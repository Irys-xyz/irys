use crate::{ApiState, conventions::probe_response, error::ApiError, routes::saturating_u32};
use actix_web::{
    HttpResponse, ResponseError as _,
    http::header::ContentType,
    web::{self},
};
use irys_database::db::IrysDatabaseExt as _;
use irys_types::{
    DatabaseVersion, H256, IrysAddress, NodeInfo, ProtocolVersion, U256, serialization::string_u64,
};
use serde::Serialize;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::ToSchema)]
struct NodeInfoResponse {
    version: String,
    peer_count: u32,
    #[schema(value_type = irys_types::openapi::DecimalString)]
    #[serde(with = "string_u64")]
    chain_id: u64,
    #[schema(value_type = irys_types::openapi::DecimalString)]
    #[serde(with = "string_u64")]
    height: u64,
    block_hash: H256,
    #[schema(value_type = irys_types::openapi::DecimalString)]
    #[serde(with = "string_u64")]
    block_index_height: u64,
    block_index_hash: H256,
    #[schema(value_type = irys_types::openapi::DecimalString)]
    #[serde(with = "string_u64")]
    pending_blocks: u64,
    is_syncing: bool,
    #[schema(value_type = irys_types::openapi::DecimalString)]
    #[serde(with = "string_u64")]
    current_sync_height: u64,
    #[schema(value_type = irys_types::openapi::DecimalString)]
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

#[utoipa::path(
    get,
    path = "/v1/info",
    operation_id = "getNodeInfo",
    summary = "Node information",
    description = "Canonical tip, sync state, and node build.",
    responses(
        (status = 200, description = "Node information.", body = NodeInfoResponse),
        (status = 415, description = "Problem (`UNSUPPORTED_MEDIA_TYPE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 500, description = "Problem (`INTERNAL`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 503, description = "Problem (`UNAVAILABLE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json", headers(("Retry-After" = String, description = "Seconds to wait before the next try.")))
    )
)]
pub async fn info_route(state: web::Data<ApiState>) -> HttpResponse {
    let block_index = state.block_index.inner();
    let indexed = state
        .blocking_pools
        .database
        .run(move || block_index.try_latest_item())
        .await;
    let indexed = match indexed {
        Ok(Ok(indexed)) => indexed,
        Ok(Err(error)) => {
            return ApiError::Internal {
                err: format!("failed to read block index: {error:#}"),
            }
            .error_response();
        }
        Err(error) => return error.error_response(),
    };
    let (tip, pending_blocks) = {
        let tree = state.block_tree.read();
        (tree.canonical_tip(), tree.canonical_pending_count())
    };
    let Some(tip) = tip else {
        return ApiError::EmptyCanonicalChain.error_response();
    };
    let (block_index_height, block_index_hash) = indexed
        .map(|(height, item)| (height, item.block_hash))
        .unwrap_or((0, H256::zero()));
    let info = NodeInfo {
        version: irys_types::get_version().to_string(),
        peer_count: u64::try_from(state.peer_list.peer_count()).unwrap_or(u64::MAX),
        chain_id: state.config.consensus.chain_id,
        height: tip.height(),
        block_hash: tip.block_hash(),
        block_index_height,
        block_index_hash,
        pending_blocks: u64::try_from(pending_blocks).unwrap_or(u64::MAX),
        is_syncing: state.sync_state.is_syncing(),
        current_sync_height: u64::try_from(state.sync_state.sync_target_height())
            .unwrap_or(u64::MAX),
        uptime_secs: state.started_at.elapsed().as_secs(),
        cumulative_difficulty: tip.header().cumulative_diff,
        mining_address: state.mining_address,
        protocol_version: ProtocolVersion::current() as u32,
        supported_protocol_versions: ProtocolVersion::supported_versions_u32().to_vec(),
        db_schema_version: u32::from(DatabaseVersion::CURRENT),
        consensus_config_hash: Some(state.cache.consensus_config_hash),
    };
    HttpResponse::Ok()
        .content_type(ContentType::json())
        .json(NodeInfoResponse::from_domain(
            info,
            state.cache.consensus_config_hash,
        ))
}

