use crate::{
    ApiState,
    error::{ADMISSION_SATURATED_RETRY_AFTER, ApiError},
    extract::{Json, Query},
    routes::saturating_u32,
};
use actix_web::web;
use irys_actors::mempool_service::{
    MEMPOOL_TXS_DEFAULT_LIMIT, MEMPOOL_TXS_MAX_LIMIT, MempoolPendingCommitmentTx,
    MempoolPendingDataTx, MempoolPendingTxs, MempoolStatus, MempoolTxsCursor,
};
use irys_types::{H256, IrysAddress, MempoolConsensusConfig, serialization::string_u64};
use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::ToSchema)]
pub struct MempoolConfigResponse {
    max_data_txs_per_block: u32,
    max_publish_txs_per_block: u32,
    #[schema(value_type = irys_types::openapi::DecimalString)]
    #[serde(with = "string_u64")]
    max_data_tx_chunks: u64,
    max_commitment_txs_per_block: u32,
    tx_anchor_expiry_depth: u32,
    ingress_proof_anchor_expiry_depth: u32,
    commitment_anchor_expiry_depth: u32,
    #[schema(value_type = irys_types::openapi::DecimalString)]
    commitment_fee: String,
}

impl From<MempoolConsensusConfig> for MempoolConfigResponse {
    fn from(config: MempoolConsensusConfig) -> Self {
        Self {
            max_data_txs_per_block: saturating_u32(config.max_data_txs_per_block),
            max_publish_txs_per_block: saturating_u32(config.max_publish_txs_per_block),
            max_data_tx_chunks: config.max_data_tx_chunks,
            max_commitment_txs_per_block: saturating_u32(config.max_commitment_txs_per_block),
            tx_anchor_expiry_depth: u32::from(config.tx_anchor_expiry_depth),
            ingress_proof_anchor_expiry_depth: u32::from(config.ingress_proof_anchor_expiry_depth),
            commitment_anchor_expiry_depth: u32::from(config.commitment_anchor_expiry_depth),
            commitment_fee: config.commitment_fee.to_string(),
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::ToSchema)]
pub struct MempoolStatusResponse {
    data_tx_count: u32,
    commitment_tx_count: u32,
    pending_chunks_count: u32,
    pending_pledges_count: u32,
    recent_valid_tx_count: u32,
    recent_invalid_tx_count: u32,
    #[schema(value_type = irys_types::openapi::DecimalString)]
    #[serde(with = "string_u64")]
    data_tx_total_size: u64,
    config: MempoolConfigResponse,
    data_tx_capacity_pct: f64,
    commitment_address_capacity_pct: f64,
}

impl From<MempoolStatus> for MempoolStatusResponse {
    fn from(status: MempoolStatus) -> Self {
        Self {
            data_tx_count: saturating_u32(status.data_tx_count),
            commitment_tx_count: saturating_u32(status.commitment_tx_count),
            pending_chunks_count: saturating_u32(status.pending_chunks_count),
            pending_pledges_count: saturating_u32(status.pending_pledges_count),
            recent_valid_tx_count: saturating_u32(status.recent_valid_tx_count),
            recent_invalid_tx_count: saturating_u32(status.recent_invalid_tx_count),
            data_tx_total_size: status.data_tx_total_size,
            config: status.config.into(),
            data_tx_capacity_pct: status.data_tx_capacity_pct,
            commitment_address_capacity_pct: status.commitment_address_capacity_pct,
        }
    }
}

/// GET /v1/mempool/status
///
/// Aggregate counters only; `/v1/mempool/txs` has the pending list.
#[utoipa::path(
    get,
    path = "/v1/mempool/status",
    operation_id = "getMempoolStatus",
    summary = "Mempool status",
    description = "Counts of what the mempool currently holds.",
    responses(
        (status = 200, description = "Mempool status.", body = MempoolStatusResponse),
        (status = 415, description = "Problem (`UNSUPPORTED_MEDIA_TYPE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 500, description = "Problem (`INTERNAL`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 503, description = "Problem (`UNAVAILABLE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json", headers(("Retry-After" = String, description = "Seconds to wait before the next try.")))
    )
)]
pub async fn get_mempool_status(
    state: web::Data<ApiState>,
) -> Result<Json<MempoolStatusResponse>, ApiError> {
    let status = state
        .mempool_guard
        .atomic_state()
        .try_get_status(&state.config.node_config, &state.chunk_ingress_state)
        .await
        .ok_or_else(|| ApiError::Unavailable {
            err: "mempool status read lock is contended".to_owned(),
            retry_after: ADMISSION_SATURATED_RETRY_AFTER,
        })?;
    Ok(Json(status.into()))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[derive(utoipa::IntoParams)]
pub struct MempoolTxsQuery {
    pub limit: Option<u32>,
    pub cursor: Option<String>,
}

/// Applies the default and the bounds to a requested page size.
fn effective_mempool_txs_limit(requested: Option<u32>) -> usize {
    usize::try_from(
        requested.unwrap_or_else(|| u32::try_from(MEMPOOL_TXS_DEFAULT_LIMIT).unwrap_or(u32::MAX)),
    )
    .unwrap_or(MEMPOOL_TXS_MAX_LIMIT)
    .clamp(1, MEMPOOL_TXS_MAX_LIMIT)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "SCREAMING_SNAKE_CASE",
    rename_all_fields = "camelCase"
)]
#[derive(utoipa::ToSchema)]
pub enum MempoolTxItem {
    // utoipa does not read `rename_all_fields`.
    #[serde(rename_all = "camelCase")]
    Data {
        id: H256,
        #[schema(value_type = irys_types::openapi::DecimalString)]
        #[serde(with = "string_u64")]
        byte_size: u64,
        #[schema(value_type = irys_types::openapi::DecimalString)]
        #[serde(with = "string_u64")]
        chunks: u64,
        data_root: H256,
        #[schema(value_type = irys_types::openapi::LedgerId)]
        ledger_id: u32,
    },
    Commitment {
        id: H256,
        address: IrysAddress,
    },
}

