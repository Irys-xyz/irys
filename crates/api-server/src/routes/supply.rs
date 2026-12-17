use actix_web::web;
use eyre::{Result, eyre};
use irys_reward_curve::HalvingCurve;
use irys_types::{U256, serialization::string_u64};
use serde::{Deserialize, Serialize};

use crate::ApiState;
use crate::error::ApiError;

const PERCENT_SCALE: u128 = 10000;
const PERCENT_DIVISOR: u128 = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[derive(utoipa::ToSchema)]
pub enum CalculationMethod {
    Actual,
    Estimated,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::ToSchema)]
pub struct SupplyResponse {
    #[schema(value_type = irys_types::openapi::DecimalString)]
    pub total_supply: String,
    #[schema(value_type = irys_types::openapi::DecimalString)]
    pub genesis_supply: String,
    #[schema(value_type = irys_types::openapi::DecimalString)]
    pub emitted_supply: String,
    #[schema(value_type = irys_types::openapi::DecimalString)]
    #[serde(with = "string_u64")]
    pub block_height: u64,
    #[schema(value_type = irys_types::openapi::DecimalString)]
    pub inflation_cap: String,
    pub inflation_progress_percent: String,
    pub calculation_method: CalculationMethod,
}

/// GET /supply - Returns total token supply.
/// Uses actual cumulative emissions when available, falls back to estimated if not ready.
#[utoipa::path(
    get,
    path = "/v1/supply",
    operation_id = "getSupply",
    summary = "Token supply",
    description = "Circulating and capped supply at the canonical tip.",
    responses(
        (status = 200, description = "Token supply.", body = SupplyResponse),
        (status = 415, description = "Problem (`UNSUPPORTED_MEDIA_TYPE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 500, description = "Problem (`INTERNAL`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 503, description = "Problem (`UNAVAILABLE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json", headers(("Retry-After" = String, description = "Seconds to wait before the next try.")))
    )
)]
pub async fn supply(
    state: web::Data<ApiState>,
) -> std::result::Result<crate::extract::Json<SupplyResponse>, ApiError> {
    let block_height = state
        .block_tree
        .read()
        .canonical_tip()
        .ok_or(ApiError::EmptyCanonicalChain)?
        .height();
    calculate_supply(&state, block_height)
        .map(crate::extract::Json)
        .map_err(|e| ApiError::Internal {
            err: format!("error calculating supply: {e}"),
        })
}

fn calculate_supply(state: &ApiState, block_height: u64) -> Result<SupplyResponse> {
    let config = &state.config.consensus;

    let genesis_supply = state
        .cache
        .genesis_supply
        .as_ref()
        .copied()
        .map_err(|error| eyre!(error.to_string()))?;

    // Use actual supply if available, otherwise fall back to estimated
    let (emitted_amount, calculation_method) = if let Some(supply_state) = &state.supply_state {
        if supply_state.is_ready() {
            (
                supply_state.get().cumulative_emitted,
                CalculationMethod::Actual,
            )
        } else {
            calculate_estimated_emission(config, block_height)?
        }
    } else {
        calculate_estimated_emission(config, block_height)?
    };

    let total_supply = genesis_supply + emitted_amount;

    Ok(SupplyResponse {
        total_supply: total_supply.to_string(),
        genesis_supply: genesis_supply.to_string(),
        emitted_supply: emitted_amount.to_string(),
        block_height,
        inflation_cap: config.block_reward_config.inflation_cap.amount.to_string(),
        inflation_progress_percent: calculate_inflation_progress(
            emitted_amount,
            config.block_reward_config.inflation_cap.amount,
        ),
        calculation_method,
    })
}

fn calculate_estimated_emission(
    config: &irys_types::ConsensusConfig,
    block_height: u64,
) -> Result<(U256, CalculationMethod)> {
    let curve = HalvingCurve {
        inflation_cap: config.block_reward_config.inflation_cap,
        half_life_secs: config.block_reward_config.half_life_secs as u128,
    };

    let target_block_time_seconds = config.difficulty_adjustment.block_time as u128;
    let simulated_time_seconds = (block_height as u128)
        .checked_mul(target_block_time_seconds)
        .ok_or_else(|| eyre!("Block height overflow in time calculation"))?;

    let emitted = curve.reward_between(0, simulated_time_seconds)?;
    Ok((emitted.amount, CalculationMethod::Estimated))
}

