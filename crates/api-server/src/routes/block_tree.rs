use actix_web::http::StatusCode;
use actix_web::{HttpResponse, ResponseError as _, web};
use irys_types::serialization::{string_u64, string_u128};
use serde::{Deserialize, Serialize};

use crate::{ApiState, error::ApiError};

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BlockAtHeight {
    pub block_hash: String,
    pub cumulative_diff: String,
    #[serde(with = "string_u128")]
    pub timestamp: u128,
    pub solution_hash: String,
    pub is_tip: bool,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForkInfo {
    #[serde(with = "string_u64")]
    pub height: u64,
    pub block_count: usize,
    pub blocks: Vec<BlockAtHeight>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BlockTreeForksResponse {
    #[serde(with = "string_u64")]
    pub current_tip_height: u64,
    pub current_tip_hash: String,
    pub forks: Vec<ForkInfo>,
    pub total_fork_count: usize,
}

pub async fn get_block_tree_forks(state: web::Data<ApiState>) -> HttpResponse {
    let block_tree_guard = state.block_tree.clone();
    let result = tokio::task::spawn_blocking(move || {
        let block_tree = block_tree_guard.read();

        let tip_hash = block_tree.tip;
        let tip_block = block_tree.get_block(&tip_hash).ok_or_else(|| {
            ApiError::CustomWithStatus(
                "Failed to get the tip block".to_owned(),
                StatusCode::INTERNAL_SERVER_ERROR,
            )
        })?;

        let tip_height = tip_block.height;

        let mut forks: Vec<ForkInfo> = Vec::new();

        let min_height = tip_height.saturating_sub(100);

        for height in min_height..=tip_height {
            if let Some(blocks_at_height) = block_tree.get_hashes_for_height(height)
                && blocks_at_height.len() > 1
            {
                let mut blocks_info: Vec<BlockAtHeight> = Vec::new();

                for block_hash in blocks_at_height {
                    if let Some(block) = block_tree.get_block(block_hash) {
                        blocks_info.push(BlockAtHeight {
                            block_hash: block_hash.to_string(),
                            cumulative_diff: block.cumulative_diff.to_string(),
                            timestamp: block.timestamp.as_millis(),
                            solution_hash: block.solution_hash.to_string(),
                            is_tip: *block_hash == tip_hash,
                        });
                    }
                }

                blocks_info.sort_by(|a, b| b.cumulative_diff.cmp(&a.cumulative_diff));

                forks.push(ForkInfo {
                    height,
                    block_count: blocks_at_height.len(),
                    blocks: blocks_info,
                });
            }
        }

        forks.sort_by(|a, b| b.height.cmp(&a.height));

        let total_fork_count = forks.len();

        Ok::<BlockTreeForksResponse, ApiError>(BlockTreeForksResponse {
            current_tip_height: tip_height,
            current_tip_hash: tip_hash.to_string(),
            forks,
            total_fork_count,
        })
    })
    .await;

    match result {
        Ok(Ok(response)) => HttpResponse::Ok().json(response),
        Ok(Err(err)) => err.error_response(),
        Err(e) => ApiError::CustomWithStatus(
            format!("Block tree forks lookup failed: {e}"),
            StatusCode::INTERNAL_SERVER_ERROR,
        )
        .error_response(),
    }
}
