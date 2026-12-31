use crate::ApiState;
use crate::error::ApiError;
use crate::routes::tx_ingress::ingest_transaction;
use actix_web::{
    HttpResponse, Result,
    http::{StatusCode, header::CACHE_CONTROL},
    web::{self, Json},
};
use irys_actors::block_discovery::{get_commitment_tx_in_parallel, get_data_tx_in_parallel};
use irys_actors::ingress_status::{
    self, IngressProofAssessment, IngressProofSigner, IngressStatusQuery,
};
use irys_database::{
    DatabaseProvider, block_ledger_tx_headers, canonical_header_at_height, canonical_ledger_height,
    database, db::IrysDatabaseExt as _, tx_path_derive::build_tx_root_proof,
    tx_root_leaves::tx_root_leaves,
};
#[cfg(test)]
use irys_database::{block_header_by_hash, canonical_promoted_height, canonical_submit_height};
use irys_domain::{BlockTreeReadGuard, EpochSnapshot, forkchoice_markers::stored_finalized_height};
use irys_types::{
    Base64, BlockHeaderProof, DataLedger, DataRoot, DataTransactionHeader, DataTransactionLedger,
    H256, IrysBlockHeader, IrysTransactionResponse, SealedBlock, TxInclusionProof, TxReceipt,
    TxReceiptStatus, UnixTimestamp, build_chunk_range_proof,
    data_tree::{Geometry, TxRootDomain, TxRootLeaf, TxRootTree},
    option_u64_stringify, u64_stringify,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
#[cfg(test)]
use std::sync::{
    Condvar, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tracing::{debug, info, warn};

/// A final block cannot be reorganised, so its plain inclusion receipt never changes.
const FINAL_RECEIPT_CACHE: &str = "public, max-age=31536000, immutable";
/// Pending receipts can be replaced by a reorg, and ranged receipts can later
/// expire with 410 Gone, so both require revalidation.
const PENDING_RECEIPT_CACHE: &str = "no-cache";

/// Receipt builds running at once. Each one walks the resident canonical
/// chain and rebuilds a transaction tree on the blocking pool.
pub const MAX_IN_FLIGHT_RECEIPT_QUERIES: usize = 8;

/// Chunk-path reads running at once, per API state. A full gate returns 503.
/// A range request takes this permit in the handler, before the receipt
/// permit and before the blocking task. The task keeps both until it returns.
pub const MAX_IN_FLIGHT_CHUNK_PATH_READS: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub enum ReceiptLedger {
    #[serde(rename = "publish", alias = "0")]
    Publish,
    #[serde(rename = "submit", alias = "1")]
    Submit,
    #[serde(rename = "one_year", alias = "one-year", alias = "10")]
    OneYear,
    #[serde(
        rename = "thirty_day",
        alias = "thirty-day",
        alias = "one_month",
        alias = "one-month",
        alias = "20"
    )]
    ThirtyDay,
}

impl From<ReceiptLedger> for DataLedger {
    fn from(value: ReceiptLedger) -> Self {
        match value {
            ReceiptLedger::Publish => Self::Publish,
            ReceiptLedger::Submit => Self::Submit,
            ReceiptLedger::OneYear => Self::OneYear,
            ReceiptLedger::ThirtyDay => Self::ThirtyDay,
        }
    }
}

