use crate::{
    ApiState,
    error::{ADMISSION_SATURATED_RETRY_AFTER, ApiError, CACHE_FULL_RETRY_AFTER},
    extract::Json,
    metrics::{record_chunk_error, record_chunk_processing_duration, record_chunk_received},
};
use actix_web::{HttpResponse, http::header::ContentType, web};
use irys_actors::{HttpChunkEnqueueError, enqueue_http_chunk};
use irys_types::{Base64, DataRoot, TxChunkOffset, UnpackedChunk, string_u64};
use irys_utils::ElapsedMs as _;
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};
use tracing::{info, instrument};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ChunkRequest {
    data_root: DataRoot,
    #[serde(with = "string_u64")]
    data_size: u64,
    data_path: Base64,
    bytes: Base64,
    tx_offset: TxChunkOffset,
}

impl From<UnpackedChunk> for ChunkRequest {
    fn from(value: UnpackedChunk) -> Self {
        Self {
            data_root: value.data_root,
            data_size: value.data_size,
            data_path: value.data_path,
            bytes: value.bytes,
            tx_offset: value.tx_offset,
        }
    }
}

impl From<ChunkRequest> for UnpackedChunk {
    fn from(value: ChunkRequest) -> Self {
        Self {
            data_root: value.data_root,
            data_size: value.data_size,
            data_path: value.data_path,
            bytes: value.bytes,
            tx_offset: value.tx_offset,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum PostChunkResponse {
    Accepted,
    Legacy,
}

fn post_chunk_response(response: PostChunkResponse) -> HttpResponse {
    match response {
        PostChunkResponse::Accepted => HttpResponse::Accepted().finish(),
        PostChunkResponse::Legacy => HttpResponse::Ok()
            .content_type(ContentType::json())
            .finish(),
    }
}

fn enqueue_error(err: &HttpChunkEnqueueError) -> ApiError {
    let retry_after = match err {
        HttpChunkEnqueueError::WaitersSaturated | HttpChunkEnqueueError::AdmissionTimeout => {
            ADMISSION_SATURATED_RETRY_AFTER
        }
        HttpChunkEnqueueError::CacheFull => CACHE_FULL_RETRY_AFTER,
        HttpChunkEnqueueError::ChannelClosed => {
            return ApiError::Internal {
                err: err.to_string(),
            };
        }
    };
    ApiError::Unavailable {
        err: err.to_string(),
        retry_after,
    }
}

fn enqueue_error_type(err: &HttpChunkEnqueueError) -> &'static str {
    match err {
        HttpChunkEnqueueError::WaitersSaturated => "waiters_saturated",
        HttpChunkEnqueueError::AdmissionTimeout => "admission_timeout",
        HttpChunkEnqueueError::CacheFull => "cache_full",
        HttpChunkEnqueueError::ChannelClosed => "channel_error",
    }
}

/// Handles the HTTP POST request for adding a chunk to the chunk ingress service.
/// Returns 202 once the body is admitted onto the ingress channel, not after
/// merkle validation, MDBX commit, or packing. Returns 503 while admission is
/// saturated or the chunk cache is at its size watermark.
#[instrument(level = "info", skip_all)]
pub async fn post_chunk(
    state: web::Data<ApiState>,
    body: Json<ChunkRequest>,
) -> Result<HttpResponse, ApiError> {
    post_chunk_inner(state, body.into_inner().into(), PostChunkResponse::Accepted).await
}

#[instrument(level = "info", skip_all)]
pub(crate) async fn post_chunk_inner(
    state: web::Data<ApiState>,
    chunk: UnpackedChunk,
    response: PostChunkResponse,
) -> Result<HttpResponse, ApiError> {
    let start = Instant::now();

    let chunk_size = u64::try_from(chunk.bytes.0.len()).unwrap_or(u64::MAX);
    let data_root = chunk.data_root;
    let number = chunk.tx_offset;

    record_chunk_received(chunk_size);

    info!(chunk.data_root = ?data_root, chunk.tx_offset = ?number, "Received chunk");

    let timeout = Duration::from_millis(state.config.mempool.http_chunk_admission_timeout_millis);
    let ingress_state = state.chunk_ingress_state.clone();
    let cache_watermark_reached = state
        .blocking_pools
        .chunk
        .run(move || ingress_state.cache_watermark_reached())
        .await?;
    match enqueue_http_chunk(
        chunk,
        &state.chunk_ingress,
        &state.http_chunk_admission,
        &state.http_chunk_waiters,
        timeout,
        &state.chunk_ingress_state.http_ingress_open,
        cache_watermark_reached,
    )
    .await
    {
        Ok(()) => {
            record_chunk_processing_duration(start.elapsed_ms());
            Ok(post_chunk_response(response))
        }
        Err(err) => {
            let error_type = enqueue_error_type(&err);
            let advisory = !matches!(err, HttpChunkEnqueueError::ChannelClosed);
            record_chunk_error(error_type, advisory);
            Err(enqueue_error(&err))
        }
    }
}

#[cfg(test)]
mod enqueue_status_tests {
    use super::*;
    use actix_web::{ResponseError as _, http::StatusCode};
    use irys_actors::HttpChunkEnqueueError;

    #[test]
    fn waiters_and_timeout_are_503_channel_is_500() {
        assert_eq!(
            enqueue_error(&HttpChunkEnqueueError::WaitersSaturated).status_code(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            enqueue_error(&HttpChunkEnqueueError::AdmissionTimeout).status_code(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            enqueue_error(&HttpChunkEnqueueError::ChannelClosed).status_code(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    #[test]
    fn cache_full_is_503_cache_full() {
        assert_eq!(
            enqueue_error(&HttpChunkEnqueueError::CacheFull).status_code(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            enqueue_error_type(&HttpChunkEnqueueError::CacheFull),
            "cache_full"
        );
    }

    #[test]
    fn chunk_post_success_forms_preserve_legacy_behavior() {
        assert_eq!(
            post_chunk_response(PostChunkResponse::Accepted).status(),
            StatusCode::ACCEPTED
        );
        assert_eq!(
            post_chunk_response(PostChunkResponse::Legacy).status(),
            StatusCode::OK
        );
    }
}
