use crate::{ApiState, error::ApiError, extract::Path};
use actix_web::{
    HttpResponse,
    http::header::ContentType,
    web::{self},
};

use irys_types::{ChunkFormat, DataCommitment, H256};
use serde::Deserialize;
use tracing::debug;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::IntoParams)]
pub struct LedgerChunkApiPath {
    #[param(value_type = irys_types::openapi::LedgerId)]
    ledger_id: u32,
    #[param(value_type = irys_types::openapi::DecimalString)]
    ledger_offset: u64,
}

#[utoipa::path(
    get,
    path = "/v1/chunks/ledger/{ledgerId}/{ledgerOffset}",
    params(LedgerChunkApiPath),
    operation_id = "getChunkByLedgerOffset",
    summary = "Chunk by ledger offset",
    description = "One packed chunk at a ledger offset.",
    responses(
        (status = 200, description = "The packed chunk.", body = irys_types::ChunkFormat),
        (status = 400, description = "Problem (`INVALID_PATH_PARAMETER`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 404, description = "Problem (`NOT_FOUND`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 415, description = "Problem (`UNSUPPORTED_MEDIA_TYPE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 500, description = "Problem (`INTERNAL`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 503, description = "Problem (`UNAVAILABLE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json", headers(("Retry-After" = String, description = "Seconds to wait before the next try.")))
    )
)]
pub async fn get_chunk_by_ledger_offset(
    state: web::Data<ApiState>,
    path: Path<LedgerChunkApiPath>,
) -> Result<HttpResponse, ApiError> {
    let ledger = crate::routes::parse_ledger_id(path.ledger_id)?;
    let provider = state.chunk_provider.clone();
    let offset = path.ledger_offset;
    let lookup = state
        .blocking_pools
        .chunk
        .run(move || provider.get_chunk_by_ledger_offset(ledger, offset.into()))
        .await?;

    match lookup {
        Ok(Some(chunk)) => Ok(HttpResponse::Ok()
            .content_type(ContentType::json())
            .json(ChunkFormat::Packed(chunk))),
        Ok(None) => Err(ApiError::ErrNoId {
            id: format!("{}:{}", path.ledger_id, path.ledger_offset),
            err: "chunk not found".to_owned(),
        }),
        Err(e) => {
            debug!(
                "Error retrieving chunk: ledger_id:{} chunk_offset: {} {}",
                path.ledger_id, path.ledger_offset, e
            );
            Err(ApiError::Internal {
                err: format!("error retrieving chunk: {e}"),
            })
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::IntoParams)]
pub struct DataCommitmentChunkApiPath {
    #[param(value_type = irys_types::openapi::LedgerId)]
    ledger_id: u32,
    #[param(value_type = irys_types::H256)]
    data_commitment: String,
    #[param(value_type = irys_types::openapi::DecimalString)]
    offset: u32,
}

/// Parses the base58 text of a data commitment. A malformed one is the
/// client's error.
fn parse_data_commitment(text: &str) -> Result<DataCommitment, ApiError> {
    let invalid = |reason: String| ApiError::InvalidCommitment { err: reason };
    let hash = irys_types::decode_base58_exact::<32>(text).map_err(|e| invalid(e.to_string()))?;
    Ok(DataCommitment(H256(hash)))
}

/// Chunk `offset` of the data with `data_commitment`.
///
/// Data is keyed by the data commitment, which fixes the tree root and the
/// data size. The lookup is a point lookup: the local placements of the
/// commitment, then the chunk cache row of the commitment.
#[utoipa::path(
    get,
    path = "/v1/chunks/data-commitment/{ledgerId}/{dataCommitment}/{offset}",
    params(DataCommitmentChunkApiPath),
    operation_id = "getChunkByDataCommitmentOffset",
    summary = "Chunk by data commitment",
    description = "One packed chunk addressed by its data commitment and offset.",
    responses(
        (status = 200, description = "The packed chunk.", body = irys_types::ChunkFormat),
        (status = 400, description = "Problem (`INVALID_PATH_PARAMETER`, `INVALID_COMMITMENT`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 404, description = "Problem (`NOT_FOUND`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 415, description = "Problem (`UNSUPPORTED_MEDIA_TYPE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 500, description = "Problem (`INTERNAL`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 503, description = "Problem (`UNAVAILABLE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json", headers(("Retry-After" = String, description = "Seconds to wait before the next try.")))
    )
)]
pub async fn get_chunk_by_data_commitment_offset(
    state: web::Data<ApiState>,
    path: Path<DataCommitmentChunkApiPath>,
) -> Result<HttpResponse, ApiError> {
    let ledger = crate::routes::parse_ledger_id(path.ledger_id)?;
    let data_commitment = parse_data_commitment(&path.data_commitment)?;

    let provider = state.chunk_provider.clone();
    let offset = path.offset;
    let lookup = state
        .blocking_pools
        .chunk
        .run(move || provider.get_chunk_by_commitment(ledger, data_commitment, offset.into()))
        .await?;
    data_commitment_chunk_response(lookup)
}

/// HTTP response for a data commitment chunk lookup.
fn data_commitment_chunk_response(
    lookup: eyre::Result<Option<ChunkFormat>>,
) -> Result<HttpResponse, ApiError> {
    match lookup {
        Ok(Some(chunk)) => Ok(HttpResponse::Ok()
            .content_type(ContentType::json())
            .json(chunk)),
        Ok(None) => Err(ApiError::ErrNoId {
            id: "data commitment chunk".to_owned(),
            err: "chunk not found".to_owned(),
        }),
        Err(e) => Err(ApiError::Internal {
            err: format!("error retrieving chunk: {e}"),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::http::StatusCode;
    use actix_web::{App, ResponseError as _, test};
    use irys_types::ToBase58 as _;

    async fn commitment_status(uri: &str) -> StatusCode {
        async fn handler(path: Path<DataCommitmentChunkApiPath>) -> Result<HttpResponse, ApiError> {
            let data_commitment = parse_data_commitment(&path.data_commitment)?;
            // Only the known commitment has a chunk.
            let known = DataCommitment(H256::repeat_byte(1));
            data_commitment_chunk_response(Ok((data_commitment == known).then(|| {
                ChunkFormat::Packed(irys_types::PackedChunk::for_test(
                    irys_types::partition_packing::PartitionPacking::Sha256Matrix { iterations: 1 },
                ))
            })))
        }
        let app = test::init_service(App::new().route(
            "/chunks/data-commitment/{ledgerId}/{dataCommitment}/{offset}",
            web::get().to(handler),
        ))
        .await;
        test::call_service(&app, test::TestRequest::get().uri(uri).to_request())
            .await
            .status()
    }

    #[actix_web::test]
    async fn commitment_path_is_ok_for_a_known_commitment() {
        let known = H256::repeat_byte(1).0.to_base58();
        let uri = format!("/chunks/data-commitment/1/{known}/0");
        assert_eq!(commitment_status(&uri).await, StatusCode::OK);
    }

    #[actix_web::test]
    async fn unknown_commitment_is_not_found() {
        let unknown = H256::repeat_byte(2).0.to_base58();
        let uri = format!("/chunks/data-commitment/1/{unknown}/0");
        assert_eq!(commitment_status(&uri).await, StatusCode::NOT_FOUND);
    }

    #[actix_web::test]
    async fn malformed_commitment_is_a_bad_request() {
        for malformed in ["not-base58-0OIl", "abc", ""] {
            let error = parse_data_commitment(malformed).expect_err("malformed commitment");
            assert_eq!(error.status_code(), StatusCode::BAD_REQUEST, "{malformed}");
        }
        assert_eq!(
            commitment_status("/chunks/data-commitment/1/abc/0").await,
            StatusCode::BAD_REQUEST
        );
    }

    #[actix_web::test]
    async fn storage_error_is_an_internal_error() {
        let error = data_commitment_chunk_response(Err(eyre::eyre!("disk"))).expect_err("error");
        assert_eq!(error.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
    }
}
