use crate::{ApiState, error::ApiError};
use actix_web::{HttpResponse, web};
use irys_types::BlockHash;
use serde::{Deserialize, Serialize};

#[utoipa::path(
    get,
    path = "/v1/anchor",
    operation_id = "getAnchor",
    summary = "Anchor",
    description = "A recent block hash a new transaction can anchor to.",
    responses(
        (status = 200, description = "Anchor block hash.", body = AnchorResponse),
        (status = 415, description = "Problem (`UNSUPPORTED_MEDIA_TYPE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 500, description = "Problem (`INTERNAL`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 503, description = "Problem (`UNAVAILABLE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json", headers(("Retry-After" = String, description = "Seconds to wait before the next try.")))
    )
)]
pub async fn anchor_route(state: web::Data<ApiState>) -> Result<HttpResponse, ApiError> {
    let block_index = state.block_index.inner();
    let tip = state
        .blocking_pools
        .database
        .run(move || block_index.try_latest_item())
        .await?
        .map_err(|error| ApiError::Internal {
            err: format!("failed to read anchor: {error:#}"),
        })?
        .ok_or(ApiError::EmptyCanonicalChain)?
        .1;
    Ok(HttpResponse::Ok().json(AnchorResponse {
        block_hash: tip.block_hash,
    }))
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
#[derive(utoipa::ToSchema)]
pub struct AnchorResponse {
    #[schema(value_type = irys_types::H256, required)]
    pub block_hash: BlockHash,
}