impl From<DataLedger> for ReceiptLedger {
    fn from(value: DataLedger) -> Self {
        match value {
            DataLedger::Publish => Self::Publish,
            DataLedger::Submit => Self::Submit,
            DataLedger::OneYear => Self::OneYear,
            DataLedger::ThirtyDay => Self::ThirtyDay,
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
    if geometry
        .chunk_count(data_size)
        .is_ok_and(|chunk_count| range.end <= chunk_count)
    {
        return Ok(());
    }
    Err(ApiError::CustomWithStatus(
        "chunk range is past the end of the transaction".to_owned(),
        StatusCode::NOT_FOUND,
    ))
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
    chain_id: u64,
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
}

impl From<&ApiState> for ReceiptRouteState {
    fn from(state: &ApiState) -> Self {
        Self {
            admission: Arc::clone(&state.receipt_query_admission),
            path_admission: Arc::clone(&state.chunk_path_admission),
            block_tree: state.block_tree.clone(),
            db: state.db.clone(),
            geometry: state.config.data_tree_geometry(),
            chain_id: state.config.consensus.chain_id,
            chunk_provider: Some(Arc::clone(&state.chunk_provider)),
            #[cfg(test)]
            hold: None,
            #[cfg(test)]
            path_hold: None,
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

/// GET /v1/tx/{tx_id}/receipt?ledger={publish|submit|one_year|thirty_day|0|1|10|20}
///
/// Optional `chunk_start` and `chunk_end` add a chunk-range proof. Set both, or
/// set neither. `chunk_end` is exclusive.
pub async fn get_tx_receipt(
    request: actix_web::HttpRequest,
    path: web::Path<H256>,
    query: web::Query<TxReceiptQuery>,
) -> Result<HttpResponse, ApiError> {
    let route = receipt_route_state(&request)?;
    let tx_id = path.into_inner();
    let query = query.into_inner();
    let ledger = DataLedger::from(query.ledger);
    // A range request takes the path permit first. A full path gate returns
    // 503 and does not take a receipt permit or start a blocking task.
    let chunk_range = match parse_chunk_receipt_range(query.chunk_start, query.chunk_end)? {
        Some(range) => Some((
            range,
            admit_semaphore(
                &route.path_admission,
                "Too many chunk path reads in flight. Please try again later.",
            )?,
        )),
        None => None,
    };
    // One receipt permit for the whole request. A full gate must not put
    // another tree rebuild on the shared blocking pool. The closure keeps
    // both permits if the waiter disconnects: the task is still on the pool.
    let permit = admit_semaphore(
        &route.admission,
        "Too many receipt lookups in flight. Please try again later.",
    )?;
    // MDBX reads, the path read, and the tx-root rebuild block this thread.
    // The Actix worker stays free. The tree guard and the database view end
    // before the path read. Finalized height is captured before that read, so
    // a block that becomes final during it stays pending.
    let receipt = tokio::task::spawn_blocking(move || {
        // The flag is declared first, so the permit drops before the flag.
        #[cfg(test)]
        let _finished = ReceiptFinished(route.finished.clone());
        let _permit = permit;
        // Plain builds wait here, before a 404, while they own the receipt
        // permit. A range read already owns the path permit. It waits later,
        // after the height capture and before the path read.
        #[cfg(test)]
        if chunk_range.is_none()
            && let Some(hold) = route.hold.as_ref()
        {
            hold.wait();
        }
        build_admitted_receipt(&route, ledger, tx_id, chunk_range)
    })
    .await
    .map_err(|error| ApiError::Internal {
        err: format!("receipt build task failed: {error}"),
    })??;
    let cache = match (receipt.status, receipt.chunk_range.is_some()) {
        (TxReceiptStatus::Final, false) => FINAL_RECEIPT_CACHE,
        (TxReceiptStatus::Pending, _) | (_, true) => PENDING_RECEIPT_CACHE,
    };
    Ok(HttpResponse::Ok()
        .insert_header((CACHE_CONTROL, cache))
        .json(receipt))
}

/// Inclusion, the past-end check, and the path read share one source load.
/// The handler already holds the path permit for a range request. This
/// function keeps that permit through the proof build.
fn build_admitted_receipt(
    route: &ReceiptRouteState,
    ledger: DataLedger,
    tx_id: H256,
    chunk_range: Option<(ChunkReceiptRange, OwnedSemaphorePermit)>,
) -> Result<TxReceipt, ApiError> {
    let finalized_height =
        stored_finalized_height(&route.db).map_err(|error| ApiError::Internal {
            err: format!("cannot read finalized height: {error:#}"),
        })?;
    let source = load_canonical_receipt_source(&route.block_tree, &route.db, ledger, tx_id)?
        .ok_or_else(|| ApiError::ErrNoId {
            id: tx_id.to_string(),
            err: format!("transaction is not included in the {ledger:?} ledger"),
        })?;
    let status = if source.header.height <= finalized_height {
        TxReceiptStatus::Final
    } else {
        TxReceiptStatus::Pending
    };
    // Past-end ranges are rejected before building the inclusion proof. The
    // inclusion proof validates any saved leaves (falling back to headers if
    // corrupt) and yields the verified ledger chunk offset used to check
    // ledger-slot expiry against the same tip snapshot captured with `source`.
    if let Some((range, _)) = chunk_range.as_ref() {
        reject_chunk_range_past_end(source.tx.data_size, &route.geometry, *range)?;
    }
    let (mut receipt, ledger_chunk_offset) = build_tx_receipt(
        route.geometry,
        route.chain_id,
        ledger,
        tx_id,
        &source,
        Some(&route.db),
        status,
    )?;
    if let Some((range, _path_permit)) = chunk_range {
        reject_expired_chunk_range(&source.epoch_snapshot, ledger, ledger_chunk_offset, range)?;
        #[cfg(test)]
        if let Some(hold) = route.path_hold.as_ref() {
            hold.wait();
        }
        let tx = &source.tx;
        let provider = route
            .chunk_provider
            .as_deref()
            .ok_or_else(|| ApiError::Internal {
                err: "receipt route has no chunk provider".to_owned(),
            })?;
        let commitment =
            irys_types::data_tree::data_commitment(&route.geometry, tx.data_root, tx.data_size);
        let paths = provider
            .get_stored_chunk_paths(commitment, tx.data_size, range.start, range.end)
            .map_err(map_chunk_path_lookup_error)?
            .ok_or_else(|| {
                ApiError::CustomWithStatus(
                    "this node does not store a chunk path for every chunk in the range".to_owned(),
                    StatusCode::NOT_FOUND,
                )
            })?;
        receipt.chunk_range = Some(
            build_chunk_range_proof(
                receipt.proof.data_root,
                receipt.proof.data_size,
                range.start,
                range.end,
                &paths,
                &route.geometry,
            )
            .map_err(|error| ApiError::Internal {
                err: format!("chunk range proof failed: {error}"),
            })?,
        );
    }
    Ok(receipt)
}

fn reject_expired_chunk_range(
    epoch_snapshot: &EpochSnapshot,
    ledger: DataLedger,
    ledger_chunk_offset: u64,
    range: ChunkReceiptRange,
) -> Result<(), ApiError> {
    let abs_start = ledger_chunk_offset
        .checked_add(u64::from(range.start))
        .ok_or_else(|| ApiError::Internal {
            err: "ledger chunk range start overflows u64".to_owned(),
        })?;
    let abs_end = ledger_chunk_offset
        .checked_add(u64::from(range.end))
        .ok_or_else(|| ApiError::Internal {
            err: "ledger chunk range end overflows u64".to_owned(),
        })?;
    if epoch_snapshot.is_chunk_range_expired(ledger, abs_start, abs_end) {
        return Err(ApiError::Coded {
            message: "requested chunk range overlaps an expired ledger slot".to_owned(),
            code: crate::error::SLOT_EXPIRED_ERROR_CODE,
            status: StatusCode::GONE,
        });
    }
    Ok(())
}

fn map_chunk_path_lookup_error(error: eyre::Report) -> ApiError {
    // The cache cap is a client limit. A stopped placement search is not
    // finished on this node. Other lookup failures stay internal.
    if error
        .downcast_ref::<irys_domain::CachedChunkReceiptLimit>()
        .is_some()
    {
        return ApiError::Coded {
            message: error.to_string(),
            code: crate::error::CACHE_CHUNK_LIMIT_ERROR_CODE,
            status: StatusCode::BAD_REQUEST,
        };
    }
    if error
        .downcast_ref::<irys_domain::PlacementSearchIncomplete>()
        .is_some()
    {
        return ApiError::Coded {
            message: error.to_string(),
            code: crate::error::PLACEMENT_SEARCH_STOPPED_ERROR_CODE,
            status: StatusCode::SERVICE_UNAVAILABLE,
        };
    }
    ApiError::Internal {
        err: format!("chunk path lookup failed: {error:#}"),
    }
}

struct BuiltTxRootProof {
    tx_path_bytes: Vec<u8>,
    block_start: u64,
    chunk_total: u64,
}

fn build_tx_receipt(
    geometry: Geometry,
    chain_id: u64,
    ledger: DataLedger,
    tx_id: H256,
    source: &CanonicalReceiptSource,
    db: Option<&DatabaseProvider>,
    status: TxReceiptStatus,
) -> Result<(TxReceipt, u64), ApiError> {
    // The node builds the path with its own consensus geometry.
    let tx = &source.tx;
    let leaf_index = source.leaf_index;
    let receipt_leaf_index = u32::try_from(leaf_index).map_err(|_| ApiError::Internal {
        err: String::from("transaction position does not fit in a receipt"),
    })?;
    let receipt_leaf_count = u32::try_from(source.leaf_count).map_err(|_| ApiError::Internal {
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
    let built = match &source.tree_input {
        ReceiptTreeInput::SavedLeaves(leaves) => match try_saved_tx_root_proof(
            source.header.block_hash(),
            ledger_entry,
            tx,
            leaf_index,
            &geometry,
            leaves,
        ) {
            Some(built) => built,
            None => {
                let db = db.ok_or_else(|| ApiError::Internal {
                    err: String::from("rebuilt transaction root does not match the block header"),
                })?;
                let headers = db
                    .view_eyre(|db_tx| block_ledger_tx_headers(db_tx, &source.header, ledger))
                    .map_err(|error| ApiError::Internal {
                        err: format!("cannot load inclusion block transaction headers: {error:#}"),
                    })?;
                tx_root_proof_from_headers(ledger_entry, &headers, leaf_index, geometry)?
            }
        },
        ReceiptTreeInput::Headers(headers) => {
            tx_root_proof_from_headers(ledger_entry, headers, leaf_index, geometry)?
        }
    };
    let previous_total = ledger_entry
        .total_chunks
        .checked_sub(built.chunk_total)
        .ok_or_else(|| ApiError::Internal {
            err: format!(
                "rebuilt chunk total {} exceeds ledger total {}",
                built.chunk_total, ledger_entry.total_chunks
            ),
        })?;
    let ledger_chunk_offset = previous_total
        .checked_add(built.block_start)
        .ok_or_else(|| ApiError::Internal {
            err: String::from("absolute ledger chunk offset overflows u64"),
        })?;

    let header_proof =
        BlockHeaderProof::from_header(&source.header, ledger, chain_id).map_err(|error| {
            ApiError::Internal {
                err: format!("cannot build block header proof: {error}"),
            }
        })?;

    let receipt = TxReceipt {
        proof: TxInclusionProof {
            block_hash: source.header.block_hash(),
            ledger_id: u32::from(ledger),
            tx_id,
            leaf_index: receipt_leaf_index,
            leaf_count: receipt_leaf_count,
            data_root: tx.data_root,
            data_size: tx.data_size,
            prefix_size: tx.prefix_size,
            metadata_format: tx.metadata_format,
            tx_path: Base64(built.tx_path_bytes),
            header_proof,
        },
        chunk_range: None,
        status,
    };
    Ok((receipt, ledger_chunk_offset))
}

/// Rebuild the `tx_root` proof from saved migration leaves. Returns `None` if
/// the saved leaves are unusable, sending the caller to the transaction headers.
fn try_saved_tx_root_proof(
    block_hash: H256,
    ledger_entry: &DataTransactionLedger,
    tx: &DataTransactionHeader,
    leaf_index: usize,
    geometry: &irys_types::data_tree::Geometry,
    leaves: &[TxRootLeaf],
) -> Option<BuiltTxRootProof> {
    let result: eyre::Result<BuiltTxRootProof> = (|| {
        eyre::ensure!(
            leaves.len() == ledger_entry.tx_ids.len(),
            "saved leaf count {} does not match block ledger tx count {}",
            leaves.len(),
            ledger_entry.tx_ids.len()
        );
        let expected_leaf = DataTransactionLedger::tx_root_leaves(
            ledger_entry.ledger_id,
            std::slice::from_ref(tx),
            geometry,
        )?;
        eyre::ensure!(
            leaves.get(leaf_index) == expected_leaf.first(),
            "saved leaf at index {leaf_index} does not match the transaction header"
        );
        let tree = TxRootTree::<TxRootDomain>::from_leaves(leaves)?;
        eyre::ensure!(
            *tree.root().as_bytes() == ledger_entry.tx_root.0,
            "saved leaves do not match the block tx_root"
        );
        let block_start = leaves[..leaf_index]
            .iter()
            .try_fold(0_u64, |acc, leaf| acc.checked_add(leaf.width))
            .ok_or_else(|| eyre::eyre!("saved leaf widths overflow u64"))?;
        let proof = tree.proof(leaf_index)?;
        Ok(BuiltTxRootProof {
            tx_path_bytes: proof.into_bytes(),
            block_start,
            chunk_total: tree.total_width(),
        })
    })();
    match result {
        Ok(built) => Some(built),
        Err(error) => {
            warn!(
                block.hash = %block_hash,
                ledger_id = ledger_entry.ledger_id,
                "saved tx_root leaves are not usable: {error:#}"
            );
            None
        }
    }
}

fn tx_root_proof_from_headers(
    ledger_entry: &DataTransactionLedger,
    headers: &[DataTransactionHeader],
    leaf_index: usize,
    geometry: Geometry,
) -> Result<BuiltTxRootProof, ApiError> {
    let (tx_root, tx_proof, chunk_total) =
        build_tx_root_proof(ledger_entry.ledger_id, headers, leaf_index, &geometry).map_err(
            |error| ApiError::Internal {
                err: format!("cannot build transaction path: {error}"),
            },
        )?;
    if tx_root != ledger_entry.tx_root {
        return Err(ApiError::Internal {
            err: String::from("rebuilt transaction root does not match the block header"),
        });
    }
    let tx_chunks = u64::from(
        geometry
            .chunk_count(headers[leaf_index].data_size)
            .map_err(|error| ApiError::Internal {
                err: format!("cannot compute transaction chunk count: {error}"),
            })?,
    );
    let block_start = tx_proof
        .last_chunk_index
        .checked_add(1)
        .and_then(|end| end.checked_sub(tx_chunks))
        .ok_or_else(|| ApiError::Internal {
            err: String::from("transaction block chunk start overflows u64"),
        })?;
    Ok(BuiltTxRootProof {
        tx_path_bytes: tx_proof.proof,
        block_start,
        chunk_total,
    })
}

enum ReceiptTreeInput {
    Headers(Vec<DataTransactionHeader>),
    SavedLeaves(Vec<TxRootLeaf>),
}

struct CanonicalReceiptSource {
    header: Arc<IrysBlockHeader>,
    tx: DataTransactionHeader,
    leaf_index: usize,
    leaf_count: usize,
    tree_input: ReceiptTreeInput,
    /// Canonical tip epoch snapshot captured under the same `block_tree` read
    /// guard that resolved this source, so a reorg cannot mix one branch's tx
    /// position with another branch's slot-expiry state.
    epoch_snapshot: Arc<EpochSnapshot>,
}

fn admit_semaphore(
    admission: &Arc<Semaphore>,
    message: &'static str,
) -> Result<OwnedSemaphorePermit, ApiError> {
    Arc::clone(admission)
        .try_acquire_owned()
        .map_err(|_| ApiError::from((message, StatusCode::SERVICE_UNAVAILABLE)))
}

/// The live tree is the canonical chain. The depth cache drops older blocks
/// while migration lags, so this walk follows parent hashes through every
/// block the tree still holds. A database row counts only below that oldest
/// resident block. A walk that still holds genesis does not read the
/// database.
fn load_canonical_receipt_source(
    block_tree: &BlockTreeReadGuard,
    db: &DatabaseProvider,
    ledger: DataLedger,
    tx_id: H256,
) -> Result<Option<CanonicalReceiptSource>, ApiError> {
    let (oldest_height, live, epoch_snapshot) = {
        let tree = block_tree.read();
        let mut cursor = tree.tip;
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
            listed.then(|| Arc::clone(sealed))
        });
        let epoch_snapshot = tree.canonical_epoch_snapshot();
        (oldest_height, live, epoch_snapshot)
    };

    if let Some(sealed) = live {
        return live_receipt_source(ledger, tx_id, &sealed, epoch_snapshot);
    }
    if oldest_height == 0 {
        return Ok(None);
    }
    migrated_receipt_source(db, ledger, tx_id, oldest_height - 1, epoch_snapshot)
}

fn live_receipt_source(
    ledger: DataLedger,
    tx_id: H256,
    sealed: &Arc<SealedBlock>,
    epoch_snapshot: Arc<EpochSnapshot>,
) -> Result<Option<CanonicalReceiptSource>, ApiError> {
    let body = sealed.transactions().get_ledger_txs(ledger);
    let Some(leaf_index) = body.iter().position(|candidate| candidate.id == tx_id) else {
        return Err(ApiError::Internal {
            err: format!(
                "inclusion block {} lists {tx_id} in the {ledger:?} ledger but the block body does not",
                sealed.header().block_hash()
            ),
        });
    };
    Ok(Some(CanonicalReceiptSource {
        header: Arc::clone(sealed.header()),
        tx: body[leaf_index].clone(),
        leaf_index,
        leaf_count: body.len(),
        tree_input: ReceiptTreeInput::Headers(body.to_vec()),
        epoch_snapshot,
    }))
}

fn migrated_receipt_source(
    db: &DatabaseProvider,
    ledger: DataLedger,
    tx_id: H256,
    max_height: u64,
    epoch_snapshot: Arc<EpochSnapshot>,
) -> Result<Option<CanonicalReceiptSource>, ApiError> {
    db.view_eyre(|tx| {
        let Some(height) = canonical_ledger_height(tx, &tx_id, ledger, max_height)? else {
            return Ok(None);
        };
        let header = canonical_header_at_height(tx, height)?.ok_or_else(|| {
            eyre::eyre!("canonical receipt lookup found height {height} without a block")
        })?;
        let ledger_id = u32::from(ledger);
        let ledger_entry = header
            .data_ledgers
            .iter()
            .find(|entry| entry.ledger_id == ledger_id)
            .ok_or_else(|| {
                eyre::eyre!(
                    "canonical {ledger:?} block {} has no {ledger:?} ledger",
                    header.block_hash()
                )
            })?;
        let leaf_index = ledger_entry
            .tx_ids
            .iter()
            .position(|candidate| *candidate == tx_id)
            .ok_or_else(|| {
                eyre::eyre!(
                    "canonical {ledger:?} block {} does not list {tx_id}",
                    header.block_hash()
                )
            })?;
        let leaf_count = ledger_entry.tx_ids.len();
        let tx_header = database::tx_header_by_txid(tx, &tx_id)?.ok_or_else(|| {
            eyre::eyre!(
                "canonical {ledger:?} block {} lists {tx_id} but its tx header is missing",
                header.block_hash()
            )
        })?;
        let tree_input = match tx_root_leaves(tx, &header.block_hash(), ledger_id) {
            Ok(Some(leaves)) => ReceiptTreeInput::SavedLeaves(leaves),
            Ok(None) => ReceiptTreeInput::Headers(block_ledger_tx_headers(tx, &header, ledger)?),
            Err(error) => {
                warn!(
                    block.hash = %header.block_hash(),
                    ledger_id,
                    "saved tx_root leaves are not usable: {error:#}"
                );
                ReceiptTreeInput::Headers(block_ledger_tx_headers(tx, &header, ledger)?)
            }
        };
        Ok(Some(CanonicalReceiptSource {
            header: Arc::new(header),
            tx: tx_header,
            leaf_index,
            leaf_count,
            tree_input,
            epoch_snapshot,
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
    get_storage_transaction_from_db(&state.db, tx_id)
}

fn get_storage_transaction_from_db(
    db: &DatabaseProvider,
    tx_id: H256,
) -> Result<DataTransactionHeader, ApiError> {
    let opt = db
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
    let state = state.into_inner();

    // MDBX header lookup and storage-module offset lookup are synchronous:
    // keep them off the Actix worker thread.
    let offset = tokio::task::spawn_blocking(move || {
        let tx_header = get_storage_transaction_from_db(&state.db, tx_id)?;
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
            Ok(Some(offsets)) => offsets.first().copied().ok_or(ApiError::Internal {
                err: String::from("ChunkProvider error"), // the ChunkProvider should only return a Some if the vec has at least one element
            }),
        }
    })
    .await
    .map_err(|e| ApiError::Internal {
        err: format!("tx local start offset task failed: {e}"),
    })??;

    Ok(web::Json(TxOffset {
        data_start_offset: offset,
    }))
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

    // DB metadata is authoritative; fetch it off the Actix worker first
    let db = state.db.clone();
    let db_metadata = tokio::task::spawn_blocking(move || {
        db.view_eyre(|db_tx| {
            irys_database::get_data_tx_metadata(db_tx, &tx_id).map_err(|e| eyre::eyre!("{:?}", e))
        })
    })
    .await
    .map_err(|e| ApiError::Internal {
        err: format!("Promotion status lookup task failed: {e}"),
    })?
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
    let state = state.into_inner();
    // Canonical-tip lookup, promotion height lookup, and proof-cache assessment
    // take the block-tree lock and read MDBX: keep them off the Actix worker.
    let status = tokio::task::spawn_blocking(move || {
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
        if let Some(height) = promotion_height {
            Ok::<IngressStatus, ApiError>(promoted_ingress_status(&header, &tip, height))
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
            Ok(unpromoted_ingress_status(&header, &tip, &assessment))
        }
    })
    .await
    .map_err(|e| ApiError::Internal {
        err: format!("ingress status task failed: {e}"),
    })??;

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

    let db = state.db.clone();
    tokio::task::spawn_blocking(move || db.view_eyre(|tx| database::tx_header_by_txid(tx, &tx_id)))
        .await
        .map_err(|e| ApiError::Internal {
            err: format!("data tx header lookup task failed: {e}"),
        })?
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

    // Block-tree read and MDBX metadata lookup are synchronous: keep them off
    // the Actix worker thread.
    let block_tree = state.block_tree.clone();
    let db = state.db.clone();
    let (current_head_height, db_metadata) = tokio::task::spawn_blocking(move || {
        let current_head_height = {
            let block_tree = block_tree.read();
            let tip_block =
                block_tree
                    .get_block(&block_tree.tip)
                    .ok_or_else(|| ApiError::Internal {
                        err: "Unable to get block tree tip".to_owned(),
                    })?;
            tip_block.height
        };

        // Load metadata from DB (if present) - check both data and commitment transactions metadata
        let db_metadata = db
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

        Ok::<_, ApiError>((current_head_height, db_metadata))
    })
    .await
    .map_err(|e| ApiError::Internal {
        err: format!("Status lookup task failed: {e}"),
    })??;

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
        make_ledger_tx(DataLedger::Submit, tx_id, data_root, data_size)
    }

    fn make_ledger_tx(
        ledger: DataLedger,
        tx_id: H256,
        data_root: H256,
        data_size: u64,
    ) -> DataTransactionHeader {
        DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1 {
                id: tx_id,
                data_root: DataRoot(data_root),
                ledger_id: u32::from(ledger),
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

    fn assert_api_error(error: &ApiError, status: StatusCode, text: &str) {
        use actix_web::ResponseError as _;
        assert_eq!(error.status_code(), status);
        assert_eq!(error.to_string(), text);
    }

    #[test]
    fn parse_chunk_receipt_range_validates_bounds() {
        let query: TxReceiptQuery =
            serde_json::from_value(serde_json::json!({"ledger": "submit"})).unwrap();
        assert_eq!(
            parse_chunk_receipt_range(query.chunk_start, query.chunk_end).unwrap(),
            None
        );
        assert_eq!(
            parse_chunk_receipt_range(Some(0), Some(256)).unwrap(),
            Some(ChunkReceiptRange { start: 0, end: 256 })
        );
        for (start, end, message) in [
            (Some(0), None, "chunk_start and chunk_end must both be set"),
            (None, Some(1), "chunk_start and chunk_end must both be set"),
            (Some(3), Some(3), "chunk range is empty"),
            (Some(4), Some(2), "chunk range is empty"),
            (Some(0), Some(257), "chunk range is longer than 256 chunks"),
        ] {
            let err = parse_chunk_receipt_range(start, end).unwrap_err();
            assert_api_error(&err, StatusCode::BAD_REQUEST, message);
        }
    }

    #[test]
    fn chunk_receipt_cache_limit_is_a_bad_request() {
        use actix_web::ResponseError as _;
        use actix_web::body::MessageBody as _;

        let error =
            map_chunk_path_lookup_error(eyre::Report::from(irys_domain::CachedChunkReceiptLimit));
        assert_api_error(
            &error,
            StatusCode::BAD_REQUEST,
            "a request can read at most 16 chunks from the chunk cache; ask for a shorter range",
        );
        let body: serde_json::Value =
            serde_json::from_slice(&error.error_response().into_body().try_into_bytes().unwrap())
                .unwrap();
        assert_eq!(body["code"], crate::error::CACHE_CHUNK_LIMIT_ERROR_CODE);

        let stopped =
            map_chunk_path_lookup_error(eyre::Report::from(irys_domain::PlacementSearchIncomplete));
        assert_api_error(
            &stopped,
            StatusCode::SERVICE_UNAVAILABLE,
            "the placement search stopped before it finished; this node cannot serve this range now, try another node",
        );
        let body: serde_json::Value = serde_json::from_slice(
            &stopped
                .error_response()
                .into_body()
                .try_into_bytes()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            body["code"],
            crate::error::PLACEMENT_SEARCH_STOPPED_ERROR_CODE
        );

        let other = map_chunk_path_lookup_error(eyre::eyre!("disk failed"));
        assert_eq!(other.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(
            other.to_string().contains("chunk path lookup failed"),
            "{other}"
        );
        let body: serde_json::Value =
            serde_json::from_slice(&other.error_response().into_body().try_into_bytes().unwrap())
                .unwrap();
        assert!(body.get("code").is_none());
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
        assert_api_error(
            &past_end,
            StatusCode::NOT_FOUND,
            "chunk range is past the end of the transaction",
        );
        let no_chunks = reject_chunk_range_past_end(0, &geometry, inside).unwrap_err();
        assert_api_error(
            &no_chunks,
            StatusCode::NOT_FOUND,
            "chunk range is past the end of the transaction",
        );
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
        let IrysBlockHeader::V1(mut inner) = IrysBlockHeader::new_mock_header() else {
            unreachable!()
        };
        inner.height = height;
        inner.previous_block_hash = previous_block_hash;
        inner.cumulative_diff = U256::from(height.saturating_add(1));
        inner.poa.chunk = None;
        let entry = inner
            .data_ledgers
            .iter_mut()
            .find(|entry| entry.ledger_id == u32::from(ledger))
            .expect("mock header has the ledger");
        entry.total_chunks = total_chunks;
        entry.tx_ids = H256List(tx_ids);
        let mut header = IrysBlockHeader::V2(inner);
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
            &Geometry::TESTING,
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
        // Migrated inclusion inside the DB cap resolves the canonical block and ledger txs.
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

        let found =
            load_canonical_receipt_source(&tree_at_height(10), &db, DataLedger::Submit, tx_id)
                .expect("receipt source")
                .expect("inclusion inside cap");
        assert_eq!(found.header.block_hash(), inclusion.block_hash());
        assert_eq!(found.leaf_count, 1);
        assert_eq!(found.tx.id, tx_id);

        // Matching header total builds a Pending receipt (1-tx block has depth 0, empty tx_path).
        let ok_tx = H256::repeat_byte(0x77);
        let (db_ok, _tmp_ok) = setup_migrated_submit_receipt(ok_tx, 1);
        let mut mismatched_source =
            load_canonical_receipt_source(&tree_at_height(2), &db_ok, DataLedger::Submit, ok_tx)
                .expect("receipt source")
                .expect("migrated inclusion");
        let route_ok = receipt_route(one_receipt_permit(), tree_at_height(2), db_ok, None, None);
        let receipt = super::build_admitted_receipt(&route_ok, DataLedger::Submit, ok_tx, None)
            .expect("receipt");
        assert_eq!(receipt.status, TxReceiptStatus::Pending);
        assert_eq!(receipt.proof.data_size, 32);
        assert_eq!(receipt.proof.tx_id, ok_tx);
        assert!(receipt.proof.tx_path.0.is_empty());

        // Rebuilt tx_root mismatch against the block header is rejected independently of totals.
        mismatched_source.tx.data_root = irys_types::DataRoot(H256::repeat_byte(0x99));
        if let super::ReceiptTreeInput::Headers(headers) = &mut mismatched_source.tree_input {
            headers[0].data_root = irys_types::DataRoot(H256::repeat_byte(0x99));
        }
        let root_err = super::build_tx_receipt(
            irys_types::data_tree::Geometry::TESTING,
            ConsensusConfig::testing().chain_id,
            DataLedger::Submit,
            ok_tx,
            &mismatched_source,
            None,
            TxReceiptStatus::Pending,
        )
        .expect_err("rebuilt tx_root mismatch must be rejected");
        assert!(
            matches!(
                &root_err,
                ApiError::Internal { err }
                    if err.contains("rebuilt transaction root does not match the block header")
            ),
            "got: {root_err:?}"
        );

        // Header total smaller than rebuilt chunk total (0 vs 1-chunk path) is rejected.
        let bad_tx = H256::repeat_byte(0x78);
        let (db_bad, _tmp_bad) = setup_migrated_submit_receipt(bad_tx, 0);
        let route_bad = receipt_route(one_receipt_permit(), tree_at_height(2), db_bad, None, None);
        let err = super::build_admitted_receipt(&route_bad, DataLedger::Submit, bad_tx, None)
            .expect_err("header total 0 < 1-chunk path");
        assert!(
            err.to_string().contains("exceeds ledger total"),
            "got: {err}"
        );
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

        // 1. Unmigrated block below depth cache resolves without needing parent in tree.
        let found = load_canonical_receipt_source(&guard, &db, DataLedger::Submit, below_cache)
            .expect("receipt source")
            .expect("below cache is canonical");
        assert_eq!(found.header.block_hash(), below.block_hash());
        assert_eq!(found.tx.id, below_cache);

        // 2. Cache-root block resolves directly from resident tree.
        let found = load_canonical_receipt_source(&guard, &db, DataLedger::Submit, cache_root_tx)
            .expect("parent in tree")
            .expect("cache root is canonical");
        assert_eq!(found.header.block_hash(), at_cache_root.block_hash());
        assert_eq!(found.tx.id, cache_root_tx);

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
        admission: Arc<Semaphore>,
        block_tree: BlockTreeReadGuard,
        db: DatabaseProvider,
        hold: Option<Arc<ReceiptBuildHold>>,
        finished: Option<Arc<AtomicBool>>,
    ) -> ReceiptRouteState {
        ReceiptRouteState {
            admission,
            path_admission: Arc::new(Semaphore::new(super::MAX_IN_FLIGHT_CHUNK_PATH_READS)),
            block_tree,
            db,
            geometry: Geometry::TESTING,
            chain_id: irys_types::ConsensusConfig::testing().chain_id,
            chunk_provider: None,
            hold,
            path_hold: None,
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

    macro_rules! get_receipt_text {
        ($app:expr, $uri:expr) => {
            async {
                let response = actix_web::test::call_service(
                    $app,
                    actix_web::test::TestRequest::get().uri($uri).to_request(),
                )
                .await;
                response_text(response).await
            }
        };
    }

    fn one_receipt_permit() -> Arc<Semaphore> {
        Arc::new(Semaphore::new(1))
    }

    fn finished_flag() -> Arc<AtomicBool> {
        Arc::new(AtomicBool::new(false))
    }

    async fn wait_until_worker_exits(finished: &AtomicBool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !finished.load(Ordering::Acquire) {
            assert!(
                std::time::Instant::now() < deadline,
                "receipt build did not release the permit"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    async fn poll_calls_until<F>(
        calls: &mut [std::pin::Pin<Box<F>>],
        ready: impl Fn() -> bool,
        timeout_msg: &str,
    ) where
        F: std::future::Future<Output = Result<actix_web::dev::ServiceResponse, actix_web::Error>>,
    {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if ready() {
                return;
            }
            if std::time::Instant::now() >= deadline {
                panic!("{timeout_msg}");
            }
            // The runtime waker has to drive the route. A noop waker leaves the
            // request pending, so the build never starts.
            for call in calls.iter_mut() {
                tokio::select! {
                    result = call.as_mut() => {
                        let response = result.expect("held receipt request");
                        panic!(
                            "receipt request finished before holding: {}",
                            response.status()
                        );
                    }
                    _ = tokio::time::sleep(std::time::Duration::from_millis(10)) => {}
                }
            }
        }
    }

    fn store_included_submit_block(
        db: &DatabaseProvider,
        tx_header: &DataTransactionHeader,
    ) -> H256 {
        let tx_id = tx_header.id;
        let (tx_root, _, _) = build_tx_root_proof(
            u32::from(DataLedger::Submit),
            std::slice::from_ref(tx_header),
            0,
            &Geometry::TESTING,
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
        store_block(db, &parent, true);
        store_block(db, &inclusion, true);
        store_tx_at(db, tx_header, 1, false);
        inclusion.block_hash()
    }

    #[actix_web::test]
    async fn receipt_route_responses_and_permit_reuse() {
        let tx_id = H256::repeat_byte(0x77);
        let (db, _tmp) = setup_migrated_submit_receipt(tx_id, 1);
        let app = mount_receipt!(receipt_route(
            one_receipt_permit(),
            tree_at_height(2),
            db,
            None,
            None,
        ));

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
                &receipt["proof"]["dataSize"],
                &receipt["status"],
                &receipt["proof"]["leafCount"],
                &receipt["proof"]["txId"]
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
        let (status, body) = get_receipt_text!(&app, &uri).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(body.contains("not included in the Submit ledger"), "{body}");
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
        let finished = finished_flag();
        let app = mount_receipt!(receipt_route(
            one_receipt_permit(),
            tree_at_height(0),
            db,
            Some(Arc::clone(&hold)),
            Some(Arc::clone(&finished)),
        ));
        let uri = receipt_uri(H256::repeat_byte(0x99), "submit");
        let mut call =
            Box::pin(app.call(actix_web::test::TestRequest::get().uri(&uri).to_request()));
        poll_calls_until(
            std::slice::from_mut(&mut call),
            || hold.entered.load(Ordering::Acquire),
            "receipt build did not take the permit",
        )
        .await;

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

        wait_until_worker_exits(&finished).await;
        assert_eq!(receipt_status!(&app, &uri), StatusCode::NOT_FOUND);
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
        let inclusion_hash = store_included_submit_block(&db, &tx.header);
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
            inclusion_hash,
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

    #[actix_web::test]
    async fn included_past_end_range_is_past_the_end() {
        let stored = stored_range_tx(false);
        let app = mount_receipt!(stored.route);
        let (status, body) = get_receipt_text!(&app, &range_uri(stored.tx_id, 1, 2)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert!(body.contains("past the end"), "{body}");
        assert!(
            !body.contains("not included"),
            "an included transaction is past the end, not missing: {body}"
        );
    }

    /// Four path slots are held, and the other receipt permits are held too.
    /// Five more range requests return the path 503 without loading the source
    /// or taking a receipt permit. After those extra permits are released, a
    /// plain receipt is served, and releasing the barrier frees all permits.
    #[actix_web::test]
    async fn full_path_gate_sheds_before_receipt_permit_and_preserves_plain_receipts() {
        use actix_web::dev::Service as _;

        let stored = stored_range_tx(false);
        let admission = Arc::clone(&stored.route.admission);
        let path_admission = Arc::clone(&stored.route.path_admission);
        let barrier = Arc::new(super::PathReadBarrier::new());
        let _release = super::ReleasePathReads(Arc::clone(&barrier));
        let mut route = stored.route;
        route.path_hold = Some(Arc::clone(&barrier));
        let app = mount_receipt!(route);
        let uri = range_uri(stored.tx_id, 0, 1);
        let mut calls = Vec::new();
        for _ in 0..super::MAX_IN_FLIGHT_CHUNK_PATH_READS {
            let request = actix_web::test::TestRequest::get().uri(&uri).to_request();
            calls.push(Box::pin(app.call(request)));
        }
        poll_calls_until(
            &mut calls,
            || barrier.entered.load(Ordering::Acquire) >= super::MAX_IN_FLIGHT_CHUNK_PATH_READS,
            "path reads did not all hold",
        )
        .await;
        assert_eq!(path_admission.available_permits(), 0);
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

        let extras: Vec<_> = (0..5)
            .map(|_| {
                let request = actix_web::test::TestRequest::get().uri(&uri).to_request();
                app.call(request)
            })
            .collect();
        let done = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            let mut responses = Vec::with_capacity(extras.len());
            for call in extras {
                responses.push(call.await);
            }
            responses
        })
        .await
        .expect("a full path gate blocked a range request");
        assert_eq!(
            admission.available_permits(),
            0,
            "a shed range request must not take a receipt permit"
        );
        for response in done {
            let (status, body) = response_text(response.expect("range request")).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
            assert!(body.contains("chunk path reads"), "{body}");
            assert!(!body.contains("receipt lookups"), "{body}");
        }

        drop(held_receipts);
        assert_eq!(admission.available_permits(), receipt_permits_while_held);

        let (status, body) = get_receipt_text!(&app, &receipt_uri(stored.tx_id, "submit")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(
            !body.contains("chunkRange"),
            "a plain receipt has no chunk range: {body}"
        );
        assert_eq!(admission.available_permits(), receipt_permits_while_held);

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

    #[actix_web::test]
    async fn cancelled_range_read_keeps_the_receipt_permit_until_the_path_read_exits() {
        use actix_web::dev::Service as _;

        let stored = stored_range_tx(false);
        let barrier = Arc::new(super::PathReadBarrier::new());
        let _release = super::ReleasePathReads(Arc::clone(&barrier));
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
        poll_calls_until(
            std::slice::from_mut(&mut call),
            || barrier.entered.load(Ordering::Acquire) >= 1,
            "path read did not hold",
        )
        .await;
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

        let shed = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            receipt_status!(&app, &receipt_uri(stored.tx_id, "submit"))
        })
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
            receipt_status!(&app, &receipt_uri(stored.tx_id, "submit")),
            StatusCode::OK
        );
    }

    #[actix_web::test]
    async fn migrated_range_hit_and_miss_return_expected_responses() {
        for cache_path in [true, false] {
            let stored = stored_range_tx(cache_path);
            let app = mount_receipt!(stored.route);
            let (status, body) = get_receipt_text!(&app, &range_uri(stored.tx_id, 0, 1)).await;
            if cache_path {
                assert_eq!(status, StatusCode::OK, "{body}");
                let receipt: serde_json::Value = serde_json::from_str(&body).expect("receipt json");
                assert!(receipt.get("chunkRange").is_some(), "{body}");
                assert_eq!(receipt["status"], "pending");
            } else {
                assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
                assert!(body.contains("does not store a chunk path"), "{body}");
            }
        }
    }

    #[actix_web::test]
    async fn range_receipt_stays_pending_when_finality_advances_during_the_path_read() {
        use actix_web::dev::Service as _;

        let stored = stored_range_tx(true);
        let db = stored.route.db.clone();
        let barrier = Arc::new(super::PathReadBarrier::new());
        let _release = super::ReleasePathReads(Arc::clone(&barrier));
        let mut route = stored.route;
        route.path_hold = Some(Arc::clone(&barrier));
        let app = mount_receipt!(route);
        let request = actix_web::test::TestRequest::get()
            .uri(&range_uri(stored.tx_id, 0, 1))
            .to_request();
        let mut call = Box::pin(app.call(request));
        poll_calls_until(
            std::slice::from_mut(&mut call),
            || barrier.entered.load(Ordering::Acquire) >= 1,
            "path read did not hold",
        )
        .await;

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

    fn signed_v2_block(
        height: u64,
        previous_block_hash: H256,
        ledger: DataLedger,
        total_chunks: u64,
        tx_ids: Vec<H256>,
        tx_root: H256,
        chain_id: u64,
    ) -> IrysBlockHeader {
        let mut base = signed_block(height, previous_block_hash, ledger, total_chunks, tx_ids);
        let target = base
            .data_ledgers
            .iter_mut()
            .find(|entry| entry.ledger_id == u32::from(ledger))
            .expect("target ledger");
        target.tx_root = tx_root;
        let mut inner = match base {
            IrysBlockHeader::V1(inner) | IrysBlockHeader::V2(inner) => inner,
        };
        // A version 2 capacity header does not carry a PoA chunk.
        inner.poa.chunk = None;
        let mut header = IrysBlockHeader::V2(inner);
        let mut config = irys_types::ConsensusConfig::testing();
        config.chain_id = chain_id;
        let signer = irys_types::irys::IrysSigner::random_signer(&config);
        signer
            .sign_block_header(&mut header)
            .expect("sign v2 block header");
        header
    }

    #[actix_web::test]
    async fn v1_block_receipt_route_returns_error() {
        let (db, _tmp) = open_db();
        let tx_id = H256::repeat_byte(0x91);
        let tx_header = make_tx(tx_id, H256::repeat_byte(0x22), 32);
        let (tx_root, _, _) = build_tx_root_proof(
            u32::from(DataLedger::Submit),
            std::slice::from_ref(&tx_header),
            0,
            &Geometry::TESTING,
        )
        .expect("one-chunk root");
        let mut parent = IrysBlockHeader::new_mock_header();
        parent.height = 0;
        parent.test_sign();
        let mut inclusion = IrysBlockHeader::new_mock_header();
        inclusion.height = 1;
        inclusion.previous_block_hash = parent.block_hash();
        let entry = inclusion
            .data_ledgers
            .iter_mut()
            .find(|e| e.ledger_id == u32::from(DataLedger::Submit))
            .expect("submit ledger");
        entry.total_chunks = 1;
        entry.tx_ids = H256List(vec![tx_id]);
        entry.tx_root = tx_root;
        inclusion.test_sign();
        store_block(&db, &parent, true);
        store_block(&db, &inclusion, true);
        store_tx_at(&db, &tx_header, 1, false);

        let route = receipt_route(one_receipt_permit(), tree_at_height(2), db, None, None);
        let app = mount_receipt!(route);
        let response = actix_web::test::call_service(
            &app,
            actix_web::test::TestRequest::get()
                .uri(&receipt_uri(tx_id, "submit"))
                .to_request(),
        )
        .await;
        let (status, body) = response_text(response).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        assert!(body.contains("version 2 header"), "{body}");
    }

    #[actix_web::test]
    async fn v2_migrated_receipt_route_serves_verifiable_header_proof() {
        let (db, _tmp) = open_db();
        let chain_id = irys_types::ConsensusConfig::testing().chain_id;
        let tx_id = H256::repeat_byte(0x92);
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
            &Geometry::TESTING,
        )
        .expect("one-chunk root");
        let parent = signed_v2_block(
            0,
            H256::zero(),
            DataLedger::Submit,
            0,
            Vec::new(),
            H256::zero(),
            chain_id,
        );
        let inclusion = signed_v2_block(
            1,
            parent.block_hash(),
            DataLedger::Submit,
            1,
            vec![tx_id],
            tx_root,
            chain_id,
        );
        store_block(&db, &parent, true);
        store_block(&db, &inclusion, true);
        db.update_eyre(|tx| {
            insert_tx_header(tx, &tx_header)?;
            set_data_tx_included_height(tx, &tx_id, 1)?;
            Ok(())
        })
        .expect("submit tx write");

        let route = receipt_route(one_receipt_permit(), tree_at_height(2), db, None, None);
        let app = mount_receipt!(route);
        let response = actix_web::test::call_service(
            &app,
            actix_web::test::TestRequest::get()
                .uri(&receipt_uri(tx_id, "submit"))
                .to_request(),
        )
        .await;
        let (status, body) = response_text(response).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let json: serde_json::Value = serde_json::from_str(&body).expect("receipt json");
        assert!(
            json["proof"].get("headerProof").is_some(),
            "V2 migrated receipt must include headerProof: {body}"
        );
        let receipt: TxReceipt = serde_json::from_value(json).expect("decode receipt");
        let verified = irys_types::verify_tx_receipt(
            tx_id,
            DataLedger::Submit,
            &receipt.proof,
            inclusion.block_hash(),
            &Geometry::TESTING,
        )
        .expect("v2 migrated receipt verifies via header proof");
        assert_eq!(verified.block_hash(), inclusion.block_hash());
        assert_eq!(verified.tx_id(), tx_id);
        assert_eq!(verified.data_root(), tx_header.data_root);
        assert_eq!(verified.ledger_chunk_offset(), 0);
    }

    #[actix_web::test]
    async fn v2_live_block_tree_receipt_route_serves_verifiable_header_proof() {
        let (db, _tmp) = open_db();
        let chain_id = irys_types::ConsensusConfig::testing().chain_id;
        let tx_id = H256::repeat_byte(0x93);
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
            &Geometry::TESTING,
        )
        .expect("one-chunk root");
        let genesis = signed_v2_block(
            0,
            H256::zero(),
            DataLedger::Submit,
            0,
            Vec::new(),
            H256::zero(),
            chain_id,
        );
        let inclusion = signed_v2_block(
            1,
            genesis.block_hash(),
            DataLedger::Submit,
            1,
            vec![tx_id],
            tx_root,
            chain_id,
        );

        let guard =
            live_tree_with_inclusion(&genesis, &inclusion, DataLedger::Submit, vec![tx_header]);
        let route = receipt_route(one_receipt_permit(), guard, db, None, None);
        let app = mount_receipt!(route);
        let (status, body) = get_receipt_text!(&app, &receipt_uri(tx_id, "submit")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let json: serde_json::Value = serde_json::from_str(&body).expect("receipt json");
        assert!(
            json["proof"].get("headerProof").is_some(),
            "V2 live receipt must include headerProof: {body}"
        );
        let receipt: TxReceipt = serde_json::from_value(json).expect("decode receipt");
        let verified = irys_types::verify_tx_receipt(
            tx_id,
            DataLedger::Submit,
            &receipt.proof,
            inclusion.block_hash(),
            &Geometry::TESTING,
        )
        .expect("v2 live receipt verifies via header proof");
        assert_eq!(verified.block_hash(), inclusion.block_hash());
        assert_eq!(verified.tx_id(), tx_id);
        assert_eq!(verified.ledger_chunk_offset(), 0);
    }

    #[actix_web::test]
    async fn receipt_route_uses_saved_leaves_falls_back_and_sets_cache_control() {
        use irys_database::{
            reth_db::transaction::DbTxMut as _,
            tables::{IrysDataTxHeaders, IrysTxRootLeaves},
            tx_root_leaves::insert_tx_root_leaves,
        };

        let (db, _tmp) = open_db();
        let geometry = Geometry::TESTING;
        let cs = geometry.chunk_size();
        let txs = [
            make_tx(H256::repeat_byte(0x11), H256::repeat_byte(0xA1), cs),
            make_tx(H256::repeat_byte(0x22), H256::repeat_byte(0xA2), 2 * cs),
            make_tx(H256::repeat_byte(0x33), H256::repeat_byte(0xA3), 3 * cs),
        ];
        let tx_ids: Vec<H256> = txs.iter().map(|tx| tx.id).collect();
        let submit = DataLedger::Submit.get_id();
        let (tx_root, total_width) =
            DataTransactionLedger::compute_tx_root_and_width(submit, &txs, &geometry)
                .expect("tx_root");
        let leaves =
            DataTransactionLedger::tx_root_leaves(submit, &txs, &geometry).expect("leaves");

        let parent = signed_block(0, H256::zero(), DataLedger::Submit, 0, Vec::new());
        let mut inclusion = signed_block(
            1,
            parent.block_hash(),
            DataLedger::Submit,
            total_width,
            tx_ids.clone(),
        );
        inclusion
            .data_ledgers
            .iter_mut()
            .find(|entry| entry.ledger_id == submit)
            .expect("submit ledger")
            .tx_root = tx_root;
        inclusion.test_sign();
        let block_hash = inclusion.block_hash();

        store_block(&db, &parent, true);
        store_block(&db, &inclusion, true);
        for tx in &txs {
            store_tx_at(&db, tx, 1, false);
        }
        db.update_eyre(|db_tx| {
            insert_tx_root_leaves(db_tx, block_hash, &[(submit, leaves.clone())])
        })
        .expect("insert saved leaves");

        let app = mount_receipt!(receipt_route(
            one_receipt_permit(),
            tree_at_height(2),
            db.clone(),
            None,
            None,
        ));

        // Pending receipt gets `no-cache`.
        let target_tx = txs[1].id;
        let uri = receipt_uri(target_tx, "submit");
        let resp = actix_web::test::call_service(
            &app,
            actix_web::test::TestRequest::get().uri(&uri).to_request(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some(super::PENDING_RECEIPT_CACHE)
        );
        let (_, body) = response_text(resp).await;
        let expected: TxReceipt = serde_json::from_str(&body).expect("decode pending receipt");
        assert_eq!(expected.status, TxReceiptStatus::Pending);
        irys_types::verify_tx_receipt(
            target_tx,
            DataLedger::Submit,
            &expected.proof,
            block_hash,
            &geometry,
        )
        .expect("pending receipt verifies");

        // Mark block height 1 finalized -> immutable Cache-Control.
        finalize_block(&db, &inclusion);

        // Delete sibling tx headers so only the saved leaves can build the proof.
        db.update_eyre(|db_tx| {
            db_tx.delete::<IrysDataTxHeaders>(txs[0].id, None)?;
            db_tx.delete::<IrysDataTxHeaders>(txs[2].id, None)?;
            Ok(())
        })
        .expect("delete sibling headers");

        let resp = actix_web::test::call_service(
            &app,
            actix_web::test::TestRequest::get().uri(&uri).to_request(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some(super::FINAL_RECEIPT_CACHE)
        );
        let (_, body) = response_text(resp).await;
        let from_leaves: TxReceipt = serde_json::from_str(&body).expect("decode final receipt");
        assert_eq!(from_leaves.status, TxReceiptStatus::Final);
        assert_eq!(from_leaves.proof, expected.proof);

        // Restore sibling headers, then corrupt/mismatch/delete saved leaves -> fallback matches.
        store_tx_at(&db, &txs[0], 1, false);
        store_tx_at(&db, &txs[2], 1, false);

        // Damaged row.
        db.update_eyre(|db_tx| Ok(db_tx.put::<IrysTxRootLeaves>(block_hash, vec![0xff; 9])?))
            .expect("corrupt row");
        let (status, body) = get_receipt_text!(&app, &uri).await;
        assert_eq!(status, StatusCode::OK);
        let from_damaged: TxReceipt = serde_json::from_str(&body).expect("decode damaged fallback");
        assert_eq!(from_damaged.proof, expected.proof);

        // Wrong leaf hash.
        let mut wrong = leaves;
        wrong[0].leaf_hash[0] ^= 1;
        db.update_eyre(|db_tx| insert_tx_root_leaves(db_tx, block_hash, &[(submit, wrong)]))
            .expect("insert wrong leaf");
        let (status, body) = get_receipt_text!(&app, &uri).await;
        assert_eq!(status, StatusCode::OK);
        let from_wrong: TxReceipt = serde_json::from_str(&body).expect("decode wrong fallback");
        assert_eq!(from_wrong.proof, expected.proof);

        // Missing row.
        db.update_eyre(|db_tx| {
            db_tx.delete::<IrysTxRootLeaves>(block_hash, None)?;
            Ok(())
        })
        .expect("delete row");
        let (status, body) = get_receipt_text!(&app, &uri).await;
        assert_eq!(status, StatusCode::OK);
        let from_missing: TxReceipt = serde_json::from_str(&body).expect("decode missing fallback");
        assert_eq!(from_missing.proof, expected.proof);

        // Cross-ledger isolation: a Submit tx's included_height must not alias into term ledgers.
        for wrong in ["thirty_day", "one_year", "publish"] {
            assert_eq!(
                receipt_status!(&app, &receipt_uri(target_tx, wrong)),
                StatusCode::NOT_FOUND,
                "wrong={wrong}"
            );
        }

        // Singleton width mismatch: for a 1-leaf tree, the count root binds
        // `(leaf_hash, 1)` but not `width`, so a saved row with matching
        // `leaf_hash` and wrong `width` must still be rejected and fall back
        // to headers rather than trusting the wrong width.
        let singleton_tx = make_tx(H256::repeat_byte(0x44), H256::repeat_byte(0xA4), 2 * cs);
        let (singleton_tx_root, singleton_total_width) =
            DataTransactionLedger::compute_tx_root_and_width(
                submit,
                std::slice::from_ref(&singleton_tx),
                &geometry,
            )
            .expect("singleton tx_root");
        let singleton_leaves = DataTransactionLedger::tx_root_leaves(
            submit,
            std::slice::from_ref(&singleton_tx),
            &geometry,
        )
        .expect("singleton leaves");
        let mut singleton_block = signed_block(
            2,
            block_hash,
            DataLedger::Submit,
            total_width + singleton_total_width,
            vec![singleton_tx.id],
        );
        singleton_block
            .data_ledgers
            .iter_mut()
            .find(|entry| entry.ledger_id == submit)
            .expect("submit ledger")
            .tx_root = singleton_tx_root;
        singleton_block.test_sign();
        let singleton_hash = singleton_block.block_hash();
        let singleton_ledger_entry = singleton_block
            .data_ledgers
            .iter()
            .find(|entry| entry.ledger_id == submit)
            .expect("submit ledger");

        store_block(&db, &singleton_block, true);
        store_tx_at(&db, &singleton_tx, 2, false);

        // Smaller wrong width: root still matches, but `try_saved_tx_root_proof` rejects it.
        let mut wrong_smaller = singleton_leaves.clone();
        wrong_smaller[0].width = 1;
        let rebuilt_smaller =
            TxRootTree::<TxRootDomain>::from_leaves(&wrong_smaller).expect("singleton tree");
        assert_eq!(*rebuilt_smaller.root().as_bytes(), singleton_tx_root.0);
        assert!(
            super::try_saved_tx_root_proof(
                singleton_hash,
                singleton_ledger_entry,
                &singleton_tx,
                0,
                &geometry,
                &wrong_smaller,
            )
            .is_none(),
            "singleton leaf with matching leaf_hash and wrong width must fall back"
        );

        // Larger wrong width saved in DB: trusting it would exceed `total_chunks`
        // and fail with 500; falling back to headers returns 200 with a valid receipt.
        let mut wrong_larger = singleton_leaves;
        wrong_larger[0].width = singleton_ledger_entry.total_chunks + 1;
        let rebuilt_larger =
            TxRootTree::<TxRootDomain>::from_leaves(&wrong_larger).expect("singleton tree");
        assert_eq!(*rebuilt_larger.root().as_bytes(), singleton_tx_root.0);
        db.update_eyre(|db_tx| {
            insert_tx_root_leaves(db_tx, singleton_hash, &[(submit, wrong_larger)])
        })
        .expect("insert wrong-width singleton leaf");

        let singleton_app = mount_receipt!(receipt_route(
            one_receipt_permit(),
            tree_at_height(3),
            db.clone(),
            None,
            None,
        ));
        let singleton_uri = receipt_uri(singleton_tx.id, "submit");
        let (status, body) = get_receipt_text!(&singleton_app, &singleton_uri).await;
        assert_eq!(status, StatusCode::OK);
        let singleton_receipt: TxReceipt =
            serde_json::from_str(&body).expect("decode singleton fallback receipt");
        irys_types::verify_tx_receipt(
            singleton_tx.id,
            DataLedger::Submit,
            &singleton_receipt.proof,
            singleton_hash,
            &geometry,
        )
        .expect("singleton fallback receipt verifies");
    }

    fn live_tree_with_inclusion(
        genesis: &IrysBlockHeader,
        inclusion: &IrysBlockHeader,
        ledger: DataLedger,
        txs: Vec<DataTransactionHeader>,
    ) -> BlockTreeReadGuard {
        let mut tree = BlockTree::new(genesis, ConsensusConfig::testing());
        let mut data_txs = std::collections::HashMap::new();
        data_txs.insert(ledger, txs);
        let sealed = Arc::new(SealedBlock::new_unchecked(
            Arc::new(inclusion.clone()),
            BlockTransactions {
                data_txs,
                ..Default::default()
            },
        ));
        tree.add_block(
            &sealed,
            Arc::new(CommitmentSnapshot::default()),
            Arc::new(EpochSnapshot::default()),
            EmaSnapshot::genesis(inclusion),
        )
        .expect("add inclusion block");
        tree.mark_block_as_validation_scheduled(&inclusion.block_hash)
            .expect("schedule validation");
        tree.mark_block_as_valid(&inclusion.block_hash)
            .expect("mark valid");
        assert!(
            tree.mark_tip(&inclusion.block_hash()).expect("mark tip"),
            "the tip moves to the inclusion block"
        );
        BlockTreeReadGuard::new(Arc::new(RwLock::new(tree)))
    }

    fn finalize_block(db: &DatabaseProvider, block: &IrysBlockHeader) {
        db.update_eyre(|db_tx| {
            irys_database::advance_finalized_block(
                db_tx,
                &irys_database::FinalizedBlock {
                    height: block.height,
                    block_hash: block.block_hash(),
                },
            )?;
            Ok(())
        })
        .expect("set finalized height");
    }

    /// Build a signed post-Cascade 4-ledger V2 block header with `ledger` populated.
    fn signed_four_ledger_v2_block(
        height: u64,
        previous_block_hash: H256,
        ledger: DataLedger,
        total_chunks: u64,
        tx_ids: Vec<H256>,
        tx_root: H256,
    ) -> IrysBlockHeader {
        let IrysBlockHeader::V1(mut inner) = IrysBlockHeader::new_mock_header() else {
            unreachable!()
        };
        inner.height = height;
        inner.previous_block_hash = previous_block_hash;
        inner.cumulative_diff = U256::from(height.saturating_add(1));
        inner.poa.chunk = None;
        inner.data_ledgers = DataLedger::ALL
            .into_iter()
            .map(|dl| DataTransactionLedger {
                ledger_id: u32::from(dl),
                ..Default::default()
            })
            .collect();
        inner.data_ledgers[ledger] = DataTransactionLedger {
            ledger_id: u32::from(ledger),
            tx_root,
            tx_ids: H256List(tx_ids),
            total_chunks,
            ..Default::default()
        };
        let mut header = IrysBlockHeader::V2(inner);
        header.test_sign();
        header
    }

    /// Build a height-0 parent and height-1 inclusion pair for `ledger` with `txs`.
    fn signed_four_ledger_v2_pair(
        ledger: DataLedger,
        previous_total_chunks: u64,
        txs: &[DataTransactionHeader],
    ) -> (IrysBlockHeader, IrysBlockHeader, u64) {
        let tx_ids: Vec<H256> = txs.iter().map(|tx| tx.id).collect();
        let (tx_root, total_width) = DataTransactionLedger::compute_tx_root_and_width(
            u32::from(ledger),
            txs,
            &Geometry::TESTING,
        )
        .expect("tx_root");
        let parent = signed_four_ledger_v2_block(
            0,
            H256::zero(),
            ledger,
            previous_total_chunks,
            Vec::new(),
            H256::zero(),
        );
        let inclusion = signed_four_ledger_v2_block(
            1,
            parent.block_hash(),
            ledger,
            previous_total_chunks + total_width,
            tx_ids,
            tx_root,
        );
        (parent, inclusion, total_width)
    }

    #[rstest]
    #[case("publish", DataLedger::Publish)]
    #[case("0", DataLedger::Publish)]
    #[case("submit", DataLedger::Submit)]
    #[case("1", DataLedger::Submit)]
    #[case("one_year", DataLedger::OneYear)]
    #[case("one-year", DataLedger::OneYear)]
    #[case("10", DataLedger::OneYear)]
    #[case("thirty_day", DataLedger::ThirtyDay)]
    #[case("thirty-day", DataLedger::ThirtyDay)]
    #[case("one_month", DataLedger::ThirtyDay)]
    #[case("one-month", DataLedger::ThirtyDay)]
    #[case("20", DataLedger::ThirtyDay)]
    fn receipt_ledger_query_accepts_all_names_and_ids(
        #[case] raw: &str,
        #[case] expected: DataLedger,
    ) {
        let query: TxReceiptQuery =
            serde_json::from_value(serde_json::json!({ "ledger": raw })).expect("valid ledger");
        assert_eq!(DataLedger::from(query.ledger), expected);
        assert_eq!(ReceiptLedger::from(expected), query.ledger);
    }

    #[actix_web::test]
    async fn receipt_route_rejects_unknown_ledger_with_bad_request() {
        let (db, _tmp) = open_db();
        let app = mount_receipt!(receipt_route(
            one_receipt_permit(),
            tree_at_height(0),
            db,
            None,
            None,
        ));
        for bad in ["unknown", "2", "99", ""] {
            assert_eq!(
                receipt_status!(&app, &receipt_uri(H256::repeat_byte(0x01), bad)),
                StatusCode::BAD_REQUEST,
                "ledger={bad:?}"
            );
        }
    }

    #[rstest]
    #[case::one_year(DataLedger::OneYear, &["one_year", "one-year", "10"], DataLedger::ThirtyDay, "thirty_day")]
    #[case::thirty_day(DataLedger::ThirtyDay, &["thirty_day", "thirty-day", "one_month", "20"], DataLedger::OneYear, "one_year")]
    #[actix_web::test]
    async fn term_ledger_live_v2_four_ledger_receipt_verifies(
        #[case] ledger: DataLedger,
        #[case] query_params: &[&str],
        #[case] other_term: DataLedger,
        #[case] other_term_name: &str,
    ) {
        let (db, _tmp) = open_db();
        let geometry = Geometry::TESTING;
        let cs = geometry.chunk_size();
        let txs = [
            make_ledger_tx(ledger, H256::repeat_byte(0x41), H256::repeat_byte(0xB1), cs),
            make_ledger_tx(
                ledger,
                H256::repeat_byte(0x42),
                H256::repeat_byte(0xB2),
                2 * cs,
            ),
        ];
        let (genesis, inclusion, _) = signed_four_ledger_v2_pair(ledger, 0, &txs);
        let guard = live_tree_with_inclusion(&genesis, &inclusion, ledger, txs.to_vec());
        let app = mount_receipt!(receipt_route(one_receipt_permit(), guard, db, None, None));

        let target_tx = txs[1].id;
        for param in query_params {
            let (status, body) = get_receipt_text!(&app, &receipt_uri(target_tx, param)).await;
            assert_eq!(status, StatusCode::OK, "param={param}: {body}");
            let receipt: TxReceipt = serde_json::from_str(&body).expect("decode receipt");
            assert_eq!(receipt.proof.header_proof.other_data_ledger_hashes.len(), 3);
            let verified = irys_types::verify_tx_receipt(
                target_tx,
                ledger,
                &receipt.proof,
                inclusion.block_hash(),
                &geometry,
            )
            .expect("4-ledger v2 term receipt verifies");
            assert_eq!(verified.ledger_id(), u32::from(ledger));
            assert_eq!(verified.ledger_chunk_offset(), 1);
            assert_eq!(verified.block_chunk_range(), 1..3);
        }

        // Querying the same tx under another ledger must return 404.
        for wrong in [
            "submit",
            "publish",
            other_term_name,
            &u32::from(other_term).to_string(),
        ] {
            assert_eq!(
                receipt_status!(&app, &receipt_uri(target_tx, wrong)),
                StatusCode::NOT_FOUND,
                "wrong={wrong}"
            );
        }
    }

    #[rstest]
    #[case::one_year(DataLedger::OneYear, "one_year", "10", "thirty_day")]
    #[case::thirty_day(DataLedger::ThirtyDay, "thirty_day", "20", "one_year")]
    #[actix_web::test]
    async fn term_ledger_migrated_receipt_supports_saved_leaves_and_header_fallback(
        #[case] ledger: DataLedger,
        #[case] name_param: &str,
        #[case] id_param: &str,
        #[case] other_term_name: &str,
    ) {
        use irys_database::{
            reth_db::transaction::DbTxMut as _,
            tables::{IrysDataTxHeaders, IrysTxRootLeaves},
            tx_root_leaves::insert_tx_root_leaves,
        };

        let (db, _tmp) = open_db();
        let geometry = Geometry::TESTING;
        let cs = geometry.chunk_size();
        let ledger_id = u32::from(ledger);
        let txs = [
            make_ledger_tx(ledger, H256::repeat_byte(0x51), H256::repeat_byte(0xC1), cs),
            make_ledger_tx(
                ledger,
                H256::repeat_byte(0x52),
                H256::repeat_byte(0xC2),
                2 * cs,
            ),
            make_ledger_tx(ledger, H256::repeat_byte(0x53), H256::repeat_byte(0xC3), cs),
        ];
        let leaves =
            DataTransactionLedger::tx_root_leaves(ledger_id, &txs, &geometry).expect("leaves");
        let (parent, inclusion, _) = signed_four_ledger_v2_pair(ledger, 0, &txs);
        let block_hash = inclusion.block_hash();

        store_block(&db, &parent, true);
        store_block(&db, &inclusion, true);
        // Term-ledger txs record included_height (not promoted_height).
        for tx in &txs {
            store_tx_at(&db, tx, 1, false);
        }
        db.update_eyre(|db_tx| {
            insert_tx_root_leaves(db_tx, block_hash, &[(ledger_id, leaves.clone())])
        })
        .expect("insert saved leaves");

        let app = mount_receipt!(receipt_route(
            one_receipt_permit(),
            tree_at_height(2),
            db.clone(),
            None,
            None,
        ));
        let target_tx = txs[1].id;

        // 1. Saved leaves path: remove sibling tx headers so only IrysTxRootLeaves can build it.
        db.update_eyre(|db_tx| {
            db_tx.delete::<IrysDataTxHeaders>(txs[0].id, None)?;
            db_tx.delete::<IrysDataTxHeaders>(txs[2].id, None)?;
            Ok(())
        })
        .expect("delete sibling headers");

        let (status, body) = get_receipt_text!(&app, &receipt_uri(target_tx, name_param)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let from_leaves: TxReceipt = serde_json::from_str(&body).expect("decode receipt");
        assert_eq!(
            from_leaves
                .proof
                .header_proof
                .other_data_ledger_hashes
                .len(),
            3
        );
        let verified = irys_types::verify_tx_receipt(
            target_tx,
            ledger,
            &from_leaves.proof,
            block_hash,
            &geometry,
        )
        .expect("migrated term receipt from saved leaves verifies");
        assert_eq!(verified.ledger_id(), ledger_id);
        assert_eq!(verified.ledger_chunk_offset(), 1);
        assert_eq!(verified.block_chunk_range(), 1..3);

        // 2. Fallback to tx headers when IrysTxRootLeaves row is missing.
        store_tx_at(&db, &txs[0], 1, false);
        store_tx_at(&db, &txs[2], 1, false);
        db.update_eyre(|db_tx| {
            db_tx.delete::<IrysTxRootLeaves>(block_hash, None)?;
            Ok(())
        })
        .expect("delete saved leaves");

        let (status, body) = get_receipt_text!(&app, &receipt_uri(target_tx, id_param)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let from_headers: TxReceipt = serde_json::from_str(&body).expect("decode fallback receipt");
        assert_eq!(from_headers.proof, from_leaves.proof);

        // 3. Cross-ledger isolation: included_height is shared across term ledgers
        //    and Submit, so querying any other ledger must return 404.
        for wrong in [other_term_name, "submit", "publish"] {
            assert_eq!(
                receipt_status!(&app, &receipt_uri(target_tx, wrong)),
                StatusCode::NOT_FOUND,
                "wrong={wrong}"
            );
        }
    }

    #[actix_web::test]
    async fn term_ledger_missing_paths_and_expires_header_binding() {
        let (db, _tmp) = open_db();
        let geometry = Geometry::TESTING;
        let cs = geometry.chunk_size();
        let chain_id = ConsensusConfig::testing().chain_id;
        let ledger = DataLedger::ThirtyDay;

        let tx = make_ledger_tx(ledger, H256::repeat_byte(0x61), H256::repeat_byte(0xD1), cs);
        let (parent, mut inclusion, _) =
            signed_four_ledger_v2_pair(ledger, 0, std::slice::from_ref(&tx));
        inclusion.data_ledgers[ledger].expires = Some(42);
        inclusion.test_sign();
        let block_hash = inclusion.block_hash();

        store_block(&db, &parent, true);
        store_block(&db, &inclusion, true);
        store_tx_at(&db, &tx, 1, false);
        finalize_block(&db, &inclusion);

        // Empty chunk provider (no storage modules, no cached chunks) simulates missing paths.
        let mut route = receipt_route(
            one_receipt_permit(),
            tree_at_height(2),
            db.clone(),
            None,
            None,
        );
        route.chunk_provider = Some(empty_chunk_provider(&db));
        let app = mount_receipt!(route);

        // Plain receipt still succeeds with immutable caching and verifies historical inclusion.
        let plain_uri = receipt_uri(tx.id, "thirty_day");
        let resp = actix_web::test::call_service(
            &app,
            actix_web::test::TestRequest::get()
                .uri(&plain_uri)
                .to_request(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some(super::FINAL_RECEIPT_CACHE)
        );
        let (_, body) = response_text(resp).await;
        let receipt: TxReceipt = serde_json::from_str(&body).expect("decode receipt");
        assert_eq!(receipt.status, TxReceiptStatus::Final);
        assert!(receipt.chunk_range.is_none());
        irys_types::verify_tx_receipt(tx.id, ledger, &receipt.proof, block_hash, &geometry)
            .expect("receipt with expires=Some(42) verifies");

        // `DataTransactionLedger.expires` is attested in `BlockHeaderProof.ledger_detail_hash`;
        // tampering `expires` must fail verification.
        for tampered_expires in [Some(43), None] {
            let mut tampered = inclusion.clone();
            tampered.data_ledgers[ledger].expires = tampered_expires;
            tampered.test_sign();
            assert_ne!(tampered.block_hash(), block_hash);

            let tampered_header_proof =
                BlockHeaderProof::from_header(&tampered, ledger, chain_id).expect("header proof");
            assert_ne!(
                tampered_header_proof.ledger_detail_hash,
                receipt.proof.header_proof.ledger_detail_hash
            );

            let mut tampered_proof = receipt.proof.clone();
            tampered_proof.header_proof.ledger_detail_hash =
                tampered_header_proof.ledger_detail_hash;
            assert!(matches!(
                irys_types::verify_tx_receipt(
                    tx.id,
                    ledger,
                    &tampered_proof,
                    block_hash,
                    &geometry
                ),
                Err(irys_types::TxReceiptError::BlockHashMismatch)
            ));
            assert!(matches!(
                irys_types::verify_tx_receipt(
                    tx.id,
                    ledger,
                    &receipt.proof,
                    tampered.block_hash(),
                    &geometry,
                ),
                Err(irys_types::TxReceiptError::BlockHashMismatch)
            ));
        }

        // Ranged receipt when paths are missing returns 404 with no immutable cache header or partial proof.
        let ranged_uri = format!("{plain_uri}&chunk_start=0&chunk_end=1");
        let resp = actix_web::test::call_service(
            &app,
            actix_web::test::TestRequest::get()
                .uri(&ranged_uri)
                .to_request(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        assert!(
            resp.headers()
                .get(CACHE_CONTROL)
                .and_then(|v| v.to_str().ok())
                .is_none_or(|v| !v.contains("immutable")),
            "404 range response must not carry immutable Cache-Control"
        );
        let (_, body) = response_text(resp).await;
        assert!(
            !body.contains("chunkRange"),
            "unexpected partial proof: {body}"
        );
    }

    #[actix_web::test]
    async fn term_ledger_straddling_slot_expiry_returns_410_and_serves_live_slot() {
        use irys_database::DatabaseProviderCacheExt as _;

        let (db, _tmp) = open_db();
        let geometry = Geometry::TESTING;
        let cs = geometry.chunk_size();
        let ledger = DataLedger::ThirtyDay;
        let ledger_id = u32::from(ledger);

        // Build canonical EpochSnapshots: one live, one with ThirtyDay slot 0 expired and slot 1 live.
        let mut live_snapshot = irys_domain::EpochSnapshot::default();
        let config = live_snapshot.config.clone();
        live_snapshot.ledgers.activate_cascade(&config.consensus);
        let chunks_per_slot = live_snapshot.partition_chunks();
        assert!(chunks_per_slot >= 4, "need at least 4 chunks per slot");
        live_snapshot.ledgers[ledger].allocate_slots(2, 0);
        let cascade = config
            .consensus
            .hardforks
            .cascade_for_block(UnixTimestamp::from_secs(u64::MAX));
        live_snapshot.ledgers.touch_filled_slots(
            ledger,
            0,
            chunks_per_slot,
            chunks_per_slot,
            0,
            cascade,
        );
        let mut expired_snapshot = live_snapshot.clone();
        let expiry_height = config
            .consensus
            .hardforks
            .cascade
            .as_ref()
            .expect("cascade config")
            .thirty_day_epoch_length
            * config.consensus.epoch.num_blocks_in_epoch;
        expired_snapshot.ledgers.expire_partitions(
            expiry_height,
            cascade,
            |_| chunks_per_slot,
            chunks_per_slot,
        );
        let slots = expired_snapshot.ledgers.get_slots(ledger);
        assert_eq!(slots.len(), 2);
        assert!(slots[0].is_expired, "slot 0 must be expired");
        assert!(!slots[1].is_expired, "slot 1 must be live");
        let expired_snapshot = Arc::new(expired_snapshot);
        let live_snapshot = Arc::new(live_snapshot);

        // Build a 4-chunk ThirtyDay tx placed at ledger offset `chunks_per_slot - 2`
        // using a nonzero `previous_total_chunks` so forgetting `previous_total` would
        // misclassify live chunks 2..4 into expired slot 0.
        let signer = irys_types::irys::IrysSigner::random_signer(&config.consensus);
        let mut unsigned = signer
            .create_transaction(vec![0xAB_u8; (4 * cs) as usize], H256::zero())
            .expect("transaction");
        unsigned.header.ledger_id = ledger_id;
        let signed_tx = signer.sign_transaction(unsigned).expect("sign");
        let chunks = signed_tx.data_chunks().expect("four chunks");
        assert_eq!(chunks.len(), 4);

        let previous_total_chunks = 1;
        let filler_chunks = chunks_per_slot - 3;
        let filler_tx = make_ledger_tx(
            ledger,
            H256::repeat_byte(0x70),
            H256::repeat_byte(0xE0),
            filler_chunks * cs,
        );
        let txs = [filler_tx, signed_tx.header.clone()];
        let (parent, inclusion, total_width) =
            signed_four_ledger_v2_pair(ledger, previous_total_chunks, &txs);
        let total_chunks = previous_total_chunks + total_width;
        assert_eq!(total_chunks, chunks_per_slot + 2);
        let block_hash = inclusion.block_hash();

        store_block(&db, &parent, true);
        store_block(&db, &inclusion, true);
        for tx in &txs {
            store_tx_at(&db, tx, 1, false);
        }
        finalize_block(&db, &inclusion);

        // Cache ALL 4 chunks (including expired slot 0) so we prove the expiry check
        // returns 410 even when cached chunks exist, and so flipping to the live
        // snapshot serves slot 0 cleanly.
        db.update_cache_eyre(|write| {
            irys_database::cache_data_root(write, &signed_tx.header, None, &geometry)?;
            for chunk in &chunks {
                irys_database::cache_chunk(write, chunk, &geometry)?;
            }
            Ok(())
        })
        .expect("cache all 4 chunks");

        let tip_header = signed_block(2, H256::zero(), DataLedger::Submit, 0, Vec::new());
        let mut tree = BlockTree::new(&tip_header, config.consensus.clone());
        let tip_hash = tree.tip;
        tree.blocks
            .get_mut(&tip_hash)
            .expect("tip entry")
            .epoch_snapshot = Arc::clone(&expired_snapshot);
        let tree_lock = Arc::new(RwLock::new(tree));
        let guard = BlockTreeReadGuard::new(Arc::clone(&tree_lock));

        let mut route = receipt_route(one_receipt_permit(), guard.clone(), db.clone(), None, None);
        route.chunk_provider = Some(empty_chunk_provider(&db));
        let app = mount_receipt!(route);

        let plain_uri = receipt_uri(signed_tx.header.id, "thirty_day");

        // 1. Plain finalized receipt succeeds with immutable caching and verifies inclusion.
        let resp = actix_web::test::call_service(
            &app,
            actix_web::test::TestRequest::get()
                .uri(&plain_uri)
                .to_request(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some(super::FINAL_RECEIPT_CACHE)
        );
        let (_, body) = response_text(resp).await;
        let plain: TxReceipt = serde_json::from_str(&body).expect("decode plain receipt");
        assert!(plain.chunk_range.is_none());
        let verified = irys_types::verify_tx_receipt(
            signed_tx.header.id,
            ledger,
            &plain.proof,
            block_hash,
            &geometry,
        )
        .expect("plain receipt verifies");
        assert_eq!(
            verified.ledger_chunk_offset(),
            previous_total_chunks + filler_chunks
        );

        // 2. Ranged receipt wholly inside live slot 1 returns 200 OK with `no-cache`
        //    (never `immutable`, so later expiry is not hidden by HTTP caches).
        let live_uri = format!("{plain_uri}&chunk_start=2&chunk_end=4");
        let resp = actix_web::test::call_service(
            &app,
            actix_web::test::TestRequest::get()
                .uri(&live_uri)
                .to_request(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some(super::PENDING_RECEIPT_CACHE),
            "ranged 200 must carry no-cache"
        );
        let (_, body) = response_text(resp).await;
        let live_receipt: TxReceipt = serde_json::from_str(&body).expect("decode live receipt");
        let range_proof = live_receipt
            .chunk_range
            .as_ref()
            .expect("live slot range must include chunkRange");
        let opened = irys_types::verify_chunk_range_proof(&verified, range_proof, 2, 4, &geometry)
            .expect("live slot chunk range proof verifies");
        assert_eq!(opened.roots().len(), 2);

        // 3. Ranged receipts overlapping expired slot 0 return 410 Gone with explicit `no-cache`
        //    and code=slot_expired even though slot 0's chunks are present in cache.
        for (start, end, label) in [(0, 2, "expired slot 0"), (1, 3, "straddling slot 0 -> 1")] {
            let expired_uri = format!("{plain_uri}&chunk_start={start}&chunk_end={end}");
            let resp = actix_web::test::call_service(
                &app,
                actix_web::test::TestRequest::get()
                    .uri(&expired_uri)
                    .to_request(),
            )
            .await;
            assert_eq!(resp.status(), StatusCode::GONE, "{label}");
            assert_eq!(
                resp.headers()
                    .get(CACHE_CONTROL)
                    .and_then(|v| v.to_str().ok()),
                Some(super::PENDING_RECEIPT_CACHE),
                "{label}: 410 response must carry explicit no-cache"
            );
            let (_, body) = response_text(resp).await;
            let parsed: serde_json::Value = serde_json::from_str(&body).expect("error json");
            assert_eq!(
                parsed.get("code").and_then(|v| v.as_str()),
                Some(crate::error::SLOT_EXPIRED_ERROR_CODE),
                "{label}: {body}"
            );
            assert!(
                parsed
                    .get("error")
                    .and_then(|v| v.as_str())
                    .is_some_and(|m| m.contains("expired ledger slot")),
                "{label}: {body}"
            );
            assert!(
                !body.contains("chunkRange"),
                "{label}: unexpected partial proof: {body}"
            );
        }

        // 4. Snapshot consistency: source captures tip A's EpochSnapshot under one lock;
        //    switching the tree to tip B (unexpired) does not retroactively alter source's
        //    expiry check, while a new request against tip B serves slot 0 with `no-cache`.
        let captured =
            super::load_canonical_receipt_source(&guard, &db, ledger, signed_tx.header.id)
                .expect("load source")
                .expect("source exists");
        tree_lock
            .write()
            .expect("write tree")
            .blocks
            .get_mut(&tip_hash)
            .expect("tip entry")
            .epoch_snapshot = Arc::clone(&live_snapshot);
        let stale_check = super::reject_expired_chunk_range(
            &captured.epoch_snapshot,
            ledger,
            previous_total_chunks + filler_chunks,
            super::ChunkReceiptRange { start: 0, end: 2 },
        );
        assert!(
            matches!(
                stale_check,
                Err(ApiError::Coded {
                    status: StatusCode::GONE,
                    code: crate::error::SLOT_EXPIRED_ERROR_CODE,
                    ..
                })
            ),
            "captured snapshot from tip A must remain authoritative: {stale_check:?}"
        );
        let slot0_uri = format!("{plain_uri}&chunk_start=0&chunk_end=2");
        let resp = actix_web::test::call_service(
            &app,
            actix_web::test::TestRequest::get()
                .uri(&slot0_uri)
                .to_request(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some(super::PENDING_RECEIPT_CACHE),
            "reorg-restored ranged 200 must carry no-cache"
        );
        // Restore expired snapshot for the corrupt-leaves fallback check below.
        tree_lock
            .write()
            .expect("write tree")
            .blocks
            .get_mut(&tip_hash)
            .expect("tip entry")
            .epoch_snapshot = Arc::clone(&expired_snapshot);

        // 5. Corrupted saved leaves in `IrysTxRootLeaves` whose widths still fit
        // `total_chunks` (shifting an unvalidated offset into expired slot 0)
        // must be rejected before checking expiry, falling back to tx headers
        // and still serving the live slot 1 range with 200 OK.
        let mut corrupt_leaves = DataTransactionLedger::tx_root_leaves(ledger_id, &txs, &geometry)
            .expect("saved leaves");
        corrupt_leaves[0].width = 1;
        corrupt_leaves[1].width = 5;
        let corrupt_total = corrupt_leaves[0].width + corrupt_leaves[1].width;
        assert!(
            corrupt_total <= total_chunks,
            "corrupt widths must still fit total_chunks"
        );
        let naive_corrupt_offset = (total_chunks - corrupt_total) + corrupt_leaves[0].width;
        assert!(
            naive_corrupt_offset + 2 < chunks_per_slot,
            "corrupt widths must shift naive live-range start into expired slot 0"
        );
        db.update_eyre(|db_tx| {
            irys_database::tx_root_leaves::insert_tx_root_leaves(
                db_tx,
                block_hash,
                &[(ledger_id, corrupt_leaves)],
            )
        })
        .expect("insert corrupt saved leaves");

        let (status, body) = get_receipt_text!(&app, &live_uri).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let fallback_receipt: TxReceipt =
            serde_json::from_str(&body).expect("decode fallback live receipt");
        let fallback_range_proof = fallback_receipt
            .chunk_range
            .as_ref()
            .expect("corrupt saved leaves fallback must still include chunkRange");
        let fallback_opened =
            irys_types::verify_chunk_range_proof(&verified, fallback_range_proof, 2, 4, &geometry)
                .expect("fallback live slot chunk range proof verifies");
        assert_eq!(fallback_opened.roots().len(), 2);
    }

    #[test]
    fn publish_slot_expiry_respects_configured_epoch_length() {
        let mut perm_snapshot = EpochSnapshot::default();
        let chunks_per_slot = perm_snapshot.partition_chunks();
        let blocks_per_epoch = perm_snapshot.config.consensus.epoch.num_blocks_in_epoch;
        let cascade = perm_snapshot
            .config
            .consensus
            .hardforks
            .cascade_for_block(UnixTimestamp::from_secs(0));

        // Permanent Publish (publish_ledger_epoch_length = None) never expires.
        perm_snapshot.ledgers[DataLedger::Publish].allocate_slots(2, 0);
        perm_snapshot.ledgers.touch_filled_slots(
            DataLedger::Publish,
            0,
            chunks_per_slot,
            chunks_per_slot,
            0,
            cascade,
        );
        perm_snapshot.ledgers.expire_partitions(
            100 * blocks_per_epoch,
            cascade,
            |_| chunks_per_slot,
            chunks_per_slot,
        );
        assert!(!perm_snapshot.is_chunk_range_expired(DataLedger::Publish, 0, 1));

        // Configured Publish expiry (e.g. testnet) marks slot 0 expired and triggers 410.
        let mut exp_snapshot = EpochSnapshot::default();
        let mut consensus = exp_snapshot.config.consensus.clone();
        consensus.epoch.publish_ledger_epoch_length = Some(2);
        exp_snapshot.ledgers = irys_database::data_ledger::Ledgers::new(&consensus, cascade);
        exp_snapshot.ledgers[DataLedger::Publish].allocate_slots(2, 0);
        exp_snapshot.ledgers.touch_filled_slots(
            DataLedger::Publish,
            0,
            chunks_per_slot,
            chunks_per_slot,
            0,
            cascade,
        );
        exp_snapshot.ledgers.expire_partitions(
            2 * blocks_per_epoch,
            cascade,
            |_| chunks_per_slot,
            chunks_per_slot,
        );
        assert!(exp_snapshot.is_chunk_range_expired(DataLedger::Publish, 0, 1));
        let err = super::reject_expired_chunk_range(
            &exp_snapshot,
            DataLedger::Publish,
            0,
            super::ChunkReceiptRange { start: 0, end: 1 },
        )
        .expect_err("configured Publish expiry must return 410");
        assert!(matches!(
            err,
            ApiError::Coded {
                status: StatusCode::GONE,
                code: crate::error::SLOT_EXPIRED_ERROR_CODE,
                ref message,
            } if message.contains("expired ledger slot")
        ));
    }
}
