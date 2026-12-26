use crate::{
    ApiState,
    error::ApiError,
    metrics::{record_chunk_error, record_chunk_processing_duration, record_chunk_received},
};
use actix_web::http::StatusCode;
use actix_web::{
    HttpResponse,
    http::header::ContentType,
    web::{self, Json},
};
use irys_actors::{HttpChunkEnqueueError, enqueue_http_chunk};
use irys_types::UnpackedChunk;
use irys_utils::ElapsedMs as _;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{info, instrument};

fn enqueue_error_status(err: &HttpChunkEnqueueError) -> StatusCode {
    match err {
        HttpChunkEnqueueError::WaitersSaturated
        | HttpChunkEnqueueError::AdmissionTimeout
        | HttpChunkEnqueueError::CacheFull => StatusCode::TOO_MANY_REQUESTS,
        HttpChunkEnqueueError::ChannelClosed => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

fn enqueue_error_message(err: &HttpChunkEnqueueError) -> &'static str {
    match err {
        HttpChunkEnqueueError::WaitersSaturated
        | HttpChunkEnqueueError::AdmissionTimeout
        | HttpChunkEnqueueError::CacheFull => "Too many requests. Please retry later.",
        HttpChunkEnqueueError::ChannelClosed => "Internal server error",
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
/// Returns 200 once the body is admitted onto the ingress channel, not after
/// merkle validation, MDBX commit, or packing. Returns 429 with a generic
/// retryable message while admission is backpressured.
#[instrument(level = "info", skip_all)]
pub async fn post_chunk(
    state: web::Data<ApiState>,
    body: Json<UnpackedChunk>,
) -> Result<HttpResponse, ApiError> {
    let start = Instant::now();

    let chunk = body.into_inner();
    let chunk_size = u64::try_from(chunk.bytes.0.len()).unwrap_or(u64::MAX);
    let data_root = chunk.data_root;
    let number = chunk.tx_offset;

    record_chunk_received(chunk_size);

    info!(chunk.data_root = ?data_root, chunk.tx_offset = ?number, "Received chunk");

    let timeout = Duration::from_millis(state.config.mempool.http_chunk_admission_timeout_millis);
    // Bound concurrent blocking-pool watermark + placement lookups under
    // `http_chunk_waiters` so a flood during `CacheFull` cannot saturate the
    // Actix blocking pool or retain unbounded decoded bodies outside semaphores.
    let lookup_guard = match Arc::clone(&state.http_chunk_waiters).try_acquire_owned() {
        Ok(permit) => permit,
        Err(tokio::sync::TryAcquireError::NoPermits) => {
            let err = HttpChunkEnqueueError::WaitersSaturated;
            record_chunk_error(enqueue_error_type(&err), true);
            return Err((enqueue_error_message(&err), enqueue_error_status(&err)).into());
        }
        Err(tokio::sync::TryAcquireError::Closed) => {
            let err = HttpChunkEnqueueError::ChannelClosed;
            record_chunk_error(enqueue_error_type(&err), false);
            return Err((enqueue_error_message(&err), enqueue_error_status(&err)).into());
        }
    };
    // Cache watermark + confirmed-SM placement check opens MDBX/RocksDB read txns:
    // keep it off the Actix worker, and fail closed if the blocking task aborts.
    let ingress_state = state.chunk_ingress_state.clone();
    let data_size = chunk.data_size;
    let cache_watermark_reached = tokio::task::spawn_blocking(move || {
        ingress_state.should_reject_http_chunk_for_cache_watermark(data_root, data_size, number)
    })
    .await
    .unwrap_or(true);
    drop(lookup_guard);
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
            Ok(HttpResponse::Ok()
                .content_type(ContentType::json())
                .finish())
        }
        Err(err) => {
            let error_type = enqueue_error_type(&err);
            let advisory = !matches!(err, HttpChunkEnqueueError::ChannelClosed);
            tracing::debug!(error_type, %err, "Rejected HTTP chunk admission");
            record_chunk_error(error_type, advisory);
            let status = enqueue_error_status(&err);
            Err((enqueue_error_message(&err), status).into())
        }
    }
}

#[cfg(test)]
mod enqueue_status_tests {
    use super::*;
    use irys_actors::HttpChunkEnqueueError;

    #[test]
    fn backpressure_errors_are_429_and_hide_internal_state() {
        for err in [
            HttpChunkEnqueueError::WaitersSaturated,
            HttpChunkEnqueueError::AdmissionTimeout,
            HttpChunkEnqueueError::CacheFull,
        ] {
            assert_eq!(enqueue_error_status(&err), StatusCode::TOO_MANY_REQUESTS);
            let msg = enqueue_error_message(&err).to_ascii_lowercase();
            assert!(!msg.contains("cache"), "must not leak cache state: {msg}");
            assert!(
                !msg.contains("watermark"),
                "must not leak watermark state: {msg}"
            );
            assert!(!msg.contains("waiter"), "must not leak waiter state: {msg}");
        }
        assert_eq!(
            enqueue_error_status(&HttpChunkEnqueueError::ChannelClosed),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert!(
            !enqueue_error_message(&HttpChunkEnqueueError::ChannelClosed)
                .to_ascii_lowercase()
                .contains("channel")
        );
        assert_eq!(
            enqueue_error_type(&HttpChunkEnqueueError::CacheFull),
            "cache_full"
        );
    }
}
