use crate::{
    ApiState,
    error::ApiError,
    metrics::{record_chunk_error, record_chunk_processing_duration, record_chunk_received},
};
use actix_web::http::StatusCode;
use actix_web::{
    HttpRequest, HttpResponse,
    http::header::{CONTENT_TYPE, ContentType},
    web::{self, Bytes},
};
use irys_actors::{HttpChunkEnqueueError, enqueue_http_chunk};
use irys_types::{Base64, DataRoot, H256, TxChunkOffset, UnpackedChunk};
use irys_utils::ElapsedMs as _;
use std::time::{Duration, Instant};
use tracing::{info, instrument};

/// Binary v1 wire format for `POST /v1/chunk` with `Content-Type: application/octet-stream`:
///
/// ```text
/// [0]         version: u8 = 1
/// [1..33]     data_root: [u8; 32]
/// [33..41]    data_size: u64 (little-endian)
/// [41..45]    tx_offset: u32 (little-endian)
/// [45..49]    data_path_len: u32 (little-endian)
/// [49..49+P]  data_path: [u8; P]
/// [49+P..]    bytes: raw chunk payload bytes
/// ```
pub const BINARY_CHUNK_VERSION_V1: u8 = 1;
pub const BINARY_CHUNK_HEADER_LEN: usize = 1 + 32 + 8 + 4 + 4;

fn decode_binary_chunk(buf: &[u8]) -> Result<UnpackedChunk, String> {
    if buf.len() < BINARY_CHUNK_HEADER_LEN {
        return Err(format!("binary chunk too short: {} bytes", buf.len()));
    }
    if buf[0] != BINARY_CHUNK_VERSION_V1 {
        return Err(format!("unsupported binary chunk version: {}", buf[0]));
    }
    let root: [u8; 32] = buf[1..33]
        .try_into()
        .map_err(|_| "invalid data_root slice".to_string())?;
    let data_size = u64::from_le_bytes(
        buf[33..41]
            .try_into()
            .map_err(|_| "invalid data_size slice".to_string())?,
    );
    let tx_offset = u32::from_le_bytes(
        buf[41..45]
            .try_into()
            .map_err(|_| "invalid tx_offset slice".to_string())?,
    );
    let path_len = usize::try_from(u32::from_le_bytes(
        buf[45..49]
            .try_into()
            .map_err(|_| "invalid data_path_len slice".to_string())?,
    ))
    .map_err(|_| "binary chunk data_path_len overflow".to_string())?;
    let payload_start = BINARY_CHUNK_HEADER_LEN
        .checked_add(path_len)
        .ok_or_else(|| "binary chunk data_path_len overflow".to_string())?;
    if buf.len() < payload_start {
        return Err(format!(
            "binary chunk truncated: need at least {payload_start} bytes, got {}",
            buf.len()
        ));
    }
    Ok(UnpackedChunk {
        data_root: DataRoot(H256::from(root)),
        data_size,
        tx_offset: TxChunkOffset(tx_offset),
        data_path: Base64(buf[BINARY_CHUNK_HEADER_LEN..payload_start].to_vec()),
        bytes: Base64(buf[payload_start..].to_vec()),
    })
}

