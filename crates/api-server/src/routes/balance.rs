use crate::{
    ApiState,
    error::ApiError,
    extract::{Json, Path, Query},
};
use actix_web::web;
use irys_actors::block_tree_service;
use irys_types::{IrysAddress, U256, u64_stringify};
use reth::providers::{BlockNumReader as _, ProviderError, StateProviderFactory};
use serde::{Deserialize, Serialize};
use std::str::FromStr as _;
use tracing::error;

use super::block_selector::BlockSelector;

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct BalanceResponse {
    pub address: IrysAddress,
    pub balance: U256,
    #[serde(with = "u64_stringify")]
    pub block_height: u64,
    pub block_parameter: String,
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BalanceQuery {
    #[serde(default = "default_block_param")]
    pub block: String,
}

#[must_use]
fn default_block_param() -> String {
    "latest".to_string()
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct BalancePath {
    address: IrysAddress,
}

/// Query account balance at specified block.
pub async fn get_balance(
    state: web::Data<ApiState>,
    address: Path<BalancePath>,
    query: Query<BalanceQuery>,
) -> Result<Json<BalanceResponse>, ApiError> {
    let address = address.address;
    let BalanceQuery { block } = query.into_inner();
    let block_param =
        BlockSelector::from_str(&block).map_err(|error| ApiError::InvalidQueryParameter {
            name: "block",
            err: error,
        })?;
    let provider = &state.reth_provider.provider;

    let (balance, block_height) = match block_param {
        BlockSelector::Latest => {
            let resolved_block_num = provider.last_block_number().map_err(|e| {
                error!("Failed to get latest block number: {}", e);
                ApiError::BalanceUnavailable {
                    reason: "Unable to retrieve latest block".to_string(),
                }
            })?;
            let state_provider = provider
                .history_by_block_number(resolved_block_num)
                .map_err(|e| state_lookup_error(&e, &block))?;
            let balance = query_balance(&state_provider, &address)?;

            (balance, resolved_block_num)
        }
        BlockSelector::Earliest | BlockSelector::Height(0) => {
            balance_at_height(provider, &address, 0, &block)?
        }
        BlockSelector::Height(height) => balance_at_height(provider, &address, height, &block)?,
        BlockSelector::Pending | BlockSelector::Safe | BlockSelector::Finalized => {
            return Err(ApiError::NotImplemented {
                feature: format!("Block parameter '{block}' not supported"),
            });
        }
        BlockSelector::Hash(irys_block_hash) => {
            let irys_block_header = block_tree_service::get_block_header(
                &state.block_tree,
                &state.db,
                irys_block_hash,
                false,
            )
            .map_err(|e| {
                error!("Error looking up block header: {}", e);
                ApiError::BalanceUnavailable {
                    reason: "Unable to retrieve block header".to_string(),
                }
            })?
            .ok_or_else(|| {
                error!(block.hash = %irys_block_hash, "Irys block not found in block tree or database");
                ApiError::BlockNotFound {
                    block_hash: irys_block_hash.to_string(),
                }
            })?;

            let resolved_block_num = irys_block_header.height;

            // By the EVM hash, not by the height: for a block on a fork, the height
            // names the canonical block, whose state is different.
            let state_provider = provider
                .history_by_block_hash(irys_block_header.evm_block_hash)
                .map_err(|e| state_lookup_error(&e, &block))?;
            let balance = query_balance(&state_provider, &address)?;

            (balance, resolved_block_num)
        }
    };

    Ok(Json(BalanceResponse {
        address,
        balance,
        block_height,
        block_parameter: block,
    }))
}

fn balance_at_height(
    provider: &impl StateProviderFactory,
    address: &IrysAddress,
    height: u64,
    received: &str,
) -> Result<(U256, u64), ApiError> {
    let state_provider = provider
        .history_by_block_number(height)
        .map_err(|error| state_lookup_error(&error, received))?;
    Ok((query_balance(&state_provider, address)?, height))
}

/// The node has no state for the block: it does not exist, it is not on the
/// canonical chain, or its state was pruned. A retry does not help, so it is a
/// `404`. Any other provider error is a `503`.
fn state_lookup_error(error: &ProviderError, block: &str) -> ApiError {
    match error {
        ProviderError::HeaderNotFound(_)
        | ProviderError::BlockHashNotFound(_)
        | ProviderError::StateForHashNotFound(_)
        | ProviderError::StateForNumberNotFound(_)
        | ProviderError::StateAtBlockPruned(_) => ApiError::BlockNotFound {
            block_hash: block.to_string(),
        },
        _ => {
            error!("Failed to get state at block {}: {}", block, error);
            ApiError::BalanceUnavailable {
                reason: "Unable to retrieve state at requested block".to_string(),
            }
        }
    }
}

fn query_balance(
    state_provider: &impl reth::providers::StateProvider,
    address: &IrysAddress,
) -> Result<U256, ApiError> {
    Ok(state_provider
        .account_balance(&(address.into()))
        .map_err(|e| {
            error!("Failed to query balance for address {}: {}", address, e);
            ApiError::BalanceUnavailable {
                reason: "Unable to retrieve account balance".to_string(),
            }
        })?
        .map(std::convert::Into::into)
        .unwrap_or(U256::zero()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::{ResponseError as _, http::StatusCode};
    use reth::revm::primitives::B256;
    use rstest::rstest;

    #[rstest]
    #[case(ProviderError::HeaderNotFound(7_u64.into()), StatusCode::NOT_FOUND)]
    #[case(ProviderError::BlockHashNotFound(B256::ZERO), StatusCode::NOT_FOUND)]
    #[case(ProviderError::StateForHashNotFound(B256::ZERO), StatusCode::NOT_FOUND)]
    #[case(ProviderError::StateForNumberNotFound(7), StatusCode::NOT_FOUND)]
    #[case(ProviderError::StateAtBlockPruned(7), StatusCode::NOT_FOUND)]
    #[case(ProviderError::BestBlockNotFound, StatusCode::SERVICE_UNAVAILABLE)]
    fn missing_block_state_is_not_found(
        #[case] error: ProviderError,
        #[case] expected: StatusCode,
    ) {
        assert_eq!(state_lookup_error(&error, "7").status_code(), expected);
    }
}
