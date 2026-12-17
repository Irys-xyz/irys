use crate::{ApiState, error::ApiError, extract::Json};
use actix_web::web::Data;
use irys_types::{
    H256, H256List, VDFLimiterInfo,
    serialization::{optional_string_u64, string_u64},
};
use serde::Serialize;

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::ToSchema)]
pub struct MiningVdfLimiterInfo {
    output: H256,
    #[schema(value_type = irys_types::openapi::DecimalString)]
    #[serde(with = "string_u64")]
    global_step_number: u64,
    seed: H256,
    next_seed: H256,
    prev_output: H256,
    last_step_checkpoints: H256List,
    steps: H256List,
    #[schema(value_type = Option<irys_types::openapi::DecimalString>)]
    #[serde(skip_serializing_if = "Option::is_none", with = "optional_string_u64")]
    vdf_difficulty: Option<u64>,
    #[schema(value_type = Option<irys_types::openapi::DecimalString>)]
    #[serde(skip_serializing_if = "Option::is_none", with = "optional_string_u64")]
    next_vdf_difficulty: Option<u64>,
}

impl From<&VDFLimiterInfo> for MiningVdfLimiterInfo {
    fn from(info: &VDFLimiterInfo) -> Self {
        Self {
            output: info.output,
            global_step_number: info.global_step_number,
            seed: info.seed,
            next_seed: info.next_seed,
            prev_output: info.prev_output,
            last_step_checkpoints: info.last_step_checkpoints.clone(),
            steps: info.steps.clone(),
            vdf_difficulty: info.vdf_difficulty,
            next_vdf_difficulty: info.next_vdf_difficulty,
        }
    }
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::ToSchema)]
pub struct MiningInfo {
    #[schema(value_type = irys_types::openapi::DecimalString)]
    #[serde(with = "string_u64")]
    pub block_height: u64,
    #[schema(value_type = irys_types::H256)]
    pub block_hash: String,
    #[schema(value_type = Option<irys_types::openapi::DateTimeString>)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub block_mined_at: Option<String>,
    #[schema(value_type = irys_types::openapi::DecimalString)]
    pub current_difficulty: String,
    #[schema(value_type = irys_types::openapi::DecimalString)]
    pub cumulative_difficulty: String,
    #[schema(value_type = Option<irys_types::openapi::DateTimeString>)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_difficulty_adjustment_at: Option<String>,
    #[schema(value_type = irys_types::IrysAddress)]
    pub miner_address: String,
    #[schema(value_type = irys_types::IrysAddress)]
    pub reward_address: String,
    #[schema(value_type = irys_types::openapi::DecimalString)]
    pub reward_amount: String,
    pub vdf_limiter_info: MiningVdfLimiterInfo,
}

#[utoipa::path(
    get,
    path = "/v1/mining/info",
    operation_id = "getMiningInfo",
    summary = "Mining information",
    description = "Mining view of the canonical tip.",
    responses(
        (status = 200, description = "Mining information.", body = MiningInfo),
        (status = 415, description = "Problem (`UNSUPPORTED_MEDIA_TYPE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 500, description = "Problem (`INTERNAL`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 503, description = "Problem (`UNAVAILABLE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json", headers(("Retry-After" = String, description = "Seconds to wait before the next try.")))
    )
)]
pub async fn get_mining_info(app_state: Data<ApiState>) -> Result<Json<MiningInfo>, ApiError> {
    let header = app_state
        .block_tree
        .read()
        .canonical_tip()
        .ok_or(ApiError::EmptyCanonicalChain)?
        .header()
        .clone();

    Ok(Json(MiningInfo {
        block_height: header.height,
        block_hash: header.block_hash.to_string(),
        block_mined_at: crate::routes::rfc3339_millis(header.timestamp.as_millis()),
        current_difficulty: header.diff.to_string(),
        cumulative_difficulty: header.cumulative_diff.to_string(),
        last_difficulty_adjustment_at: crate::routes::rfc3339_millis(
            header.last_diff_timestamp.as_millis(),
        ),
        miner_address: header.miner_address.to_string(),
        reward_address: header.reward_address.to_string(),
        reward_amount: header.reward_amount.to_string(),
        vdf_limiter_info: (&header.vdf_limiter_info).into(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mining_info_uses_plain_addresses_times_and_omits_absent_vdf_difficulties() {
        let mut info = MiningInfo {
            block_height: 7,
            block_hash: H256::repeat_byte(1).to_string(),
            block_mined_at: Some("2023-11-14T22:13:20.000Z".to_owned()),
            current_difficulty: "10".to_owned(),
            cumulative_difficulty: "20".to_owned(),
            last_difficulty_adjustment_at: Some("2023-11-14T22:13:19.000Z".to_owned()),
            miner_address: "miner".to_owned(),
            reward_address: "reward".to_owned(),
            reward_amount: "30".to_owned(),
            vdf_limiter_info: (&VDFLimiterInfo::default()).into(),
        };
        let value = serde_json::to_value(&info).unwrap();
        assert_eq!(value["blockHeight"], "7");
        assert_eq!(value["blockMinedAt"], "2023-11-14T22:13:20.000Z");
        assert_eq!(value["minerAddress"], "miner");
        assert!(value["vdfLimiterInfo"].get("vdfDifficulty").is_none());
        assert!(value["vdfLimiterInfo"].get("nextVdfDifficulty").is_none());

        info.block_mined_at = None;
        info.last_difficulty_adjustment_at = None;
        let without_times = serde_json::to_value(info).unwrap();
        assert!(without_times.get("blockMinedAt").is_none());
        assert!(without_times.get("lastDifficultyAdjustmentAt").is_none());
    }
}
