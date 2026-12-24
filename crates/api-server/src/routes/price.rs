use actix_web::http::StatusCode;
use actix_web::{
    HttpResponse, Result as ActixResult,
    web::{self, Path},
};
use irys_types::{
    CommitmentTransaction, DataLedger, IrysAddress, PledgeDataProvider as _, U256,
    serialization::string_u64,
};
use serde::{Deserialize, Serialize};

use irys_domain::HardforkConfigExt as _;

use crate::{ApiState, error::ApiError};

#[derive(Serialize, Deserialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PriceInfo {
    pub perm_fee: U256,
    pub term_fee: U256,
    pub ledger: u32,
    #[serde(with = "string_u64")]
    pub bytes: u64,
}

#[derive(Serialize, Deserialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CommitmentPriceInfo {
    pub value: U256,
    pub fee: U256,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_address: Option<IrysAddress>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        default,
        with = "irys_types::serialization::optional_string_u64"
    )]
    pub pledge_count: Option<u64>,
}

pub async fn get_price(
    path: Path<(u32, u64)>,
    state: web::Data<ApiState>,
) -> Result<HttpResponse, ApiError> {
    let (ledger, bytes_to_store) = path.into_inner();
    let chunk_size = state.config.consensus.chunk_size;

    // Convert ledger to enum, or bail out with an HTTP 400
    let data_ledger = DataLedger::try_from(ledger)
        .map_err(|_| ("Ledger type not supported", StatusCode::BAD_REQUEST))?;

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
        return Err((
            format!(
                "Data size exceeds the maximum transaction size of {} bytes",
                max_bytes
            ),
            StatusCode::BAD_REQUEST,
        )
            .into());
    }
    let bytes_to_store = chunks
        .checked_mul(chunk_size)
        .expect("accepted chunk count is within the validated admission cap");

    let publish = match data_ledger {
        DataLedger::Publish => true,
        DataLedger::Submit => {
            return Err((
                "Submit ledger is not user-targetable",
                StatusCode::BAD_REQUEST,
            )
                .into());
        }
        DataLedger::OneYear | DataLedger::ThirtyDay => false,
    };

    // Cascade gating and fee inputs must come from the same snapshot.
    // Acquire `block_tree.read()` on the blocking pool so a writer on the tree
    // cannot stall the Actix worker thread.
    let block_tree = state.block_tree.clone();
    let config = state.config.clone();
    let (ema, latest_block_timestamp_secs, tip_height) = tokio::task::spawn_blocking(move || {
        let tree = block_tree.read();
        if !publish {
            let epoch_snapshot = tree.canonical_epoch_snapshot();
            let cascade_active = config
                .consensus
                .hardforks
                .cascade_for_epoch(&epoch_snapshot)
                .is_active();
            if !cascade_active {
                return Err(ApiError::from((
                    format!(
                        "{:?} ledger not available: Cascade hardfork not active",
                        data_ledger
                    ),
                    StatusCode::BAD_REQUEST,
                )));
            }

            if config.consensus.hardforks.cascade.is_none() {
                return Err(ApiError::from((
                    "Cascade hardfork not configured",
                    StatusCode::INTERNAL_SERVER_ERROR,
                )));
            }
        }

        // Get the latest EMA for pricing calculations from the canonical chain
        let (canonical, _) = tree.get_canonical_chain();
        let last_block_entry = canonical
            .last()
            .ok_or_else(|| ApiError::from(("Empty canonical chain", StatusCode::BAD_REQUEST)))?;
        let ema = tree
            .get_ema_snapshot(&last_block_entry.block_hash())
            .ok_or_else(|| {
                ApiError::from(("EMA snapshot not available", StatusCode::BAD_REQUEST))
            })?;
        // Convert block timestamp from millis to seconds for hardfork params
        let latest_block_timestamp_secs = last_block_entry.header().timestamp_secs();
        let tip_height = last_block_entry.height();
        Ok((ema, latest_block_timestamp_secs, tip_height))
    })
    .await
    .map_err(|e| ApiError::Internal {
        err: format!("price snapshot task failed: {e}"),
    })??;

    let next_block_height = tip_height + 1;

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
        .map_err(|e| {
            (
                format!("Failed to calculate term fee: {e:?}"),
                StatusCode::BAD_REQUEST,
            )
        })?;

    let perm_fee = if publish {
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

        // If the cost calculation fails, return 400 with the error text
        // A quote has no tx of its own: the expected term fee is the term fee.
        state
            .config
            .required_publish_perm_fee_at(
                latest_block_timestamp_secs,
                bytes_to_store,
                pricing_ema,
                term_fee,
                term_fee,
            )
            .map_err(|e| (format!("{e:?}"), StatusCode::BAD_REQUEST))?
            .amount
    } else {
        // Term ledgers pay only the term fee.
        U256::zero()
    };

    Ok(HttpResponse::Ok().json(PriceInfo {
        perm_fee,
        term_fee,
        ledger,
        bytes: bytes_to_store,
    }))
}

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

pub use get_stake_price as get_unstake_price;

pub async fn get_pledge_price(
    address: Path<IrysAddress>,
    state: web::Data<ApiState>,
) -> ActixResult<HttpResponse> {
    pledge_price(address.into_inner(), &state, Some).await
}

pub async fn get_unpledge_price(
    address: Path<IrysAddress>,
    state: web::Data<ApiState>,
) -> ActixResult<HttpResponse> {
    // Refund the last pledge, or zero if there are none.
    pledge_price(address.into_inner(), &state, |count| count.checked_sub(1)).await
}

async fn pledge_price(
    user_address: IrysAddress,
    state: &ApiState,
    value_index: impl FnOnce(u64) -> Option<u64>,
) -> ActixResult<HttpResponse> {
    // Include pending commitments when pricing the next pledge or refund.
    let pledge_count = state
        .mempool_pledge_provider
        .pledge_count(user_address)
        .await;
    let value = value_index(pledge_count).map_or_else(U256::zero, |count| {
        CommitmentTransaction::calculate_pledge_value_at_count(&state.config.consensus, count)
    });

    Ok(HttpResponse::Ok().json(CommitmentPriceInfo {
        value,
        fee: U256::from(state.config.consensus.mempool.commitment_fee),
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
