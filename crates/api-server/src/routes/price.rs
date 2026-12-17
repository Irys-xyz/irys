use actix_web::{HttpResponse, Result as ActixResult, web};
use irys_types::{
    CommitmentTransaction, DataLedger, IrysAddress, PledgeDataProvider as _, U256,
    serialization::string_u64,
};
use serde::{Deserialize, Serialize};

use irys_domain::HardforkConfigExt as _;

use crate::routes::parse_ledger_id;
use crate::{
    ApiState,
    error::{ApiError, NO_CANONICAL_CHAIN_RETRY_AFTER},
    extract::Path,
};

#[derive(Serialize, Deserialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::ToSchema)]
pub struct PriceInfo {
    pub perm_fee: U256,
    pub term_fee: U256,
    #[schema(value_type = irys_types::openapi::LedgerId)]
    #[serde(rename = "ledgerId", alias = "ledger")]
    pub ledger: u32,
    #[schema(value_type = irys_types::openapi::DecimalString)]
    #[serde(with = "string_u64")]
    pub bytes: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::IntoParams)]
pub struct PricePath {
    #[param(value_type = irys_types::openapi::LedgerId)]
    ledger_id: u32,
    #[param(value_type = irys_types::openapi::DecimalString)]
    size: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::IntoParams)]
pub struct UserAddressPath {
    user_address: IrysAddress,
}

#[derive(Serialize, Deserialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::ToSchema)]
pub struct CommitmentPriceInfo {
    pub value: U256,
    pub fee: U256,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_address: Option<IrysAddress>,
    #[schema(value_type = Option<irys_types::openapi::DecimalString>)]
    #[serde(
        skip_serializing_if = "Option::is_none",
        default,
        with = "irys_types::serialization::optional_string_u64"
    )]
    pub pledge_count: Option<u64>,
}

#[utoipa::path(
    get,
    path = "/v1/prices/{ledgerId}/{size}",
    params(PricePath),
    operation_id = "getPrice",
    summary = "Storage price",
    description = "Price to store a payload of the given size on a ledger.",
    responses(
        (status = 200, description = "Storage price.", body = PriceInfo),
        (status = 400, description = "Problem (`INVALID_PATH_PARAMETER`, `INVALID_LEDGER`, `DATA_SIZE_TOO_LARGE`, `LEDGER_NOT_ACTIVE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 404, description = "Problem (`NOT_FOUND`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 415, description = "Problem (`UNSUPPORTED_MEDIA_TYPE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 500, description = "Problem (`INTERNAL`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 503, description = "Problem (`UNAVAILABLE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json", headers(("Retry-After" = String, description = "Seconds to wait before the next try.")))
    )
)]
pub async fn get_price(
    path: Path<PricePath>,
    state: web::Data<ApiState>,
) -> Result<HttpResponse, ApiError> {
    let ledger = parse_ledger_id(path.ledger_id)?;
    let quote = calculate_price(ledger, path.size, &state)?;
    Ok(HttpResponse::Ok().json(quote))
}

pub(crate) async fn get_legacy_price(
    path: Path<PricePath>,
    state: web::Data<ApiState>,
) -> Result<HttpResponse, ApiError> {
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct LegacyPriceInfo {
        perm_fee: U256,
        term_fee: U256,
        ledger: u32,
        #[serde(with = "string_u64")]
        bytes: u64,
    }

    // Convert ledger to enum, or bail out with an HTTP 400
    let ledger = DataLedger::try_from(path.ledger_id).map_err(|_| ApiError::InvalidLedger {
        err: format!("ledger type {} is not supported", path.ledger_id),
    })?;
    let quote = calculate_price(ledger, path.size, &state)?;
    Ok(HttpResponse::Ok().json(LegacyPriceInfo {
        perm_fee: quote.perm_fee,
        term_fee: quote.term_fee,
        ledger: quote.ledger,
        bytes: quote.bytes,
    }))
}