fn calculate_inflation_progress(emitted: U256, cap: U256) -> String {
    if cap.is_zero() {
        return "0.00".to_string();
    }

    let progress = (emitted * U256::from(PERCENT_SCALE)) / cap;
    let whole = progress / U256::from(PERCENT_DIVISOR);
    let frac = progress % U256::from(PERCENT_DIVISOR);

    let whole_u128: u128 = whole.try_into().unwrap_or(0);
    let frac_u128: u128 = frac.try_into().unwrap_or(0);

    format!("{}.{:02}", whole_u128, frac_u128)
}

#[cfg(test)]
mod tests {
    use super::*;
    use irys_types::ConsensusConfig;
    use proptest::prelude::*;
    use rstest::rstest;

    #[rstest]
    #[case(0_u128, "0.00")]
    #[case(650_000_000_u128, "50.00")]
    #[case(1_300_000_000_u128, "100.00")]
    #[case(325_000_000_u128, "25.00")]
    #[case(160_420_000_u128, "12.34")]
    fn test_calculate_inflation_progress(#[case] emitted: u128, #[case] expected: &str) {
        let cap = U256::from(1_300_000_000_u128) * U256::from(10_u128.pow(18));
        let emitted_amount = U256::from(emitted) * U256::from(10_u128.pow(18));
        assert_eq!(calculate_inflation_progress(emitted_amount, cap), expected);
    }

    #[test]
    fn calculate_inflation_progress_zero_cap_returns_zero() {
        // Exercises the early-return guard that prevents division by zero.
        let result = calculate_inflation_progress(U256::from(1_000_u64), U256::zero());
        assert_eq!(result, "0.00");
    }

    #[test]
    fn calculation_method_uses_the_public_enum_spelling() {
        assert_eq!(
            serde_json::to_value(CalculationMethod::Actual).unwrap(),
            serde_json::json!("ACTUAL")
        );
        assert_eq!(
            serde_json::to_value(CalculationMethod::Estimated).unwrap(),
            serde_json::json!("ESTIMATED")
        );
    }

    #[test]
    fn test_estimated_emission_zero_height() {
        let config = ConsensusConfig::testing();
        let (emitted, method) = calculate_estimated_emission(&config, 0).unwrap();
        assert_eq!(emitted, U256::zero());
        assert_eq!(method, CalculationMethod::Estimated);
    }

    proptest! {
        #[test]
        fn emission_monotonically_increases(
            h1 in 0_u64..10_000_000_u64,
            h2 in 0_u64..10_000_000_u64
        ) {
            let config = ConsensusConfig::testing();
            let min_h = h1.min(h2);
            let max_h = h1.max(h2);
            let (e1, _) = calculate_estimated_emission(&config, min_h).unwrap();
            let (e2, _) = calculate_estimated_emission(&config, max_h).unwrap();
            prop_assert!(e2 >= e1, "Higher height {} should produce >= emissions than {}", max_h, min_h);
        }

        #[test]
        fn emission_bounded_by_cap(height in 0_u64..u64::MAX / 1000) {
            let config = ConsensusConfig::testing();
            let (emitted, _) = calculate_estimated_emission(&config, height).unwrap();
            prop_assert!(
                emitted <= config.block_reward_config.inflation_cap.amount,
                "Emissions {} should not exceed cap {}",
                emitted,
                config.block_reward_config.inflation_cap.amount
            );
        }

        #[test]
        fn emission_method_always_estimated(height in 0_u64..1_000_000_u64) {
            let config = ConsensusConfig::testing();
            let (_, method) = calculate_estimated_emission(&config, height).unwrap();
            prop_assert_eq!(method, CalculationMethod::Estimated);
        }
    }
}
