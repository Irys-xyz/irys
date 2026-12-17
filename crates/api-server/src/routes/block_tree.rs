use actix_web::{HttpResponse, ResponseError as _, web};
use irys_types::{IrysBlockHeader, serialization::string_u64};
use serde::{Deserialize, Serialize};

use crate::{ApiState, error::ApiError};

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::ToSchema)]
pub struct BlockAtHeight {
    #[schema(value_type = irys_types::H256)]
    pub block_hash: String,
    #[schema(value_type = irys_types::openapi::DecimalString)]
    pub cumulative_diff: String,
    #[schema(value_type = Option<irys_types::openapi::DateTimeString>)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mined_at: Option<String>,
    #[schema(value_type = irys_types::H256)]
    pub solution_hash: String,
    pub is_tip: bool,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::ToSchema)]
pub struct ForkInfo {
    #[schema(value_type = irys_types::openapi::DecimalString)]
    #[serde(with = "string_u64")]
    pub height: u64,
    pub block_count: u32,
    pub blocks: Vec<BlockAtHeight>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::ToSchema)]
pub struct BlockTreeForksResponse {
    #[schema(value_type = irys_types::openapi::DecimalString)]
    #[serde(with = "string_u64")]
    pub current_tip_height: u64,
    #[schema(value_type = irys_types::H256)]
    pub current_tip_hash: String,
    pub forks: Vec<ForkInfo>,
    pub total_fork_count: u32,
}

/// Sorts by the number, not by its decimal text: "9" is above "10" as text.
fn heaviest_first(blocks: &mut [&IrysBlockHeader]) {
    blocks.sort_by(|a, b| b.cumulative_diff.cmp(&a.cumulative_diff));
}

#[utoipa::path(
    get,
    path = "/v1/block-tree/forks",
    operation_id = "getBlockTreeForks",
    summary = "Block tree forks",
    description = "Forks the node is currently tracking.",
    responses(
        (status = 200, description = "Forks at each height.", body = BlockTreeForksResponse),
        (status = 415, description = "Problem (`UNSUPPORTED_MEDIA_TYPE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 500, description = "Problem (`INTERNAL`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json")
    )
)]
pub async fn get_block_tree_forks(state: web::Data<ApiState>) -> HttpResponse {
    let block_tree = state.block_tree.read();

    let tip_hash = block_tree.tip;
    let tip_block = match block_tree.get_block(&tip_hash) {
        Some(block) => block,
        None => {
            return ApiError::Internal {
                err: "failed to get the tip block".to_owned(),
            }
            .error_response();
        }
    };

    let tip_height = tip_block.height;

    let mut forks: Vec<ForkInfo> = Vec::new();

    let min_height = tip_height.saturating_sub(100);

    for height in min_height..=tip_height {
        if let Some(blocks_at_height) = block_tree.get_hashes_for_height(height)
            && blocks_at_height.len() > 1
        {
            let mut blocks: Vec<_> = blocks_at_height
                .iter()
                .filter_map(|block_hash| block_tree.get_block(block_hash))
                .collect();
            heaviest_first(&mut blocks);
            let blocks_info: Vec<BlockAtHeight> = blocks
                .into_iter()
                .map(|block| BlockAtHeight {
                    block_hash: block.block_hash.to_string(),
                    cumulative_diff: block.cumulative_diff.to_string(),
                    mined_at: crate::routes::rfc3339_millis(block.timestamp.as_millis()),
                    solution_hash: block.solution_hash.to_string(),
                    is_tip: block.block_hash == tip_hash,
                })
                .collect();

            forks.push(ForkInfo {
                height,
                block_count: crate::routes::saturating_u32(blocks_at_height.len()),
                blocks: blocks_info,
            });
        }
    }

    forks.sort_by(|a, b| b.height.cmp(&a.height));

    let total_fork_count = crate::routes::saturating_u32(forks.len());

    HttpResponse::Ok().json(BlockTreeForksResponse {
        current_tip_height: tip_height,
        current_tip_hash: tip_hash.to_string(),
        forks,
        total_fork_count,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use irys_types::U256;

    #[test]
    fn forks_are_sorted_by_numeric_difficulty() {
        let headers: Vec<IrysBlockHeader> = [9_u64, 100, 10]
            .into_iter()
            .map(|difficulty| {
                let mut header = IrysBlockHeader::new_mock_header();
                header.cumulative_diff = U256::from(difficulty);
                header
            })
            .collect();
        let mut blocks: Vec<_> = headers.iter().collect();

        heaviest_first(&mut blocks);

        let order: Vec<U256> = blocks.iter().map(|b| b.cumulative_diff).collect();
        assert_eq!(order, [100_u64, 10, 9].map(U256::from));
    }

    #[test]
    fn fork_block_time_is_an_rfc3339_millisecond_timestamp() {
        let block = BlockAtHeight {
            block_hash: "block".to_owned(),
            cumulative_diff: "10".to_owned(),
            mined_at: Some("2023-11-14T22:13:20.000Z".to_owned()),
            solution_hash: "solution".to_owned(),
            is_tip: false,
        };
        let value = serde_json::to_value(block).unwrap();
        assert_eq!(value["minedAt"], "2023-11-14T22:13:20.000Z");
        assert!(value.get("timestamp").is_none());

        let without_time = serde_json::to_value(BlockAtHeight {
            block_hash: "block".to_owned(),
            cumulative_diff: "10".to_owned(),
            mined_at: None,
            solution_hash: "solution".to_owned(),
            is_tip: false,
        })
        .unwrap();
        assert!(without_time.get("minedAt").is_none());
    }
}
