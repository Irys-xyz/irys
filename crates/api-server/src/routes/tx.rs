use crate::ApiState;
use crate::error::{ApiError, ApiStatusResponse};
use crate::routes::tx_ingress::{MEMPOOL_REPLY_TIMEOUT, ingest_via_mempool};
use actix_web::{
    HttpResponse, Result,
    web::{self, Json},
};
use awc::http::StatusCode;
use irys_actors::ingress_status::{
    self, IngressProofAssessment, IngressProofSigner, IngressStatusQuery,
};
use irys_actors::{
    block_discovery::{get_commitment_tx_in_parallel, get_data_tx_in_parallel},
    mempool_service::{MempoolServiceMessage, TxIngressError},
};
use irys_database::{
    DatabaseProvider, block_header_by_hash, block_ledger_tx_headers, canonical_header_at_height,
    canonical_promoted_height, canonical_submit_height, database, db::IrysDatabaseExt as _,
    tx_path_derive::build_tx_root_proof,
};
use irys_domain::{BlockTreeReadGuard, EpochSnapshot, forkchoice_markers::stored_finalized_height};
use irys_types::{
    Base64, CommitmentTransaction, DataLedger, DataRoot, DataTransactionHeader, H256,
    IrysBlockHeader, IrysTransactionResponse, SealedBlock, TxReceipt, TxReceiptStatus,
    UnixTimestamp, build_chunk_range_proof, data_tree::Geometry, option_u64_stringify,
    u64_stringify,
};
use serde::{Deserialize, Serialize};
#[cfg(test)]
use std::cell::RefCell;
use std::sync::Arc;
#[cfg(test)]
use std::sync::{
    Condvar, Mutex,
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tracing::{debug, info};

/// Receipt builds running at once. Each one walks the resident canonical
/// chain and rebuilds a transaction tree on the blocking pool.
pub const MAX_IN_FLIGHT_RECEIPT_QUERIES: usize = 8;

/// Chunk-path reads running at once, per API state. A full gate returns 503.
/// A range request takes this permit in the handler, before the receipt
/// permit and before the blocking task. The task keeps both until it returns.
pub const MAX_IN_FLIGHT_CHUNK_PATH_READS: usize = 4;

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
    /// First chunk index. Set together with `chunk_end`, or omit both.
    #[serde(default)]
    pub chunk_start: Option<u32>,
    /// Exclusive end chunk index. Set together with `chunk_start`, or omit both.
    #[serde(default)]
    pub chunk_end: Option<u32>,
}

/// Half-open chunk range requested on a receipt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ChunkReceiptRange {
    start: u32,
    end: u32,
}

/// `None` when the caller did not ask for chunks.
///
/// Both bounds are required. An empty range, an inverted range, and a range
/// longer than [`irys_domain::MAX_CHUNK_RECEIPT_CHUNKS`] are 400. This does
/// not read the transaction.
fn parse_chunk_receipt_range(
    chunk_start: Option<u32>,
    chunk_end: Option<u32>,
) -> Result<Option<ChunkReceiptRange>, ApiError> {
    let (start, end) = match (chunk_start, chunk_end) {
        (None, None) => return Ok(None),
        (Some(start), Some(end)) => (start, end),
        _ => {
            return Err(ApiError::Custom(
                "chunk_start and chunk_end must both be set".to_owned(),
            ));
        }
    };
    if end <= start {
        return Err(ApiError::Custom("chunk range is empty".to_owned()));
    }
    if end - start > irys_domain::MAX_CHUNK_RECEIPT_CHUNKS {
        return Err(ApiError::Custom(format!(
            "chunk range is longer than {} chunks",
            irys_domain::MAX_CHUNK_RECEIPT_CHUNKS
        )));
    }
    Ok(Some(ChunkReceiptRange { start, end }))
}

/// 404 when `[range.start, range.end)` does not fit in `data_size`.
///
/// A size that is not a transaction (`0`, or above the geometry maximum) is
/// also past the end: it has no chunk the range can name.
fn reject_chunk_range_past_end(
    data_size: u64,
    geometry: &irys_types::data_tree::Geometry,
    range: ChunkReceiptRange,
) -> Result<(), ApiError> {
    let past_end = match geometry.chunk_count(data_size) {
        Ok(chunk_count) => range.end > chunk_count,
        Err(_) => true,
    };
    if past_end {
        return Err(ApiError::CustomWithStatus(
            "chunk range is past the end of the transaction".to_owned(),
            StatusCode::NOT_FOUND,
        ));
    }
    Ok(())
}

/// 404 when the node has no valid stored path for every chunk in the range.
fn missing_chunk_paths_error() -> ApiError {
    ApiError::CustomWithStatus(
        "this node does not store a chunk path for every chunk in the range".to_owned(),
        StatusCode::NOT_FOUND,
    )
}

/// Pieces of [`ApiState`] the receipt route reads. Tests mount this directly.
/// Production builds it from the API state. The blocking task owns the receipt
/// permit until it returns, including when the waiter is dropped. A range read
/// also owns one path permit for that same task.
#[derive(Clone)]
struct ReceiptRouteState {
    admission: Arc<Semaphore>,
    path_admission: Arc<Semaphore>,
    block_tree: BlockTreeReadGuard,
    db: DatabaseProvider,
    geometry: Geometry,
    /// Absent in receipt tests that never read a path. A range request without
    /// one is an internal error.
    chunk_provider: Option<Arc<irys_domain::ChunkProvider>>,
    #[cfg(test)]
    hold: Option<Arc<ReceiptBuildHold>>,
    /// Blocks every range read that has already taken a path permit.
    #[cfg(test)]
    path_hold: Option<Arc<PathReadBarrier>>,
    /// Set after the receipt permit drops, so a test can see that the gate is free.
    #[cfg(test)]
    finished: Option<Arc<AtomicBool>>,
    /// Counts `load_canonical_receipt_source` on this route's blocking task.
    #[cfg(test)]
    source_loads: Option<Arc<AtomicU64>>,
}

