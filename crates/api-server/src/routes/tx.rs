use crate::ApiState;
use crate::error::ApiError;
use crate::routes::tx_ingress::ingest_transaction;
use actix_web::{
    HttpResponse, Result,
    http::StatusCode,
    web::{self, Json},
};
use irys_actors::block_discovery::{get_commitment_tx_in_parallel, get_data_tx_in_parallel};
use irys_actors::ingress_status::{
    self, IngressProofAssessment, IngressProofSigner, IngressStatusQuery,
};
use irys_database::{
    DatabaseProvider, block_header_by_hash, block_ledger_tx_headers, canonical_header_at_height,
    canonical_promoted_height, canonical_submit_height, database, db::IrysDatabaseExt as _,
    tx_path_derive::build_tx_root_proof,
};
use irys_domain::{BlockTreeReadGuard, EpochSnapshot, forkchoice_markers::stored_finalized_height};
use irys_types::{
    Base64, DataLedger, DataRoot, DataTransactionHeader, H256, IrysBlockHeader,
    IrysTransactionResponse, SealedBlock, TxReceipt, TxReceiptStatus, UnixTimestamp,
    data_tree::Geometry, option_u64_stringify, u64_stringify,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
#[cfg(test)]
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tracing::{debug, info};

/// Receipt builds running at once. Each one walks the resident canonical
/// chain and rebuilds a transaction tree on the blocking pool.
pub const MAX_IN_FLIGHT_RECEIPT_QUERIES: usize = 8;

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReceiptLedger {
    Submit,
    Publish,
}

impl From<ReceiptLedger> for DataLedger {
    fn from(value: ReceiptLedger) -> Self {
        match value {
            ReceiptLedger::Submit => Self::Submit,
            ReceiptLedger::Publish => Self::Publish,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize)]
pub struct TxReceiptQuery {
    pub ledger: ReceiptLedger,
}

/// Pieces of [`ApiState`] the receipt route reads. Tests mount this directly.
/// Production builds it from the API state. The blocking build owns the permit
/// until it returns, including when the waiter is dropped.
#[derive(Clone)]
struct ReceiptRouteState {
    admission: Arc<Semaphore>,
    block_tree: BlockTreeReadGuard,
    db: DatabaseProvider,
    geometry: Geometry,
    #[cfg(test)]
    hold: Option<Arc<ReceiptBuildHold>>,
    /// Set after the permit drops, so a test can see that the gate is free.
    #[cfg(test)]
    finished: Option<Arc<AtomicBool>>,
}

impl From<&ApiState> for ReceiptRouteState {
    fn from(state: &ApiState) -> Self {
        Self {
            admission: Arc::clone(&state.receipt_query_admission),
            block_tree: state.block_tree.clone(),
            db: state.db.clone(),
            geometry: state.config.data_tree_geometry(),
            #[cfg(test)]
            hold: None,
            #[cfg(test)]
            finished: None,
        }
    }
}

fn receipt_route_state(request: &actix_web::HttpRequest) -> Result<ReceiptRouteState, ApiError> {
    #[cfg(test)]
    if let Some(route) = request.app_data::<web::Data<ReceiptRouteState>>() {
        return Ok(ReceiptRouteState::clone(route.get_ref()));
    }
    let Some(state) = request.app_data::<web::Data<ApiState>>() else {
        return Err(ApiError::Internal {
            err: "receipt route has no API state".to_owned(),
        });
    };
    Ok(ReceiptRouteState::from(state.get_ref()))
}

/// Test barrier inside the blocking receipt build, while that build owns the permit.
#[cfg(test)]
struct ReceiptBuildHold {
    entered: AtomicBool,
    release: Mutex<std::sync::mpsc::Receiver<()>>,
    unwind: bool,
}

#[cfg(test)]
impl ReceiptBuildHold {
    fn wait(&self) {
        // One build waits. A later request on this route must not block again.
        if self.entered.swap(true, Ordering::AcqRel) {
            return;
        }
        let _ = self.release.lock().expect("receipt build hold").recv();
        if self.unwind {
            panic!("receipt build unwind");
        }
    }
}

/// Set after the worker drops its permit. Declared before the permit so the
/// permit is released first, including when the build unwinds.
#[cfg(test)]
struct ReceiptFinished(Option<Arc<AtomicBool>>);

#[cfg(test)]
impl Drop for ReceiptFinished {
    fn drop(&mut self) {
        if let Some(finished) = self.0.take() {
            finished.store(true, Ordering::Release);
        }
    }
}

/// GET /v1/tx/{tx_id}/receipt?ledger={submit|publish}
pub async fn get_tx_receipt(
    request: actix_web::HttpRequest,
    path: web::Path<H256>,
    query: web::Query<TxReceiptQuery>,
) -> Result<Json<TxReceipt>, ApiError> {
    let route = receipt_route_state(&request)?;
    let tx_id = path.into_inner();
    let ledger = DataLedger::from(query.into_inner().ledger);
    // Acquire before spawn. A full gate must not put another tree rebuild on
    // the shared blocking pool. The closure keeps the permit if the waiter
    // disconnects: the rebuild is still on the pool.
    let permit = admit_receipt_query(&route.admission)?;
    let block_tree = route.block_tree.clone();
    let db = route.db.clone();
    let geometry = route.geometry;
    #[cfg(test)]
    let hold = route.hold.clone();
    #[cfg(test)]
    let finished = route.finished.clone();
    // MDBX reads and the tx-root rebuild block the thread. The Actix worker stays free.
    let receipt = tokio::task::spawn_blocking(move || {
        // The flag is declared first, so the permit drops before the flag.
        #[cfg(test)]
        let _finished = ReceiptFinished(finished);
        let _permit = permit;
        #[cfg(test)]
        if let Some(hold) = hold {
            hold.wait();
        }
        assemble_tx_receipt(&block_tree, &db, geometry, ledger, tx_id)
    })
    .await
    .map_err(|error| ApiError::Internal {
        err: format!("receipt build task failed: {error}"),
    })??;
    Ok(Json(receipt))
}

fn assemble_tx_receipt(
    block_tree: &BlockTreeReadGuard,
    db: &DatabaseProvider,
    geometry: Geometry,
    ledger: DataLedger,
    tx_id: H256,
) -> Result<TxReceipt, ApiError> {
    // Captured before the inclusion lookup, so a block that becomes final
    // during this request stays pending.
    let finalized_height = stored_finalized_height(db).map_err(|error| ApiError::Internal {
        err: format!("cannot read finalized height: {error:#}"),
    })?;
    let source =
        load_canonical_receipt_source(block_tree, db, ledger, tx_id)?.ok_or_else(|| {
            ApiError::ErrNoId {
                id: tx_id.to_string(),
                err: format!("transaction is not included in the {ledger:?} ledger"),
            }
        })?;
    let status = if source.header.height <= finalized_height {
        TxReceiptStatus::Final
    } else {
        TxReceiptStatus::Pending
    };
    build_tx_receipt(geometry, ledger, tx_id, &source, status)
}

fn build_tx_receipt(
    geometry: Geometry,
    ledger: DataLedger,
    tx_id: H256,
    source: &CanonicalReceiptSource,
    status: TxReceiptStatus,
) -> Result<TxReceipt, ApiError> {
    // The node builds the path with its own consensus geometry.

    let leaf_index = source
        .ledger_txs
        .iter()
        .position(|candidate| candidate.id == tx_id)
        .ok_or_else(|| ApiError::Internal {
            err: format!("transaction {tx_id} is not in the {ledger:?} receipt body"),
        })?;
    let tx = &source.ledger_txs[leaf_index];
    let receipt_leaf_index = u32::try_from(leaf_index).map_err(|_| ApiError::Internal {
        err: String::from("transaction position does not fit in a receipt"),
    })?;
    let receipt_leaf_count =
        u32::try_from(source.ledger_txs.len()).map_err(|_| ApiError::Internal {
            err: String::from("transaction count does not fit in a receipt"),
        })?;
    let ledger_entry = source
        .header
        .data_ledgers
        .iter()
        .find(|entry| entry.ledger_id == u32::from(ledger))
        .ok_or_else(|| ApiError::Internal {
            err: format!("inclusion block has no {ledger:?} ledger"),
        })?;
    let (tx_root, tx_proof, chunk_total) = build_tx_root_proof(
        ledger_entry.ledger_id,
        &source.ledger_txs,
        leaf_index,
        geometry.chunk_size(),
    )
    .map_err(|error| ApiError::Internal {
        err: format!("cannot build transaction path: {error}"),
    })?;
    if tx_root != ledger_entry.tx_root {
        return Err(ApiError::Internal {
            err: String::from("rebuilt transaction root does not match the block header"),
        });
    }
    // `build_tx_root_proof` already checked this path and returns the sum of
    // chunk widths. Bind that sum to the header's chunk growth.
    let trusted_block_total = ledger_entry
        .total_chunks
        .checked_sub(source.previous_total_chunks)
        .ok_or_else(|| ApiError::Internal {
            err: format!(
                "previous total {} exceeds ledger total {}",
                source.previous_total_chunks, ledger_entry.total_chunks
            ),
        })?;
    if chunk_total != trusted_block_total {
        return Err(ApiError::Internal {
            err: format!(
                "rebuilt chunk total {chunk_total} does not match the block's chunk growth {trusted_block_total}"
            ),
        });
    }

    let receipt = TxReceipt {
        block_hash: source.header.block_hash(),
        ledger_id: u32::from(ledger),
        tx_id,
        leaf_index: receipt_leaf_index,
        leaf_count: receipt_leaf_count,
        data_root: tx.data_root,
        data_size: tx.data_size,
        prefix_size: tx.prefix_size,
        metadata_format: tx.metadata_format,
        tx_path: Base64(tx_proof.proof),
        status,
    };
    Ok(receipt)
}

struct CanonicalReceiptSource {
    header: Arc<IrysBlockHeader>,
    ledger_txs: Vec<DataTransactionHeader>,
    previous_total_chunks: u64,
}

enum PreviousTotal {
    Known(u64),
    Load(H256),
}

fn required_ledger_total(header: &IrysBlockHeader, ledger: DataLedger) -> eyre::Result<u64> {
    header
        .data_ledgers
        .iter()
        .find(|entry| entry.ledger_id == u32::from(ledger))
        .map(|entry| entry.total_chunks)
        .ok_or_else(|| eyre::eyre!("block {} has no {ledger:?} ledger", header.block_hash()))
}

fn admit_receipt_query(admission: &Arc<Semaphore>) -> Result<OwnedSemaphorePermit, ApiError> {
    Arc::clone(admission).try_acquire_owned().map_err(|_| {
        ApiError::from((
            "Too many receipt lookups in flight. Please try again later.",
            StatusCode::SERVICE_UNAVAILABLE,
        ))
    })
}

fn receipt_internal(error: eyre::Report) -> ApiError {
    ApiError::Internal {
        err: format!("{error:#}"),
    }
}

/// The live tree is the canonical chain. The depth cache drops older blocks
/// while migration lags, so this walk follows parent hashes through every
/// block the tree still holds. A database row counts only below that oldest
/// resident block. A walk that still holds genesis does not read the
/// database. The parent total is the ledger total of `previous_block_hash`,
/// taken from the tree when the parent is still resident.
fn load_canonical_receipt_source(
    block_tree: &BlockTreeReadGuard,
    db: &DatabaseProvider,
    ledger: DataLedger,
    tx_id: H256,
) -> Result<Option<CanonicalReceiptSource>, ApiError> {
    let (oldest_height, live) = {
        let tree = block_tree.read();
        let mut cursor = tree.tip;
        // Tip first. The parent of a hit is the next block in this walk when
        // the tree still holds it.
        let mut resident = Vec::new();
        while let Some(sealed) = tree.get_sealed_block(&cursor) {
            let header = sealed.header();
            let next = header.previous_block_hash;
            let height = header.height;
            resident.push(sealed);
            if height == 0 {
                break;
            }
            cursor = next;
        }
        let oldest = resident.last().ok_or(ApiError::EmptyCanonicalChain)?;
        let oldest_height = oldest.header().height;
        let live = resident.iter().find_map(|sealed| {
            let header = sealed.header();
            let listed = header
                .get_data_ledger_tx_ids_ordered(ledger)
                .is_some_and(|tx_ids| tx_ids.contains(&tx_id));
            if !listed {
                return None;
            }
            let previous = if header.height == 0 {
                Ok(PreviousTotal::Known(0))
            } else if let Some(parent) = resident
                .iter()
                .find(|candidate| candidate.header().block_hash() == header.previous_block_hash)
            {
                required_ledger_total(parent.header(), ledger).map(PreviousTotal::Known)
            } else {
                Ok(PreviousTotal::Load(header.previous_block_hash))
            };
            Some((Arc::clone(sealed), previous))
        });
        (oldest_height, live)
    };

    if let Some((sealed, previous)) = live {
        return live_receipt_source(db, ledger, tx_id, &sealed, previous);
    }
    if oldest_height == 0 {
        return Ok(None);
    }
    migrated_receipt_source(db, ledger, tx_id, oldest_height - 1)
}

fn load_parent_total<TX: irys_database::reth_db::transaction::DbTx>(
    tx: &TX,
    block_hash: H256,
    parent_hash: H256,
    ledger: DataLedger,
) -> eyre::Result<u64> {
    let parent = block_header_by_hash(tx, &parent_hash, false)?
        .ok_or_else(|| eyre::eyre!("parent {parent_hash} of block {block_hash} is missing"))?;
    required_ledger_total(&parent, ledger)
}

fn live_receipt_source(
    db: &DatabaseProvider,
    ledger: DataLedger,
    tx_id: H256,
    sealed: &Arc<SealedBlock>,
    previous: eyre::Result<PreviousTotal>,
) -> Result<Option<CanonicalReceiptSource>, ApiError> {
    let body = sealed.transactions().get_ledger_txs(ledger);
    if !body.iter().any(|candidate| candidate.id == tx_id) {
        return Err(ApiError::Internal {
            err: format!(
                "inclusion block {} lists {tx_id} in the {ledger:?} ledger but the block body does not",
                sealed.header().block_hash()
            ),
        });
    }
    let previous_total_chunks = match previous.map_err(receipt_internal)? {
        PreviousTotal::Known(total) => total,
        PreviousTotal::Load(parent_hash) => {
            let block_hash = sealed.header().block_hash();
            db.view_eyre(|tx| load_parent_total(tx, block_hash, parent_hash, ledger))
                .map_err(receipt_internal)?
        }
    };
    Ok(Some(CanonicalReceiptSource {
        header: Arc::clone(sealed.header()),
        ledger_txs: body.to_vec(),
        previous_total_chunks,
    }))
}

fn migrated_receipt_source(
    db: &DatabaseProvider,
    ledger: DataLedger,
    tx_id: H256,
    max_height: u64,
) -> Result<Option<CanonicalReceiptSource>, ApiError> {
    db.view_eyre(|tx| {
        let height = match ledger {
            DataLedger::Publish => canonical_promoted_height(tx, &tx_id, max_height)?,
            DataLedger::Submit => canonical_submit_height(tx, &tx_id, max_height)?,
            _ => return Ok(None),
        };
        let Some(height) = height else {
            return Ok(None);
        };
        let header = canonical_header_at_height(tx, height)?.ok_or_else(|| {
            eyre::eyre!("canonical receipt lookup found height {height} without a block")
        })?;
        let ledger_txs = block_ledger_tx_headers(tx, &header, ledger)?;
        if !ledger_txs.iter().any(|candidate| candidate.id == tx_id) {
            eyre::bail!(
                "canonical {ledger:?} block {} lists {tx_id} but its ordered headers do not",
                header.block_hash()
            );
        }
        let previous_total_chunks = if header.height == 0 {
            0
        } else {
            load_parent_total(tx, header.block_hash(), header.previous_block_hash, ledger)?
        };
        Ok(Some(CanonicalReceiptSource {
            header: Arc::new(header),
            ledger_txs,
            previous_total_chunks,
        }))
    })
    .map_err(|error| ApiError::Internal {
        err: format!("cannot read canonical receipt block: {error:#}"),
    })
}

/// Handles the HTTP POST request for adding a transaction to the mempool.
pub async fn post_tx(
    state: web::Data<ApiState>,
    body: Json<DataTransactionHeader>,
) -> Result<HttpResponse, ApiError> {
    ingest_transaction(&state, body.into_inner().into()).await
}

pub async fn get_transaction_api(
    state: web::Data<ApiState>,
    path: web::Path<H256>,
) -> Result<Json<IrysTransactionResponse>, ApiError> {
    let tx_id: H256 = path.into_inner();
    info!("Get tx by tx_id: {}", tx_id);
    get_transaction(&state, tx_id).await.map(web::Json)
}
/// Helper function to retrieve DataTransactionHeader from mdbx
pub fn get_storage_transaction(
    state: &web::Data<ApiState>,
    tx_id: H256,
) -> Result<DataTransactionHeader, ApiError> {
    let opt = state
        .db
        .view_eyre(|tx| database::tx_header_by_txid(tx, &tx_id))
        .map_err(|_| ApiError::Internal {
            err: String::from("db error while looking up Irys transaction"),
        })?;
    opt.ok_or(ApiError::ErrNoId {
        id: tx_id.to_string(),
        err: String::from("storage tx not found"),
    })
}

// Combined function to get either type of transaction
// it can retrieve both data or commitment txs
// from either mempool or mdbx
pub async fn get_transaction(
    state: &web::Data<ApiState>,
    tx_id: H256,
) -> Result<IrysTransactionResponse, ApiError> {
    let vec = vec![tx_id];
    if let Ok(mut result) =
        get_commitment_tx_in_parallel(&vec, &state.mempool_guard, &state.db).await
        && let Some(tx) = result.pop()
    {
        return Ok(IrysTransactionResponse::Commitment(tx));
    };

    if let Ok(mut result) =
        get_data_tx_in_parallel(vec.clone(), &state.mempool_guard, &state.db).await
        && let Some(tx) = result.pop()
    {
        return Ok(IrysTransactionResponse::Storage(tx));
    };

    Err(ApiError::ErrNoId {
        id: tx_id.to_string(),
        err: "id not found".to_string(),
    })
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TxOffset {
    #[serde(default, with = "u64_stringify")]
    pub data_start_offset: u64,
}

// Modified to work only with storage transactions
pub async fn get_tx_local_start_offset(
    state: web::Data<ApiState>,
    path: web::Path<H256>,
) -> Result<Json<TxOffset>, ApiError> {
    let tx_id: H256 = path.into_inner();
    info!("Get tx data metadata by tx_id: {}", tx_id);

    // Only works for storage transaction header
    // read storage tx from mempool or database
    let tx_header = get_storage_transaction(&state, tx_id)?;
    let ledger = DataLedger::try_from(tx_header.ledger_id).map_err(|_| ApiError::Internal {
        err: String::from("invalid ledger id"),
    })?;

    match state.chunk_provider.get_ledger_offsets_for_commitment(
        ledger,
        tx_header.data_commitment(&state.config.data_tree_geometry()),
    ) {
        Err(_error) => Err(ApiError::Internal {
            err: String::from("db error"),
        }),
        Ok(None) => Err(ApiError::ErrNoId {
            id: tx_id.to_string(),
            err: String::from("Transaction data isn't stored by this node"),
        }),
        Ok(Some(offsets)) => {
            let offset = offsets.first().copied().ok_or(ApiError::Internal {
                err: String::from("ChunkProvider error"), // the ChunkProvider should only return a Some if the vec has at least one element
            })?;
            Ok(web::Json(TxOffset {
                data_start_offset: offset,
            }))
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PromotionStatus {
    #[serde(default, with = "option_u64_stringify")]
    pub promotion_height: Option<u64>,
}

// TODO: REMOVE ME ONCE WE HAVE A GATEWAY
/// Returns whether or not a transaction has been promoted
/// by checking if the ingress_proofs field of the tx's header is `Some`,
///  which only occurs when it's been promoted.
pub async fn get_tx_promotion_status(
    state: web::Data<ApiState>,
    path: web::Path<H256>,
) -> Result<Json<PromotionStatus>, ApiError> {
    let tx_id: H256 = path.into_inner();
    debug!("Get tx_is_promoted by tx_id: {}", tx_id);

    // DB metadata is authoritative; fetch it first
    let db_metadata = state
        .db
        .view_eyre(|db_tx| {
            irys_database::get_data_tx_metadata(db_tx, &tx_id).map_err(|e| eyre::eyre!("{:?}", e))
        })
        .map_err(|e| ApiError::Internal {
            err: format!("Database error: {}", e),
        })?;

    // `promoted_height` is written to the DB only at migration, so a
    // confirmed-but-unmigrated promotion lives only in the live mempool. Prefer
    // the DB value when present; otherwise fall back to the mempool (a DB row
    // may exist from the Submit migration with `promoted_height = None` while
    // the Publish block is still unmigrated).
    let promotion_height = match db_metadata.as_ref().and_then(|m| m.promoted_height) {
        Some(height) => Some(height),
        None => match state.mempool_guard.get_tx_metadata(&tx_id).await {
            Some(mempool_meta) => mempool_meta.promoted_height(),
            // No mempool entry: known (DB row exists) but not promoted, or
            // entirely unknown → 404.
            None if db_metadata.is_none() => {
                return Err(ApiError::ErrNoId {
                    id: tx_id.to_string(),
                    err: String::from("Unable to find tx"),
                });
            }
            None => None,
        },
    };

    Ok(web::Json(PromotionStatus { promotion_height }))
}

/// Read-only Submit-ledger ingress status for one data transaction.
///
/// `promotion_height` is the only evidence of promotion. Enough eligible
/// proofs leave it null. `proof_requirements_met` is true when the producer's
/// proof selector can build a valid promotion set. It does not promise
/// inclusion in the next block.
/// The deficits overlap: do not add `remaining.total` and `remaining.assigned`.
///
/// Once promoted, `proofs`, `requirements`, `remaining`, `coverage`, and
/// `proof_requirements_met` are null. Cached rows are not the historical
/// promotion set, and current configured requirements say nothing about the
/// gate the promotion actually passed.
///
/// While unpromoted, an empty cache is a confirmed empty set: `proofs` is
/// present, every count is zero, and `miners` is empty. A lookup failure is
/// HTTP 500. `requirements.assigned` is then the clamped assignee gate. That
/// gate can be lower than the configured value, and it is a different number
/// from `proofs.assigned`. With a known placement it is the largest per-slot
/// requirement. Without one it remains configured and assignee readiness is
/// unmet when the configured value is above zero.
///
/// Counts are this node's stored proofs for the data commitment, deduplicated by
/// the stored signer. Heights are decimal strings. Counts are JSON numbers.
/// Null fields are present.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IngressStatus {
    pub tx_id: H256,
    pub data_root: DataRoot,
    #[serde(with = "u64_stringify")]
    pub as_of_block_height: u64,
    pub as_of_block_hash: H256,
    /// Block that promoted the transaction, or null when it has not.
    #[serde(with = "option_u64_stringify")]
    pub promotion_height: Option<u64>,
    /// Null once promoted. Present, with zero counts, for a confirmed empty cache.
    pub proofs: Option<IngressProofCounts>,
    /// Null once promoted.
    pub requirements: Option<IngressProofPair>,
    /// Null once promoted. `total` is the deficit at the least-covered chunk.
    /// `assigned` is the largest assignee deficit across touched slots. If placement
    /// is unknown, `assigned` is the configured assignee requirement.
    pub remaining: Option<IngressProofPair>,
    /// Null once promoted. Otherwise true when a valid promotion proof set exists.
    pub proof_requirements_met: Option<bool>,
    /// Null once promoted.
    pub coverage: Option<ingress_status::IngressCoverage>,
}

/// Counts derived from [`IngressProofCounts::miners`].
///
/// `eligible` is the pool promotion would draw from before truncating it to
/// `requirements.total`. `miners` is one row per observed signer, in
/// first-seen cache order. `eligible: true` is an active proof. `eligible:
/// false` is stored but does not qualify. Miners who have not stored a proof
/// on this node are absent, so a deficit stays a count.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IngressProofCounts {
    pub observed: u64,
    pub assigned: u64,
    pub unassigned: u64,
    pub eligible: u64,
    pub eligible_assigned: u64,
    pub eligible_unassigned: u64,
    pub miners: Vec<IngressProofSigner>,
}

/// `requirements` and `remaining` share this shape.
///
/// On `requirements`, `assigned` is the assignee gate. On `remaining`, both
/// fields are deficits against the eligible counts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IngressProofPair {
    pub total: u64,
    pub assigned: u64,
}

struct CanonicalTip {
    height: u64,
    hash: H256,
    timestamp: UnixTimestamp,
    epoch: Arc<EpochSnapshot>,
}

/// GET /v1/tx/{tx_id}/ingress-status
///
/// Header lookup, then one canonical-tip read (height, hash, timestamp, epoch
/// snapshot), then promotion on that tip's branch. The proof cache is read only
/// when the transaction has not been promoted. `as_of_block_*` is that tip.
/// Counts treat it as the parent of the block that would be produced now.
pub async fn get_tx_ingress_status(
    state: web::Data<ApiState>,
    path: web::Path<H256>,
) -> Result<Json<IngressStatus>, ApiError> {
    let tx_id: H256 = path.into_inner();
    debug!("Get ingress status by tx_id: {}", tx_id);

    let header = lookup_data_tx_header(&state, tx_id).await?;
    // Only Publish-targeting txs are promoted. A term-ledger tx would report
    // proofs and deficits for a promotion that cannot happen.
    if header.ledger_id != u32::from(DataLedger::Publish) {
        return Err(ApiError::Custom(format!(
            "tx {tx_id} targets ledger {}, not Publish; it is never promoted",
            header.ledger_id
        )));
    }
    let tip = read_canonical_tip(&state)?;
    // Publish membership on the tip's branch, the check the selector uses. The
    // header's `promoted_height` is a branch-variant local hint.
    let promotion_height = ingress_status::canonical_promotion_height(
        tx_id,
        tip.hash,
        tip.height,
        &state.config,
        &state.block_tree,
        &state.db,
    )
    .map_err(|e| ApiError::Internal {
        err: format!("promotion lookup failed: {e:#}"),
    })?;

    // A sufficient eligible count is not promotion. Only a recorded height is.
    let status =
        if let Some(height) = promotion_height {
            promoted_ingress_status(&header, &tip, height)
        } else {
            let query = IngressStatusQuery {
                parent_height: tip.height,
                requirement_timestamp: child_requirement_timestamp(tip.timestamp)?,
                block_tree: &state.block_tree,
                db: &state.db,
                config: &state.config,
                epoch_snapshot: &tip.epoch,
            };
            let assessment = ingress_status::load_submit_ingress_assessment(&header, &query)
                .map_err(|e| ApiError::Internal {
                    err: format!("ingress status assessment failed: {e:#}"),
                })?;
            unpromoted_ingress_status(&header, &tip, &assessment)
        };

    Ok(web::Json(status))
}

/// Mempool first, then the database. A read error is an internal failure.
/// Both stores missing the header is 404. A commitment id is not a data tx.
async fn lookup_data_tx_header(
    state: &web::Data<ApiState>,
    tx_id: H256,
) -> Result<DataTransactionHeader, ApiError> {
    match state.mempool_guard.get_data_txs(&[tx_id]).await {
        Ok(mut found) => {
            if let Some(header) = found.remove(&tx_id) {
                return Ok(header);
            }
        }
        Err(e) => {
            return Err(ApiError::Internal {
                err: format!("mempool data tx lookup failed: {e:#}"),
            });
        }
    }

    state
        .db
        .view_eyre(|tx| database::tx_header_by_txid(tx, &tx_id))
        .map_err(|e| ApiError::Internal {
            err: format!("data tx header lookup failed: {e:#}"),
        })?
        .ok_or(ApiError::ErrNoId {
            id: tx_id.to_string(),
            err: String::from("storage tx not found"),
        })
}

fn read_canonical_tip(state: &ApiState) -> Result<CanonicalTip, ApiError> {
    let block_tree = state.block_tree.read();
    let (chain, _) = block_tree.get_canonical_chain();
    let tip = chain.last().ok_or(ApiError::EmptyCanonicalChain)?;
    let hash = tip.block_hash();
    let epoch = block_tree
        .get_epoch_snapshot(&hash)
        .ok_or_else(|| ApiError::Internal {
            err: format!("missing epoch snapshot for canonical tip {hash}"),
        })?;
    Ok(CanonicalTip {
        height: tip.height(),
        hash,
        timestamp: tip.header().timestamp_secs(),
        epoch,
    })
}

/// Timestamp the next block would carry if it were produced now.
///
/// Hardfork rules switch on wall-clock time. This does not sleep: when
/// the clock is already past the parent second, that reading is used.
/// Otherwise the parent second plus one, including when the two seconds match.
fn child_requirement_timestamp(parent: UnixTimestamp) -> Result<UnixTimestamp, ApiError> {
    let now = UnixTimestamp::now().map_err(|e| ApiError::Internal {
        err: format!("system clock error: {e}"),
    })?;
    if now.as_secs() > parent.as_secs() {
        Ok(now)
    } else {
        Ok(UnixTimestamp::from_secs(parent.as_secs().saturating_add(1)))
    }
}

fn promoted_ingress_status(
    header: &DataTransactionHeader,
    tip: &CanonicalTip,
    promotion_height: u64,
) -> IngressStatus {
    IngressStatus {
        tx_id: header.id,
        data_root: header.data_root,
        as_of_block_height: tip.height,
        as_of_block_hash: tip.hash,
        promotion_height: Some(promotion_height),
        proofs: None,
        requirements: None,
        remaining: None,
        proof_requirements_met: None,
        coverage: None,
    }
}

fn unpromoted_ingress_status(
    header: &DataTransactionHeader,
    tip: &CanonicalTip,
    assessment: &IngressProofAssessment,
) -> IngressStatus {
    IngressStatus {
        tx_id: header.id,
        data_root: header.data_root,
        as_of_block_height: tip.height,
        as_of_block_hash: tip.hash,
        promotion_height: None,
        proofs: Some(IngressProofCounts {
            observed: assessment.observed(),
            assigned: assessment.assigned(),
            unassigned: assessment.unassigned(),
            eligible: assessment.eligible(),
            eligible_assigned: assessment.eligible_assigned(),
            eligible_unassigned: assessment.eligible_unassigned(),
            miners: assessment.signers.clone(),
        }),
        requirements: Some(IngressProofPair {
            total: assessment.required_total,
            assigned: assessment.required_assigned,
        }),
        remaining: Some(IngressProofPair {
            total: assessment.remaining_total(),
            assigned: assessment.remaining_assigned(),
        }),
        proof_requirements_met: Some(assessment.proof_requirements_met()),
        coverage: assessment.coverage.clone(),
    }
}

/// GET /v1/tx/{tx_id}/status
/// Returns the current status of a transaction
pub async fn get_tx_status(
    state: web::Data<ApiState>,
    path: web::Path<H256>,
) -> Result<Json<irys_types::TransactionStatusResponse>, ApiError> {
    let tx_id: H256 = path.into_inner();
    info!("Get tx status by tx_id: {}", tx_id);

    let current_head_height = {
        // Get current head height from the block tree
        let block_tree = state.block_tree.read();
        let tip_block =
            block_tree
                .get_block(&block_tree.tip)
                .ok_or_else(|| ApiError::Internal {
                    err: "Unable to get block tree tip".to_owned(),
                })?;
        tip_block.height
    };

    // Load metadata from DB (if present) - check both data and commitment transactions metadata
    let db_metadata = state
        .db
        .view_eyre(|db_tx| {
            let data_metadata = irys_database::get_data_tx_metadata(db_tx, &tx_id)
                .map_err(|e| eyre::eyre!("{:?}", e))?;
            let commitment_metadata = irys_database::get_commitment_tx_metadata(db_tx, &tx_id)
                .map_err(|e| eyre::eyre!("{:?}", e))?;
            Ok(irys_actors::db_metadata_to_tx_metadata(
                commitment_metadata,
                data_metadata,
            ))
        })
        .map_err(|e| ApiError::Internal {
            err: format!("Database error: {}", e),
        })?;

    // Compute status (async mempool reads)
    let status = irys_actors::compute_transaction_status(
        db_metadata,
        &tx_id,
        &state.block_index,
        current_head_height,
        &state.mempool_guard,
    )
    .await
    .map_err(|e| ApiError::Internal {
        err: format!("Status computation error: {}", e),
    })?;

    match status {
        Some(status) => Ok(Json(status)),
        None => Err(ApiError::ErrNoId {
            id: tx_id.to_string(),
            err: "Transaction not found".to_owned(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use irys_database::{
        DatabaseProviderTestExt as _, insert_block_header, insert_block_index_items_for_block,
        insert_tx_header, set_data_tx_included_height, set_data_tx_promoted_height,
    };
    use irys_domain::{BlockTree, CommitmentSnapshot, EmaSnapshot};
    use irys_testing_utils::{IrysBlockHeaderTestExt as _, TempDirBuilder};
    use irys_types::{
        BlockTransactions, ConsensusConfig, DataTransactionHeaderV1,
        DataTransactionHeaderV1WithMetadata, DataTransactionMetadata, H256List, IrysAddress,
        SealedBlock, U256,
    };
    use rstest::rstest;
    use std::sync::RwLock;

    fn make_tx(tx_id: H256, data_root: H256, data_size: u64) -> DataTransactionHeader {
        DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1 {
                id: tx_id,
                data_root: DataRoot(data_root),
                ledger_id: u32::from(DataLedger::Submit),
                data_size,
                ..Default::default()
            },
            metadata: DataTransactionMetadata::new(),
        })
    }

    fn tip(height: u64) -> CanonicalTip {
        CanonicalTip {
            height,
            hash: H256::repeat_byte(7),
            timestamp: UnixTimestamp::from_secs(1_700_000_000),
            epoch: Arc::new(EpochSnapshot::default()),
        }
    }

    fn signer(byte: u8, assigned: bool, eligible: bool) -> IngressProofSigner {
        IngressProofSigner {
            address: IrysAddress::repeat_byte(byte),
            assigned,
            eligible,
        }
    }

    #[test]
    fn ingress_status_json_contract_and_timestamp() {
        let (tx_id, data_root) = (H256::repeat_byte(1), H256::repeat_byte(2));
        let (header, as_of) = (make_tx(tx_id, data_root, 0), tip(33_957));
        let cov_json = serde_json::json!({
            "lowestChunkCoverage": 4,
            "required": 6,
            "assigneesRequired": 2,
            "assignedSlots": [{
                "slotIndex": 7, "chunkStart": 0, "chunkEnd": 10,
                "assignees": [IrysAddress::repeat_byte(1), IrysAddress::repeat_byte(2)],
                "proofs": [IrysAddress::repeat_byte(1)]
            }]
        });
        let partial = IngressProofAssessment {
            required_total: 6,
            required_assigned: 2,
            coverage: Some(serde_json::from_value(cov_json.clone()).unwrap()),
            signers: vec![
                signer(1, true, true),
                signer(2, true, true),
                signer(3, false, true),
                signer(4, false, true),
                signer(5, false, false),
            ],
            selector_ready: false,
        };
        let awaiting = unpromoted_ingress_status(&header, &as_of, &partial);
        assert!(
            awaiting.promotion_height.is_none() && awaiting.proof_requirements_met == Some(false)
        );

        let v = serde_json::to_value(&awaiting).unwrap();
        assert_eq!(v["txId"], serde_json::to_value(tx_id).unwrap());
        assert_eq!(v["dataRoot"], serde_json::to_value(data_root).unwrap());
        assert_eq!(v["asOfBlockHeight"], "33957");
        assert!(v["asOfBlockHash"].is_string());
        assert!(
            v.get("promotionHeight")
                .is_some_and(serde_json::Value::is_null)
        );
        assert!(v.get("tx_id").is_none() && v.get("copies").is_none());
        assert_eq!(v["proofs"]["observed"], 5);
        assert!(v["proofs"]["observed"].is_u64());
        assert_eq!(v["proofs"]["assigned"], 2);
        assert_eq!(v["proofs"]["unassigned"], 3);
        assert_eq!(v["proofs"]["eligible"], 4);
        assert_eq!(v["proofs"]["eligibleAssigned"], 2);
        assert_eq!(v["proofs"]["eligibleUnassigned"], 2);
        let miners = v["proofs"]["miners"].as_array().unwrap();
        assert_eq!(miners.len(), 5);
        assert_eq!(miners.iter().filter(|m| m["eligible"] == true).count(), 4);
        assert!(miners.iter().all(|m| m["address"].is_string()
            && m["assigned"].is_boolean()
            && m["eligible"].is_boolean()));
        assert!(miners[0]["assigned"] == true && miners[4]["eligible"] == false);
        assert_eq!(
            v["requirements"],
            serde_json::json!({"total": 6, "assigned": 2})
        );
        assert_eq!(
            v["remaining"],
            serde_json::json!({"total": 2, "assigned": 1})
        );
        assert_eq!(v["proofRequirementsMet"], false);
        assert_eq!(v["coverage"], cov_json);
        assert_eq!(
            serde_json::from_value::<IngressStatus>(v).unwrap(),
            awaiting
        );

        // Eligible counts alone do not mark promotion_height.
        let met = IngressProofAssessment {
            required_total: 1,
            required_assigned: 0,
            coverage: Some(serde_json::from_value(serde_json::json!({
                "lowestChunkCoverage": 1, "required": 1, "assigneesRequired": 0, "assignedSlots": []
            })).unwrap()),
            signers: vec![signer(9, false, true)],
            selector_ready: true,
        };
        let ready = unpromoted_ingress_status(&header, &as_of, &met);
        assert!(ready.promotion_height.is_none() && ready.proof_requirements_met == Some(true));
        assert_eq!(ready.remaining.as_ref().unwrap().total, 0);
        assert_eq!(
            serde_json::to_value(ready).unwrap()["coverage"]["lowestChunkCoverage"],
            1
        );

        let promoted = promoted_ingress_status(&header, &tip(33_958), 33_958);
        assert_eq!(promoted.promotion_height, Some(33_958));
        let pj = serde_json::to_value(&promoted).unwrap();
        assert_eq!(pj["promotionHeight"], "33958");
        assert_eq!(pj["asOfBlockHeight"], "33958");
        for field in [
            "proofs",
            "remaining",
            "proofRequirementsMet",
            "requirements",
            "coverage",
        ] {
            assert!(
                pj.get(field).is_some_and(serde_json::Value::is_null),
                "{field}"
            );
        }
        assert!(pj.get("miners").is_none() && pj.get("copies").is_none());
        assert_eq!(
            serde_json::from_value::<IngressStatus>(pj).unwrap(),
            promoted
        );

        // Child requirement timestamp is strictly after parent.
        let now = UnixTimestamp::now().unwrap().as_secs();
        let future = UnixTimestamp::from_secs(now.saturating_add(10_000));
        assert_eq!(
            child_requirement_timestamp(future).unwrap().as_secs(),
            future.as_secs() + 1
        );
        let past = UnixTimestamp::from_secs(now.saturating_sub(10_000));
        assert!(child_requirement_timestamp(past).unwrap().as_secs() > past.as_secs());
    }

    fn open_db() -> (DatabaseProvider, irys_testing_utils::tempfile::TempDir) {
        let tmp = TempDirBuilder::new().build();
        let db = DatabaseProvider::for_testing(tmp.path(), &tmp.path().join("cache"))
            .expect("test database");
        (db, tmp)
    }

    fn signed_block(
        height: u64,
        previous_block_hash: H256,
        ledger: DataLedger,
        total_chunks: u64,
        tx_ids: Vec<H256>,
    ) -> IrysBlockHeader {
        let mut header = IrysBlockHeader::new_mock_header();
        header.height = height;
        header.previous_block_hash = previous_block_hash;
        header.cumulative_diff = U256::from(height.saturating_add(1));
        let entry = header
            .data_ledgers
            .iter_mut()
            .find(|entry| entry.ledger_id == u32::from(ledger))
            .expect("mock header has the ledger");
        entry.total_chunks = total_chunks;
        entry.tx_ids = H256List(tx_ids);
        header.test_sign();
        header
    }

    fn tree_at_height(height: u64) -> BlockTreeReadGuard {
        let header = signed_block(height, H256::zero(), DataLedger::Submit, 0, Vec::new());
        BlockTreeReadGuard::new(Arc::new(RwLock::new(BlockTree::new(
            &header,
            ConsensusConfig::testing(),
        ))))
    }

    fn store_block(db: &DatabaseProvider, header: &IrysBlockHeader, canonical: bool) {
        db.update_eyre(|tx| {
            insert_block_header(tx, header)?;
            if canonical {
                insert_block_index_items_for_block(tx, header)?;
            }
            Ok(())
        })
        .expect("block write");
    }

    fn store_tx_at(
        db: &DatabaseProvider,
        tx_header: &DataTransactionHeader,
        height: u64,
        promoted: bool,
    ) {
        db.update_eyre(|tx| {
            insert_tx_header(tx, tx_header)?;
            set_data_tx_included_height(tx, &tx_header.id, height)?;
            if promoted {
                set_data_tx_promoted_height(tx, &tx_header.id, height)?;
            }
            Ok(())
        })
        .expect("tx write");
    }

    /// Populate a 2-block migrated Submit chain (height 0 -> height 1) with a
    /// valid one-chunk tx_root and custom `header_total_chunks` on block 1.
    fn setup_migrated_submit_receipt(
        tx_id: H256,
        header_total_chunks: u64,
    ) -> (DatabaseProvider, irys_testing_utils::tempfile::TempDir) {
        let (db, tmp) = open_db();
        let tx_header = make_tx(tx_id, H256::repeat_byte(0x22), 32);
        let (tx_root, _, _) = build_tx_root_proof(
            u32::from(DataLedger::Submit),
            std::slice::from_ref(&tx_header),
            0,
            32,
        )
        .expect("one-chunk root");
        let parent = signed_block(0, H256::zero(), DataLedger::Submit, 0, Vec::new());
        let mut inclusion = signed_block(
            1,
            parent.block_hash(),
            DataLedger::Submit,
            header_total_chunks,
            vec![tx_id],
        );
        inclusion
            .data_ledgers
            .iter_mut()
            .find(|e| e.ledger_id == u32::from(DataLedger::Submit))
            .expect("submit ledger")
            .tx_root = tx_root;
        store_block(&db, &parent, true);
        store_block(&db, &inclusion, true);
        store_tx_at(&db, &tx_header, 1, false);
        (db, tmp)
    }

    #[rstest]
    #[case::submit_at_tree_root(DataLedger::Submit, 10, 0x11)]
    #[case::submit_at_genesis(DataLedger::Submit, 0, 0x44)]
    #[case::publish_at_tree_root(DataLedger::Publish, 10, 0x55)]
    fn db_row_at_live_tree_root_or_genesis_is_excluded(
        #[case] ledger: DataLedger,
        #[case] height: u64,
        #[case] tx_byte: u8,
    ) {
        let (db, _tmp) = open_db();
        let tx_id = H256::repeat_byte(tx_byte);
        let prev = if height == 0 {
            H256::zero()
        } else {
            let parent = signed_block(height - 1, H256::zero(), ledger, 0, Vec::new());
            store_block(&db, &parent, true);
            parent.block_hash()
        };
        let inclusion = signed_block(height, prev, ledger, 4, vec![tx_id]);
        store_block(&db, &inclusion, true);
        store_tx_at(
            &db,
            &make_tx(tx_id, H256::repeat_byte(0x22), 0),
            height,
            ledger == DataLedger::Publish,
        );

        let visible = db
            .view_eyre(|tx| match ledger {
                DataLedger::Publish => canonical_promoted_height(tx, &tx_id, height),
                _ => canonical_submit_height(tx, &tx_id, height),
            })
            .expect("height read");
        assert_eq!(visible, Some(height), "row is canonical at cap");

        let tree = tree_at_height(height);
        assert!(
            load_canonical_receipt_source(&tree, &db, ledger, tx_id)
                .expect("receipt source")
                .is_none(),
            "a database row at or above the live tree root must be skipped"
        );
    }

    #[test]
    fn migrated_receipt_parent_hash_build_and_chunk_growth_check() {
        // Parent total must come from previous_block_hash, not a canonical decoy at height-1.
        let (db, _tmp) = open_db();
        let tx_id = H256::repeat_byte(0x66);
        let parent = signed_block(8, H256::zero(), DataLedger::Submit, 17, Vec::new());
        let decoy = signed_block(8, H256::zero(), DataLedger::Submit, 99, Vec::new());
        let inclusion = signed_block(9, parent.block_hash(), DataLedger::Submit, 21, vec![tx_id]);
        assert_ne!(parent.block_hash(), decoy.block_hash());
        store_block(&db, &parent, false);
        store_block(&db, &decoy, true);
        store_block(&db, &inclusion, true);
        store_tx_at(&db, &make_tx(tx_id, H256::repeat_byte(0x22), 0), 9, false);

        let decoy_total = db
            .view_eyre(|tx| {
                let h = canonical_header_at_height(tx, 8)?.expect("decoy");
                required_ledger_total(&h, DataLedger::Submit)
            })
            .expect("decoy read");
        assert_eq!(decoy_total, 99);

        let found =
            load_canonical_receipt_source(&tree_at_height(10), &db, DataLedger::Submit, tx_id)
                .expect("receipt source")
                .expect("inclusion inside cap");
        assert_eq!(found.header.block_hash(), inclusion.block_hash());
        assert_eq!(found.previous_total_chunks, 17);
        assert_eq!(found.ledger_txs.len(), 1);
        assert_eq!(found.ledger_txs[0].id, tx_id);

        // Matching header total builds a Pending receipt with a non-empty path.
        let ok_tx = H256::repeat_byte(0x77);
        let (db_ok, _tmp_ok) = setup_migrated_submit_receipt(ok_tx, 1);
        let receipt = assemble_tx_receipt(
            &tree_at_height(2),
            &db_ok,
            Geometry::TESTING,
            DataLedger::Submit,
            ok_tx,
        )
        .expect("receipt");
        assert_eq!(receipt.status, TxReceiptStatus::Pending);
        assert_eq!(receipt.data_size, 32);
        assert_eq!(receipt.tx_id, ok_tx);
        assert!(!receipt.tx_path.0.is_empty());

        // Mismatched header total (4 vs 1-chunk path) is rejected with "chunk growth".
        let bad_tx = H256::repeat_byte(0x78);
        let (db_bad, _tmp_bad) = setup_migrated_submit_receipt(bad_tx, 4);
        let err = assemble_tx_receipt(
            &tree_at_height(2),
            &db_bad,
            Geometry::TESTING,
            DataLedger::Submit,
            bad_tx,
        )
        .expect_err("header total 4 != 1-chunk path");
        assert!(err.to_string().contains("chunk growth"), "got: {err}");
    }

    #[test]
    fn lagging_migration_chain_resolves_below_cache_and_enforces_db_cap() {
        let (db, _tmp) = open_db();
        let below_cache = H256::repeat_byte(0xB2);
        let cache_root_tx = H256::repeat_byte(0xB3);
        const PARENT_TOTAL: u64 = 17;
        const BELOW_CACHE_TOTAL: u64 = 21;

        let mut config = ConsensusConfig::testing();
        config.block_tree_depth = 2;
        let genesis = signed_block(0, H256::zero(), DataLedger::Submit, 0, Vec::new());
        let mut tree = BlockTree::new(&genesis, config);

        let chain_hdr = |prev: &IrysBlockHeader, h: u64, total: u64, txs: Vec<H256>| {
            let mut hdr = signed_block(h, prev.block_hash(), DataLedger::Submit, total, txs);
            hdr.solution_hash = H256::from_low_u64_be(h.saturating_add(1));
            hdr.previous_cumulative_diff = prev.cumulative_diff;
            hdr.test_sign();
            hdr
        };

        let parent = chain_hdr(&genesis, 1, PARENT_TOTAL, Vec::new());
        let below = chain_hdr(&parent, 2, BELOW_CACHE_TOTAL, vec![below_cache]);
        let at_cache_root = chain_hdr(&below, 3, 25, vec![cache_root_tx]);
        let height_4 = chain_hdr(&at_cache_root, 4, 25, Vec::new());
        let tip = chain_hdr(&height_4, 5, 25, Vec::new());

        for (blk, tx_id) in [
            (&parent, None),
            (&below, Some(below_cache)),
            (&at_cache_root, Some(cache_root_tx)),
            (&height_4, None),
            (&tip, None),
        ] {
            let mut data_txs = std::collections::HashMap::new();
            if let Some(id) = tx_id {
                data_txs.insert(
                    DataLedger::Submit,
                    vec![make_tx(id, H256::repeat_byte(0x22), 0)],
                );
            }
            let sealed = Arc::new(SealedBlock::new_unchecked(
                Arc::new(blk.clone()),
                BlockTransactions {
                    data_txs,
                    ..Default::default()
                },
            ));
            tree.add_block(
                &sealed,
                Arc::new(CommitmentSnapshot::default()),
                Arc::new(EpochSnapshot::default()),
                EmaSnapshot::genesis(blk),
            )
            .expect("add block");
            tree.mark_block_as_validation_scheduled(&blk.block_hash)
                .expect("schedule");
            tree.mark_block_as_valid(&blk.block_hash).expect("valid");
        }
        assert!(tree.mark_tip(&tip.block_hash()).expect("mark tip"));
        let cached = |t: &BlockTree| -> Vec<u64> {
            t.get_canonical_chain()
                .0
                .iter()
                .map(irys_domain::BlockTreeEntry::height)
                .collect()
        };
        assert_eq!(cached(&tree), vec![3, 4, 5]);
        assert!(tree.get_sealed_block(&below.block_hash()).is_some());

        store_block(&db, &parent, false);
        // `prune(3)` keeps heights 2..=5 resident and drops migrated parent height 1.
        tree.prune(3);
        assert!(tree.get_sealed_block(&parent.block_hash()).is_none());
        assert!(tree.get_sealed_block(&below.block_hash()).is_some());
        assert_eq!(cached(&tree), vec![3, 4, 5]);
        assert!(
            db.view_eyre(|tx| block_header_by_hash(tx, &below.block_hash(), false))
                .expect("parent read")
                .is_none()
        );

        let guard = BlockTreeReadGuard::new(Arc::new(RwLock::new(tree)));

        // 1. Unmigrated block below depth cache uses migrated parent in DB.
        let found = load_canonical_receipt_source(&guard, &db, DataLedger::Submit, below_cache)
            .expect("receipt source")
            .expect("below cache is canonical");
        assert_eq!(found.previous_total_chunks, PARENT_TOTAL);
        assert_eq!(found.ledger_txs[0].id, below_cache);

        // 2. Cache-root block gets previous_total_chunks from resident below-cache parent.
        let found = load_canonical_receipt_source(&guard, &db, DataLedger::Submit, cache_root_tx)
            .expect("parent in tree")
            .expect("cache root is canonical");
        assert_eq!(found.previous_total_chunks, BELOW_CACHE_TOTAL);
        assert_eq!(found.ledger_txs[0].id, cache_root_tx);

        // 3. Stale DB row at oldest resident height (2) is rejected as above the DB cap.
        let stale_tx = H256::repeat_byte(0xB4);
        let stale_parent = signed_block(1, H256::zero(), DataLedger::Submit, 4, Vec::new());
        let stale = signed_block(
            2,
            stale_parent.block_hash(),
            DataLedger::Submit,
            9,
            vec![stale_tx],
        );
        store_block(&db, &stale_parent, false);
        store_block(&db, &stale, true);
        store_tx_at(
            &db,
            &make_tx(stale_tx, H256::repeat_byte(0x22), 0),
            2,
            false,
        );
        assert_eq!(
            db.view_eyre(|tx| canonical_submit_height(tx, &stale_tx, 2))
                .expect("height read"),
            Some(2)
        );
        assert!(
            load_canonical_receipt_source(&guard, &db, DataLedger::Submit, stale_tx)
                .expect("receipt source")
                .is_none()
        );
    }

    fn receipt_uri(tx_id: H256, ledger: &str) -> String {
        let tx_id = serde_json::to_value(tx_id)
            .expect("tx id")
            .as_str()
            .expect("base58 tx id")
            .to_owned();
        format!("/v1/tx/{tx_id}/receipt?ledger={ledger}")
    }

    fn receipt_route(
        block_tree: BlockTreeReadGuard,
        db: DatabaseProvider,
        hold: Option<Arc<ReceiptBuildHold>>,
        finished: Option<Arc<AtomicBool>>,
    ) -> ReceiptRouteState {
        ReceiptRouteState {
            admission: Arc::new(Semaphore::new(1)),
            block_tree,
            db,
            geometry: Geometry::TESTING,
            hold,
            finished,
        }
    }

    macro_rules! mount_receipt {
        ($route:expr) => {
            actix_web::test::init_service(
                actix_web::App::new()
                    .app_data(web::Data::new($route))
                    .service(
                        web::scope(crate::API_VERSION)
                            .route("/tx/{tx_id}/receipt", web::get().to(super::get_tx_receipt)),
                    ),
            )
            .await
        };
    }

    macro_rules! receipt_status {
        ($app:expr, $uri:expr) => {
            actix_web::test::call_service(
                $app,
                actix_web::test::TestRequest::get().uri($uri).to_request(),
            )
            .await
            .status()
        };
    }

    async fn wait_flag(flag: &AtomicBool, msg: &str) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !flag.load(Ordering::Acquire) {
            assert!(std::time::Instant::now() < deadline, "{msg}");
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    async fn poll_until_build_holds<F>(call: &mut std::pin::Pin<Box<F>>, hold: &ReceiptBuildHold)
    where
        F: std::future::Future<Output = Result<actix_web::dev::ServiceResponse, actix_web::Error>>,
    {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !hold.entered.load(Ordering::Acquire) {
            assert!(
                std::time::Instant::now() < deadline,
                "receipt build did not take the permit"
            );
            tokio::select! {
                result = call.as_mut() => {
                    let resp = result.expect("held receipt request");
                    panic!("request finished before build held permit: {}", resp.status());
                }
                _ = tokio::time::sleep(std::time::Duration::from_millis(10)) => {}
            }
        }
    }

    #[actix_web::test]
    async fn receipt_route_responses_and_permit_reuse() {
        let tx_id = H256::repeat_byte(0x77);
        let (db, _tmp) = setup_migrated_submit_receipt(tx_id, 1);
        let app = mount_receipt!(receipt_route(tree_at_height(2), db, None, None));

        // Successful build returns expected JSON and releases permit for subsequent requests.
        let ok_uri = receipt_uri(tx_id, "submit");
        let first = actix_web::test::call_service(
            &app,
            actix_web::test::TestRequest::get()
                .uri(&ok_uri)
                .to_request(),
        )
        .await;
        assert_eq!(first.status(), StatusCode::OK);
        let receipt: serde_json::Value =
            serde_json::from_slice(&actix_web::test::read_body(first).await).expect("json");
        assert_eq!(
            (
                &receipt["dataSize"],
                &receipt["status"],
                &receipt["leafCount"],
                &receipt["txId"]
            ),
            (
                &"32".into(),
                &"pending".into(),
                &1.into(),
                &serde_json::to_value(tx_id).unwrap()
            )
        );
        assert_eq!(receipt_status!(&app, &ok_uri), StatusCode::OK);

        // Unknown ledger -> 400; missing tx -> 404 twice (permit released after NotFound).
        let missing = H256::repeat_byte(0x99);
        assert_eq!(
            receipt_status!(&app, &receipt_uri(missing, "nope")),
            StatusCode::BAD_REQUEST
        );
        let missing_uri = receipt_uri(missing, "submit");
        assert_eq!(receipt_status!(&app, &missing_uri), StatusCode::NOT_FOUND);
        assert_eq!(receipt_status!(&app, &missing_uri), StatusCode::NOT_FOUND);
    }

    #[rstest]
    #[case::cancelled_waiter_sheds_until_exit(false)]
    #[case::unwinding_build_releases_permit(true)]
    #[actix_web::test]
    async fn receipt_route_admission_gate_under_cancellation_and_unwind(#[case] unwind: bool) {
        use actix_web::dev::Service as _;

        let (db, _tmp) = open_db();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let hold = Arc::new(ReceiptBuildHold {
            entered: AtomicBool::new(false),
            release: Mutex::new(release_rx),
            unwind,
        });
        let finished = Arc::new(AtomicBool::new(false));
        let app = mount_receipt!(receipt_route(
            tree_at_height(0),
            db,
            Some(Arc::clone(&hold)),
            Some(Arc::clone(&finished)),
        ));
        let uri = receipt_uri(H256::repeat_byte(0x99), "submit");
        let mut call =
            Box::pin(app.call(actix_web::test::TestRequest::get().uri(&uri).to_request()));
        poll_until_build_holds(&mut call, &hold).await;

        if unwind {
            release_tx.send(()).expect("release");
            let resp = tokio::time::timeout(std::time::Duration::from_secs(5), call.as_mut())
                .await
                .expect("unwind finished")
                .expect("unwind response");
            assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
            drop(resp);
            drop(call);
        } else {
            drop(call);
            // Cancelled waiter must keep shedding with 503 while blocking build owns permit.
            let shed = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                actix_web::test::call_service(
                    &app,
                    actix_web::test::TestRequest::get().uri(&uri).to_request(),
                ),
            )
            .await
            .expect("second request returned 503 instead of blocking")
            .status();
            assert_eq!(shed, StatusCode::SERVICE_UNAVAILABLE);
            release_tx.send(()).expect("release");
        }

        wait_flag(&finished, "receipt build did not release the permit").await;
        assert_eq!(receipt_status!(&app, &uri), StatusCode::NOT_FOUND);
    }
}