fn calculate_price(
    data_ledger: DataLedger,
    bytes_to_store: u64,
    state: &ApiState,
) -> Result<PriceInfo, ApiError> {
    let chunk_size = state.config.consensus.chunk_size;

    // enforce that the requested size is at least equal to a single chunk,
    // rounded up to the next multiple of chunk_size
    let chunks = std::cmp::max(chunk_size, bytes_to_store).div_ceil(chunk_size);

    // reject sizes no data tx can carry (the cap mempool ingress and consensus
    // enforce). This also bounds the multiply below, which overflowed for
    // sizes near u64::MAX and panicked the node.
    let max_chunks = state.config.consensus.mempool.max_data_tx_chunks;
    let max_bytes = max_chunks
        .checked_mul(chunk_size)
        .expect("validated admission cap and chunk size fit u64");
    if chunks > max_chunks {
        return Err(ApiError::DataSizeTooLarge {
            err: format!("data size exceeds the maximum transaction size of {max_bytes} bytes"),
            max_bytes,
        });
    }
    let bytes_to_store = chunks
        .checked_mul(chunk_size)
        .expect("accepted chunk count is within the validated admission cap");

    match data_ledger {
        DataLedger::Publish => {
            // Get the latest EMA for pricing calculations from the canonical chain
            let tree = state.block_tree.read();
            let last_block_entry = tree.canonical_tip().ok_or(ApiError::EmptyCanonicalChain)?;
            let ema = tree
                .get_ema_snapshot(&last_block_entry.block_hash())
                .ok_or(ApiError::Unavailable {
                    err: "EMA snapshot not available".to_owned(),
                    retry_after: NO_CANONICAL_CHAIN_RETRY_AFTER,
                })?;
            // Get the actual block to access its timestamp
            // Convert block timestamp from millis to seconds for hardfork params
            let latest_block_timestamp_secs = last_block_entry.header().timestamp_secs();
            drop(tree);

            let tip_height = last_block_entry.height();
            let next_block_height =
                tip_height
                    .checked_add(1)
                    .ok_or_else(|| ApiError::Internal {
                        err: "tip height cannot advance".to_owned(),
                    })?;

            // Determine pricing EMA for public quotes with special handling in
            // the last quarter of the adjustment interval.
            // - Not in last quarter: use stable public pricing (2 intervals ago)
            // - In last quarter: use the LOWER of the last two EMAs (more conservative in IRYS)
            //   Note: lower USD price -> higher IRYS required
            let pricing_ema = ema.ema_for_public_quote_at(
                tip_height,
                latest_block_timestamp_secs,
                &state.config.consensus,
            );

            // From Delta the term fee pays for the full term; before, for the epochs left in the cycle
            let term_fee = state
                .config
                .required_term_fee_at(
                    data_ledger,
                    latest_block_timestamp_secs,
                    next_block_height,
                    bytes_to_store,
                    pricing_ema,
                )
                .map_err(|e| ApiError::Internal {
                    err: format!("failed to calculate term fee: {e:?}"),
                })?;

            tracing::debug!(
                "Fee calculation - bytes: {}, term_fee: {}, inclusion_reward_percent raw: {}",
                bytes_to_store,
                term_fee,
                state
                    .config
                    .consensus
                    .immediate_tx_inclusion_reward_percent
                    .amount
            );

            // A quote has no tx of its own: the expected term fee is the term fee.
            let total_perm_cost = state
                .config
                .required_publish_perm_fee_at(
                    latest_block_timestamp_secs,
                    bytes_to_store,
                    pricing_ema,
                    term_fee,
                    term_fee,
                )
                .map_err(|e| ApiError::Internal {
                    err: format!("failed to calculate perm fee: {e:?}"),
                })?;

            Ok(PriceInfo {
                perm_fee: total_perm_cost.amount,
                term_fee,
                ledger: data_ledger as u32,
                bytes: bytes_to_store,
            })
        }
        DataLedger::Submit => Err(ApiError::InvalidLedger {
            err: "Submit ledger is not user-targetable".to_owned(),
        }),
        DataLedger::OneYear | DataLedger::ThirtyDay => {
            // Term ledger pricing — term-fee only, no perm_fee
            // Single lock scope: cascade gating + fee/pricing inputs from same snapshot
            let tree = state.block_tree.read();
            let epoch_snapshot = tree.canonical_epoch_snapshot();
            let cascade_active = state
                .config
                .consensus
                .hardforks
                .cascade_for_epoch(&epoch_snapshot)
                .is_active();
            if !cascade_active {
                return Err(ApiError::LedgerNotActive {
                    err: format!(
                        "{data_ledger:?} ledger not available: Cascade hardfork not active"
                    ),
                });
            }

            if state.config.consensus.hardforks.cascade.is_none() {
                return Err(ApiError::Internal {
                    err: "Cascade hardfork not configured".to_owned(),
                });
            }

            let last_block_entry = tree.canonical_tip().ok_or(ApiError::EmptyCanonicalChain)?;
            let ema = tree
                .get_ema_snapshot(&last_block_entry.block_hash())
                .ok_or(ApiError::Unavailable {
                    err: "EMA snapshot not available".to_owned(),
                    retry_after: NO_CANONICAL_CHAIN_RETRY_AFTER,
                })?;
            let latest_block_timestamp_secs = last_block_entry.header().timestamp_secs();
            let tip_height = last_block_entry.height();
            drop(tree);

            let next_block_height =
                tip_height
                    .checked_add(1)
                    .ok_or_else(|| ApiError::Internal {
                        err: "tip height cannot advance".to_owned(),
                    })?;
            let pricing_ema = ema.ema_for_public_quote_at(
                tip_height,
                latest_block_timestamp_secs,
                &state.config.consensus,
            );

            let term_fee = state
                .config
                .required_term_fee_at(
                    data_ledger,
                    latest_block_timestamp_secs,
                    next_block_height,
                    bytes_to_store,
                    pricing_ema,
                )
                .map_err(|e| ApiError::Internal {
                    err: format!("failed to calculate term fee: {e:?}"),
                })?;

            Ok(PriceInfo {
                perm_fee: U256::from(0),
                term_fee,
                ledger: data_ledger as u32,
                bytes: bytes_to_store,
            })
        }
    }
}

