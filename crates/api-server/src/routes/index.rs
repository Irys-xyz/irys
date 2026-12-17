use crate::{ApiState, conventions::probe_response, error::ApiError, routes::saturating_u32};
use actix_web::{
    HttpResponse, ResponseError as _,
    http::header::ContentType,
    web::{self},
};
use irys_database::db::IrysDatabaseExt as _;
use irys_domain::get_node_info;
use irys_types::{H256, IrysAddress, NodeInfo, U256, serialization::string_u64};
use serde::Serialize;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct NodeInfoResponse {
    version: String,
    peer_count: u32,
    #[serde(with = "string_u64")]
    chain_id: u64,
    #[serde(with = "string_u64")]
    height: u64,
    block_hash: H256,
    #[serde(with = "string_u64")]
    block_index_height: u64,
    block_index_hash: H256,
    #[serde(with = "string_u64")]
    pending_blocks: u64,
    is_syncing: bool,
    #[serde(with = "string_u64")]
    current_sync_height: u64,
    #[serde(with = "string_u64")]
    uptime_secs: u64,
    mining_address: IrysAddress,
    cumulative_difficulty: U256,
    protocol_version: u32,
    supported_protocol_versions: Vec<u32>,
    db_schema_version: u32,
    consensus_config_hash: H256,
}

impl NodeInfoResponse {
    fn from_domain(info: NodeInfo, consensus_config_hash: H256) -> Self {
        Self {
            version: info.version,
            peer_count: saturating_u32(info.peer_count),
            chain_id: info.chain_id,
            height: info.height,
            block_hash: info.block_hash,
            block_index_height: info.block_index_height,
            block_index_hash: info.block_index_hash,
            pending_blocks: info.pending_blocks,
            is_syncing: info.is_syncing,
            current_sync_height: info.current_sync_height,
            uptime_secs: info.uptime_secs,
            mining_address: info.mining_address,
            cumulative_difficulty: info.cumulative_difficulty,
            protocol_version: info.protocol_version,
            supported_protocol_versions: info.supported_protocol_versions,
            db_schema_version: info.db_schema_version,
            consensus_config_hash: info.consensus_config_hash.unwrap_or(consensus_config_hash),
        }
    }
}

pub async fn info_route(state: web::Data<ApiState>) -> HttpResponse {
    let consensus_config_hash = state.config.consensus.keccak256_hash();
    match get_node_info(
        &state.block_index,
        &state.block_tree,
        &state.peer_list,
        &state.sync_state,
        state.started_at,
        state.mining_address,
        state.config.consensus.chain_id,
        consensus_config_hash,
    )
    .await
    {
        Ok(node_info) => HttpResponse::Ok().content_type(ContentType::json()).json(
            NodeInfoResponse::from_domain(node_info, consensus_config_hash),
        ),
        Err(e) => {
            tracing::error!(error = %e, "Failed to retrieve node info");
            ApiError::Internal { err: e.to_string() }.error_response()
        }
    }
}

pub async fn legacy_ready_route() -> HttpResponse {
    HttpResponse::Ok().finish()
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum HealthStatus {
    Ok,
}

#[derive(Debug, Serialize)]
struct HealthResponse {
    status: HealthStatus,
}

pub async fn health_route() -> HttpResponse {
    probe_response(HttpResponse::Ok().json(HealthResponse {
        status: HealthStatus::Ok,
    }))
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum ReadinessReason {
    StoreUnreadable,
    Syncing,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ReadinessResponse {
    ready: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<ReadinessReason>,
}

fn readiness_response(database_readable: bool, syncing: bool) -> HttpResponse {
    if !database_readable {
        return probe_response(HttpResponse::ServiceUnavailable().json(ReadinessResponse {
            ready: false,
            reason: Some(ReadinessReason::StoreUnreadable),
        }));
    }

    probe_response(HttpResponse::Ok().json(ReadinessResponse {
        ready: true,
        reason: syncing.then_some(ReadinessReason::Syncing),
    }))
}

pub async fn readyz_route(state: web::Data<ApiState>) -> HttpResponse {
    let database_readable = match state.db.view_eyre(|_| Ok(())) {
        Ok(()) => true,
        Err(error) => {
            tracing::error!(%error, "Readiness database check failed");
            false
        }
    };
    readiness_response(database_readable, state.sync_state.is_syncing())
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct GenesisResponse {
    genesis_block_hash: H256,
    #[serde(with = "string_u64")]
    height: u64,
}

pub async fn genesis_route(state: web::Data<ApiState>) -> HttpResponse {
    let genesis_hash = state
        .block_index
        .read()
        .get_item(0)
        .map(|item| item.block_hash);

    if let Some(hash) = genesis_hash {
        HttpResponse::Ok()
            .content_type(ContentType::json())
            .json(GenesisResponse {
                genesis_block_hash: hash,
                height: 0,
            })
    } else {
        ApiError::Internal {
            err: "genesis block not found in block index".to_owned(),
        }
        .error_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::{
        App, body::to_bytes, http::StatusCode, middleware::from_fn, test as actix_test, web,
    };

    #[test]
    fn info_keeps_the_old_members_and_wire_types() {
        let response = NodeInfoResponse::from_domain(
            NodeInfo {
                peer_count: u64::MAX,
                uptime_secs: 12,
                consensus_config_hash: None,
                ..Default::default()
            },
            H256::repeat_byte(1),
        );
        let value = serde_json::to_value(response).unwrap();
        assert_eq!(value["peerCount"], u32::MAX);
        assert_eq!(value["uptimeSecs"], "12");
        assert_eq!(
            value["consensusConfigHash"],
            H256::repeat_byte(1).to_string()
        );
        assert!(value.get("uptime_secs").is_none());
    }

    #[test]
    fn genesis_uses_the_corrected_form() {
        let value = serde_json::to_value(GenesisResponse {
            genesis_block_hash: H256::repeat_byte(2),
            height: 0,
        })
        .unwrap();
        assert_eq!(value["height"], "0");
        assert!(value.get("genesisBlockHash").is_some());
        assert!(value.get("genesis_block_hash").is_none());
    }

    #[actix_web::test]
    async fn probes_keep_the_probe_body_even_on_503() {
        let app = actix_test::init_service(
            App::new()
                .route(
                    "/readyz",
                    web::get().to(|| async { readiness_response(false, false) }),
                )
                .wrap(from_fn(crate::conventions::problem_layer)),
        )
        .await;
        let response = actix_test::call_service(
            &app,
            actix_test::TestRequest::get().uri("/readyz").to_request(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            response.headers().get("content-type").unwrap(),
            "application/json"
        );
        let body = to_bytes(response.into_body()).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
            serde_json::json!({"ready": false, "reason": "STORE_UNREADABLE"})
        );
    }

    #[test]
    fn syncing_is_a_ready_reason() {
        let response = readiness_response(true, true);
        assert_eq!(response.status(), StatusCode::OK);
    }
}
