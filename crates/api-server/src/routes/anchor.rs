use crate::{ApiState, error::ApiError};
use actix_web::{HttpResponse, web};
use irys_types::BlockHash;
use serde::{Deserialize, Serialize};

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
pub struct AnchorResponse {
    pub block_hash: BlockHash,
}