#[utoipa::path(
    get,
    path = "/v1/prices/commitment/stake",
    operation_id = "getStakePrice",
    summary = "Stake price",
    description = "Price to stake.",
    responses(
        (status = 200, description = "Stake price.", body = CommitmentPriceInfo),
        (status = 415, description = "Problem (`UNSUPPORTED_MEDIA_TYPE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 500, description = "Problem (`INTERNAL`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 503, description = "Problem (`UNAVAILABLE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json", headers(("Retry-After" = String, description = "Seconds to wait before the next try.")))
    )
)]
pub async fn get_stake_price(state: web::Data<ApiState>) -> ActixResult<HttpResponse> {
    let stake_value = state.config.consensus.stake_value;
    let commitment_fee = state.config.consensus.mempool.commitment_fee;

    Ok(HttpResponse::Ok().json(CommitmentPriceInfo {
        value: stake_value.amount,
        fee: U256::from(commitment_fee),
        user_address: None,
        pledge_count: None,
    }))
}

#[utoipa::path(
    get,
    path = "/v1/prices/commitment/unstake",
    operation_id = "getUnstakePrice",
    summary = "Unstake price",
    description = "Price to unstake.",
    responses(
        (status = 200, description = "Unstake price.", body = CommitmentPriceInfo),
        (status = 415, description = "Problem (`UNSUPPORTED_MEDIA_TYPE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 500, description = "Problem (`INTERNAL`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 503, description = "Problem (`UNAVAILABLE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json", headers(("Retry-After" = String, description = "Seconds to wait before the next try.")))
    )
)]
pub async fn get_unstake_price(state: web::Data<ApiState>) -> ActixResult<HttpResponse> {
    let stake_value = state.config.consensus.stake_value;
    let commitment_fee = state.config.consensus.mempool.commitment_fee;

    Ok(HttpResponse::Ok().json(CommitmentPriceInfo {
        value: stake_value.amount,
        fee: U256::from(commitment_fee),
        user_address: None,
        pledge_count: None,
    }))
}

