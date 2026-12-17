use crate::{ApiState, error::ApiError, extract::Query};
use actix_web::{HttpResponse, Result, web};
use irys_actors::mempool_service::{
    MEMPOOL_TXS_DEFAULT_LIMIT, MEMPOOL_TXS_MAX_LIMIT, MempoolPendingTxs, MempoolTxsCursor,
};
use serde::Deserialize;

/// GET /v1/mempool/status
///
/// Aggregate mempool counters (counts, capacity %). Unchanged for existing
/// count-only consumers — use `/v1/mempool/txs` for the pending list.
pub async fn get_mempool_status(state: web::Data<ApiState>) -> Result<HttpResponse> {
    let status = state
        .mempool_guard
        .atomic_state()
        .get_status(&state.config.node_config, &state.chunk_ingress_state)
        .await;
    Ok(HttpResponse::Ok().json(status))
}

/// Query params for `GET /v1/mempool/txs`.
#[derive(Debug, Deserialize)]
pub struct MempoolTxsQuery {
    /// Max entries per list (`data_txs` / `commitment_txs`). Default 100, cap 500.
    pub limit: Option<usize>,
    /// Opaque dual-list cursor from a prior `next_cursor` (`v1.<data|_>.<commit|_>`).
    pub cursor: Option<String>,
}

/// Applies the documented default (100) and bounds (1..=500) to a requested page size.
fn effective_mempool_txs_limit(requested: Option<usize>) -> usize {
    requested
        .unwrap_or(MEMPOOL_TXS_DEFAULT_LIMIT)
        .clamp(1, MEMPOOL_TXS_MAX_LIMIT)
}

/// GET /v1/mempool/txs — light unconfirmed pending-tx list (empty pool → 200 + `[]`).
///
/// When `truncated`, continue with `?cursor=<next_cursor>`. See `MempoolPendingTxs`.
pub async fn get_mempool_txs(
    state: web::Data<ApiState>,
    query: Query<MempoolTxsQuery>,
) -> Result<HttpResponse, ApiError> {
    let limit = effective_mempool_txs_limit(query.limit);

    let cursor = match query.cursor.as_deref() {
        Some(s) => match MempoolTxsCursor::decode(s) {
            Ok(c) => c,
            Err(e) => {
                return Err(ApiError::CursorInvalid { err: e });
            }
        },
        None => MempoolTxsCursor::default(),
    };

    let pending: MempoolPendingTxs = state
        .mempool_guard
        .atomic_state()
        .get_pending_txs(
            state.config.consensus.chunk_size,
            &state.chunk_ingress_state,
            limit,
            cursor,
        )
        .await;
    Ok(HttpResponse::Ok().json(pending))
}

#[cfg(test)]
mod tests {
    use super::*;
    use irys_actors::mempool_service::{MempoolPendingCommitmentTx, MempoolPendingDataTx};
    use irys_types::{H256, IrysAddress};

    #[test]
    fn mempool_pending_txs_empty_serialises_with_zero_counts() {
        let body = MempoolPendingTxs::empty(0);
        let value: serde_json::Value = serde_json::to_value(&body).expect("serialise");
        let object = value.as_object().expect("top-level JSON object");

        assert_eq!(object["data_txs"], serde_json::json!([]));
        assert_eq!(object["commitment_txs"], serde_json::json!([]));
        assert_eq!(object["data_tx_count"], 0);
        assert_eq!(object["commitment_tx_count"], 0);
        assert_eq!(object["pending_chunks_count"], 0);
        assert_eq!(object["truncated"], false);
        assert!(object.get("total_data_tx_count").is_none());
        assert!(object.get("total_commitment_tx_count").is_none());
        assert!(object.get("next_cursor").is_none());
    }

    #[test]
    fn mempool_pending_txs_truncation_fields_round_trip() {
        let id = H256([1; 32]);
        let body = MempoolPendingTxs {
            data_txs: vec![MempoolPendingDataTx {
                id,
                byte_size: 512,
                chunks: 1,
                data_root: H256([2; 32]),
                ledger_id: 1,
            }],
            commitment_txs: vec![MempoolPendingCommitmentTx {
                id: H256([3; 32]),
                address: IrysAddress::ZERO,
            }],
            data_tx_count: 1,
            commitment_tx_count: 1,
            pending_chunks_count: 4,
            truncated: true,
            next_cursor: Some("v1.a.b".to_owned()),
            total_data_tx_count: Some(250),
            total_commitment_tx_count: Some(10),
        };
        let json = serde_json::to_string(&body).expect("serialise");
        let parsed: MempoolPendingTxs = serde_json::from_str(&json).expect("deserialise");
        assert_eq!(parsed, body);
        let value: serde_json::Value = serde_json::from_str(&json).expect("value");
        assert!(value["data_txs"][0]["id"].as_str().is_some());
        assert_eq!(value["data_txs"][0]["byte_size"], 512);
        assert_eq!(value["data_txs"][0]["chunks"], 1);
        assert_eq!(value["total_data_tx_count"], 250);
        assert_eq!(value["next_cursor"], "v1.a.b");
    }

    #[test]
    fn limit_bounds_match_documented_values() {
        assert_eq!(MEMPOOL_TXS_DEFAULT_LIMIT, 100);
        assert_eq!(MEMPOOL_TXS_MAX_LIMIT, 500);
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
