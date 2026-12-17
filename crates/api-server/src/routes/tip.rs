use crate::{ApiState, error::ApiError, routes::rfc3339_millis};
use actix_web::{HttpResponse, ResponseError as _, http::header::ContentType, web};
use irys_types::{H256, U256, serialization::string_u64};

#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::ToSchema)]
pub struct TipResponse {
    pub hash: H256,
    #[schema(value_type = irys_types::openapi::DecimalString)]
    #[serde(with = "string_u64")]
    pub height: u64,
    pub cumulative_diff: U256,
    pub parent_hash: H256,
    #[schema(value_type = Option<irys_types::openapi::DateTimeString>)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_reorg_at: Option<String>,
    #[schema(value_type = Option<irys_types::openapi::DateTimeString>)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_block_at: Option<String>,
}

#[utoipa::path(
    get,
    path = "/v1/tip",
    operation_id = "getTip",
    summary = "Canonical tip",
    description = "The canonical chain tip.",
    responses(
        (status = 200, description = "Canonical tip.", body = TipResponse),
        (status = 415, description = "Problem (`UNSUPPORTED_MEDIA_TYPE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 500, description = "Problem (`INTERNAL`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 503, description = "Problem (`UNAVAILABLE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json", headers(("Retry-After" = String, description = "Seconds to wait before the next try.")))
    )
)]
pub async fn tip_route(state: web::Data<ApiState>) -> HttpResponse {
    let tip = state.block_tree.read().canonical_tip();
    let Some(tip) = tip else {
        return ApiError::EmptyCanonicalChain.error_response();
    };
    let header = tip.header();
    let time = |ms: i64| rfc3339_millis(u128::try_from(ms).unwrap_or(0));
    let body = TipResponse {
        hash: tip.block_hash(),
        height: tip.height(),
        cumulative_diff: header.cumulative_diff,
        parent_hash: header.previous_block_hash,
        last_reorg_at: time(state.block_tree_lifecycle.last_reorg_at_ms()),
        last_block_at: time(state.block_tree_lifecycle.last_block_at_ms()),
    };
    HttpResponse::Ok()
        .content_type(ContentType::json())
        .json(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tip_response_serialises_with_documented_field_set() {
        let body = TipResponse {
            hash: H256([1; 32]),
            height: 42,
            cumulative_diff: U256::from(1_000_u64),
            parent_hash: H256([2; 32]),
            last_reorg_at: Some("2023-11-14T22:13:20.000Z".to_owned()),
            last_block_at: Some("2023-11-14T22:13:21.000Z".to_owned()),
        };
        let value: serde_json::Value = serde_json::to_value(&body).expect("serialise");
        let object = value.as_object().expect("top-level JSON object");
        let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
        keys.sort();
        assert_eq!(
            keys,
            [
                "cumulativeDiff",
                "hash",
                "height",
                "lastBlockAt",
                "lastReorgAt",
                "parentHash",
            ],
            "documented /v1/tip JSON field set drifted"
        );
        assert_eq!(object["height"], "42");
        assert_eq!(object["lastBlockAt"], "2023-11-14T22:13:21.000Z");
        assert_eq!(object["lastReorgAt"], "2023-11-14T22:13:20.000Z");
    }

    #[test]
    fn tip_response_round_trips_through_json() {
        let body = TipResponse {
            hash: H256([3; 32]),
            height: 7,
            cumulative_diff: U256::from(99_u64),
            parent_hash: H256([4; 32]),
            last_reorg_at: None,
            last_block_at: None,
        };
        let json = serde_json::to_string(&body).expect("serialise");
        assert!(!json.contains("lastBlockAt"));
        assert!(!json.contains("lastReorgAt"));
        let parsed: TipResponse = serde_json::from_str(&json).expect("deserialise");
        assert_eq!(parsed, body);
    }
}