#[utoipa::path(
    get,
    path = "/v1/prices/commitment/pledge/{userAddress}",
    params(UserAddressPath),
    operation_id = "getPledgePrice",
    summary = "Pledge price",
    description = "Price for the next pledge of an address.",
    responses(
        (status = 200, description = "Pledge price.", body = CommitmentPriceInfo),
        (status = 400, description = "Problem (`INVALID_PATH_PARAMETER`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 415, description = "Problem (`UNSUPPORTED_MEDIA_TYPE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 500, description = "Problem (`INTERNAL`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 503, description = "Problem (`UNAVAILABLE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json", headers(("Retry-After" = String, description = "Seconds to wait before the next try.")))
    )
)]
pub async fn get_pledge_price(
    address: Path<UserAddressPath>,
    state: web::Data<ApiState>,
) -> ActixResult<HttpResponse> {
    let user_address = address.user_address;

    // Use the MempoolPledgeProvider to get accurate pledge count
    let pledge_count = state
        .mempool_pledge_provider
        .pledge_count(user_address)
        .await;

    // Calculate the pledge value using the same logic as CommitmentTransaction
    let pledge_value = CommitmentTransaction::calculate_pledge_value_at_count(
        &state.config.consensus,
        pledge_count,
    );

    let commitment_fee = state.config.consensus.mempool.commitment_fee;

    Ok(HttpResponse::Ok().json(CommitmentPriceInfo {
        value: pledge_value,
        fee: U256::from(commitment_fee),
        user_address: Some(user_address),
        pledge_count: Some(pledge_count),
    }))
}

#[utoipa::path(
    get,
    path = "/v1/prices/commitment/unpledge/{userAddress}",
    params(UserAddressPath),
    operation_id = "getUnpledgePrice",
    summary = "Unpledge price",
    description = "Price to unpledge an address.",
    responses(
        (status = 200, description = "Unpledge price.", body = CommitmentPriceInfo),
        (status = 400, description = "Problem (`INVALID_PATH_PARAMETER`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 415, description = "Problem (`UNSUPPORTED_MEDIA_TYPE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 500, description = "Problem (`INTERNAL`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 503, description = "Problem (`UNAVAILABLE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json", headers(("Retry-After" = String, description = "Seconds to wait before the next try.")))
    )
)]
pub async fn get_unpledge_price(
    address: Path<UserAddressPath>,
    state: web::Data<ApiState>,
) -> ActixResult<HttpResponse> {
    let user_address = address.user_address;

    // Use the MempoolPledgeProvider to get accurate pledge count
    let pledge_count = state
        .mempool_pledge_provider
        .pledge_count(user_address)
        .await;

    // Calculate refund amount using the same logic as CommitmentTransaction
    let refund_amount = if pledge_count == 0 {
        U256::zero()
    } else {
        CommitmentTransaction::calculate_pledge_value_at_count(
            &state.config.consensus,
            pledge_count.saturating_sub(1),
        )
    };

    let commitment_fee = state.config.consensus.mempool.commitment_fee;

    Ok(HttpResponse::Ok().json(CommitmentPriceInfo {
        value: refund_amount,
        fee: U256::from(commitment_fee),
        user_address: Some(user_address),
        pledge_count: Some(pledge_count),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn price_info_serialization_roundtrip(bytes_val: u64, ledger_val in 0_u32..=10) {
            let price_info = PriceInfo {
                perm_fee: U256::from(1000),
                term_fee: U256::from(2000),
                ledger: ledger_val,
                bytes: bytes_val,
            };

            let json = serde_json::to_string(&price_info).unwrap();
            let deserialized: PriceInfo = serde_json::from_str(&json).unwrap();
            prop_assert_eq!(deserialized, price_info);
        }

        #[test]
        fn price_info_bytes_always_serialized_as_string(bytes_val: u64) {
            let price_info = PriceInfo {
                perm_fee: U256::from(1000),
                term_fee: U256::from(2000),
                ledger: 1,
                bytes: bytes_val,
            };

            let json = serde_json::to_string(&price_info).unwrap();
            let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
            let bytes_field = parsed.get("bytes").unwrap();
            prop_assert!(
                bytes_field.is_string(),
                "bytes must serialize as string, got: {}",
                bytes_field
            );
            let parsed_bytes: u64 = bytes_field.as_str().unwrap().parse().unwrap();
            prop_assert_eq!(parsed_bytes, bytes_val);
        }
    }
}