impl From<&ApiState> for ReceiptRouteState {
    fn from(state: &ApiState) -> Self {
        Self {
            admission: Arc::clone(&state.receipt_query_admission),
            path_admission: Arc::clone(&state.chunk_path_admission),
            block_tree: state.block_tree.clone(),
            db: state.db.clone(),
            geometry: state.config.data_tree_geometry(),
            chunk_provider: Some(Arc::clone(&state.chunk_provider)),
            #[cfg(test)]
            hold: None,
            #[cfg(test)]
            path_hold: None,
            #[cfg(test)]
            finished: None,
            #[cfg(test)]
            source_loads: None,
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

/// Drops the permit, then signals. The signal is after the drop so a waiter
/// can tell that the gate is free.
#[cfg(test)]
struct ReceiptPermitHold {
    permit: Option<OwnedSemaphorePermit>,
    finished: Option<Arc<AtomicBool>>,
}

#[cfg(test)]
impl Drop for ReceiptPermitHold {
    fn drop(&mut self) {
        self.permit.take();
        if let Some(finished) = self.finished.take() {
            finished.store(true, Ordering::Release);
        }
    }
}

/// Every caller waits. [`ReceiptBuildHold`] lets only the first caller wait.
#[cfg(test)]
struct PathReadBarrier {
    entered: AtomicUsize,
    released: Mutex<bool>,
    wake: Condvar,
}

#[cfg(test)]
impl PathReadBarrier {
    fn new() -> Self {
        Self {
            entered: AtomicUsize::new(0),
            released: Mutex::new(false),
            wake: Condvar::new(),
        }
    }

    fn wait(&self) {
        self.entered.fetch_add(1, Ordering::AcqRel);
        let mut released = self.released.lock().expect("path read barrier");
        while !*released {
            released = self.wake.wait(released).expect("path read barrier");
        }
    }

    fn release_all(&self) {
        let mut released = self.released.lock().expect("path read barrier");
        *released = true;
        self.wake.notify_all();
    }

    fn entered(&self) -> usize {
        self.entered.load(Ordering::Acquire)
    }
}

/// Releases every waiter when dropped, including when a test unwinds.
#[cfg(test)]
struct ReleasePathReads(Arc<PathReadBarrier>);

#[cfg(test)]
impl Drop for ReleasePathReads {
    fn drop(&mut self) {
        self.0.release_all();
    }
}

#[cfg(test)]
fn release_path_reads_on_drop(barrier: &Arc<PathReadBarrier>) -> ReleasePathReads {
    ReleasePathReads(Arc::clone(barrier))
}

#[cfg(test)]
thread_local! {
    static RECEIPT_SOURCE_LOADS: RefCell<Option<Arc<AtomicU64>>> = const { RefCell::new(None) };
}

/// Installs the load counter for this blocking thread and clears it on drop.
#[cfg(test)]
struct SourceLoadGuard;

#[cfg(test)]
impl SourceLoadGuard {
    fn arm(counter: &Option<Arc<AtomicU64>>) -> Self {
        RECEIPT_SOURCE_LOADS.with(|slot| {
            *slot.borrow_mut() = counter.clone();
        });
        Self
    }
}

#[cfg(test)]
impl Drop for SourceLoadGuard {
    fn drop(&mut self) {
        RECEIPT_SOURCE_LOADS.with(|slot| {
            *slot.borrow_mut() = None;
        });
    }
}

#[cfg(test)]
fn note_receipt_source_load() {
    RECEIPT_SOURCE_LOADS.with(|slot| {
        if let Some(counter) = slot.borrow().as_ref() {
            counter.fetch_add(1, Ordering::Relaxed);
        }
    });
}

/// GET /v1/tx/{tx_id}/receipt?ledger={submit|publish}
///
/// Optional `chunk_start` and `chunk_end` add a chunk-range proof. Set both, or
/// set neither. `chunk_end` is exclusive.
pub async fn get_tx_receipt(
    request: actix_web::HttpRequest,
    path: web::Path<H256>,
    query: web::Query<TxReceiptQuery>,
) -> Result<Json<TxReceipt>, ApiError> {
    let route = receipt_route_state(&request)?;
    let tx_id = path.into_inner();
    let query = query.into_inner();
    let chunk_range = parse_chunk_receipt_range(query.chunk_start, query.chunk_end)?;
    let ledger = DataLedger::from(query.ledger);
    // A range request takes the path permit first. A full path gate returns
    // 503 and does not take a receipt permit or start a blocking task.
    let path_permit = match &chunk_range {
        Some(_) => Some(admit_chunk_path_read(&route.path_admission)?),
        None => None,
    };
    // One receipt permit for the whole request. A full gate must not put
    // another tree rebuild on the shared blocking pool. The closure keeps
    // both permits if the waiter disconnects: the task is still on the pool.
    let permit = admit_receipt_query(&route.admission)?;
    let block_tree = route.block_tree.clone();
    let db = route.db.clone();
    let geometry = route.geometry;
    let chunk_provider = route.chunk_provider.clone();
    #[cfg(test)]
    let hold = route.hold.clone();
    #[cfg(test)]
    let path_hold = route.path_hold.clone();
    #[cfg(test)]
    let finished = route.finished.clone();
    #[cfg(test)]
    let source_loads = route.source_loads.clone();
    // MDBX reads, the path read, and the tx-root rebuild block this thread.
    // The Actix worker stays free. The tree guard and the database view end
    // before the path read. Finalized height is captured before that read, so
    // a block that becomes final during it stays pending.
    let receipt = tokio::task::spawn_blocking(move || {
        #[cfg(test)]
        let _permit = ReceiptPermitHold {
            permit: Some(permit),
            finished,
        };
        #[cfg(not(test))]
        let _permit = permit;
        // Plain builds wait here, before a 404, while they own the receipt
        // permit. A range read already owns the path permit. It waits later,
        // after the height capture and before the path read.
        #[cfg(test)]
        if chunk_range.is_none()
            && let Some(hold) = hold
        {
            hold.wait();
        }
        #[cfg(test)]
        let _loads = SourceLoadGuard::arm(&source_loads);
        let mut before_path_read = {
            #[cfg(test)]
            {
                move || {
                    if let Some(hold) = path_hold.as_ref() {
                        hold.wait();
                    }
                }
            }
            #[cfg(not(test))]
            {
                || {}
            }
        };
        build_admitted_receipt(
            &block_tree,
            &db,
            geometry,
            ledger,
            tx_id,
            chunk_range,
            path_permit,
            chunk_provider.as_deref(),
            &mut before_path_read,
        )
    })
    .await
    .map_err(|error| ApiError::Internal {
        err: format!("receipt build task failed: {error}"),
    })??;
    Ok(Json(receipt))
}

/// Inclusion, the past-end check, and the path read share one source load.
/// The handler already holds the path permit for a range request. This
/// function keeps that permit through the proof build.
fn build_admitted_receipt(
    block_tree: &BlockTreeReadGuard,
    db: &DatabaseProvider,
    geometry: Geometry,
    ledger: DataLedger,
    tx_id: H256,
    chunk_range: Option<ChunkReceiptRange>,
    path_permit: Option<OwnedSemaphorePermit>,
    chunk_provider: Option<&irys_domain::ChunkProvider>,
    before_path_read: &mut dyn FnMut(),
) -> Result<TxReceipt, ApiError> {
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
    // A missing ledger is reported before a missing path. The path read stays
    // before the transaction tree, so a missing path does not rebuild that tree.
    let range_paths = match chunk_range {
        Some(range) => {
            let tx = source
                .ledger_txs
                .iter()
                .find(|candidate| candidate.id == tx_id)
                .ok_or_else(|| ApiError::Internal {
                    err: format!("transaction {tx_id} is not in the {ledger:?} receipt body"),
                })?;
            reject_chunk_range_past_end(tx.data_size, &geometry, range)?;
            let path_permit = path_permit.ok_or_else(|| ApiError::Internal {
                err: "chunk range request has no path permit".to_owned(),
            })?;
            before_path_read();
            let provider = chunk_provider.ok_or_else(|| ApiError::Internal {
                err: "receipt route has no chunk provider".to_owned(),
            })?;
            let commitment =
                irys_types::data_tree::data_commitment(&geometry, tx.data_root, tx.data_size);
            let paths = provider
                .get_stored_chunk_paths(commitment, tx.data_size, range.start, range.end)
                .map_err(map_chunk_path_lookup_error)?
                .ok_or_else(missing_chunk_paths_error)?;
            Some((range, paths, path_permit))
        }
        None => {
            drop(path_permit);
            None
        }
    };
    let mut receipt = build_tx_receipt(geometry, ledger, tx_id, &source, status)?;
    if let Some((range, paths, _path_permit)) = range_paths {
        receipt.chunk_range = Some(
            build_chunk_range_proof(
                receipt.data_root,
                receipt.data_size,
                range.start,
                range.end,
                &paths,
                &geometry,
            )
            .map_err(|error| ApiError::Internal {
                err: format!("chunk range proof failed: {error}"),
            })?,
        );
    }
    Ok(receipt)
}

fn map_chunk_path_lookup_error(error: eyre::Report) -> ApiError {
    // The cache cap is a client limit. A stopped placement search is not
    // finished on this node. Other lookup failures stay internal.
    if error
        .downcast_ref::<irys_domain::CachedChunkReceiptLimit>()
        .is_some()
    {
        return ApiError::Custom(error.to_string());
    }
    if error
        .downcast_ref::<irys_domain::PlacementSearchIncomplete>()
        .is_some()
    {
        return ApiError::CustomWithStatus(error.to_string(), StatusCode::SERVICE_UNAVAILABLE);
    }
    ApiError::Internal {
        err: format!("chunk path lookup failed: {error:#}"),
    }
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
    let (tx_root, tx_proof, proved_block_total) = build_tx_root_proof(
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
    // `build_tx_root_proof` already checked this path and returns its block
    // total. Bind that total to the header's chunk growth.
    let trusted_block_total = ledger_entry
        .total_chunks
        .checked_sub(source.previous_total_chunks)
        .ok_or_else(|| ApiError::Internal {
            err: format!(
                "previous total {} exceeds ledger total {}",
                source.previous_total_chunks, ledger_entry.total_chunks
            ),
        })?;
    if proved_block_total != trusted_block_total {
        return Err(ApiError::Internal {
            err: format!(
                "transaction path total {proved_block_total} does not match the block's chunk growth {trusted_block_total}"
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
        chunk_range: None,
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

fn admit_chunk_path_read(admission: &Arc<Semaphore>) -> Result<OwnedSemaphorePermit, ApiError> {
    Arc::clone(admission).try_acquire_owned().map_err(|_| {
        ApiError::from((
            "Too many chunk path reads in flight. Please try again later.",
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
    #[cfg(test)]
    note_receipt_source_load();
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
            db.view_eyre(|tx| {
                let parent = block_header_by_hash(tx, &parent_hash, false)?.ok_or_else(|| {
                    eyre::eyre!("parent {parent_hash} of block {block_hash} is missing")
                })?;
                required_ledger_total(&parent, ledger)
            })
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
            let parent =
                block_header_by_hash(tx, &header.previous_block_hash, false)?.ok_or_else(|| {
                    eyre::eyre!(
                        "parent {} of block {} is missing",
                        header.previous_block_hash,
                        header.block_hash()
                    )
                })?;
            required_ledger_total(&parent, ledger)?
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
/// This function takes in a JSON payload of a `DataTransactionHeader` type,
/// encapsulates it into a `TxIngressMessage` for further processing by the
/// mempool actor, and manages error handling based on the results of message
/// delivery and transaction validation.
pub async fn post_tx(
    state: web::Data<ApiState>,
    body: Json<DataTransactionHeader>,
) -> Result<HttpResponse, ApiError> {
    let tx = body.into_inner();

    // Validate transaction is valid. Check balances etc etc.
    let inner_result = ingest_via_mempool(
        &state.tx_ingress_admission,
        &state.mempool_service,
        MEMPOOL_REPLY_TIMEOUT,
        |reply| MempoolServiceMessage::IngestDataTxFromApi(tx, reply),
    )
    .await?;

    // If message delivery succeeded, check for validation errors within the response
    if let Err(err) = inner_result {
        tracing::warn!("API: {}", err);
        return match err {
            TxIngressError::InvalidSignature(address) => Err((
                format!("Invalid Signature: {err} (address: {address})"),
                StatusCode::BAD_REQUEST,
            )
                .into()),
            TxIngressError::Unfunded(tx_id) => Err((
                format!("Unfunded: {err} (tx_id: {tx_id})"),
                StatusCode::PAYMENT_REQUIRED,
            )
                .into()),
            TxIngressError::Skipped => Ok(ApiStatusResponse(
                "Already processed: the transaction was previously handled".to_owned(),
                StatusCode::OK,
            )
            .into()),
            TxIngressError::Other(err) => {
                tracing::error!("API: {}", err);
                // we explicitly don't forward these to the user
                Err((
                    format!("Failed to deliver transaction: {err}"),
                    StatusCode::INTERNAL_SERVER_ERROR,
                )
                    .into())
            }
            TxIngressError::InvalidAnchor(anchor) => Err((
                format!("Invalid Anchor: {err} (anchor: {anchor})"),
                StatusCode::BAD_REQUEST,
            )
                .into()),
            TxIngressError::DatabaseError(ref db_err) => {
                tracing::error!("API: {}", err);
                Err((
                    format!("Internal database error: {db_err}"),
                    StatusCode::INTERNAL_SERVER_ERROR,
                )
                    .into())
            }
            TxIngressError::ServiceUninitialized => {
                tracing::error!("API: {}", err);
                Err((
                    format!("Internal service error: {err}"),
                    StatusCode::INTERNAL_SERVER_ERROR,
                )
                    .into())
            }
            TxIngressError::CommitmentValidationError(commitment_validation_error) => Err((
                format!("Commitment validation error: {commitment_validation_error}"),
                StatusCode::BAD_REQUEST,
            )
                .into()),
            TxIngressError::InvalidLedger(_) => {
                Err((format!("Invalid ledger ID: {err}"), StatusCode::BAD_REQUEST).into())
            }
            TxIngressError::BalanceFetchError { address, reason } => {
                tracing::error!("API: Balance fetch error for {}: {}", address, reason);
                Err((
                    format!("Unable to verify balance for {address}: {reason}"),
                    StatusCode::SERVICE_UNAVAILABLE,
                )
                    .into())
            }
            TxIngressError::MempoolFull(reason) => {
                tracing::warn!("API: Mempool at capacity: {}", reason);
                Err((
                    format!("Mempool is at capacity. Please try again later. {reason}"),
                    StatusCode::SERVICE_UNAVAILABLE,
                )
                    .into())
            }
            TxIngressError::FundMisalignment(reason) => {
                tracing::debug!("Tx has invalid funding params: {}", reason);
                Err((
                    format!("Funding for tx is invalid. {reason}"),
                    StatusCode::BAD_REQUEST,
                )
                    .into())
            }
            TxIngressError::InvalidVersion { version, minimum } => {
                Err(ApiError::InvalidTransactionVersion { version, minimum })
            }
            TxIngressError::UpdateRewardAddressNotAllowed => {
                Err((err.to_string(), StatusCode::BAD_REQUEST).into())
            }
            TxIngressError::ZeroDataSize(_) => {
                Err((err.to_string(), StatusCode::BAD_REQUEST).into())
            }
            TxIngressError::PrefixSizeExceedsDataSize(_) => {
                Err((err.to_string(), StatusCode::BAD_REQUEST).into())
            }
            TxIngressError::ChainIdMismatch { .. } => {
                Err((err.to_string(), StatusCode::BAD_REQUEST).into())
            }
            TxIngressError::DataSizeExceedsMax { .. } => {
                Err((err.to_string(), StatusCode::BAD_REQUEST).into())
            }
        };
    }

    // If everything succeeded, return an HTTP 200 OK response
    Ok(HttpResponse::Ok().finish())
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

// Helper function to retrieve CommitmentTransaction from mdbx
pub fn get_commitment_transaction(
    state: &web::Data<ApiState>,
    tx_id: H256,
) -> Result<CommitmentTransaction, ApiError> {
    let opt = state
        .db
        .view_eyre(|tx| database::commitment_tx_by_txid(tx, &tx_id))
        .map_err(|_| ApiError::Internal {
            err: String::from("db error while looking up commitment transaction"),
        })?;
    opt.ok_or(ApiError::ErrNoId {
        id: tx_id.to_string(),
        err: String::from("commitment tx not found"),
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
    use irys_types::{
        DataTransactionHeaderV1, DataTransactionHeaderV1WithMetadata, DataTransactionMetadata,
        IrysAddress,
    };

    fn header(tx_id: H256, data_root: H256) -> DataTransactionHeader {
        DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1 {
                id: tx_id,
                data_root: DataRoot(data_root),
                ledger_id: u32::from(DataLedger::Submit),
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

    fn partial_assessment() -> IngressProofAssessment {
        IngressProofAssessment {
            required_total: 6,
            required_assigned: 2,
            coverage: Some(
                serde_json::from_value(serde_json::json!({
                    "lowestChunkCoverage": 4,
                    "required": 6,
                    "assigneesRequired": 2,
                    "assignedSlots": [{
                        "slotIndex": 7,
                        "chunkStart": 0,
                        "chunkEnd": 10,
                        "assignees": [
                            IrysAddress::repeat_byte(1),
                            IrysAddress::repeat_byte(2)
                        ],
                        "proofs": [IrysAddress::repeat_byte(1)]
                    }]
                }))
                .expect("coverage"),
            ),
            signers: vec![
                signer(1, true, true),
                signer(2, true, true),
                signer(3, false, true),
                signer(4, false, true),
                signer(5, false, false),
            ],
            selector_ready: false,
        }
    }

    #[test]
    fn ingress_status_json_contract_and_promotion_nulls() {
        let tx_id = H256::repeat_byte(1);
        let data_root = H256::repeat_byte(2);
        let header = header(tx_id, data_root);
        let as_of = tip(33_957);

        let awaiting = unpromoted_ingress_status(&header, &as_of, &partial_assessment());
        assert!(awaiting.promotion_height.is_none());
        assert_eq!(awaiting.proof_requirements_met, Some(false));

        let value = serde_json::to_value(&awaiting).expect("serialize");
        assert_eq!(value["txId"], serde_json::to_value(tx_id).unwrap());
        assert_eq!(value["dataRoot"], serde_json::to_value(data_root).unwrap());
        assert_eq!(value["asOfBlockHeight"], "33957");
        assert!(value["asOfBlockHash"].is_string());
        assert!(value.get("promotionHeight").is_some());
        assert!(value["promotionHeight"].is_null());
        assert!(value.get("tx_id").is_none());
        assert_eq!(value["proofs"]["observed"], 5);
        assert_eq!(value["proofs"]["assigned"], 2);
        assert_eq!(value["proofs"]["unassigned"], 3);
        assert_eq!(value["proofs"]["eligible"], 4);
        assert_eq!(value["proofs"]["eligibleAssigned"], 2);
        assert_eq!(value["proofs"]["eligibleUnassigned"], 2);
        assert!(value["proofs"]["observed"].is_u64());
        let miners = value["proofs"]["miners"].as_array().expect("miners");
        assert_eq!(miners.len(), 5);
        assert_eq!(
            miners
                .iter()
                .filter(|miner| miner["eligible"].as_bool() == Some(true))
                .count(),
            4
        );
        assert!(miners.iter().all(|miner| {
            miner["address"].is_string()
                && miner["assigned"].is_boolean()
                && miner["eligible"].is_boolean()
        }));
        assert_eq!(miners[0]["assigned"], true);
        assert_eq!(miners[4]["eligible"], false);
        assert_eq!(value["requirements"]["total"], 6);
        assert_eq!(value["requirements"]["assigned"], 2);
        assert_eq!(value["remaining"]["total"], 2);
        assert_eq!(value["remaining"]["assigned"], 1);
        assert_eq!(value["proofRequirementsMet"], false);
        assert!(value.get("copies").is_none());
        assert_eq!(value["coverage"]["lowestChunkCoverage"], 4);
        assert_eq!(value["coverage"]["required"], 6);
        assert_eq!(value["coverage"]["assigneesRequired"], 2);
        assert_eq!(value["coverage"]["assignedSlots"][0]["slotIndex"], 7);
        assert_eq!(value["coverage"]["assignedSlots"][0]["chunkStart"], 0);
        assert_eq!(value["coverage"]["assignedSlots"][0]["chunkEnd"], 10);
        assert_eq!(
            value["coverage"]["assignedSlots"][0]["assignees"][0],
            serde_json::to_value(IrysAddress::repeat_byte(1)).unwrap()
        );
        assert_eq!(
            value["coverage"]["assignedSlots"][0]["proofs"][0],
            serde_json::to_value(IrysAddress::repeat_byte(1)).unwrap()
        );

        let parsed: IngressStatus = serde_json::from_value(value).expect("round trip");
        assert_eq!(parsed, awaiting);

        // Eligible counts do not imply promotion. The assembler leaves the
        // height null; the handler sets it only from a promotion record.
        let met = IngressProofAssessment {
            required_total: 1,
            required_assigned: 0,
            coverage: Some(
                serde_json::from_value(serde_json::json!({
                    "lowestChunkCoverage": 1,
                    "required": 1,
                    "assigneesRequired": 0,
                    "assignedSlots": []
                }))
                .expect("coverage"),
            ),
            signers: vec![signer(9, false, true)],
            selector_ready: true,
        };
        let ready = unpromoted_ingress_status(&header, &as_of, &met);
        assert!(ready.promotion_height.is_none());
        assert_eq!(ready.proof_requirements_met, Some(true));
        assert_eq!(ready.remaining.as_ref().unwrap().total, 0);
        assert_eq!(
            serde_json::to_value(ready).expect("serialize")["coverage"]["lowestChunkCoverage"],
            1
        );

        let promoted = promoted_ingress_status(&header, &tip(33_958), 33_958);
        assert_eq!(promoted.promotion_height, Some(33_958));
        assert!(promoted.proofs.is_none());
        assert!(promoted.requirements.is_none());
        assert!(promoted.remaining.is_none());
        assert!(promoted.proof_requirements_met.is_none());
        assert!(promoted.coverage.is_none());

        let promoted_json = serde_json::to_value(&promoted).expect("serialize promoted");
        assert_eq!(promoted_json["promotionHeight"], "33958");
        assert_eq!(promoted_json["asOfBlockHeight"], "33958");
        assert!(promoted_json.get("proofs").is_some());
        assert!(promoted_json["proofs"].is_null());
        assert!(
            promoted_json.get("miners").is_none(),
            "miner attribution is inside proofs and is null once promoted"
        );
        assert!(promoted_json.get("remaining").is_some());
        assert!(promoted_json["remaining"].is_null());
        assert!(promoted_json.get("proofRequirementsMet").is_some());
        assert!(promoted_json["proofRequirementsMet"].is_null());
        assert!(promoted_json.get("requirements").is_some());
        assert!(promoted_json["requirements"].is_null());
        assert!(promoted_json.get("coverage").is_some());
        assert!(promoted_json["coverage"].is_null());
        assert!(promoted_json.get("copies").is_none());
        let promoted_parsed: IngressStatus =
            serde_json::from_value(promoted_json).expect("promoted round trip");
        assert_eq!(promoted_parsed, promoted);
    }

    fn assert_api_error(error: &ApiError, status: StatusCode, text: &str) {
        use actix_web::ResponseError as _;
        assert_eq!(error.status_code(), status);
        assert_eq!(error.to_string(), text);
    }

    #[test]
    fn chunk_receipt_query_accepts_neither_bound() {
        let query: TxReceiptQuery =
            serde_json::from_value(serde_json::json!({"ledger": "submit"})).unwrap();
        assert!(query.chunk_start.is_none());
        assert!(query.chunk_end.is_none());
        assert!(
            parse_chunk_receipt_range(query.chunk_start, query.chunk_end)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn chunk_receipt_query_requires_both_bounds() {
        let only_start = parse_chunk_receipt_range(Some(0), None).unwrap_err();
        let only_end = parse_chunk_receipt_range(None, Some(1)).unwrap_err();
        let text = "chunk_start and chunk_end must both be set";
        assert_api_error(&only_start, StatusCode::BAD_REQUEST, text);
        assert_api_error(&only_end, StatusCode::BAD_REQUEST, text);
    }

    #[test]
    fn chunk_receipt_query_rejects_an_empty_or_inverted_range() {
        let empty = parse_chunk_receipt_range(Some(3), Some(3)).unwrap_err();
        let inverted = parse_chunk_receipt_range(Some(4), Some(2)).unwrap_err();
        let text = "chunk range is empty";
        assert_api_error(&empty, StatusCode::BAD_REQUEST, text);
        assert_api_error(&inverted, StatusCode::BAD_REQUEST, text);
    }

    #[test]
    fn chunk_receipt_query_accepts_256_chunks_and_rejects_257() {
        let accepted = parse_chunk_receipt_range(Some(0), Some(256))
            .unwrap()
            .unwrap();
        assert_eq!((accepted.start, accepted.end), (0, 256));
        let rejected = parse_chunk_receipt_range(Some(0), Some(257)).unwrap_err();
        assert_api_error(
            &rejected,
            StatusCode::BAD_REQUEST,
            "chunk range is longer than 256 chunks",
        );
    }

    #[test]
    fn chunk_receipt_cache_limit_is_a_bad_request() {
        use actix_web::ResponseError as _;

        let error =
            map_chunk_path_lookup_error(eyre::Report::from(irys_domain::CachedChunkReceiptLimit));
        assert_api_error(
            &error,
            StatusCode::BAD_REQUEST,
            "a request can read at most 16 chunks from the chunk cache; ask for a shorter range",
        );
        let stopped =
            map_chunk_path_lookup_error(eyre::Report::from(irys_domain::PlacementSearchIncomplete));
        assert_api_error(
            &stopped,
            StatusCode::SERVICE_UNAVAILABLE,
            "the placement search stopped before it finished; this node cannot serve this range now, try another node",
        );
        let other = map_chunk_path_lookup_error(eyre::eyre!("disk failed"));
        assert_eq!(other.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(
            other.to_string().contains("chunk path lookup failed"),
            "{other}"
        );
    }

    #[test]
    fn chunk_receipt_range_past_the_transaction_is_not_a_missing_path() {
        let geometry = irys_types::data_tree::Geometry::TESTING;
        let chunk = geometry.chunk_size();
        let inside = parse_chunk_receipt_range(Some(0), Some(2))
            .unwrap()
            .unwrap();
        assert!(reject_chunk_range_past_end(chunk * 2, &geometry, inside).is_ok());
        let past = parse_chunk_receipt_range(Some(1), Some(3))
            .unwrap()
            .unwrap();
        let past_end = reject_chunk_range_past_end(chunk * 2, &geometry, past).unwrap_err();
        let missing = missing_chunk_paths_error();
        assert_api_error(
            &past_end,
            StatusCode::NOT_FOUND,
            "chunk range is past the end of the transaction",
        );
        assert_api_error(
            &missing,
            StatusCode::NOT_FOUND,
            "this node does not store a chunk path for every chunk in the range",
        );
        let no_chunks = reject_chunk_range_past_end(0, &geometry, inside).unwrap_err();
        assert_api_error(
            &no_chunks,
            StatusCode::NOT_FOUND,
            "chunk range is past the end of the transaction",
        );
    }

    #[test]
    fn ingress_status_child_timestamp_is_strictly_after_the_parent() {
        let now = UnixTimestamp::now().expect("system clock");
        let future = UnixTimestamp::from_secs(now.as_secs().saturating_add(10_000));
        let after_future = child_requirement_timestamp(future).expect("system clock");
        assert_eq!(after_future.as_secs(), future.as_secs().saturating_add(1));

        let past = UnixTimestamp::from_secs(now.as_secs().saturating_sub(10_000));
        let after_past = child_requirement_timestamp(past).expect("system clock");
        assert!(after_past.as_secs() > past.as_secs());
    }

    use irys_database::{
        DatabaseProviderTestExt as _, insert_block_header, insert_block_index_items_for_block,
        insert_tx_header, set_data_tx_included_height, set_data_tx_promoted_height,
    };
    use irys_domain::BlockTree;
    use irys_testing_utils::IrysBlockHeaderTestExt as _;
    use irys_testing_utils::TempDirBuilder;
    use irys_types::{ConsensusConfig, H256List, U256};
    use std::sync::RwLock;

    fn open_db() -> (
        irys_database::DatabaseProvider,
        irys_testing_utils::tempfile::TempDir,
    ) {
        let tmp = TempDirBuilder::new().build();
        let db =
            irys_database::DatabaseProvider::for_testing(tmp.path(), &tmp.path().join("cache"))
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
        let tree = BlockTree::new(&header, ConsensusConfig::testing());
        BlockTreeReadGuard::new(Arc::new(RwLock::new(tree)))
    }

    fn store_canonical(db: &irys_database::DatabaseProvider, header: &IrysBlockHeader) {
        db.update_eyre(|tx| {
            insert_block_header(tx, header)?;
            insert_block_index_items_for_block(tx, header)?;
            Ok(())
        })
        .expect("canonical block write");
    }

    fn store_header(db: &irys_database::DatabaseProvider, header: &IrysBlockHeader) {
        db.update_eyre(|tx| {
            insert_block_header(tx, header)?;
            Ok(())
        })
        .expect("header write");
    }

    fn store_submit_tx(db: &irys_database::DatabaseProvider, tx_id: H256, included_height: u64) {
        let header = header(tx_id, H256::repeat_byte(0x22));
        db.update_eyre(|tx| {
            insert_tx_header(tx, &header)?;
            set_data_tx_included_height(tx, &tx_id, included_height)?;
            Ok(())
        })
        .expect("submit tx write");
    }

    fn store_publish_tx(db: &irys_database::DatabaseProvider, tx_id: H256, height: u64) {
        let tx_header = header(tx_id, H256::repeat_byte(0x33));
        db.update_eyre(|tx| {
            insert_tx_header(tx, &tx_header)?;
            set_data_tx_included_height(tx, &tx_id, height)?;
            set_data_tx_promoted_height(tx, &tx_id, height)?;
            Ok(())
        })
        .expect("publish tx write");
    }

    #[test]
    fn stale_submit_row_at_the_live_tree_root_is_not_a_receipt_source() {
        let (db, _tmp) = open_db();
        let tx_id = H256::repeat_byte(0x11);
        let parent = signed_block(9, H256::zero(), DataLedger::Submit, 0, Vec::new());
        let inclusion = signed_block(10, parent.block_hash(), DataLedger::Submit, 4, vec![tx_id]);
        store_canonical(&db, &parent);
        store_canonical(&db, &inclusion);
        store_submit_tx(&db, tx_id, 10);

        let visible = db
            .view_eyre(|tx| canonical_submit_height(tx, &tx_id, 10))
            .expect("height read");
        assert_eq!(
            visible,
            Some(10),
            "the row is a real inclusion at the tip cap"
        );

        let tree = tree_at_height(10);
        let found = super::load_canonical_receipt_source(&tree, &db, DataLedger::Submit, tx_id)
            .expect("receipt source");
        assert!(
            found.is_none(),
            "a database row at the live tree root is above the cap"
        );
    }

    #[test]
    fn genesis_tree_skips_a_database_row_at_height_zero() {
        let (db, _tmp) = open_db();
        let tx_id = H256::repeat_byte(0x44);
        let inclusion = signed_block(0, H256::zero(), DataLedger::Submit, 4, vec![tx_id]);
        store_canonical(&db, &inclusion);
        store_submit_tx(&db, tx_id, 0);

        let visible = db
            .view_eyre(|tx| canonical_submit_height(tx, &tx_id, 0))
            .expect("height read");
        assert_eq!(visible, Some(0), "max_height 0 would accept the row");

        let tree = tree_at_height(0);
        let found = super::load_canonical_receipt_source(&tree, &db, DataLedger::Submit, tx_id)
            .expect("receipt source");
        assert!(
            found.is_none(),
            "a tree rooted at genesis does not read the database"
        );
    }

    #[test]
    fn stale_publish_row_at_the_live_tree_root_is_not_a_receipt_source() {
        let (db, _tmp) = open_db();
        let tx_id = H256::repeat_byte(0x55);
        let parent = signed_block(9, H256::zero(), DataLedger::Publish, 0, Vec::new());
        let inclusion = signed_block(10, parent.block_hash(), DataLedger::Publish, 4, vec![tx_id]);
        store_canonical(&db, &parent);
        store_canonical(&db, &inclusion);
        store_publish_tx(&db, tx_id, 10);

        let visible = db
            .view_eyre(|tx| canonical_promoted_height(tx, &tx_id, 10))
            .expect("height read");
        assert_eq!(
            visible,
            Some(10),
            "the row is a real promotion at the tip cap"
        );

        let tree = tree_at_height(10);
        let found = super::load_canonical_receipt_source(&tree, &db, DataLedger::Publish, tx_id)
            .expect("receipt source");
        assert!(
            found.is_none(),
            "a Publish database row at the live tree root is above the cap"
        );
    }

    #[test]
    fn migrated_receipt_parent_total_comes_from_the_previous_block_hash() {
        let (db, _tmp) = open_db();
        let tx_id = H256::repeat_byte(0x66);
        let parent = signed_block(8, H256::zero(), DataLedger::Submit, 17, Vec::new());
        let decoy = signed_block(8, H256::zero(), DataLedger::Submit, 99, Vec::new());
        let inclusion = signed_block(9, parent.block_hash(), DataLedger::Submit, 21, vec![tx_id]);
        assert_ne!(parent.block_hash(), decoy.block_hash());
        store_header(&db, &parent);
        store_canonical(&db, &decoy);
        store_canonical(&db, &inclusion);
        store_submit_tx(&db, tx_id, 9);

        let decoy_total = db
            .view_eyre(|tx| {
                let header = canonical_header_at_height(tx, 8)?
                    .ok_or_else(|| eyre::eyre!("decoy missing"))?;
                header
                    .data_ledgers
                    .iter()
                    .find(|entry| entry.ledger_id == u32::from(DataLedger::Submit))
                    .map(|entry| entry.total_chunks)
                    .ok_or_else(|| eyre::eyre!("decoy has no Submit ledger"))
            })
            .expect("decoy read");
        assert_eq!(decoy_total, 99);

        let tree = tree_at_height(10);
        let found = super::load_canonical_receipt_source(&tree, &db, DataLedger::Submit, tx_id)
            .expect("receipt source")
            .expect("inclusion at height 9 is inside the cap");
        assert_eq!(found.header.block_hash(), inclusion.block_hash());
        assert_eq!(found.previous_total_chunks, 17);
        assert_eq!(found.ledger_txs.len(), 1);
        assert_eq!(found.ledger_txs[0].id, tx_id);
    }

    #[test]
    fn migrated_receipt_builds_from_the_blocking_path() {
        let (db, _tmp) = open_db();
        let tx_id = H256::repeat_byte(0x77);
        let tx_header = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1 {
                id: tx_id,
                data_root: DataRoot(H256::repeat_byte(0x22)),
                ledger_id: u32::from(DataLedger::Submit),
                data_size: 32,
                ..Default::default()
            },
            metadata: DataTransactionMetadata::new(),
        });
        let (tx_root, _, _) = build_tx_root_proof(
            u32::from(DataLedger::Submit),
            std::slice::from_ref(&tx_header),
            0,
            32,
        )
        .expect("one-chunk root");
        let parent = signed_block(0, H256::zero(), DataLedger::Submit, 0, Vec::new());
        let mut inclusion =
            signed_block(1, parent.block_hash(), DataLedger::Submit, 1, vec![tx_id]);
        inclusion
            .data_ledgers
            .iter_mut()
            .find(|entry| entry.ledger_id == u32::from(DataLedger::Submit))
            .expect("submit ledger")
            .tx_root = tx_root;
        inclusion.test_sign();
        store_canonical(&db, &parent);
        store_canonical(&db, &inclusion);
        db.update_eyre(|tx| {
            insert_tx_header(tx, &tx_header)?;
            set_data_tx_included_height(tx, &tx_id, 1)?;
            Ok(())
        })
        .expect("submit tx write");

        let tree = tree_at_height(2);
        let receipt = super::build_admitted_receipt(
            &tree,
            &db,
            Geometry::TESTING,
            DataLedger::Submit,
            tx_id,
            None,
            None,
            None,
            &mut || {},
        )
        .expect("receipt");
        assert_eq!(receipt.status, TxReceiptStatus::Pending);
        assert_eq!(receipt.data_size, 32);
        assert_eq!(receipt.tx_id, tx_id);
        assert!(!receipt.tx_path.0.is_empty());
        irys_types::verify_tx_receipt(
            tx_id,
            DataLedger::Submit,
            &receipt,
            &inclusion,
            0,
            &Geometry::TESTING,
        )
        .expect("receipt matches the signed header");
    }

    #[test]
    fn receipt_rejects_a_header_total_that_disagrees_with_the_path() {
        let (db, _tmp) = open_db();
        let tx_id = H256::repeat_byte(0x78);
        let tx_header = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1 {
                id: tx_id,
                data_root: DataRoot(H256::repeat_byte(0x22)),
                ledger_id: u32::from(DataLedger::Submit),
                data_size: 32,
                ..Default::default()
            },
            metadata: DataTransactionMetadata::new(),
        });
        let (tx_root, _, _) = build_tx_root_proof(
            u32::from(DataLedger::Submit),
            std::slice::from_ref(&tx_header),
            0,
            32,
        )
        .expect("one-chunk root");
        let parent = signed_block(0, H256::zero(), DataLedger::Submit, 0, Vec::new());
        let mut inclusion =
            signed_block(1, parent.block_hash(), DataLedger::Submit, 4, vec![tx_id]);
        inclusion
            .data_ledgers
            .iter_mut()
            .find(|entry| entry.ledger_id == u32::from(DataLedger::Submit))
            .expect("submit ledger")
            .tx_root = tx_root;
        inclusion.test_sign();
        store_canonical(&db, &parent);
        store_canonical(&db, &inclusion);
        db.update_eyre(|tx| {
            insert_tx_header(tx, &tx_header)?;
            set_data_tx_included_height(tx, &tx_id, 1)?;
            Ok(())
        })
        .expect("submit tx write");

        let tree = tree_at_height(2);
        let error = super::build_admitted_receipt(
            &tree,
            &db,
            Geometry::TESTING,
            DataLedger::Submit,
            tx_id,
            None,
            None,
            None,
            &mut || {},
        )
        .expect_err("a header total of 4 is not the one-chunk path");
        assert!(error.to_string().contains("chunk growth"), "got: {error}");
    }

    use irys_domain::{CommitmentSnapshot, EmaSnapshot};
    use irys_types::{BlockTransactions, SealedBlock};

    /// Chain 0..=5 with `block_tree_depth = 2`. The depth cache holds 3..=5.
    /// Prune drops 0 and 1, so the tree still holds unmigrated block 2 while
    /// the database holds only its parent. That is migration paused between
    /// the index tip and the canonical tip.
    struct LaggingReceiptChain {
        tree: BlockTreeReadGuard,
        db: irys_database::DatabaseProvider,
        _tmp: irys_testing_utils::tempfile::TempDir,
        below_cache: H256,
        cache_root: H256,
        parent_total: u64,
        below_cache_total: u64,
    }

    fn lagging_receipt_chain() -> LaggingReceiptChain {
        let (db, tmp) = open_db();
        let below_cache = H256::repeat_byte(0xB2);
        let cache_root_tx = H256::repeat_byte(0xB3);
        const PARENT_TOTAL: u64 = 17;
        const BELOW_CACHE_TOTAL: u64 = 21;

        let mut config = ConsensusConfig::testing();
        config.block_tree_depth = 2;
        let genesis = signed_block(0, H256::zero(), DataLedger::Submit, 0, Vec::new());
        let mut tree = BlockTree::new(&genesis, config);

        let parent = chain_header(&genesis, 1, PARENT_TOTAL, Vec::new());
        let below = chain_header(&parent, 2, BELOW_CACHE_TOTAL, vec![below_cache]);
        let at_cache_root = chain_header(&below, 3, 25, vec![cache_root_tx]);
        let height_4 = chain_header(&at_cache_root, 4, 25, Vec::new());
        let tip = chain_header(&height_4, 5, 25, Vec::new());

        for (header, tx_id) in [
            (&parent, None),
            (&below, Some(below_cache)),
            (&at_cache_root, Some(cache_root_tx)),
            (&height_4, None),
            (&tip, None),
        ] {
            push_sealed(&mut tree, header, tx_id);
        }
        assert!(
            tree.mark_tip(&tip.block_hash()).expect("mark tip"),
            "the tip moves to height 5"
        );
        let cached_heights: Vec<u64> = tree
            .get_canonical_chain()
            .0
            .iter()
            .map(irys_domain::BlockTreeEntry::height)
            .collect();
        assert_eq!(
            cached_heights,
            vec![3, 4, 5],
            "the depth cache drops block 2 while the tree still holds it"
        );
        assert!(tree.get_sealed_block(&below.block_hash()).is_some());

        store_header(&db, &parent);
        // Keep every block above the migrated parent. `prune` keeps
        // `tip_height - depth`, so depth 3 leaves height 2 resident.
        tree.prune(3);
        assert!(
            tree.get_sealed_block(&parent.block_hash()).is_none(),
            "the migrated parent is no longer in the tree"
        );
        assert!(tree.get_sealed_block(&below.block_hash()).is_some());
        let cached_after_prune: Vec<u64> = tree
            .get_canonical_chain()
            .0
            .iter()
            .map(irys_domain::BlockTreeEntry::height)
            .collect();
        assert_eq!(cached_after_prune, vec![3, 4, 5]);
        let parent_in_db = db
            .view_eyre(|tx| block_header_by_hash(tx, &below.block_hash(), false))
            .expect("parent read");
        assert!(
            parent_in_db.is_none(),
            "the unmigrated block is not in the database"
        );

        LaggingReceiptChain {
            tree: BlockTreeReadGuard::new(Arc::new(RwLock::new(tree))),
            db,
            _tmp: tmp,
            below_cache,
            cache_root: cache_root_tx,
            parent_total: PARENT_TOTAL,
            below_cache_total: BELOW_CACHE_TOTAL,
        }
    }

    fn chain_header(
        previous: &IrysBlockHeader,
        height: u64,
        total_chunks: u64,
        tx_ids: Vec<H256>,
    ) -> IrysBlockHeader {
        let mut header = signed_block(
            height,
            previous.block_hash(),
            DataLedger::Submit,
            total_chunks,
            tx_ids,
        );
        header.solution_hash = H256::from_low_u64_be(height.saturating_add(1));
        header.previous_cumulative_diff = previous.cumulative_diff;
        header.test_sign();
        header
    }

    fn push_sealed(tree: &mut BlockTree, block: &IrysBlockHeader, tx_id: Option<H256>) {
        let mut data_txs = std::collections::HashMap::new();
        if let Some(tx_id) = tx_id {
            data_txs.insert(
                DataLedger::Submit,
                vec![header(tx_id, H256::repeat_byte(0x22))],
            );
        }
        let sealed = Arc::new(SealedBlock::new_unchecked(
            Arc::new(block.clone()),
            BlockTransactions {
                data_txs,
                ..Default::default()
            },
        ));
        tree.add_block(
            &sealed,
            Arc::new(CommitmentSnapshot::default()),
            Arc::new(EpochSnapshot::default()),
            EmaSnapshot::genesis(block),
        )
        .expect("add block");
        tree.mark_block_as_validation_scheduled(&block.block_hash)
            .expect("schedule validation");
        tree.mark_block_as_valid(&block.block_hash)
            .expect("mark valid");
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
        admission: Arc<Semaphore>,
        block_tree: BlockTreeReadGuard,
        db: irys_database::DatabaseProvider,
        hold: Option<Arc<super::ReceiptBuildHold>>,
        finished: Option<Arc<std::sync::atomic::AtomicBool>>,
    ) -> super::ReceiptRouteState {
        super::ReceiptRouteState {
            admission,
            path_admission: Arc::new(Semaphore::new(super::MAX_IN_FLIGHT_CHUNK_PATH_READS)),
            block_tree,
            db,
            geometry: Geometry::TESTING,
            chunk_provider: None,
            hold,
            path_hold: None,
            finished,
            source_loads: None,
        }
    }

    /// The service type from `init_service` is not nameable here. The macro keeps it inferred.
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
            async {
                let response = actix_web::test::call_service(
                    $app,
                    actix_web::test::TestRequest::get().uri($uri).to_request(),
                )
                .await;
                response.status()
            }
        };
    }

    fn one_receipt_permit() -> Arc<Semaphore> {
        Arc::new(Semaphore::new(1))
    }

    fn hold_pair(unwind: bool) -> (Arc<super::ReceiptBuildHold>, std::sync::mpsc::Sender<()>) {
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let hold = Arc::new(super::ReceiptBuildHold {
            entered: std::sync::atomic::AtomicBool::new(false),
            release: Mutex::new(release_rx),
            unwind,
        });
        (hold, release_tx)
    }

    async fn poll_until_build_holds<F>(
        call: &mut std::pin::Pin<Box<F>>,
        hold: &super::ReceiptBuildHold,
    ) where
        F: std::future::Future<Output = Result<actix_web::dev::ServiceResponse, actix_web::Error>>,
    {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if hold.entered.load(std::sync::atomic::Ordering::Acquire) {
                return;
            }
            if std::time::Instant::now() >= deadline {
                panic!("receipt build did not take the permit");
            }
            // The runtime waker has to drive the route. A noop waker leaves the
            // request pending, so the build never starts.
            tokio::select! {
                result = call.as_mut() => {
                    let response = result.expect("held receipt request");
                    panic!(
                        "receipt request finished before the build held the permit: {}",
                        response.status()
                    );
                }
                _ = tokio::time::sleep(std::time::Duration::from_millis(10)) => {}
            }
        }
    }

    async fn poll_until_ready<F>(
        call: &mut std::pin::Pin<Box<F>>,
    ) -> Result<actix_web::dev::ServiceResponse, actix_web::Error>
    where
        F: std::future::Future<Output = Result<actix_web::dev::ServiceResponse, actix_web::Error>>,
    {
        tokio::time::timeout(std::time::Duration::from_secs(5), call.as_mut())
            .await
            .expect("receipt request did not finish")
    }

    async fn wait_until_worker_exits(finished: &std::sync::atomic::AtomicBool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if finished.load(std::sync::atomic::Ordering::Acquire) {
                return;
            }
            if std::time::Instant::now() >= deadline {
                panic!("receipt build did not release the permit");
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    fn included_submit_route(
        tx_id: H256,
    ) -> (
        super::ReceiptRouteState,
        irys_testing_utils::tempfile::TempDir,
    ) {
        let (db, tmp) = open_db();
        let tx_header = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1 {
                id: tx_id,
                data_root: DataRoot(H256::repeat_byte(0x22)),
                ledger_id: u32::from(DataLedger::Submit),
                data_size: 32,
                ..Default::default()
            },
            metadata: DataTransactionMetadata::new(),
        });
        let (tx_root, _, _) = build_tx_root_proof(
            u32::from(DataLedger::Submit),
            std::slice::from_ref(&tx_header),
            0,
            32,
        )
        .expect("one-chunk root");
        let parent = signed_block(0, H256::zero(), DataLedger::Submit, 0, Vec::new());
        let mut inclusion =
            signed_block(1, parent.block_hash(), DataLedger::Submit, 1, vec![tx_id]);
        inclusion
            .data_ledgers
            .iter_mut()
            .find(|entry| entry.ledger_id == u32::from(DataLedger::Submit))
            .expect("submit ledger")
            .tx_root = tx_root;
        inclusion.test_sign();
        store_canonical(&db, &parent);
        store_canonical(&db, &inclusion);
        db.update_eyre(|tx| {
            insert_tx_header(tx, &tx_header)?;
            set_data_tx_included_height(tx, &tx_id, 1)?;
            Ok(())
        })
        .expect("submit tx write");
        let route = receipt_route(one_receipt_permit(), tree_at_height(2), db, None, None);
        (route, tmp)
    }

    #[test]
    fn unmigrated_block_below_the_cache_is_a_receipt_source() {
        let chain = lagging_receipt_chain();
        let found = super::load_canonical_receipt_source(
            &chain.tree,
            &chain.db,
            DataLedger::Submit,
            chain.below_cache,
        )
        .expect("receipt source")
        .expect("the block below the cache is still canonical");
        assert_eq!(found.previous_total_chunks, chain.parent_total);
        assert_eq!(found.ledger_txs[0].id, chain.below_cache);
    }

    #[test]
    fn cache_root_parent_still_in_the_tree_supplies_the_previous_total() {
        let chain = lagging_receipt_chain();
        let found = super::load_canonical_receipt_source(
            &chain.tree,
            &chain.db,
            DataLedger::Submit,
            chain.cache_root,
        )
        .expect("the parent is in the tree, so a missing database row is not an error")
        .expect("the cache-root block is canonical");
        assert_eq!(found.previous_total_chunks, chain.below_cache_total);
        assert_eq!(found.ledger_txs[0].id, chain.cache_root);
    }

    #[test]
    fn database_row_at_the_oldest_resident_height_is_above_the_receipt_cap() {
        let chain = lagging_receipt_chain();
        let stale_tx = H256::repeat_byte(0xB4);
        let stale_parent = signed_block(1, H256::zero(), DataLedger::Submit, 4, Vec::new());
        let stale = signed_block(
            2,
            stale_parent.block_hash(),
            DataLedger::Submit,
            9,
            vec![stale_tx],
        );
        store_header(&chain.db, &stale_parent);
        store_canonical(&chain.db, &stale);
        store_submit_tx(&chain.db, stale_tx, 2);
        let visible = chain
            .db
            .view_eyre(|tx| canonical_submit_height(tx, &stale_tx, 2))
            .expect("height read");
        assert_eq!(
            visible,
            Some(2),
            "the row is canonical at the cap used today"
        );

        let found = super::load_canonical_receipt_source(
            &chain.tree,
            &chain.db,
            DataLedger::Submit,
            stale_tx,
        )
        .expect("receipt source");
        assert!(
            found.is_none(),
            "a database row at the oldest resident height is still in the tree"
        );
    }

    fn finished_flag() -> Arc<std::sync::atomic::AtomicBool> {
        Arc::new(std::sync::atomic::AtomicBool::new(false))
    }

    #[actix_web::test]
    async fn cancelled_receipt_waiter_stays_unavailable_until_the_build_exits() {
        use actix_web::dev::Service as _;

        let (db, _tmp) = open_db();
        let (hold, release_tx) = hold_pair(false);
        let finished = finished_flag();
        let app = mount_receipt!(receipt_route(
            one_receipt_permit(),
            tree_at_height(0),
            db,
            Some(Arc::clone(&hold)),
            Some(Arc::clone(&finished)),
        ));
        let uri = receipt_uri(H256::repeat_byte(0x99), "submit");
        let request = actix_web::test::TestRequest::get().uri(&uri).to_request();
        let mut call = Box::pin(app.call(request));
        poll_until_build_holds(&mut call, &hold).await;
        drop(call);

        // A request that enters the build blocks on the barrier. The gate must
        // reject it while the cancelled build still owns the permit.
        let shed = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            receipt_status!(&app, &uri),
        )
        .await
        .expect("second receipt request blocked instead of returning 503");
        assert_eq!(shed, StatusCode::SERVICE_UNAVAILABLE);

        release_tx.send(()).expect("release the build");
        wait_until_worker_exits(&finished).await;
        assert_eq!(receipt_status!(&app, &uri).await, StatusCode::NOT_FOUND);
    }

    #[actix_web::test]
    async fn receipt_route_serves_again_after_a_successful_build() {
        let tx_id = H256::repeat_byte(0x77);
        let (route, _tmp) = included_submit_route(tx_id);
        let app = mount_receipt!(route);
        let uri = receipt_uri(tx_id, "submit");

        let first = actix_web::test::call_service(
            &app,
            actix_web::test::TestRequest::get().uri(&uri).to_request(),
        )
        .await;
        assert_eq!(first.status(), StatusCode::OK);
        let body = actix_web::test::read_body(first).await;
        let receipt: serde_json::Value = serde_json::from_slice(&body).expect("receipt json");
        assert_eq!(receipt["dataSize"], "32");
        assert_eq!(receipt["status"], "pending");
        assert_eq!(receipt["leafCount"], 1);
        assert_eq!(
            receipt["txId"],
            serde_json::to_value(tx_id).expect("tx id json")
        );

        assert_eq!(receipt_status!(&app, &uri).await, StatusCode::OK);
    }

    #[actix_web::test]
    async fn receipt_route_rejects_an_unknown_ledger() {
        let (db, _tmp) = open_db();
        let app = mount_receipt!(receipt_route(
            one_receipt_permit(),
            tree_at_height(0),
            db,
            None,
            None,
        ));
        let tx_id = H256::repeat_byte(0x99);
        assert_eq!(
            receipt_status!(&app, &receipt_uri(tx_id, "nope")).await,
            StatusCode::BAD_REQUEST
        );
    }

    #[actix_web::test]
    async fn past_end_range_for_an_unknown_tx_says_it_is_not_included() {
        let (db, _tmp) = open_db();
        let app = mount_receipt!(receipt_route(
            one_receipt_permit(),
            tree_at_height(0),
            db,
            None,
            None,
        ));
        let uri = format!(
            "{}&chunk_start=1&chunk_end=2",
            receipt_uri(H256::repeat_byte(0x99), "submit")
        );
        let response = actix_web::test::call_service(
            &app,
            actix_web::test::TestRequest::get().uri(&uri).to_request(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let body = actix_web::test::read_body(response).await;
        let body = String::from_utf8(body.to_vec()).expect("utf8");
        assert!(body.contains("not included in the Submit ledger"), "{body}");
    }

    #[actix_web::test]
    async fn receipt_route_serves_again_after_a_missing_tx() {
        let (db, _tmp) = open_db();
        let app = mount_receipt!(receipt_route(
            one_receipt_permit(),
            tree_at_height(0),
            db,
            None,
            None,
        ));
        let uri = receipt_uri(H256::repeat_byte(0x99), "submit");
        assert_eq!(receipt_status!(&app, &uri).await, StatusCode::NOT_FOUND);
        assert_eq!(receipt_status!(&app, &uri).await, StatusCode::NOT_FOUND);
    }

    #[actix_web::test]
    async fn receipt_route_serves_again_after_the_build_unwinds() {
        use actix_web::dev::Service as _;

        let (db, _tmp) = open_db();
        let (hold, release_tx) = hold_pair(true);
        let finished = finished_flag();
        let app = mount_receipt!(receipt_route(
            one_receipt_permit(),
            tree_at_height(0),
            db,
            Some(Arc::clone(&hold)),
            Some(Arc::clone(&finished)),
        ));
        let uri = receipt_uri(H256::repeat_byte(0x99), "submit");
        let request = actix_web::test::TestRequest::get().uri(&uri).to_request();
        let mut call = Box::pin(app.call(request));
        poll_until_build_holds(&mut call, &hold).await;
        release_tx.send(()).expect("release the build");
        let response = poll_until_ready(&mut call).await.expect("unwind response");
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        drop(response);
        drop(call);
        wait_until_worker_exits(&finished).await;
        assert_eq!(receipt_status!(&app, &uri).await, StatusCode::NOT_FOUND);
    }

    fn empty_chunk_provider(
        db: &irys_database::DatabaseProvider,
    ) -> Arc<irys_domain::ChunkProvider> {
        let config = irys_types::Config::new_with_random_peer_id(irys_types::NodeConfig::testing());
        Arc::new(irys_domain::ChunkProvider::new(
            config,
            irys_domain::StorageModulesReadGuard::new(Arc::new(RwLock::new(Vec::new()))),
            db.clone(),
        ))
    }

    struct StoredRangeTx {
        route: super::ReceiptRouteState,
        _tmp: irys_testing_utils::tempfile::TempDir,
        tx_id: H256,
        inclusion_hash: H256,
    }

    /// One included Submit transaction of one testing chunk. `cache_path` stores
    /// chunk 0 in the chunk cache of the same database the provider reads.
    fn stored_range_tx(cache_path: bool) -> StoredRangeTx {
        let (db, tmp) = open_db();
        let config = irys_types::Config::new_with_random_peer_id(irys_types::NodeConfig::testing());
        let signer = irys_types::irys::IrysSigner::random_signer(&config.consensus);
        let mut unsigned = signer
            .create_transaction(vec![7_u8; 32], H256::zero())
            .expect("transaction");
        unsigned.header.ledger_id = u32::from(DataLedger::Submit);
        let tx = signer.sign_transaction(unsigned).expect("sign");
        let tx_id = tx.header.id;
        let chunks = tx.data_chunks().expect("one chunk");
        assert_eq!(chunks.len(), 1);

        let (tx_root, _, _) = build_tx_root_proof(
            u32::from(DataLedger::Submit),
            std::slice::from_ref(&tx.header),
            0,
            32,
        )
        .expect("one-chunk root");
        let parent = signed_block(0, H256::zero(), DataLedger::Submit, 0, Vec::new());
        let mut inclusion =
            signed_block(1, parent.block_hash(), DataLedger::Submit, 1, vec![tx_id]);
        inclusion
            .data_ledgers
            .iter_mut()
            .find(|entry| entry.ledger_id == u32::from(DataLedger::Submit))
            .expect("submit ledger")
            .tx_root = tx_root;
        inclusion.test_sign();
        store_canonical(&db, &parent);
        store_canonical(&db, &inclusion);
        db.update_eyre(|write| {
            insert_tx_header(write, &tx.header)?;
            set_data_tx_included_height(write, &tx_id, 1)?;
            Ok(())
        })
        .expect("submit tx write");
        if cache_path {
            use irys_database::DatabaseProviderCacheExt as _;
            db.update_cache_eyre(|write| {
                irys_database::cache_data_root(write, &tx.header, None, &Geometry::TESTING)?;
                irys_database::cache_chunk(write, &chunks[0], &Geometry::TESTING)?;
                Ok(())
            })
            .expect("cache the chunk path");
        }

        let mut route = receipt_route(
            Arc::new(Semaphore::new(super::MAX_IN_FLIGHT_RECEIPT_QUERIES)),
            tree_at_height(2),
            db.clone(),
            None,
            None,
        );
        route.chunk_provider = Some(empty_chunk_provider(&db));
        StoredRangeTx {
            route,
            _tmp: tmp,
            tx_id,
            inclusion_hash: inclusion.block_hash(),
        }
    }

    fn range_uri(tx_id: H256, start: u32, end: u32) -> String {
        format!(
            "{}&chunk_start={start}&chunk_end={end}",
            receipt_uri(tx_id, "submit")
        )
    }

    async fn response_text(response: actix_web::dev::ServiceResponse) -> (StatusCode, String) {
        let status = response.status();
        let body = actix_web::test::read_body(response).await;
        let body = String::from_utf8(body.to_vec()).expect("utf8");
        (status, body)
    }

    #[test]
    fn path_read_barrier_drop_guard_releases_a_waiter() {
        let barrier = Arc::new(super::PathReadBarrier::new());
        let waiting = Arc::clone(&barrier);
        let done = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&done);
        let thread = std::thread::spawn(move || {
            waiting.wait();
            flag.store(true, Ordering::Release);
        });
        let entered = std::time::Instant::now();
        while barrier.entered() == 0 {
            if entered.elapsed() > std::time::Duration::from_secs(2) {
                barrier.release_all();
                let _ = thread.join();
                panic!("waiter did not enter the barrier");
            }
            std::thread::yield_now();
        }
        drop(super::release_path_reads_on_drop(&barrier));
        let released = std::time::Instant::now();
        while !done.load(Ordering::Acquire) {
            if released.elapsed() > std::time::Duration::from_secs(2) {
                barrier.release_all();
                let _ = thread.join();
                panic!("drop guard did not release the waiter");
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        thread.join().expect("waiter");
    }

    async fn drive_until_path_reads_hold<F>(
        calls: &mut [std::pin::Pin<Box<F>>],
        barrier: &super::PathReadBarrier,
        need: usize,
    ) where
        F: std::future::Future<Output = Result<actix_web::dev::ServiceResponse, actix_web::Error>>,
    {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if barrier.entered() >= need {
                return;
            }
            if std::time::Instant::now() >= deadline {
                panic!("path reads held {} of {need}", barrier.entered());
            }
            for call in calls.iter_mut() {
                tokio::select! {
                    result = call.as_mut() => {
                        let response = result.expect("held path request");
                        panic!(
                            "path request finished before the read held: {}",
                            response.status()
                        );
                    }
                    _ = tokio::time::sleep(std::time::Duration::from_millis(10)) => {}
                }
            }
        }
    }

    #[actix_web::test]
    async fn included_past_end_range_is_past_the_end() {
        let stored = stored_range_tx(false);
        let app = mount_receipt!(stored.route);
        let response = actix_web::test::call_service(
            &app,
            actix_web::test::TestRequest::get()
                .uri(&range_uri(stored.tx_id, 1, 2))
                .to_request(),
        )
        .await;
        let (status, body) = response_text(response).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert!(body.contains("past the end"), "{body}");
        assert!(
            !body.contains("not included"),
            "an included transaction is past the end, not missing: {body}"
        );
    }

    #[actix_web::test]
    async fn fifth_chunk_path_read_returns_503_while_four_reads_hold() {
        use actix_web::dev::Service as _;

        let stored = stored_range_tx(false);
        let admission = Arc::clone(&stored.route.admission);
        let path_admission = Arc::clone(&stored.route.path_admission);
        let barrier = Arc::new(super::PathReadBarrier::new());
        let _release = super::release_path_reads_on_drop(&barrier);
        let mut route = stored.route;
        route.path_hold = Some(Arc::clone(&barrier));
        let app = mount_receipt!(route);
        let uri = range_uri(stored.tx_id, 0, 1);
        let mut calls = Vec::new();
        for _ in 0..super::MAX_IN_FLIGHT_CHUNK_PATH_READS {
            let request = actix_web::test::TestRequest::get().uri(&uri).to_request();
            calls.push(Box::pin(app.call(request)));
        }
        drive_until_path_reads_hold(&mut calls, &barrier, super::MAX_IN_FLIGHT_CHUNK_PATH_READS)
            .await;
        assert_eq!(
            admission.available_permits(),
            super::MAX_IN_FLIGHT_RECEIPT_QUERIES - super::MAX_IN_FLIGHT_CHUNK_PATH_READS
        );
        assert_eq!(path_admission.available_permits(), 0);

        let fifth = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            let response = actix_web::test::call_service(
                &app,
                actix_web::test::TestRequest::get().uri(&uri).to_request(),
            )
            .await;
            response_text(response).await
        })
        .await
        .expect("fifth chunk path read blocked instead of returning 503");
        assert_eq!(fifth.0, StatusCode::SERVICE_UNAVAILABLE, "{}", fifth.1);
        assert!(
            fifth.1.contains("chunk path reads"),
            "a full path gate is not the receipt admission limit: {}",
            fifth.1
        );
        assert_eq!(
            admission.available_permits(),
            super::MAX_IN_FLIGHT_RECEIPT_QUERIES - super::MAX_IN_FLIGHT_CHUNK_PATH_READS,
            "the rejected read must release its receipt permit"
        );

        let plain = actix_web::test::call_service(
            &app,
            actix_web::test::TestRequest::get()
                .uri(&receipt_uri(stored.tx_id, "submit"))
                .to_request(),
        )
        .await;
        let (status, body) = response_text(plain).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(
            !body.contains("chunkRange"),
            "a plain receipt has no chunk range: {body}"
        );
        assert_eq!(
            admission.available_permits(),
            super::MAX_IN_FLIGHT_RECEIPT_QUERIES - super::MAX_IN_FLIGHT_CHUNK_PATH_READS
        );

        barrier.release_all();
        for call in calls {
            let response = tokio::time::timeout(std::time::Duration::from_secs(5), call)
                .await
                .expect("held path read did not finish")
                .expect("held path read");
            let (status, body) = response_text(response).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
            assert!(body.contains("does not store a chunk path"), "{body}");
        }
        assert_eq!(
            admission.available_permits(),
            super::MAX_IN_FLIGHT_RECEIPT_QUERIES
        );
        assert_eq!(
            path_admission.available_permits(),
            super::MAX_IN_FLIGHT_CHUNK_PATH_READS
        );
    }

    /// Four path slots are held, and the other receipt permits are held too.
    /// Five more range requests return the path 503. They do not take a
    /// receipt permit. After those extra permits are released, a plain
    /// receipt is served.
    #[actix_web::test]
    async fn five_range_reads_stop_before_a_receipt_permit() {
        use actix_web::dev::Service as _;

        let stored = stored_range_tx(false);
        let loads = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let admission = Arc::clone(&stored.route.admission);
        let barrier = Arc::new(super::PathReadBarrier::new());
        let _release = super::release_path_reads_on_drop(&barrier);
        let mut route = stored.route;
        route.path_hold = Some(Arc::clone(&barrier));
        route.source_loads = Some(Arc::clone(&loads));
        let app = mount_receipt!(route);
        let uri = range_uri(stored.tx_id, 0, 1);
        let mut calls = Vec::new();
        for _ in 0..super::MAX_IN_FLIGHT_CHUNK_PATH_READS {
            let request = actix_web::test::TestRequest::get().uri(&uri).to_request();
            calls.push(Box::pin(app.call(request)));
        }
        drive_until_path_reads_hold(&mut calls, &barrier, super::MAX_IN_FLIGHT_CHUNK_PATH_READS)
            .await;
        let held_loads = loads.load(std::sync::atomic::Ordering::Acquire);
        assert_eq!(
            held_loads,
            u64::try_from(super::MAX_IN_FLIGHT_CHUNK_PATH_READS).expect("permit count")
        );
        let receipt_permits_while_held = admission.available_permits();
        assert_eq!(
            receipt_permits_while_held,
            super::MAX_IN_FLIGHT_RECEIPT_QUERIES - super::MAX_IN_FLIGHT_CHUNK_PATH_READS
        );
        let mut held_receipts = Vec::new();
        for _ in 0..receipt_permits_while_held {
            held_receipts.push(
                Arc::clone(&admission)
                    .try_acquire_owned()
                    .expect("remaining receipt permit"),
            );
        }
        assert_eq!(admission.available_permits(), 0);

        let mut extras = Vec::new();
        for _ in 0..5 {
            let request = actix_web::test::TestRequest::get().uri(&uri).to_request();
            extras.push(Box::pin(app.call(request)));
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut done = Vec::new();
        while done.len() < 5 {
            if std::time::Instant::now() >= deadline {
                panic!(
                    "a full path gate blocked {} of 5 range requests",
                    5 - done.len()
                );
            }
            let mut waiting = Vec::new();
            for mut call in extras {
                tokio::select! {
                    result = call.as_mut() => {
                        done.push(result.expect("range request"));
                    }
                    _ = tokio::time::sleep(std::time::Duration::from_millis(5)) => {
                        waiting.push(call);
                    }
                }
            }
            extras = waiting;
        }
        assert_eq!(
            loads.load(std::sync::atomic::Ordering::Acquire),
            held_loads,
            "a shed range request must not load the receipt source"
        );
        assert_eq!(
            admission.available_permits(),
            0,
            "a shed range request must not take a receipt permit"
        );
        for response in done {
            let (status, body) = response_text(response).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
            assert!(body.contains("chunk path reads"), "{body}");
            assert!(!body.contains("receipt lookups"), "{body}");
        }

        drop(held_receipts);
        assert_eq!(admission.available_permits(), receipt_permits_while_held);

        let plain = actix_web::test::call_service(
            &app,
            actix_web::test::TestRequest::get()
                .uri(&receipt_uri(stored.tx_id, "submit"))
                .to_request(),
        )
        .await;
        let (status, body) = response_text(plain).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(admission.available_permits(), receipt_permits_while_held);

        barrier.release_all();
        for call in calls {
            let response = tokio::time::timeout(std::time::Duration::from_secs(5), call)
                .await
                .expect("held path read did not finish")
                .expect("held path read");
            let _ = response_text(response).await;
        }
    }

    #[actix_web::test]
    async fn cancelled_range_read_keeps_the_receipt_permit_until_the_path_read_exits() {
        use actix_web::dev::Service as _;

        let stored = stored_range_tx(false);
        let barrier = Arc::new(super::PathReadBarrier::new());
        let _release = super::release_path_reads_on_drop(&barrier);
        let finished = finished_flag();
        let mut route = stored.route;
        route.admission = one_receipt_permit();
        let admission = Arc::clone(&route.admission);
        let path_admission = Arc::clone(&route.path_admission);
        route.path_hold = Some(Arc::clone(&barrier));
        route.finished = Some(Arc::clone(&finished));
        let app = mount_receipt!(route);
        let uri = range_uri(stored.tx_id, 0, 1);
        let request = actix_web::test::TestRequest::get().uri(&uri).to_request();
        let mut call = Box::pin(app.call(request));
        drive_until_path_reads_hold(std::slice::from_mut(&mut call), &barrier, 1).await;
        assert_eq!(admission.available_permits(), 0);
        assert_eq!(
            path_admission.available_permits(),
            super::MAX_IN_FLIGHT_CHUNK_PATH_READS - 1
        );
        drop(call);
        assert_eq!(
            admission.available_permits(),
            0,
            "dropping the waiter must not free the receipt permit"
        );
        assert_eq!(
            path_admission.available_permits(),
            super::MAX_IN_FLIGHT_CHUNK_PATH_READS - 1,
            "dropping the waiter must not free the path permit"
        );

        let shed = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            receipt_status!(&app, &receipt_uri(stored.tx_id, "submit")),
        )
        .await
        .expect("second receipt request blocked instead of returning 503");
        assert_eq!(shed, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(admission.available_permits(), 0);

        barrier.release_all();
        wait_until_worker_exits(&finished).await;
        assert_eq!(admission.available_permits(), 1);
        assert_eq!(
            path_admission.available_permits(),
            super::MAX_IN_FLIGHT_CHUNK_PATH_READS
        );
        assert_eq!(
            receipt_status!(&app, &receipt_uri(stored.tx_id, "submit")).await,
            StatusCode::OK
        );
    }

    #[actix_web::test]
    async fn migrated_range_hit_loads_the_receipt_source_once() {
        let stored = stored_range_tx(true);
        let loads = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let mut route = stored.route;
        route.source_loads = Some(Arc::clone(&loads));
        let app = mount_receipt!(route);
        let response = actix_web::test::call_service(
            &app,
            actix_web::test::TestRequest::get()
                .uri(&range_uri(stored.tx_id, 0, 1))
                .to_request(),
        )
        .await;
        let (status, body) = response_text(response).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let receipt: serde_json::Value = serde_json::from_str(&body).expect("receipt json");
        assert!(receipt.get("chunkRange").is_some(), "{body}");
        assert_eq!(receipt["status"], "pending");
        assert_eq!(
            loads.load(std::sync::atomic::Ordering::Acquire),
            1,
            "a range hit loads the receipt source once"
        );
    }

    #[actix_web::test]
    async fn migrated_range_miss_loads_the_receipt_source_once() {
        let stored = stored_range_tx(false);
        let loads = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let mut route = stored.route;
        route.source_loads = Some(Arc::clone(&loads));
        let app = mount_receipt!(route);
        let response = actix_web::test::call_service(
            &app,
            actix_web::test::TestRequest::get()
                .uri(&range_uri(stored.tx_id, 0, 1))
                .to_request(),
        )
        .await;
        let (status, body) = response_text(response).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert!(body.contains("does not store a chunk path"), "{body}");
        assert_eq!(
            loads.load(std::sync::atomic::Ordering::Acquire),
            1,
            "a path miss still loads the receipt source once"
        );
    }

    #[actix_web::test]
    async fn range_receipt_stays_pending_when_finality_advances_during_the_path_read() {
        use actix_web::dev::Service as _;

        let stored = stored_range_tx(true);
        let db = stored.route.db.clone();
        let barrier = Arc::new(super::PathReadBarrier::new());
        let _release = super::release_path_reads_on_drop(&barrier);
        let mut route = stored.route;
        route.path_hold = Some(Arc::clone(&barrier));
        let app = mount_receipt!(route);
        let request = actix_web::test::TestRequest::get()
            .uri(&range_uri(stored.tx_id, 0, 1))
            .to_request();
        let mut call = Box::pin(app.call(request));
        drive_until_path_reads_hold(std::slice::from_mut(&mut call), &barrier, 1).await;

        db.update_eyre(|write| {
            irys_database::advance_finalized_block(
                write,
                &irys_database::FinalizedBlock {
                    height: 1,
                    block_hash: stored.inclusion_hash,
                },
            )?;
            Ok(())
        })
        .expect("advance finalized height");
        barrier.release_all();

        let response = tokio::time::timeout(std::time::Duration::from_secs(5), call)
            .await
            .expect("range receipt did not finish")
            .expect("range receipt");
        let (status, body) = response_text(response).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let receipt: serde_json::Value = serde_json::from_str(&body).expect("receipt json");
        assert_eq!(
            receipt["status"], "pending",
            "finality during the path read stays pending: {body}"
        );
    }
}
