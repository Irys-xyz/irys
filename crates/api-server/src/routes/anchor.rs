use crate::ApiState;
use actix_web::{HttpResponse, http::header::ContentType, web};
use irys_types::BlockHash;
use serde::{Deserialize, Serialize};

pub async fn anchor_route(state: web::Data<ApiState>) -> HttpResponse {
    let block_index = state.block_index.clone();
    // `BlockIndex::get_latest_item` reads MDBX synchronously: keep it off the Actix worker.
    let latest =
        match tokio::task::spawn_blocking(move || block_index.read().get_latest_item()).await {
            Ok(item) => item,
            Err(e) => {
                tracing::error!(error = %e, "Anchor lookup task failed");
                return HttpResponse::InternalServerError().finish();
            }
        };

    if let Some(tip) = latest {
        let resp = AnchorResponse {
            block_hash: tip.block_hash,
        };
        HttpResponse::Ok()
            .content_type(ContentType::json())
            .body(serde_json::to_string(&resp).unwrap())
    } else {
        HttpResponse::NoContent().finish()
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AnchorResponse {
    pub block_hash: BlockHash,
}