pub async fn legacy_ready_route() -> HttpResponse {
    HttpResponse::Ok().finish()
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[derive(utoipa::ToSchema)]
enum HealthStatus {
    Ok,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
struct HealthResponse {
    status: HealthStatus,
}

#[utoipa::path(
    get,
    path = "/health",
    operation_id = "getHealth",
    summary = "Liveness",
    description = "The process is running.",
    responses(
        (status = 200, description = "The process is running.", body = HealthResponse),
        (status = 415, description = "Problem (`UNSUPPORTED_MEDIA_TYPE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 500, description = "Problem (`INTERNAL`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json")
    )
)]
pub async fn health_route() -> HttpResponse {
    probe_response(HttpResponse::Ok().json(HealthResponse {
        status: HealthStatus::Ok,
    }))
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[derive(utoipa::ToSchema)]
enum ReadinessReason {
    StoreUnreadable,
    Syncing,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::ToSchema)]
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

/// A permit timeout is not proof that the store cannot be read. Only a failed read is.
fn store_was_unreadable<E>(outcome: Result<Result<(), E>, ApiError>) -> bool {
    matches!(outcome, Ok(Err(_)))
}

#[utoipa::path(
    get,
    path = "/readyz",
    operation_id = "getReadiness",
    summary = "Readiness",
    description = "Whether this node can serve reads.",
    responses(
        (status = 200, description = "The node can serve reads.", body = ReadinessResponse),
        (status = 503, description = "The store could not be read.", body = ReadinessResponse),
        (status = 415, description = "Problem (`UNSUPPORTED_MEDIA_TYPE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 500, description = "Problem (`INTERNAL`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json")
    )
)]
pub async fn readyz_route(state: web::Data<ApiState>) -> HttpResponse {
    let database = state.db.clone();
    let check = state
        .blocking_pools
        .database
        .run(move || database.view_eyre(|_| Ok(())))
        .await;
    if let Ok(Err(error)) = &check {
        tracing::error!(%error, "Readiness database check failed");
    } else if let Err(error) = &check {
        tracing::warn!(%error, "Readiness database check was shed");
    }
    readiness_response(!store_was_unreadable(check), state.sync_state.is_syncing())
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::ToSchema)]
struct GenesisResponse {
    genesis_block_hash: H256,
    #[schema(value_type = irys_types::openapi::DecimalString)]
    #[serde(with = "string_u64")]
    height: u64,
}

fn genesis_read_error(error: &dyn std::fmt::Display) -> ApiError {
    ApiError::Internal {
        err: format!("failed to read genesis block index item: {error:#}"),
    }
}

#[utoipa::path(
    get,
    path = "/v1/genesis",
    operation_id = "getGenesis",
    summary = "Genesis block",
    description = "Hash and height of the genesis block.",
    responses(
        (status = 200, description = "Genesis block.", body = GenesisResponse),
        (status = 415, description = "Problem (`UNSUPPORTED_MEDIA_TYPE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 500, description = "Problem (`INTERNAL`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 503, description = "Problem (`UNAVAILABLE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json", headers(("Retry-After" = String, description = "Seconds to wait before the next try.")))
    )
)]
pub async fn genesis_route(state: web::Data<ApiState>) -> HttpResponse {
    let block_index = state.block_index.inner();
    let item = match state
        .blocking_pools
        .database
        .run(move || block_index.try_get_item(0))
        .await
    {
        Ok(Ok(item)) => item,
        Ok(Err(error)) => return genesis_read_error(&error).error_response(),
        Err(error) => return error.error_response(),
    };

    HttpResponse::Ok()
        .content_type(ContentType::json())
        .json(GenesisResponse {
            genesis_block_hash: item.block_hash,
            height: 0,
        })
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

    #[test]
    fn a_shed_readiness_check_does_not_mark_the_store_unreadable() {
        let shed = Err(ApiError::Unavailable {
            err: "database blocking reads are saturated".to_owned(),
            retry_after: crate::error::ADMISSION_SATURATED_RETRY_AFTER,
        });
        assert!(!store_was_unreadable::<&str>(shed));
        assert!(store_was_unreadable(Ok(Err("mdbx page corrupt"))));
        assert!(!store_was_unreadable::<&str>(Ok(Ok(()))));
    }

    #[test]
    fn a_genesis_read_error_is_not_reported_as_missing() {
        let ApiError::Internal { err } = genesis_read_error(&"mdbx page corrupt") else {
            panic!("a genesis read error is an internal error");
        };
        assert!(err.contains("mdbx page corrupt"));
        assert!(!err.contains("not found"));
    }
}