impl From<&MempoolPendingDataTx> for MempoolTxItem {
    fn from(tx: &MempoolPendingDataTx) -> Self {
        Self::Data {
            id: tx.id,
            byte_size: tx.byte_size,
            chunks: tx.chunks,
            data_root: tx.data_root,
            ledger_id: tx.ledger_id,
        }
    }
}

impl From<&MempoolPendingCommitmentTx> for MempoolTxItem {
    fn from(tx: &MempoolPendingCommitmentTx) -> Self {
        Self::Commitment {
            id: tx.id,
            address: tx.address,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::ToSchema)]
pub struct MempoolTxsPage {
    pub items: Vec<MempoolTxItem>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// One page: data transactions first, then commitments.
///
/// Once a page has listed a commitment, the data part is over for this cursor.
/// A data transaction that arrives later is left for the next full read: it
/// cannot go on the page, so counting it would repeat the same cursor forever.
fn mempool_page(
    pending: MempoolPendingTxs,
    cursor: MempoolTxsCursor,
    limit: usize,
) -> MempoolTxsPage {
    let data_txs: &[MempoolPendingDataTx] = if cursor.after_commitment_id.is_some() {
        &[]
    } else {
        &pending.data_txs
    };
    let data_count = data_txs.len().min(limit);
    let commitment_count = pending
        .commitment_txs
        .len()
        .min(limit.saturating_sub(data_count));
    let data_page = &data_txs[..data_count];
    let commitment_page = &pending.commitment_txs[..commitment_count];

    let mut items = Vec::with_capacity(data_count.saturating_add(commitment_count));
    items.extend(data_page.iter().map(MempoolTxItem::from));
    items.extend(commitment_page.iter().map(MempoolTxItem::from));

    let has_more = data_txs.len() > data_count || pending.commitment_txs.len() > commitment_count;
    let next_cursor = has_more.then(|| cursor.advance(data_page, commitment_page).encode());

    MempoolTxsPage { items, next_cursor }
}

/// GET /v1/mempool/txs: a live view of the pending transactions. An empty pool
/// is `200` with no items.
#[utoipa::path(
    get,
    path = "/v1/mempool/txs",
    params(MempoolTxsQuery),
    operation_id = "getMempoolTxs",
    summary = "Mempool transactions",
    description = "One page of pending mempool transactions.",
    responses(
        (status = 200, description = "One page of pending transactions.", body = MempoolTxsPage),
        (status = 400, description = "Problem (`INVALID_QUERY_PARAMETER`, `UNKNOWN_FIELD`, `CURSOR_INVALID`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 415, description = "Problem (`UNSUPPORTED_MEDIA_TYPE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 500, description = "Problem (`INTERNAL`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 503, description = "Problem (`UNAVAILABLE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json", headers(("Retry-After" = String, description = "Seconds to wait before the next try.")))
    )
)]
pub async fn get_mempool_txs(
    state: web::Data<ApiState>,
    query: Query<MempoolTxsQuery>,
) -> Result<Json<MempoolTxsPage>, ApiError> {
    let limit = effective_mempool_txs_limit(query.limit);
    let cursor = match query.cursor.as_deref() {
        Some(cursor) => {
            MempoolTxsCursor::decode(cursor).map_err(|err| ApiError::CursorInvalid { err })?
        }
        None => MempoolTxsCursor::default(),
    };

    // One extra item per internal list tells the HTTP page whether another item exists.
    let pending = state
        .mempool_guard
        .atomic_state()
        .try_get_pending_txs(
            state.config.consensus.chunk_size,
            &state.chunk_ingress_state,
            limit.saturating_add(1),
            cursor,
        )
        .await
        .ok_or_else(|| ApiError::Unavailable {
            err: "mempool transaction read lock is contended".to_owned(),
            retry_after: ADMISSION_SATURATED_RETRY_AFTER,
        })?;
    Ok(Json(mempool_page(pending, cursor, limit)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use irys_types::{ConsensusConfig, H256, IrysAddress};

    fn pending_page(data_count: usize, commitment_count: usize) -> MempoolPendingTxs {
        MempoolPendingTxs {
            data_txs: (0..data_count)
                .map(|index| MempoolPendingDataTx {
                    id: H256::from_low_u64_be(u64::try_from(index + 1).unwrap()),
                    byte_size: 512,
                    chunks: 1,
                    data_root: H256::repeat_byte(2),
                    ledger_id: 1,
                })
                .collect(),
            commitment_txs: (0..commitment_count)
                .map(|index| MempoolPendingCommitmentTx {
                    id: H256::from_low_u64_be(u64::try_from(index + 100).unwrap()),
                    address: IrysAddress::ZERO,
                })
                .collect(),
            data_tx_count: data_count,
            commitment_tx_count: commitment_count,
            pending_chunks_count: 0,
            truncated: false,
            next_cursor: None,
            total_data_tx_count: None,
            total_commitment_tx_count: None,
        }
    }

    #[test]
    fn mempool_page_is_one_bounded_items_list_with_data_first() {
        let page = mempool_page(pending_page(2, 2), MempoolTxsCursor::default(), 3);
        assert_eq!(page.items.len(), 3);
        assert!(matches!(page.items[0], MempoolTxItem::Data { .. }));
        assert!(matches!(page.items[1], MempoolTxItem::Data { .. }));
        assert!(matches!(page.items[2], MempoolTxItem::Commitment { .. }));
        assert!(page.next_cursor.is_some());
        let value = serde_json::to_value(page).unwrap();
        assert_eq!(value["items"][0]["kind"], "DATA");
        assert_eq!(value["items"][0]["byteSize"], "512");
        assert_eq!(value["items"][0]["chunks"], "1");
        assert!(value["items"][0].get("byte_size").is_none());
        assert!(value.get("dataTxs").is_none());
        assert!(value.get("truncated").is_none());
    }

    #[test]
    fn data_that_arrives_after_the_commitments_started_does_not_repeat_the_cursor() {
        let cursor = MempoolTxsCursor {
            after_data_id: None,
            after_commitment_id: Some(H256::from_low_u64_be(99)),
        };
        let last = mempool_page(pending_page(1, 0), cursor, 3);
        assert!(last.items.is_empty());
        assert!(last.next_cursor.is_none());
    }

    #[test]
    fn mempool_status_uses_camel_case_bounded_counts_and_wide_size_string() {
        let response = MempoolStatusResponse::from(MempoolStatus {
            data_tx_count: usize::MAX,
            commitment_tx_count: 2,
            pending_chunks_count: 3,
            pending_pledges_count: 4,
            recent_valid_tx_count: 5,
            recent_invalid_tx_count: 6,
            data_tx_total_size: u64::MAX,
            config: ConsensusConfig::testing().mempool,
            data_tx_capacity_pct: 1.0,
            commitment_address_capacity_pct: 2.0,
        });
        let value = serde_json::to_value(response).unwrap();
        assert_eq!(value["dataTxCount"], u32::MAX);
        assert_eq!(value["dataTxTotalSize"], u64::MAX.to_string());
        assert!(value.get("data_tx_count").is_none());
        assert!(value["config"].get("maxDataTxsPerBlock").is_some());
    }

    #[test]
    fn effective_limit_defaults_and_clamps() {
        assert_eq!(effective_mempool_txs_limit(None), MEMPOOL_TXS_DEFAULT_LIMIT);
        assert_eq!(effective_mempool_txs_limit(Some(0)), 1);
        assert_eq!(effective_mempool_txs_limit(Some(250)), 250);
        assert_eq!(
            effective_mempool_txs_limit(Some(10_000)),
            MEMPOOL_TXS_MAX_LIMIT
        );
    }
}
