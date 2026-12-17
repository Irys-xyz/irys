use crate::{
    ApiState,
    error::{ADMISSION_SATURATED_RETRY_AFTER, ApiError, CACHE_FULL_RETRY_AFTER},
    extract::Json,
    metrics::{record_chunk_error, record_chunk_processing_duration, record_chunk_received},
};
use actix_web::{HttpResponse, http::header::ContentType, web};
use irys_actors::{
    AdvisoryChunkIngressError, ChunkIngressError, CriticalChunkIngressError, HttpChunkEnqueueError,
    Precheck, admit_http_chunk, send_admitted_http_chunk,
};
use irys_types::{Base64, DataRoot, TxChunkOffset, UnpackedChunk, string_u64};
use irys_utils::ElapsedMs as _;
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};
use tracing::{error, info, instrument};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[derive(utoipa::ToSchema)]
pub struct ChunkRequest {
    data_root: DataRoot,
    #[schema(value_type = irys_types::openapi::DecimalString)]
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

/// Which POST path received the chunk. Both run the same check.
#[derive(Clone, Copy)]
pub(crate) enum ChunkPostPath {
    /// `POST /v1/chunks`. 204 when checked or already stored, 202 when parked.
    Current,
    /// `POST /v1/chunk`. 200 for every accepted chunk, parked included.
    Legacy,
}

fn chunk_accepted_response(path: ChunkPostPath, precheck: &Precheck) -> HttpResponse {
    match path {
        ChunkPostPath::Legacy => HttpResponse::Ok()
            .content_type(ContentType::json())
            .finish(),
        ChunkPostPath::Current => match precheck {
            Precheck::Parked { .. } => HttpResponse::Accepted().finish(),
            Precheck::Checked { .. } | Precheck::Duplicate => HttpResponse::NoContent().finish(),
        },
    }
}

/// A rejected chunk is 400. A node-side failure is 500 or 503, never 400.
fn chunk_check_error(error: &ChunkIngressError) -> ApiError {
    match error {
        ChunkIngressError::Critical(CriticalChunkIngressError::InvalidProof) => {
            ApiError::InvalidProof
        }
        ChunkIngressError::Critical(CriticalChunkIngressError::InvalidChunkSize) => {
            ApiError::InvalidChunkSize
        }
        ChunkIngressError::Critical(CriticalChunkIngressError::InvalidDataSize) => {
            ApiError::InvalidDataSize
        }
        ChunkIngressError::Critical(CriticalChunkIngressError::InvalidOffset(_)) => {
            ApiError::InvalidOffset
        }
        ChunkIngressError::Critical(
            CriticalChunkIngressError::DatabaseError
            | CriticalChunkIngressError::ServiceUninitialized
            | CriticalChunkIngressError::Other(_),
        ) => ApiError::Internal {
            err: error.to_string(),
        },
        ChunkIngressError::Advisory(AdvisoryChunkIngressError::PreHeaderOversizedBytes) => {
            ApiError::OversizedBytes
        }
        ChunkIngressError::Advisory(AdvisoryChunkIngressError::PreHeaderOversizedDataPath) => {
            ApiError::OversizedDataPath
        }
        ChunkIngressError::Advisory(AdvisoryChunkIngressError::PreHeaderInvalidOffset(_)) => {
            ApiError::OffsetExceedsSize
        }
        ChunkIngressError::Advisory(
            AdvisoryChunkIngressError::Overloaded
            | AdvisoryChunkIngressError::PartialWrite
            | AdvisoryChunkIngressError::PreHeaderOffsetExceedsCap,
        ) => ApiError::Unavailable {
            err: error.error_type().to_owned(),
            retry_after: ADMISSION_SATURATED_RETRY_AFTER,
        },
        ChunkIngressError::Advisory(AdvisoryChunkIngressError::Other(_)) => ApiError::Internal {
            err: error.error_type().to_owned(),
        },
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

/// Handles `POST /v1/chunks`. Checks the chunk after admission and before
/// enqueue. 204 when the proof is valid and a header or a placement is known,
/// or the chunk is already stored. 202 when the proof is valid and no header
/// for this commitment is known yet. 400 when the chunk is rejected.
#[instrument(level = "info", skip_all)]
#[utoipa::path(
    post,
    path = "/v1/chunks",
    operation_id = "submitChunk",
    summary = "Submit a chunk",
    description = "Accept one unpacked chunk.",
    responses(
        (status = 204, description = "The chunk is stored, or its proof was already known."),
        (status = 202, description = "The proof is valid and no header for this data is known yet."),
        (status = 400, description = "Problem (`MALFORMED_BODY`, `UNKNOWN_FIELD`, `INVALID_PROOF`, `INVALID_CHUNK_SIZE`, `INVALID_DATA_SIZE`, `INVALID_OFFSET`, `OVERSIZED_BYTES`, `OVERSIZED_DATA_PATH`, `OFFSET_EXCEEDS_SIZE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 413, description = "Problem (`CONTENT_TOO_LARGE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 415, description = "Problem (`UNSUPPORTED_MEDIA_TYPE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 500, description = "Problem (`INTERNAL`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 503, description = "Problem (`UNAVAILABLE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json", headers(("Retry-After" = String, description = "Seconds to wait before the next try.")))
    )
)]
pub async fn post_chunk(
    state: web::Data<ApiState>,
    body: Json<ChunkRequest>,
) -> Result<HttpResponse, ApiError> {
    post_chunk_inner(state, body.into_inner().into(), ChunkPostPath::Current).await
}

#[instrument(level = "info", skip_all)]
pub(crate) async fn post_chunk_inner(
    state: web::Data<ApiState>,
    chunk: UnpackedChunk,
    path: ChunkPostPath,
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
        .cache_size
        .run(move || ingress_state.cache_watermark_reached())
        .await?;
    let guard = match admit_http_chunk(
        &state.http_chunk_admission,
        &state.http_chunk_waiters,
        timeout,
        &state.chunk_ingress_state.http_ingress_open,
        cache_watermark_reached,
    )
    .await
    {
        Ok(guard) => guard,
        Err(err) => return Err(record_enqueue_error(&err)),
    };

    let runtime = tokio::runtime::Handle::current();
    let ingress = state.chunk_ingress_state.clone();
    let checked = state
        .blocking_pools
        .proof
        .run(move || {
            let result = runtime.block_on(ingress.precheck_http_chunk(&chunk));
            (chunk, result)
        })
        .await;
    let (chunk, precheck) = match checked {
        Ok((chunk, Ok(precheck))) => (chunk, precheck),
        Ok((_, Err(error))) => {
            drop(guard);
            return Err(record_check_error(&error));
        }
        Err(error) => {
            // The proof group did not run the check. Release admission now.
            drop(guard);
            let saturated = matches!(error, ApiError::Unavailable { .. });
            record_chunk_error(
                if saturated {
                    "proof_saturated"
                } else {
                    "proof_check_failed"
                },
                saturated,
            );
            return Err(error);
        }
    };

    if let Err(err) = send_admitted_http_chunk(
        chunk,
        &state.chunk_ingress,
        guard,
        &state.chunk_ingress_state.http_ingress_open,
    ) {
        return Err(record_enqueue_error(&err));
    }
    record_chunk_processing_duration(start.elapsed_ms());
    Ok(chunk_accepted_response(path, &precheck))
}

fn record_enqueue_error(err: &HttpChunkEnqueueError) -> ApiError {
    let advisory = !matches!(err, HttpChunkEnqueueError::ChannelClosed);
    record_chunk_error(enqueue_error_type(err), advisory);
    enqueue_error(err)
}

fn record_check_error(error: &ChunkIngressError) -> ApiError {
    record_chunk_error(error.error_type(), error.is_advisory());
    let api_error = chunk_check_error(error);
    if matches!(api_error, ApiError::Internal { .. }) {
        error!(%error, "chunk check failed");
    }
    api_error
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
        use irys_types::{DataCommitment, H256};

        let parked = Precheck::Parked {
            data_commitment: DataCommitment(H256::zero()),
            validation: Duration::ZERO,
        };
        assert_eq!(
            chunk_accepted_response(ChunkPostPath::Current, &parked).status(),
            StatusCode::ACCEPTED
        );
        assert_eq!(
            chunk_accepted_response(ChunkPostPath::Current, &Precheck::Duplicate).status(),
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            chunk_accepted_response(ChunkPostPath::Legacy, &parked).status(),
            StatusCode::OK
        );
        assert_eq!(
            chunk_accepted_response(ChunkPostPath::Legacy, &Precheck::Duplicate).status(),
            StatusCode::OK
        );
    }

    #[test]
    fn a_reject_is_400_and_a_node_failure_is_not() {
        use irys_actors::ChunkIngressError;

        assert_eq!(
            chunk_check_error(&ChunkIngressError::Critical(
                CriticalChunkIngressError::InvalidProof
            ))
            .status_code(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            chunk_check_error(&ChunkIngressError::Critical(
                CriticalChunkIngressError::InvalidDataSize
            ))
            .code(),
            irys_api_routes::problem::NodeCode::InvalidDataSize
        );
        assert_eq!(
            chunk_check_error(&ChunkIngressError::Critical(
                CriticalChunkIngressError::InvalidOffset("hidden".to_owned())
            ))
            .code(),
            irys_api_routes::problem::NodeCode::InvalidOffset
        );
        assert_eq!(
            chunk_check_error(&ChunkIngressError::Critical(
                CriticalChunkIngressError::InvalidChunkSize
            ))
            .code(),
            irys_api_routes::problem::NodeCode::InvalidChunkSize
        );
        assert_eq!(
            chunk_check_error(&ChunkIngressError::Advisory(
                AdvisoryChunkIngressError::PreHeaderOversizedBytes
            ))
            .code(),
            irys_api_routes::problem::NodeCode::OversizedBytes
        );
        assert_eq!(
            chunk_check_error(&ChunkIngressError::Advisory(
                AdvisoryChunkIngressError::PreHeaderOversizedDataPath
            ))
            .code(),
            irys_api_routes::problem::NodeCode::OversizedDataPath
        );
        assert_eq!(
            chunk_check_error(&ChunkIngressError::Advisory(
                AdvisoryChunkIngressError::PreHeaderInvalidOffset("hidden".to_owned())
            ))
            .code(),
            irys_api_routes::problem::NodeCode::OffsetExceedsSize
        );
        assert_eq!(
            chunk_check_error(&ChunkIngressError::Critical(
                CriticalChunkIngressError::DatabaseError
            ))
            .status_code(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(
            chunk_check_error(&ChunkIngressError::Advisory(
                AdvisoryChunkIngressError::PreHeaderOffsetExceedsCap
            ))
            .status_code(),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }
}