fn enqueue_error_status(err: &HttpChunkEnqueueError) -> StatusCode {
    match err {
        HttpChunkEnqueueError::WaitersSaturated
        | HttpChunkEnqueueError::AdmissionTimeout
        | HttpChunkEnqueueError::CacheFull => StatusCode::SERVICE_UNAVAILABLE,
        HttpChunkEnqueueError::ChannelClosed => StatusCode::INTERNAL_SERVER_ERROR,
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
/// Accepts either `Content-Type: application/octet-stream` (fixed binary v1 framing,
/// avoiding Base64/JSON overhead) or `application/json` (`UnpackedChunk`).
/// Returns 200 once the body is admitted onto the ingress channel, not after
/// merkle validation, MDBX commit, or packing. Returns 503 while admission is
/// saturated or the chunk cache is at its size watermark.
#[instrument(level = "info", skip_all)]
pub async fn post_chunk(
    req: HttpRequest,
    state: web::Data<ApiState>,
    body: Bytes,
) -> Result<HttpResponse, ApiError> {
    let start = Instant::now();

    let is_binary = req
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.starts_with("application/octet-stream"));
    let chunk: UnpackedChunk = if is_binary {
        decode_binary_chunk(&body).map_err(|msg| (msg, StatusCode::BAD_REQUEST))?
    } else {
        serde_json::from_slice(&body).map_err(|err| {
            (
                format!("JSON decode/parse error: {err}"),
                StatusCode::BAD_REQUEST,
            )
        })?
    };
    let chunk_size = u64::try_from(chunk.bytes.0.len()).unwrap_or(u64::MAX);
    let data_root = chunk.data_root;
    let number = chunk.tx_offset;

    record_chunk_received(chunk_size);

    info!(chunk.data_root = ?data_root, chunk.tx_offset = ?number, "Received chunk");

    let timeout = Duration::from_millis(state.config.mempool.http_chunk_admission_timeout_millis);
    // `cache_watermark_reached` opens a cache MDBX read transaction: keep it off the Actix worker.
    let ingress_state = state.chunk_ingress_state.clone();
    let cache_watermark_reached =
        tokio::task::spawn_blocking(move || ingress_state.cache_watermark_reached())
            .await
            .unwrap_or(false);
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
            record_chunk_error(error_type, advisory);
            let status = enqueue_error_status(&err);
            Err((err.to_string(), status).into())
        }
    }
}

#[cfg(test)]
mod enqueue_status_tests {
    use super::*;
    use irys_actors::HttpChunkEnqueueError;

    #[test]
    fn waiters_and_timeout_are_503_channel_is_500() {
        assert_eq!(
            enqueue_error_status(&HttpChunkEnqueueError::WaitersSaturated),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            enqueue_error_status(&HttpChunkEnqueueError::AdmissionTimeout),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            enqueue_error_status(&HttpChunkEnqueueError::ChannelClosed),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    #[test]
    fn cache_full_is_503_cache_full() {
        assert_eq!(
            enqueue_error_status(&HttpChunkEnqueueError::CacheFull),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            enqueue_error_type(&HttpChunkEnqueueError::CacheFull),
            "cache_full"
        );
    }

    #[test]
    fn decode_binary_chunk_round_trips() {
        let root = [0xAB_u8; 32];
        let data_size: u64 = 33_554_432;
        let tx_offset: u32 = 42;
        let path = vec![1_u8, 2, 3, 4, 5];
        let payload = vec![0xCD_u8; 256];

        let mut buf = Vec::with_capacity(BINARY_CHUNK_HEADER_LEN + path.len() + payload.len());
        buf.push(BINARY_CHUNK_VERSION_V1);
        buf.extend_from_slice(&root);
        buf.extend_from_slice(&data_size.to_le_bytes());
        buf.extend_from_slice(&tx_offset.to_le_bytes());
        buf.extend_from_slice(&(u32::try_from(path.len()).unwrap()).to_le_bytes());
        buf.extend_from_slice(&path);
        buf.extend_from_slice(&payload);

        let chunk = decode_binary_chunk(&buf).expect("valid binary chunk");
        assert_eq!(chunk.data_root, DataRoot(H256::from(root)));
        assert_eq!(chunk.data_size, data_size);
        assert_eq!(chunk.tx_offset, TxChunkOffset(tx_offset));
        assert_eq!(chunk.data_path.0, path);
        assert_eq!(chunk.bytes.0, payload);
    }

    #[test]
    fn decode_binary_chunk_rejects_malformed_inputs() {
        assert!(decode_binary_chunk(&[1_u8; 10]).is_err());

        let mut bad_version = vec![0_u8; BINARY_CHUNK_HEADER_LEN];
        bad_version[0] = 2;
        assert!(decode_binary_chunk(&bad_version).is_err());

        let mut truncated_path = vec![0_u8; BINARY_CHUNK_HEADER_LEN];
        truncated_path[0] = BINARY_CHUNK_VERSION_V1;
        truncated_path[45..49].copy_from_slice(&10_u32.to_le_bytes());
        assert!(decode_binary_chunk(&truncated_path).is_err());
    }
}
