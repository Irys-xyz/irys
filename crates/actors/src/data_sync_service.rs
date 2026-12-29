pub mod assignee_intervals;
pub mod chunk_fetcher;
pub mod chunk_orchestrator;
pub mod peer_bandwidth_manager;
pub mod peer_stats;

use crate::{
    chunk_fetcher::ChunkFetcherFactory,
    chunk_ingress_service::{
        AdvisoryChunkIngressError, ChunkIngressError, ChunkIngressSource,
        CriticalChunkIngressError, facade::ChunkIngressFacadeImpl,
    },
    metrics,
    services::ServiceSenders,
};
use chunk_fetcher::ChunkFetchFailureKind;
use chunk_orchestrator::{ChunkBlockReason, ChunkOrchestrator, ChunkRequestState};
use futures::FutureExt as _;
use irys_database::DatabaseProvider;
use irys_database::db::DatabaseProviderCacheExt as _;
use irys_database::ingress_proofs_by_tx;
use irys_domain::{
    BatchEnqueueItem, BlockTreeReadGuard, ChainSyncState, ChunkType, PeerList, StorageModule,
    check_peer_chunk_packing,
};
use irys_packing::unpack;
use irys_types::DataRoot;
use irys_types::{
    ChunkFormat, Config, DataCommitment, DataLedger, IrysAddress, PartitionChunkOffset,
    SendTraced as _, TokioServiceHandle, Traced, TxChunkOffset, UnpackedChunk, data_tree::Geometry,
};
use peer_bandwidth_manager::PeerBandwidthManager;
use reth::tasks::shutdown::Shutdown;
use std::{
    collections::{HashMap, HashSet},
    panic::AssertUnwindSafe,
    sync::{
        Arc, RwLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{mpsc::UnboundedReceiver, oneshot};
use tracing::{Instrument as _, debug, error, warn};

/// Cap online ingress-proof signers appended to `current_peers` per SM refresh.
/// Prefer assignees; these are residual-hole recovery hints only.
const MAX_INGRESS_PROOF_SIGNER_PEERS: usize = 2;
/// Max residual entropy offsets sampled when collecting data_commitments for proof lookup.
const MAX_RESIDUAL_OFFSETS_FOR_PROOF_SCAN: usize = 16;

/// Local write outcome after a successful peer fetch or a local-cache hit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DataSyncWriteOutcome {
    /// Another writer already made the requested offset durably `Data`.
    AlreadyDurable,
    /// Offset is buffered as [`ChunkType::Data`] and awaits a completed fsync.
    AwaitingDurability,
    /// SM has no `DataRootInfos` entry for this data_commitment — needs index rebuild.
    MissingDataRootIndex,
    /// data_commitment is indexed but no Entropy target at the expected offsets.
    NoWriteableOffset,
    /// Other write error.
    Other(String),
}

pub(crate) fn ingress_error_is_invalid_peer_data(error: &ChunkIngressError) -> bool {
    matches!(
        error,
        ChunkIngressError::Critical(
            CriticalChunkIngressError::InvalidProof
                | CriticalChunkIngressError::InvalidChunkSize
                | CriticalChunkIngressError::InvalidDataSize
                | CriticalChunkIngressError::InvalidOffset(_)
        )
    )
}

/// Bodies data sync may have in the ingress service at once, across every
/// peer and storage module. The ingress chunk lane is
/// `max_concurrent_chunk_ingress_tasks` less the control-plane share (26 on
/// the presets), and gossip and HTTP uploads share it. Data sync stays under
/// that lane instead of drawing `Overloaded` replies.
const DATA_SYNC_INGRESS_PERMITS: usize = 20;

/// Delivered bodies held between arrival and their ingress result. At this
/// many, `tick` starts no fetch, so a slow unpack or ingress backs up to the
/// network instead of into memory.
const MAX_DELIVERED_BODIES: usize = 2 * DATA_SYNC_INGRESS_PERMITS;

/// A delivered body that has not finished unpack, validation, and ingress in
/// this long goes back to the queue. Nothing else would release it.
const DELIVERY_TIMEOUT: Duration = Duration::from_secs(60);

/// Wait before the first resend of a body that ingress answered `Overloaded`.
/// Each resend doubles it up to [`INGRESS_OVERLOADED_BACKOFF_MAX`].
const INGRESS_OVERLOADED_BACKOFF: Duration = Duration::from_millis(50);
const INGRESS_OVERLOADED_BACKOFF_MAX: Duration = Duration::from_secs(1);

/// Why a delivered body was not accepted.
#[derive(Debug, thiserror::Error)]
pub enum DeliveryError {
    /// The peer's bytes are wrong for this chunk. The peer is penalized.
    #[error("invalid peer chunk: {0}")]
    InvalidBody(String),
    /// Ingress rejected the body. [`ingress_error_is_invalid_peer_data`]
    /// decides whether the peer is at fault.
    #[error("chunk ingress rejected the body: {0}")]
    Ingress(ChunkIngressError),
    /// The node failed, not the peer: an unpack panic or a timeout. The
    /// offset is requeued without blaming the peer.
    #[error("{0}")]
    Local(String),
    /// The packing check failed while the node is syncing. The canonical
    /// snapshot can lag the chain, so the peer is not at fault. The body is
    /// dropped and the offset is retried.
    #[error("peer chunk packing is unconfirmed while syncing: {0}")]
    UnconfirmedPacking(String),
    /// Direct route: the body names a different data root, tx offset, or data
    /// size than the placement captured when the request was dispatched. The peer is at fault
    /// only if that placement is still current; a rollback in between means
    /// the peer may have served the new chunk correctly.
    #[error("invalid peer chunk: {detail}")]
    PlacementMismatch {
        expected: (DataRoot, TxChunkOffset, u64),
        detail: String,
    },
}

impl DeliveryError {
    fn is_peer_fault(&self) -> bool {
        match self {
            Self::InvalidBody(_) | Self::PlacementMismatch { .. } => true,
            Self::Ingress(error) => ingress_error_is_invalid_peer_data(error),
            Self::Local(_) | Self::UnconfirmedPacking(_) => false,
        }
    }
}

/// How a delivered body reaches the storage-module write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeliveryRoute {
    /// Through chunk ingress. When the commitment has a cache row, ingress
    /// commits the body and its compact leaf before the storage module may
    /// make the offset durable. Submit data needs that leaf: this node may
    /// sign an ingress proof to promote it. With no cache row (it was pruned)
    /// but a storage placement, ingress checks the body against the placement
    /// and writes it to the modules only.
    Ingress,
    /// Straight to the storage-module write, skipping the ingress lane, the
    /// chunk cache, gossip, and the ingress-proof attempt. No ingress proof
    /// can be needed: term-ledger data never takes one, and Publish data is
    /// already promoted. The body must match this offset's local placement.
    Direct,
}

/// Check a body against a captured placement: it must be the chunk indexed at
/// the requested offset, and its bytes must match its data path.
fn check_against_placement(
    unpacked: UnpackedChunk,
    data_root: DataRoot,
    tx_offset: TxChunkOffset,
    data_size: u64,
    geometry: &Geometry,
) -> Result<UnpackedChunk, DeliveryError> {
    if unpacked.data_root != data_root
        || unpacked.tx_offset != tx_offset
        || unpacked.data_size != data_size
    {
        return Err(DeliveryError::PlacementMismatch {
            expected: (data_root, tx_offset, data_size),
            detail: format!(
                "fetched data_root {} tx_offset {} data_size {} does not match the requested data_root {data_root} tx_offset {tx_offset} data_size {data_size}",
                unpacked.data_root, unpacked.tx_offset, unpacked.data_size,
            ),
        });
    }
    irys_types::validate_unpacked_chunk(&unpacked, geometry)
        .map_err(|error| DeliveryError::InvalidBody(error.to_string()))?;
    Ok(unpacked)
}

/// Everything the task that carries one delivered body needs.
#[derive(Clone)]
struct DeliveryPipeline {
    service_senders: ServiceSenders,
    /// Packed bodies unpacked at once on the blocking pool. One per core.
    unpack_permits: Arc<tokio::sync::Semaphore>,
    /// See [`DATA_SYNC_INGRESS_PERMITS`].
    ingress_permits: Arc<tokio::sync::Semaphore>,
    /// Delivered bodies whose task has not finished.
    held_bodies: Arc<AtomicUsize>,
    data_tree_geometry: Geometry,
    chain_id: u64,
    /// Read per packed chunk. The canonical snapshot is the chain's assignment,
    /// so a peer cannot choose the unpack cost.
    block_tree: BlockTreeReadGuard,
    /// While this reports syncing, a packing-check miss is not a peer fault.
    /// The canonical snapshot can lag the chain.
    chain_sync_state: ChainSyncState,
    /// [`DELIVERY_TIMEOUT`] outside tests.
    timeout: Duration,
}

/// RAII increment/decrement guard for an in-flight counter (held bodies,
/// offloaded Submit reads), releasing even if the task is dropped or panics.
pub(crate) struct ActiveCounterGuard(Arc<AtomicUsize>);

impl ActiveCounterGuard {
    pub(crate) fn new(count: &Arc<AtomicUsize>) -> Self {
        count.fetch_add(1, Ordering::SeqCst);
        Self(Arc::clone(count))
    }
}

impl Drop for ActiveCounterGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The packed path opens `tx_offset` of the commitment the chunk claims.
///
/// This does not hash the chunk bytes. Call it before unpack.
fn reject_unopened_packed_path(
    geometry: &Geometry,
    data_root: DataRoot,
    data_size: u64,
    tx_offset: TxChunkOffset,
    data_path: &[u8],
) -> Result<(), String> {
    let commitment = irys_types::data_tree::data_commitment(geometry, data_root, data_size);
    irys_types::data_tree::verify_data_chunk_path(
        geometry, commitment, data_size, tx_offset, data_path,
    )
    .map(|_| ())
    .map_err(|error| format!("peer chunk data path failed before unpack: {error}"))
}

/// Unpack a peer body on the blocking pool. At mainnet packing iterations
/// one 256 KiB chunk is tens of milliseconds of hashing, which must not hold
/// the data-sync loop.
async fn unpack_off_loop(
    chunk: ChunkFormat,
    expected_placement: Option<(DataRoot, TxChunkOffset, u64)>,
    pipeline: &DeliveryPipeline,
) -> Result<UnpackedChunk, DeliveryError> {
    let chunk_size = usize::try_from(pipeline.data_tree_geometry.chunk_size())
        .map_err(|_| DeliveryError::Local("chunk size exceeds usize".to_string()))?;
    // Entropy is `chunk_size` bytes. A longer body is the peer's data, rejected
    // before the XOR indexes that buffer.
    let body_len = match &chunk {
        ChunkFormat::Unpacked(unpacked) => unpacked.bytes.0.len(),
        ChunkFormat::Packed(packed) => packed.bytes.0.len(),
    };
    if body_len > chunk_size {
        return Err(DeliveryError::InvalidBody(format!(
            "peer chunk is {body_len} bytes, more than the {chunk_size}-byte chunk size"
        )));
    }
    let packed = match chunk {
        ChunkFormat::Unpacked(unpacked) => return Ok(unpacked),
        ChunkFormat::Packed(packed) => packed,
    };
    // The snapshot clone is one Arc. The tree lock is not held across unpack.
    let epoch_snapshot = pipeline.block_tree.read().canonical_epoch_snapshot();
    if let Err(error) = check_peer_chunk_packing(&packed, &epoch_snapshot) {
        // The canonical snapshot can lag the chain while this node is syncing.
        // Drop the body and retry the offset. Do not unpack, and do not treat
        // the peer as faulty.
        if pipeline.chain_sync_state.is_syncing() {
            return Err(DeliveryError::UnconfirmedPacking(error.to_string()));
        }
        return Err(DeliveryError::InvalidBody(error.to_string()));
    }
    // Packing is already checked. A route that carries a placement is the
    // trusted triple: the peer must name it, and the path must open under it.
    // With no placement the path is checked against the peer's own fields.
    // Both run before the unpack permit. An anchored check follows unpack.
    let (data_root, data_size, tx_offset) = match expected_placement {
        Some((data_root, tx_offset, data_size)) => {
            if packed.data_root != data_root
                || packed.tx_offset != tx_offset
                || packed.data_size != data_size
            {
                return Err(DeliveryError::PlacementMismatch {
                    expected: (data_root, tx_offset, data_size),
                    detail: format!(
                        "fetched data_root {} tx_offset {} data_size {} does not match the local data_root {data_root} tx_offset {tx_offset} data_size {data_size}",
                        packed.data_root, packed.tx_offset, packed.data_size,
                    ),
                });
            }
            (data_root, data_size, tx_offset)
        }
        None => (packed.data_root, packed.data_size, packed.tx_offset),
    };
    if let Err(error) = reject_unopened_packed_path(
        &pipeline.data_tree_geometry,
        data_root,
        data_size,
        tx_offset,
        &packed.data_path.0,
    ) {
        return Err(DeliveryError::InvalidBody(error));
    }
    let unpack_failed =
        |error: String| DeliveryError::Local(format!("could not unpack the peer chunk: {error}"));
    // The semaphore is never closed. The permit is held until the blocking
    // unpack returns.
    let _permit = Arc::clone(&pipeline.unpack_permits)
        .acquire_owned()
        .await
        .map_err(|error| unpack_failed(error.to_string()))?;
    let chain_id = pipeline.chain_id;
    let unpacked = tokio::task::spawn_blocking(move || unpack(&packed, chunk_size, chain_id))
        .await
        .map_err(|error| unpack_failed(error.to_string()))?;
    unpacked.map_err(|error| DeliveryError::InvalidBody(error.to_string()))
}

/// Unpack, then check the body. On the direct route it is checked against
/// the request's captured placement and returned for the storage-module write.
///
/// On the ingress route it is checked against its own data path, then
/// handed to ingress. Ingress can accept a body it did not hash, so the path
/// check runs first and an invalid body never reaches the ingress cache.
/// The ingress acknowledgement means ingress stored the body. With a cache
/// row it is the durable compact-leaf fence: ingress committed the cached
/// body and the signer-specific ingress hash before the storage module may
/// make this fetch permanently complete. With no cache row, ingress
/// acknowledges after the storage-module write from the placement, and
/// nothing is cached and no leaf is written.
/// `Overloaded` means the shared lane is full, not that the body is bad, so
/// the same body is sent again after a short wait.
async fn process_delivered_body(
    chunk: ChunkFormat,
    route: DeliveryRoute,
    expected_placement: Option<(DataRoot, TxChunkOffset, u64)>,
    pipeline: &DeliveryPipeline,
) -> Result<UnpackedChunk, DeliveryError> {
    let unpacked = unpack_off_loop(chunk, expected_placement, pipeline).await?;
    let unpacked = match expected_placement {
        Some((data_root, tx_offset, data_size)) => check_against_placement(
            unpacked,
            data_root,
            tx_offset,
            data_size,
            &pipeline.data_tree_geometry,
        )?,
        None => {
            irys_types::validate_unpacked_chunk(&unpacked, &pipeline.data_tree_geometry)
                .map_err(|error| DeliveryError::InvalidBody(error.to_string()))?;
            unpacked
        }
    };
    if route == DeliveryRoute::Direct {
        return Ok(unpacked);
    }
    let _permit = Arc::clone(&pipeline.ingress_permits)
        .acquire_owned()
        .await
        .map_err(|error| DeliveryError::Local(error.to_string()))?;
    let mut backoff = INGRESS_OVERLOADED_BACKOFF;
    loop {
        match forward_chunk_to_ingress(&pipeline.service_senders, unpacked.clone()).await {
            Ok(()) => return Ok(unpacked),
            Err(ChunkIngressError::Advisory(AdvisoryChunkIngressError::Overloaded)) => {
                tokio::time::sleep(backoff).await;
                backoff = backoff
                    .saturating_mul(2)
                    .min(INGRESS_OVERLOADED_BACKOFF_MAX);
            }
            Err(error) => return Err(DeliveryError::Ingress(error)),
        }
    }
}

/// Run a delivery to its result. A delivery that takes longer than `timeout`
/// or panics still yields a local error, so the offset waiting on it goes back
/// to pending. Without a result the offset would stay requested for good:
/// it holds no peer slot, so no slot sweep or peer removal touches it.
async fn settle_delivery(
    delivery: impl Future<Output = Result<UnpackedChunk, DeliveryError>>,
    timeout: Duration,
) -> Result<UnpackedChunk, DeliveryError> {
    match AssertUnwindSafe(tokio::time::timeout(timeout, delivery))
        .catch_unwind()
        .await
    {
        Ok(Ok(result)) => result,
        Ok(Err(_elapsed)) => Err(DeliveryError::Local(format!(
            "unpack, validation, and ingress took longer than {timeout:?}"
        ))),
        Err(panic) => {
            let message = panic
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
                .unwrap_or("non-string panic payload");
            Err(DeliveryError::Local(format!(
                "delivery task panicked: {message}"
            )))
        }
    }
}

async fn forward_chunk_to_ingress(
    service_senders: &ServiceSenders,
    unpacked: UnpackedChunk,
) -> Result<(), ChunkIngressError> {
    // Data sync fetched this chunk for an existing local placement.
    // Do not park it as a new upload.
    ChunkIngressFacadeImpl::from(service_senders)
        .handle_chunk_ingress(unpacked, ChunkIngressSource::Fetched)
        .await
}

pub struct DataSyncService {
    shutdown: Shutdown,
    msg_rx: UnboundedReceiver<Traced<DataSyncServiceMessage>>,
    pub inner: DataSyncServiceInner,
}

type StorageModuleId = usize;

/// Resolve a storage module by its stable `id` field.
///
/// The `storage_modules` vec is **not** ordered by id — modules are inserted in
/// ledger-assignment processing order (Publish → Submit → OneYear → ThirtyDay →
/// Capacity). Using `vec.get(id)` therefore returns the wrong module whenever
/// `id != vec_index` (common for term-ledger SMs whose directory indices are
/// higher than their insertion rank). Always look up by `StorageModule::id`.
fn storage_module_by_id(
    storage_modules: &[Arc<StorageModule>],
    id: StorageModuleId,
) -> Option<Arc<StorageModule>> {
    storage_modules.iter().find(|sm| sm.id == id).cloned()
}

pub struct DataSyncServiceInner {
    pub block_tree: BlockTreeReadGuard,
    pub storage_modules: Arc<RwLock<Vec<Arc<StorageModule>>>>,
    pub active_peer_bandwidth_managers: Arc<RwLock<HashMap<IrysAddress, PeerBandwidthManager>>>,
    pub chunk_orchestrators: HashMap<StorageModuleId, ChunkOrchestrator>,
    pub peer_list: PeerList,
    /// Main node DB — used to look up accepted ingress proofs for residual-hole
    /// peer expansion. Proof gossip is not chunk replication; signers are fetch hints.
    pub db: DatabaseProvider,
    pub chunk_fetcher_factory: ChunkFetcherFactory,
    pub service_senders: ServiceSenders,
    pub config: Config,
    pub runtime_handle: tokio::runtime::Handle,
    /// Dispatch-tick counter; re-arm Blocked offsets every [`REARM_EVERY_N_TICKS`].
    rearm_tick: u64,
    /// Re-arm *passes* still to skip after a zero-yield probe (counts down to 0).
    rearm_backoff_remaining: u64,
    /// Skip budget applied after the next zero-yield pass (grows, capped).
    rearm_backoff_next_skips: u64,
    /// Rotates which term-ledger storage module is visited first each tick.
    term_dispatch_cursor: usize,
    /// Rotates which Publish storage module is visited first each tick.
    publish_dispatch_cursor: usize,
    /// The previous successful refill started a term-ledger module. The next
    /// refill tries Publish first.
    last_refill_was_term: bool,
    /// Unpack, validation, and ingress for delivered bodies.
    delivery: DeliveryPipeline,
    /// See [`MAX_DELIVERED_BODIES`].
    max_delivered_bodies: usize,
    /// Dispatch into a slot as soon as its request finishes. Tests that count
    /// slots across a completion turn it off.
    #[cfg(test)]
    refill_on_release: bool,
}

/// Re-arm `Blocked(MissingDataRootIndex)` when the local index looks ready.
/// Dispatch runs on 250ms; re-arm is ~1s so probe cost stays off the hot path.
const REARM_EVERY_N_TICKS: u64 = 4;

/// Max readiness probes per orchestrator per re-arm = free_slots × this.
/// Stops a large still-unindexed Blocked map from becoming a full index walk
/// every second while still searching a few candidates past free-slot budget
/// for holes that are not at the lowest offsets.
pub(crate) const REARM_PROBE_MULTIPLIER: usize = 4;

/// After a zero-yield re-arm that actually probed Blocked offsets, skip this
/// many subsequent re-arm passes (then grow up to [`REARM_BACKOFF_MAX_SKIPS`]).
const REARM_BACKOFF_INITIAL_SKIPS: u64 = 1;

/// Cap zero-yield skip budget (~16s at 1s re-arm cadence).
const REARM_BACKOFF_MAX_SKIPS: u64 = 16;

fn rotate_with_cursor<T>(slice: &mut [T], cursor: usize) -> usize {
    if slice.is_empty() {
        return 0;
    }
    slice.rotate_left(cursor % slice.len());
    (cursor + 1) % slice.len()
}

/// Term-ledger SMs (Submit / OneYear / ThirtyDay) take one turn before Publish
/// in each pass, and the pass repeats while any module dispatched. One start
/// per module per pass: a run of starts on every term module can fill the
/// shared peer slots before Publish is visited. Publish copies Submit data for
/// promotion; if Submit replicas stay on the write frontier, Publish has many
/// sources. When shared peer permits are fewer than the number of SMs,
/// term-first keeps a busy permanent backlog from skipping the term write head.
/// Within each group the start index still rotates so two Submit SMs share fairly.
fn dispatch_term_then_publish<T: Copy>(
    term_ids: &mut [T],
    publish_ids: &mut [T],
    term_cursor: usize,
    publish_cursor: usize,
    mut dispatch: impl FnMut(T) -> bool,
) -> (usize, usize) {
    let next_term = rotate_with_cursor(term_ids, term_cursor);
    let next_publish = rotate_with_cursor(publish_ids, publish_cursor);

    loop {
        let mut dispatched = false;
        for id in term_ids.iter().chain(publish_ids.iter()).copied() {
            dispatched |= dispatch(id);
        }
        if !dispatched {
            break;
        }
    }
    (next_term, next_publish)
}

/// One freed peer slot. The tick stays term-first. A refill alternates, so a
/// peer shared by term and Publish modules does not give every freed slot
/// back to term. `last_refill_was_term` tries Publish first, then term.
/// Otherwise term is first. An idle group falls through. The first module
/// that starts wins. `Some(true)` means that start was a term module.
fn dispatch_refill<T: Copy>(
    term_ids: &[T],
    publish_ids: &[T],
    last_refill_was_term: bool,
    mut dispatch: impl FnMut(T) -> bool,
) -> Option<bool> {
    let groups: [(&[T], bool); 2] = if last_refill_was_term {
        [(publish_ids, false), (term_ids, true)]
    } else {
        [(term_ids, true), (publish_ids, false)]
    };
    groups
        .into_iter()
        .find_map(|(ids, is_term)| ids.iter().copied().any(&mut dispatch).then_some(is_term))
}

pub(crate) fn classify_synced_chunk(
    sm: &StorageModule,
    unpacked: &UnpackedChunk,
    expected_offset: PartitionChunkOffset,
    item: &BatchEnqueueItem,
) -> DataSyncWriteOutcome {
    if matches!(item, BatchEnqueueItem::DataRootNotFound) {
        return DataSyncWriteOutcome::MissingDataRootIndex;
    }
    if sm.is_data_chunk_durable_at(expected_offset) {
        return DataSyncWriteOutcome::AlreadyDurable;
    }
    let queued_here = match item {
        BatchEnqueueItem::Queued(offsets) => offsets.contains(&expected_offset),
        BatchEnqueueItem::NotQueued | BatchEnqueueItem::DataRootNotFound => false,
    };
    if queued_here
        || sm.is_data_write_pending_at(expected_offset)
        || matches!(sm.get_chunk_type(&expected_offset), Some(ChunkType::Data))
    {
        return DataSyncWriteOutcome::AwaitingDurability;
    }
    if irys_domain::trace_index_read(irys_domain::DATA_SYNC, || {
        matches!(
            sm.collect_data_root_infos(unpacked.data_commitment(&sm.config.data_tree_geometry())),
            Ok(infos) if infos.0.is_empty()
        )
    }) {
        return DataSyncWriteOutcome::MissingDataRootIndex;
    }
    DataSyncWriteOutcome::NoWriteableOffset
}

pub enum DataSyncServiceMessage {
    /// Refresh peer/orchestrator membership for current ledger-assigned SMs.
    ///
    /// Does **not** drive Blocked-offset re-queue. Orchestrators re-arm
    /// `MissingDataRootIndex` offsets by probing local index readiness on the
    /// re-arm tick (see [`DataSyncServiceInner::rearm_index_ready_blocked`]).
    SyncPartitions,
    ChunkCompleted {
        storage_module_id: usize,
        chunk_offset: PartitionChunkOffset,
        peer_address: IrysAddress,
        /// Packed from assignee ledger-offset fetch, or Unpacked from cache-backed
        /// data_commitment fetch (ingress-proof signers).
        chunk: ChunkFormat,
    },
    /// The task carrying a `ChunkCompleted` body finished unpack, validation,
    /// and ingress. The peer slot was released when the body arrived. This
    /// checks placement and makes the storage-module write.
    ChunkIngressed {
        storage_module_id: usize,
        chunk_offset: PartitionChunkOffset,
        peer_address: IrysAddress,
        /// Start of the attempt this body answered. A result for another
        /// attempt is ignored.
        requested_at: Instant,
        result: Result<UnpackedChunk, DeliveryError>,
    },
    ChunkFailed {
        storage_module_id: usize,
        chunk_offset: PartitionChunkOffset,
        peer_addr: IrysAddress,
        failure_kind: ChunkFetchFailureKind,
    },
    GetActivePeersList(oneshot::Sender<Arc<RwLock<HashMap<IrysAddress, PeerBandwidthManager>>>>),
    /// Newly migrated block indexes are durable on these storage modules.
    /// Clears stale pre-migration local-cache miss memos and ticks immediately.
    IndexesMigrated {
        storage_module_ids: Vec<usize>,
    },
    /// Results of an offloaded blocking read from local durable Submit replicas
    /// for Publish cache misses.
    LocalSubmitReadCompleted {
        storage_module_id: usize,
        expected_partition_hash: irys_types::H256,
        expected_slot_index: Option<usize>,
        results: Vec<chunk_orchestrator::LocalSubmitReadResult>,
    },
    /// An assignee's Data intervals for one window, fetched so the scan can
    /// skip local Entropy no assignee holds. `head` is the write head when the
    /// fetch was planned.
    AssigneeIntervalsFetched {
        storage_module_id: usize,
        fetch: assignee_intervals::WindowFetch,
        head: u32,
        result: Result<chunk_fetcher::DataIntervalsPage, chunk_fetcher::ChunkFetchError>,
    },
}

impl DataSyncServiceInner {
    pub fn new(
        block_tree: BlockTreeReadGuard,
        storage_modules: Arc<RwLock<Vec<Arc<StorageModule>>>>,
        peer_list: PeerList,
        db: DatabaseProvider,
        chunk_fetcher_factory: ChunkFetcherFactory,
        service_senders: ServiceSenders,
        config: Config,
        runtime_handle: tokio::runtime::Handle,
        chain_sync_state: ChainSyncState,
    ) -> Self {
        let delivery = DeliveryPipeline {
            service_senders: service_senders.clone(),
            unpack_permits: Arc::new(tokio::sync::Semaphore::new(
                std::thread::available_parallelism().map_or(1, std::num::NonZero::get),
            )),
            ingress_permits: Arc::new(tokio::sync::Semaphore::new(DATA_SYNC_INGRESS_PERMITS)),
            held_bodies: Arc::new(AtomicUsize::new(0)),
            data_tree_geometry: config.data_tree_geometry(),
            chain_id: config.consensus.chain_id,
            block_tree: block_tree.clone(),
            chain_sync_state,
            timeout: DELIVERY_TIMEOUT,
        };
        let mut data_sync = Self {
            block_tree,
            storage_modules,
            peer_list,
            db,
            active_peer_bandwidth_managers: Default::default(),
            chunk_fetcher_factory,
            chunk_orchestrators: Default::default(),
            service_senders,
            config,
            runtime_handle,
            rearm_tick: 0,
            rearm_backoff_remaining: 0,
            rearm_backoff_next_skips: 0,
            term_dispatch_cursor: 0,
            publish_dispatch_cursor: 0,
            last_refill_was_term: false,
            delivery,
            max_delivered_bodies: MAX_DELIVERED_BODIES,
            #[cfg(test)]
            refill_on_release: true,
        };
        data_sync.synchronize_peers_and_orchestrators();
        data_sync
    }

    #[tracing::instrument(level = "trace", skip_all, err)]
    pub async fn handle_message(&mut self, msg: DataSyncServiceMessage) -> eyre::Result<()> {
        match msg {
            DataSyncServiceMessage::SyncPartitions => {
                // New membership / post-heal: probe again promptly.
                self.reset_rearm_backoff();
                self.synchronize_peers_and_orchestrators();
            }
            DataSyncServiceMessage::ChunkCompleted {
                storage_module_id,
                chunk_offset,
                peer_address: peer_addr,
                chunk,
            } => match self.on_chunk_completed(storage_module_id, chunk_offset, peer_addr, chunk) {
                Ok(true) => self.dispatch_after_release(),
                Ok(false) => {}
                Err(e) => error!(
                    storage_module.id = storage_module_id,
                    chunk.offset = %chunk_offset,
                    peer.address = %peer_addr,
                    "Failed to handle chunk completion: {e:?}"
                ),
            },
            DataSyncServiceMessage::ChunkIngressed {
                storage_module_id,
                chunk_offset,
                peer_address: peer_addr,
                requested_at,
                result,
            } => {
                if let Err(e) = self.on_chunk_ingressed(
                    storage_module_id,
                    chunk_offset,
                    peer_addr,
                    requested_at,
                    result,
                ) {
                    error!(
                        storage_module.id = storage_module_id,
                        chunk.offset = %chunk_offset,
                        peer.address = %peer_addr,
                        "Failed to handle chunk ingress result: {e:?}"
                    );
                }
                // A finished body freed a held-body place. A slot released
                // while that limit was reached is filled now, not at the tick.
                self.dispatch_after_release();
            }
            DataSyncServiceMessage::ChunkFailed {
                storage_module_id,
                chunk_offset,
                peer_addr,
                failure_kind,
            } => {
                metrics::record_data_sync_chunk_failure();
                // A failure that matched a live request released its slot.
                if let Some(orchestrator) = self.chunk_orchestrators.get_mut(&storage_module_id) {
                    match orchestrator.on_chunk_failed(chunk_offset, peer_addr, failure_kind) {
                        Ok(()) => {
                            if failure_kind != ChunkFetchFailureKind::NotFound
                                && let Some(pa) = orchestrator.storage_module.partition_assignment()
                            {
                                debug!(
                                    "chunk failed: ledger:{:?}, slot_index:{:?} chunk_offset:{} peer:{} kind:{:?}",
                                    pa.ledger_id,
                                    pa.slot_index,
                                    chunk_offset,
                                    peer_addr,
                                    failure_kind
                                );
                            }
                            self.dispatch_after_release();
                        }
                        Err(e) => error!(
                            "Failed to handle chunk failure for storage_module {} chunk_offset {} from peer {}: {e:?}",
                            storage_module_id, chunk_offset, peer_addr
                        ),
                    }
                } else {
                    self.dispatch_after_release();
                }
            }
            DataSyncServiceMessage::GetActivePeersList(tx) => {
                if let Err(e) = tx.send(self.active_peer_bandwidth_managers.clone()) {
                    error!("handle_get_active_peers_list() tx.send() error: {:?}", e);
                }
            }
            DataSyncServiceMessage::AssigneeIntervalsFetched {
                storage_module_id,
                fetch,
                head,
                result,
            } => {
                if let Some(orchestrator) = self.chunk_orchestrators.get_mut(&storage_module_id) {
                    orchestrator.on_assignee_intervals(fetch, head, result);
                }
            }
            DataSyncServiceMessage::IndexesMigrated { storage_module_ids } => {
                if !storage_module_ids.is_empty() {
                    self.reset_rearm_backoff();
                }
                for sm_id in storage_module_ids {
                    if let Some(orchestrator) = self.chunk_orchestrators.get_mut(&sm_id) {
                        orchestrator.on_indexes_migrated();
                    }
                }
                self.tick()?;
            }
            DataSyncServiceMessage::LocalSubmitReadCompleted {
                storage_module_id,
                expected_partition_hash,
                expected_slot_index,
                results,
            } => {
                if let Some(orchestrator) = self.chunk_orchestrators.get_mut(&storage_module_id) {
                    orchestrator.on_local_submit_read_completed(
                        expected_partition_hash,
                        expected_slot_index,
                        results,
                    );
                }
                self.dispatch_after_release();
            }
        }
        Ok(())
    }

    fn partitioned_orchestrator_ids(
        &self,
        ids: &[StorageModuleId],
    ) -> (Vec<StorageModuleId>, Vec<StorageModuleId>) {
        ids.iter().copied().partition(|id| {
            self.chunk_orchestrators
                .get(id)
                .is_some_and(ChunkOrchestrator::prioritizes_write_frontier)
        })
    }

    /// A finished request released one peer slot. Use it now: waiting for
    /// the next tick idles that slot for up to 250 ms, even after a 1 ms 404.
    /// One dispatch, under the same held-body limit. Each group starts at its
    /// tick cursor. Publish is tried first when the previous refill started a
    /// term module, so a shared peer does not stay on term work. The tick
    /// still refills each queue, stays term-first, and advances the cursors.
    // Retaining prior requests as span parents makes teardown recurse without bound
    // and overflow the worker stack. Each refill starts an independent trace.
    #[tracing::instrument(skip_all, parent = None)]
    fn dispatch_after_release(&mut self) {
        #[cfg(test)]
        if !self.refill_on_release {
            return;
        }
        if self.delivery.held_bodies.load(Ordering::SeqCst) >= self.max_delivered_bodies {
            return;
        }
        let mut ids: Vec<_> = self.chunk_orchestrators.keys().copied().collect();
        ids.sort_unstable();
        let (mut term, mut publish) = self.partitioned_orchestrator_ids(&ids);
        let _ = rotate_with_cursor(&mut term, self.term_dispatch_cursor);
        let _ = rotate_with_cursor(&mut publish, self.publish_dispatch_cursor);
        if let Some(was_term) = dispatch_refill(&term, &publish, self.last_refill_was_term, |id| {
            self.chunk_orchestrators
                .get_mut(&id)
                .is_some_and(ChunkOrchestrator::dispatch_next)
        }) {
            self.last_refill_was_term = was_term;
        }
    }

    #[tracing::instrument(level = "trace", skip_all, err)]
    pub fn tick(&mut self) -> eyre::Result<()> {
        let mut orchestrator_ids: Vec<_> = self.chunk_orchestrators.keys().copied().collect();
        orchestrator_ids.sort_unstable();
        // A module that was fully Data at the last peer sync has an orchestrator
        // and no bandwidth managers. Discovery of a new Entropy interval is the
        // first time that hole can be fetched, so attach the slot's assignees
        // before this tick dispatches.
        let mut sync_new_entropy = false;
        for id in &orchestrator_ids {
            if let Some(orchestrator) = self.chunk_orchestrators.get_mut(id) {
                orchestrator.prepare_tick();
                sync_new_entropy |= orchestrator.note_new_entropy_without_peers();
            }
        }
        if sync_new_entropy {
            self.sync_peer_partition_assignments();
            self.update_orchestrator_peers();
        }
        if !orchestrator_ids.is_empty() {
            // Term-ledger SMs (especially Submit) visit first in each pass so
            // a large Publish backlog cannot consume every shared peer permit
            // before the term write head is fetched. Publish later copies
            // Submit data; that path is healthy when Submit replicas are on
            // the frontier. Within each group, rotate so two Submit SMs still
            // share fairly.
            let (mut term_ids, mut publish_ids) =
                self.partitioned_orchestrator_ids(&orchestrator_ids);
            // Bodies only join the held set in `handle_message`, so one
            // check covers the whole pass.
            let held = self.delivery.held_bodies.load(Ordering::SeqCst);
            if held >= self.max_delivered_bodies {
                debug!(
                    held_bodies = held,
                    "data sync holds its delivered-body limit; no new fetch this tick"
                );
            } else {
                let (next_term, next_publish) = dispatch_term_then_publish(
                    &mut term_ids,
                    &mut publish_ids,
                    self.term_dispatch_cursor,
                    self.publish_dispatch_cursor,
                    |id| {
                        self.chunk_orchestrators
                            .get_mut(&id)
                            .is_some_and(ChunkOrchestrator::dispatch_next)
                    },
                );
                self.term_dispatch_cursor = next_term;
                self.publish_dispatch_cursor = next_publish;
            }

            for id in &orchestrator_ids {
                if let Some(orchestrator) = self.chunk_orchestrators.get(id) {
                    let state = orchestrator.get_metrics();
                    metrics::record_data_sync_scheduler_state(
                        orchestrator.ledger_id(),
                        *id,
                        &state,
                    );
                }
            }
        }
        self.optimize_peer_concurrency();
        self.rearm_tick = self.rearm_tick.wrapping_add(1);
        if self.rearm_tick.is_multiple_of(REARM_EVERY_N_TICKS) {
            if self.rearm_backoff_remaining > 0 {
                self.rearm_backoff_remaining -= 1;
            } else {
                self.rearm_index_ready_blocked();
            }
        }
        Ok(())
    }

    fn reset_rearm_backoff(&mut self) {
        self.rearm_backoff_remaining = 0;
        self.rearm_backoff_next_skips = 0;
    }

    /// After probing Blocked offsets with zero unblocks, skip more re-arm passes.
    fn grow_rearm_backoff(&mut self) {
        let next = if self.rearm_backoff_next_skips == 0 {
            REARM_BACKOFF_INITIAL_SKIPS
        } else {
            self.rearm_backoff_next_skips
                .saturating_mul(2)
                .min(REARM_BACKOFF_MAX_SKIPS)
        };
        self.rearm_backoff_next_skips = next;
        self.rearm_backoff_remaining = next;
        debug!(
            data_sync.rearm_backoff_skips = next,
            "zero-yield re-arm; backing off index readiness probes"
        );
    }

    /// Re-queue `Blocked(MissingDataRootIndex)` offsets whose local SM index is
    /// ready ([`StorageModule::is_data_root_index_ready_at`] — same completion
    /// predicate as index heal), capped by free pending budget.
    ///
    /// Anti-thrash is local: still-unindexed offsets stay Blocked. Probe work is
    /// also capped (`free_slots × REARM_PROBE_MULTIPLIER`) so a large unready
    /// backlog cannot force a full-map index walk every re-arm tick.
    ///
    /// Zero-yield passes that actually saw Blocked offsets grow a skip backoff
    /// (reset on unblock success or [`DataSyncServiceMessage::SyncPartitions`]).
    fn rearm_index_ready_blocked(&mut self) {
        let storage_modules = self.storage_modules.read().unwrap().clone();
        let mut total = 0_usize;
        // True if we ran readiness probes against at least one Blocked map entry.
        let mut probed_blocked = false;
        for (&id, orchestrator) in &mut self.chunk_orchestrators {
            let Some(sm) = storage_module_by_id(&storage_modules, id) else {
                continue;
            };
            let free_slots = orchestrator.free_hot_slots();
            let has_blocked = orchestrator.chunk_requests.values().any(|r| {
                matches!(
                    r.request_state,
                    ChunkRequestState::Blocked(ChunkBlockReason::MissingDataRootIndex)
                )
            });
            if free_slots == 0 || !has_blocked {
                continue;
            }
            let max_probes = free_slots.saturating_mul(REARM_PROBE_MULTIPLIER);
            probed_blocked = true;
            let unblocked = irys_domain::trace_index_read(irys_domain::DATA_SYNC, || {
                orchestrator.unblock_missing_data_root_index_where(free_slots, max_probes, |off| {
                    sm.is_data_root_index_ready_at(off)
                })
            });
            if unblocked > 0 {
                debug!(
                    storage_module.id = id,
                    data_sync.unblocked = unblocked,
                    data_sync.unblock_cap = free_slots,
                    data_sync.probe_cap = max_probes,
                    "re-queued Blocked offsets with ready local data_root index"
                );
                total += unblocked;
            }
        }
        if total > 0 {
            metrics::record_data_sync_chunk_unblocked(total as u64);
            self.reset_rearm_backoff();
        } else if probed_blocked {
            self.grow_rearm_backoff();
        }
    }

    #[tracing::instrument(level = "trace", skip_all)]
    fn optimize_peer_concurrency(&mut self) {
        let Ok(mut peers) = self.active_peer_bandwidth_managers.write() else {
            return;
        };
        for (&peer_addr, peer_manager) in peers.iter_mut() {
            let health_score = peer_manager.stats.health_score();
            if health_score < 0.7 {
                continue;
            }
            let current_max = peer_manager.stats.max_concurrency as usize;
            let utilization_ratio = if current_max > 0 {
                peer_manager.stats.active_requests as f32 / current_max as f32
            } else {
                0.0
            };
            // Only increase concurrency if peer is highly utilized. 0.9+ gets the
            // larger step, clamped to the construction ceiling (bandwidth scale or
            // 10 MiB sweep span, whichever is larger).
            if utilization_ratio >= 0.8 {
                let increase = if health_score >= 0.9 { 5 } else { 3 };
                let ceiling = peer_manager.stats.concurrency_ceiling as usize;
                let next = current_max.saturating_add(increase).min(ceiling);
                if next == current_max {
                    continue;
                }
                debug!(
                    "Increasing max concurrency from {} to {} for peer {} (utilization: {:.1}%, health: {:.2})",
                    current_max,
                    next,
                    peer_addr,
                    utilization_ratio * 100.0,
                    health_score
                );
                peer_manager.set_max_concurrency(next);
            }
        }
    }

    /// A peer delivered a body. Release its slot now and carry the body
    /// through unpack, validation, and ingress in a spawned task, so the
    /// service loop keeps ticking and `dispatch_next` can refill the slot. The
    /// offset stays `Requested` until [`DataSyncServiceMessage::ChunkIngressed`].
    ///
    /// A body no request is waiting for (its orchestrator is gone, or the
    /// offset was requeued) still goes to ingress, which writes it to any
    /// module with a writeable offset. No result comes back for it.
    #[tracing::instrument(level = "trace", skip_all, fields(
        chunk.storage_module_id = storage_module_id,
        chunk.offset = %chunk_offset,
        peer.address = %peer_addr,
    ))]
    fn on_chunk_completed(
        &mut self,
        storage_module_id: usize,
        chunk_offset: PartitionChunkOffset,
        peer_addr: IrysAddress,
        chunk: ChunkFormat,
    ) -> eyre::Result<bool> {
        let tracked_request = match self.chunk_orchestrators.get_mut(&storage_module_id) {
            // Releases the peer slot. Validation and ingress can still reject
            // the body; that path counts the failure without a second release.
            Some(orchestrator) => match orchestrator.on_chunk_fetched(chunk_offset, peer_addr) {
                Ok(record) => Some((
                    record.start_time,
                    orchestrator
                        .chunk_requests
                        .get(&chunk_offset)
                        .and_then(|request| request.expected_placement),
                )),
                Err(error) => {
                    debug!(
                        storage_module.id = storage_module_id,
                        chunk.offset = %chunk_offset,
                        "no request is waiting for this body; handing it to ingress only: {error}"
                    );
                    None
                }
            },
            // The orchestrator was removed and released its slots.
            None => None,
        };

        // A body no request waits for still goes to ingress, which writes it
        // wherever it belongs. Nothing here would write a direct-route body.
        let (route, expected_placement) = if let Some((_, expected_placement)) = tracked_request {
            (
                self.delivery_route(storage_module_id, expected_placement.is_some()),
                expected_placement,
            )
        } else {
            (DeliveryRoute::Ingress, None)
        };
        metrics::record_data_sync_delivery_route(match route {
            DeliveryRoute::Ingress => "ingress",
            DeliveryRoute::Direct => "direct",
        });
        let pipeline = self.delivery.clone();
        let held = ActiveCounterGuard::new(&pipeline.held_bodies);
        self.runtime_handle.spawn(
            async move {
                let result = settle_delivery(
                    process_delivered_body(chunk, route, expected_placement, &pipeline),
                    pipeline.timeout,
                )
                .await;
                // Release the held-body place before the result is sent, so
                // the refill that handles it can count this body as gone.
                drop(held);
                let Some((requested_at, _)) = tracked_request else {
                    if let Err(error) = result {
                        debug!("untracked data-sync body was not accepted: {error}");
                    }
                    return;
                };
                let _ = pipeline.service_senders.data_sync.send_traced(
                    DataSyncServiceMessage::ChunkIngressed {
                        storage_module_id,
                        chunk_offset,
                        peer_address: peer_addr,
                        requested_at,
                        result,
                    },
                );
            }
            .instrument(tracing::Span::current()),
        );
        // A tracked body released its peer slot in `on_chunk_fetched`.
        Ok(tracked_request.is_some())
    }

    /// Direct for Publish and the term ledgers when the request captured a
    /// placement. Submit, an unknown ledger, and a missing placement use
    /// ingress, which keeps the missing-index handling.
    fn delivery_route(&self, storage_module_id: usize, has_placement: bool) -> DeliveryRoute {
        if has_placement
            && self
                .chunk_orchestrators
                .get(&storage_module_id)
                .is_some_and(|o| {
                    matches!(
                        DataLedger::try_from(o.ledger_id()),
                        Ok(DataLedger::Publish | DataLedger::OneYear | DataLedger::ThirtyDay)
                    )
                })
        {
            DeliveryRoute::Direct
        } else {
            DeliveryRoute::Ingress
        }
    }

    /// Data root, tx offset, and data size indexed at `chunk_offset`. `None`
    /// when nothing is placed there or the index cannot be read.
    fn local_placement_in(
        sm: &StorageModule,
        chunk_offset: PartitionChunkOffset,
    ) -> Option<(DataRoot, TxChunkOffset, u64)> {
        let placement = irys_domain::trace_index_read(irys_domain::DATA_SYNC, || {
            sm.data_root_and_tx_offset_span(chunk_offset, chunk_offset)
        });
        let (_data_commitment, data_root, tx_offset, data_size) =
            placement.ok()?.into_iter().next().flatten()?;
        Some((data_root, tx_offset, data_size))
    }

    /// Penalize the peer for a body it delivered and retry the offset from
    /// another peer. Its slot was released on arrival and is not touched.
    fn reject_delivered_body(
        &mut self,
        storage_module_id: usize,
        chunk_offset: PartitionChunkOffset,
        peer_addr: IrysAddress,
    ) -> eyre::Result<()> {
        let Some(orchestrator) = self.chunk_orchestrators.get_mut(&storage_module_id) else {
            return Ok(());
        };
        metrics::record_data_sync_chunk_failure();
        metrics::record_data_sync_fetch_failure(
            orchestrator.ledger_id(),
            peer_addr,
            "invalid_chunk",
        );
        orchestrator.on_ingressed_chunk_rejected(chunk_offset, peer_addr)
    }

    /// Apply the result for a body [`Self::on_chunk_completed`] handed off.
    /// The peer slot was released there and is not touched again.
    #[tracing::instrument(level = "trace", skip_all, fields(
        chunk.storage_module_id = storage_module_id,
        chunk.offset = %chunk_offset,
        peer.address = %peer_addr,
    ))]
    fn on_chunk_ingressed(
        &mut self,
        storage_module_id: usize,
        chunk_offset: PartitionChunkOffset,
        peer_addr: IrysAddress,
        requested_at: Instant,
        result: Result<UnpackedChunk, DeliveryError>,
    ) -> eyre::Result<()> {
        let Some(orchestrator) = self.chunk_orchestrators.get_mut(&storage_module_id) else {
            debug!(
                storage_module.id = storage_module_id,
                chunk.offset = %chunk_offset,
                "chunk ingress finished for a storage module with no orchestrator"
            );
            return Ok(());
        };
        if !orchestrator.body_awaiting_ingress(chunk_offset, peer_addr, requested_at) {
            // A replaced orchestrator or a later dispatch owns this offset now.
            debug!(
                storage_module.id = storage_module_id,
                chunk.offset = %chunk_offset,
                peer.address = %peer_addr,
                "chunk ingress result no longer matches the request"
            );
            return Ok(());
        }

        let expected_placement = orchestrator
            .chunk_requests
            .get(&chunk_offset)
            .and_then(|request| request.expected_placement);
        let sm = storage_module_by_id(&self.storage_modules.read().unwrap(), storage_module_id);
        if expected_placement.is_some()
            && sm
                .as_deref()
                .and_then(|m| Self::local_placement_in(m, chunk_offset))
                != expected_placement
        {
            orchestrator.requeue_after_local_write_failure(chunk_offset)?;
            return Err(eyre::eyre!(
                "the placement at offset {chunk_offset} changed while its body was in delivery; retrying without blaming the peer"
            ));
        }

        let unpacked_chunk = match result {
            Ok(unpacked) => unpacked,
            Err(error) => {
                let missing_local_placement = matches!(
                    &error,
                    DeliveryError::Ingress(ChunkIngressError::Advisory(
                        AdvisoryChunkIngressError::NoLocalPlacement,
                    ))
                ) && sm
                    .as_deref()
                    .is_some_and(|m| !m.is_data_root_index_ready_at(chunk_offset));
                if error.is_peer_fault() {
                    self.reject_delivered_body(storage_module_id, chunk_offset, peer_addr)?;
                } else if missing_local_placement {
                    // Ingress rejected a fetched body because this module still
                    // has no local index for the offset. Park it in Blocked so
                    // `dispatch_after_release` cannot spin on the same offset
                    // and starve later work; `on_indexes_migrated` / periodic
                    // re-arm wakes it once the local index is written.
                    metrics::record_data_sync_chunk_blocked(
                        ChunkBlockReason::MissingDataRootIndex.as_metric_label(),
                    );
                    orchestrator
                        .mark_chunk_blocked(chunk_offset, ChunkBlockReason::MissingDataRootIndex)?;
                } else if matches!(error, DeliveryError::UnconfirmedPacking(_)) {
                    // A packing miss while syncing is a deferred judgment, not
                    // a node failure. Every honest chunk can miss during
                    // catch-up, so this is not an error. The peer is not
                    // asked again for this offset until the retry backs off.
                    orchestrator.on_ingressed_chunk_unconfirmed(chunk_offset, peer_addr)?;
                    debug!(
                        storage_module.id = storage_module_id,
                        chunk.offset = %chunk_offset,
                        peer.address = %peer_addr,
                        "peer chunk packing is unconfirmed while syncing; retrying the offset: {error}"
                    );
                    return Ok(());
                } else {
                    // The peer delivered valid bytes as far as the network is
                    // concerned; local ingress/database pressure must not
                    // penalize that peer, but the offset remains unresolved.
                    orchestrator.requeue_after_local_write_failure(chunk_offset)?;
                }
                let message =
                    format!("data sync did not accept the peer body before durable write: {error}");
                return Err(eyre::Report::new(error).wrap_err(message));
            }
        };

        if let Some((data_root, tx_offset, data_size)) = expected_placement {
            if (
                unpacked_chunk.data_root,
                unpacked_chunk.tx_offset,
                unpacked_chunk.data_size,
            ) != (data_root, tx_offset, data_size)
            {
                self.reject_delivered_body(storage_module_id, chunk_offset, peer_addr)?;
                return Err(eyre::eyre!(
                    "data sync rejected peer chunk at offset {chunk_offset}: fetched data_root {} tx_offset {} data_size {} does not match the requested data_root {data_root} tx_offset {tx_offset} data_size {data_size}",
                    unpacked_chunk.data_root,
                    unpacked_chunk.tx_offset,
                    unpacked_chunk.data_size,
                ));
            }
        } else if let Some(sm_ref) = sm.as_deref() {
            // The body matches its own data path. It still has to be the chunk
            // indexed at the offset we asked for. A self-consistent chunk for
            // another data commitment (another root, or the same root under
            // another data_size) would otherwise be written at that commitment's
            // placement, and the requested offset would be blocked or re-queued
            // with the peer still eligible. A missing local index is not a
            // mismatch: the enqueue path still classifies that write.
            let delivered_commitment =
                unpacked_chunk.data_commitment(&sm_ref.config.data_tree_geometry());
            if let Some((placed_commitment, _, local_tx_offset)) =
                irys_domain::trace_index_read(irys_domain::DATA_SYNC, || {
                    sm_ref.data_root_and_tx_offset_at(chunk_offset)
                })
                .ok()
                .flatten()
                && (placed_commitment, local_tx_offset)
                    != (delivered_commitment, unpacked_chunk.tx_offset)
            {
                self.reject_delivered_body(storage_module_id, chunk_offset, peer_addr)?;
                return Err(eyre::eyre!(
                    "data sync rejected peer chunk at offset {chunk_offset}: fetched data commitment {delivered_commitment} tx_offset {} does not match the local data commitment {placed_commitment} tx_offset {local_tx_offset}",
                    unpacked_chunk.tx_offset,
                ));
            }
        }

        // The body is accepted. Now the peer earns the success credit: its
        // failure streak clears and its bytes count.
        metrics::record_data_sync_chunk_fetched();
        if let Some(orchestrator) = self.chunk_orchestrators.get(&storage_module_id) {
            orchestrator.credit_accepted_delivery(peer_addr);
        }

        let sm =
            sm.ok_or_else(|| eyre::eyre!("storage_module_id {storage_module_id} not found"))?;
        let outcome = if sm.is_data_chunk_durable_at(chunk_offset) {
            DataSyncWriteOutcome::AlreadyDurable
        } else if sm.is_data_write_pending_at(chunk_offset)
            || matches!(sm.get_chunk_type(&chunk_offset), Some(ChunkType::Data))
        {
            DataSyncWriteOutcome::AwaitingDurability
        } else {
            match sm.enqueue_ingress_batch(std::slice::from_ref(&unpacked_chunk)) {
                Ok(items) => items.first().map_or_else(
                    || {
                        DataSyncWriteOutcome::Other(
                            "data sync enqueue returned no item".to_string(),
                        )
                    },
                    |item| classify_synced_chunk(&sm, &unpacked_chunk, chunk_offset, item),
                ),
                Err(error) => DataSyncWriteOutcome::Other(error.to_string()),
            }
        };
        self.apply_sync_outcome(
            storage_module_id,
            chunk_offset,
            &unpacked_chunk,
            peer_addr,
            sm.partition_assignment(),
            outcome,
        )
    }

    fn apply_sync_outcome(
        &mut self,
        storage_module_id: usize,
        chunk_offset: PartitionChunkOffset,
        unpacked_chunk: &UnpackedChunk,
        peer_addr: IrysAddress,
        pa: Option<irys_types::partition::PartitionAssignment>,
        write_outcome: DataSyncWriteOutcome,
    ) -> eyre::Result<()> {
        let ledger_id = pa.and_then(|p| p.ledger_id);
        let slot_index = pa.and_then(|p| p.slot_index);
        let partition_hash = pa.map(|p| p.partition_hash);
        let orchestrator = self.chunk_orchestrators.get_mut(&storage_module_id);
        let (reason, error_detail) = match &write_outcome {
            DataSyncWriteOutcome::AlreadyDurable | DataSyncWriteOutcome::AwaitingDurability => {
                let already_durable = matches!(write_outcome, DataSyncWriteOutcome::AlreadyDurable);
                if already_durable {
                    metrics::record_data_sync_chunk_stored();
                    if let Some(o) = orchestrator {
                        o.mark_chunk_already_durable(chunk_offset)?;
                    }
                } else if let Some(o) = orchestrator {
                    o.note_body_buffered(chunk_offset)?;
                }
                debug!(
                    storage_module.id = storage_module_id,
                    chunk.offset = %chunk_offset,
                    chunk.data_root = %unpacked_chunk.data_root,
                    ?ledger_id,
                    ?slot_index,
                    ?partition_hash,
                    peer.address = %peer_addr,
                    already_durable,
                    "data_sync chunk accepted locally"
                );
                return Ok(());
            }
            DataSyncWriteOutcome::MissingDataRootIndex => {
                let label = ChunkBlockReason::MissingDataRootIndex.as_metric_label();
                metrics::record_data_sync_chunk_blocked(label);
                if let Some(o) = orchestrator {
                    o.mark_chunk_blocked(chunk_offset, ChunkBlockReason::MissingDataRootIndex)?;
                }
                (label, "")
            }
            DataSyncWriteOutcome::NoWriteableOffset | DataSyncWriteOutcome::Other(_) => {
                if let Some(o) = orchestrator
                    && matches!(
                        o.chunk_requests
                            .get(&chunk_offset)
                            .map(|r| &r.request_state),
                        Some(ChunkRequestState::Requested(..))
                    )
                {
                    o.requeue_after_local_write_failure(chunk_offset)?;
                }
                match &write_outcome {
                    DataSyncWriteOutcome::NoWriteableOffset => ("no_writeable_offset", ""),
                    DataSyncWriteOutcome::Other(err) => ("other", err.as_str()),
                    _ => unreachable!(),
                }
            }
        };
        metrics::record_data_sync_chunk_write_failed(reason);
        warn!(
            storage_module.id = storage_module_id,
            chunk.offset = %chunk_offset,
            chunk.data_root = %unpacked_chunk.data_root,
            chunk.tx_offset = %unpacked_chunk.tx_offset,
            ?ledger_id,
            ?slot_index,
            ?partition_hash,
            peer.address = %peer_addr,
            reason,
            error = error_detail,
            "data_sync local write did not land"
        );
        Ok(())
    }

    fn handle_peer_disconnection(&mut self, peer_addr: IrysAddress) {
        // Another peer can still serve this mining address. Excluding it
        // would skip that peer on the next fetch.
        let still_served = self.peer_list.peer_by_mining_address(&peer_addr).is_some();
        if !still_served {
            for orchestrator in self.chunk_orchestrators.values_mut() {
                orchestrator.remove_peer(peer_addr);
            }
        }
        self.update_orchestrator_peers();
    }

    /// Point each manager at the peer the mining lookup selects now.
    /// Drop a manager when no peer serves its address. An API change drops
    /// interval hints from the previous endpoint.
    fn reconcile_bandwidth_managers(&mut self) {
        let mut forget: Vec<IrysAddress> = Vec::new();
        {
            let mut managers = self.active_peer_bandwidth_managers.write().unwrap();
            let miners: Vec<IrysAddress> = managers.keys().copied().collect();
            for miner in miners {
                match self.peer_list.peer_by_mining_address(&miner) {
                    Some(peer) => {
                        let Some(manager) = managers.get_mut(&miner) else {
                            continue;
                        };
                        if manager.peer_address.api != peer.address.api {
                            forget.push(miner);
                        }
                        manager.peer_address = peer.address;
                    }
                    None => {
                        managers.remove(&miner);
                        forget.push(miner);
                    }
                }
            }
        }
        for miner in forget {
            for orchestrator in self.chunk_orchestrators.values_mut() {
                orchestrator.assignee_intervals.forget(&miner);
            }
        }
    }

    fn synchronize_peers_and_orchestrators(&mut self) {
        self.sync_peer_partition_assignments();
        self.create_chunk_orchestrators();
        self.update_orchestrator_peers();
        metrics::record_data_sync_active_peers(
            self.active_peer_bandwidth_managers.read().unwrap().len() as u64,
        );
    }

    /// Synchronizes peer bandwidth managers with current network peers and local
    /// storage module assignments.
    ///
    /// For each local storage module assigned to a data ledger slot with entropy
    /// chunks requiring data, ensures PeerBandwidthManagers exist for all peers
    /// storing that slot, then refreshes every live manager's partition list
    /// from the canonical epoch. The epoch read is dropped before the peer map
    /// is locked.
    #[tracing::instrument(level = "trace", skip_all)]
    fn sync_peer_partition_assignments(&mut self) {
        let needed_slots: HashSet<(u32, usize)> = self
            .storage_modules
            .read()
            .unwrap()
            .iter()
            .filter_map(|sm| {
                let pa = sm.partition_assignment()?;
                let (ledger_id, slot_index) = (pa.ledger_id?, pa.slot_index?);
                // The live interval map is enough: rebuilding every span is the cost that
                // stalls a fragmented module, and pending-only entropy appears after the next sync.
                if !storage_module_has_entropy(sm) {
                    debug!("StorageModule has no entropy chunks\n{:?}", pa);
                    return None;
                }
                Some((ledger_id, slot_index))
            })
            .collect();

        // Read epoch once and drop the block_tree guard before locking active peers.
        let (by_miner, needed_peers) = {
            let epoch = self.block_tree.read().canonical_epoch_snapshot();
            let mut by_miner: HashMap<IrysAddress, Vec<_>> = HashMap::new();
            let mut needed_miners = HashSet::new();
            for &assignment in epoch.partition_assignments.data_partitions.values() {
                by_miner
                    .entry(assignment.miner_address)
                    .or_default()
                    .push(assignment);
                if let (Some(l), Some(s)) = (assignment.ledger_id, assignment.slot_index)
                    && needed_slots.contains(&(l, s))
                {
                    needed_miners.insert(assignment.miner_address);
                }
            }
            let needed_peers: Vec<_> = needed_miners
                .into_iter()
                .filter_map(|miner| {
                    self.peer_list
                        .peer_by_mining_address(&miner)
                        .map(|peer| (miner, peer))
                })
                .collect();
            (by_miner, needed_peers)
        };

        let mut active = self.active_peer_bandwidth_managers.write().unwrap();
        for (miner, peer) in needed_peers {
            active
                .entry(miner)
                .or_insert_with(|| PeerBandwidthManager::new(&miner, &peer, &self.config));
        }
        // Managers outlive a single slot. Replace each list with the epoch's
        // current data partitions for that miner, so a slot the peer left
        // does not stay preferred.
        for manager in active.values_mut() {
            manager.partition_assignments = by_miner
                .get(&manager.miner_address)
                .cloned()
                .unwrap_or_default();
        }
    }

    /// Ensure a PeerBandwidthManager exists for an online peer that is only a
    /// residual-hole fetch hint (ingress-proof signer), with no new partition
    /// assignment attached. Such peers are fetched via data_root + tx_offset.
    fn ensure_bandwidth_manager_for_peer(&self, miner_address: IrysAddress) -> bool {
        let Some(peer) = self.peer_list.peer_by_mining_address(&miner_address) else {
            return false;
        };
        if !peer.is_online {
            return false;
        }
        self.active_peer_bandwidth_managers
            .write()
            .unwrap()
            .entry(miner_address)
            .or_insert_with(|| PeerBandwidthManager::new(&miner_address, &peer, &self.config));
        true
    }

    /// Sample residual Entropy offsets that already have tx migration
    /// (`data_root_and_tx_offset_at` succeeds) and collect unique root/offset pairs.
    fn residual_data_commitments_for_proof_lookup(
        storage_module: &StorageModule,
    ) -> Vec<(DataCommitment, u32)> {
        irys_domain::trace_index_read(irys_domain::DATA_SYNC, || {
            // Sample a bounded prefix of each entropy span. Walking a packing tail
            // offset by offset is one iteration per chunk in the partition.
            let (low, high) = sample_residual_entropy_offsets(storage_module);
            let collect = |offsets: Vec<u32>| {
                let mut roots = Vec::new();
                let mut seen = HashSet::new();
                for offset in offsets {
                    if let Ok(Some((data_commitment, _, tx_offset))) = storage_module
                        .data_root_and_tx_offset_at(PartitionChunkOffset::from(offset))
                        && seen.insert((data_commitment, tx_offset.0))
                    {
                        roots.push((data_commitment, tx_offset.0));
                    }
                }
                roots
            };
            let roots = collect(low);
            // High samples exist only to fill the cap when the low holes produced
            // no indexed root. A root from the low holes ends the scan.
            if roots.is_empty() {
                collect(high)
            } else {
                roots
            }
        })
    }

    /// Online peers whose accepted ingress proofs cover sampled residual chunks.
    ///
    /// Ingress-proof gossip is **not** chunk replication — these addresses are
    /// hints for data_sync dual-fetch (data-commitment path). Cap at
    /// [`MAX_INGRESS_PROOF_SIGNER_PEERS`].
    fn collect_ingress_proof_signer_peers(
        &self,
        storage_module: &StorageModule,
    ) -> Vec<IrysAddress> {
        let data_commitments = Self::residual_data_commitments_for_proof_lookup(storage_module);
        if data_commitments.is_empty() {
            return Vec::new();
        }

        let local_miner = self.config.node_config.miner_address();
        let mut signers = Vec::new();
        let mut seen = HashSet::new();

        for (data_commitment, tx_offset) in data_commitments {
            let proofs = match self.db.view_cache_eyre(|tx| {
                let mut proofs = Vec::new();
                for tx_id in unique_cached_tx_ids(tx, data_commitment)? {
                    proofs.extend(ingress_proofs_by_tx(tx, tx_id)?);
                }
                Ok(proofs)
            }) {
                Ok(p) => p,
                Err(e) => {
                    warn!(
                        data_commitment = %data_commitment,
                        error = %e,
                        "failed to load ingress proofs for residual-hole peer expansion"
                    );
                    continue;
                }
            };

            for (_root, compact) in proofs {
                if tx_offset < compact.proof.chunk_start || tx_offset >= compact.proof.chunk_end {
                    continue;
                }
                let address = compact.0.address;
                if address == local_miner
                    || !seen.insert(address)
                    || !self.ensure_bandwidth_manager_for_peer(address)
                {
                    continue;
                }
                debug!(
                    data_commitment = %data_commitment,
                    peer.address = %address,
                    "data_sync adding ingress-proof signer as residual-hole fetch peer"
                );
                signers.push(address);
                if signers.len() >= MAX_INGRESS_PROOF_SIGNER_PEERS {
                    return signers;
                }
            }
        }
        signers
    }

    fn create_chunk_orchestrators(&mut self) {
        let storage_modules = self.storage_modules.read().unwrap().clone();

        // Drop an orchestrator whose ledger is gone or has changed. The loop
        // below builds a new one with a fetcher for the live ledger. A
        // same-ledger slot change stays: the slot and the ledger range are
        // read from the module on each request.
        //
        // `Requested` rows still hold a peer slot. The dropped orchestrator
        // will not see their completion, so release those slots here. A row
        // that already left `Requested` released its own slot. Do not penalize
        // the peer: the ledger changed, the peer did not fail.
        self.chunk_orchestrators.retain(|sm_id, orchestrator| {
            let keep = storage_module_by_id(&storage_modules, *sm_id)
                .and_then(|sm| sm.partition_assignment())
                .and_then(|pa| pa.ledger_id)
                == Some(orchestrator.ledger_id());
            if !keep {
                orchestrator.release_in_flight_peer_slots();
            }
            keep
        });

        for sm in storage_modules {
            let sm_id = sm.id;
            if self.chunk_orchestrators.contains_key(&sm_id) {
                continue;
            }
            // Skip unassigned and capacity partitions (only data ledgers sync chunks).
            let Some(ledger_id) = sm.partition_assignment().and_then(|pa| pa.ledger_id) else {
                continue;
            };

            // The fetcher is bound to this ledger. A second read inside the
            // constructor must still see the same ledger, or the build aborts.
            let chunk_fetcher = (self.chunk_fetcher_factory)(ledger_id);
            if let Some(orchestrator) = ChunkOrchestrator::try_new_for_ledger(
                sm,
                self.storage_modules.clone(),
                self.active_peer_bandwidth_managers.clone(),
                self.block_tree.clone(),
                &self.service_senders,
                chunk_fetcher,
                self.config.node_config.clone(),
                self.runtime_handle.clone(),
                self.db.clone(),
                ledger_id,
            ) {
                self.chunk_orchestrators.insert(sm_id, orchestrator);
            }
        }
    }

    fn on_peer_event(&mut self, event: irys_domain::PeerEvent) {
        match event {
            irys_domain::PeerEvent::BecameActive { .. } => {
                self.synchronize_peers_and_orchestrators();
            }
            irys_domain::PeerEvent::BecameInactive { mining_addr, .. } => {
                debug!("Peer became inactive: {}", mining_addr);
                self.synchronize_peers_and_orchestrators();
            }
            irys_domain::PeerEvent::PeerUpdated { mining_addr, .. } => {
                // A key change can name a miner that has no manager yet.
                // Build that manager from the epoch assignments before the
                // orchestrators choose peers. An existing miner only refreshes.
                let missing = !self
                    .active_peer_bandwidth_managers
                    .read()
                    .unwrap()
                    .contains_key(&mining_addr);
                if missing {
                    self.sync_peer_partition_assignments();
                }
                self.update_orchestrator_peers();
            }
            irys_domain::PeerEvent::PeerRemoved { mining_addr, .. } => {
                debug!("Peer removed: {}", mining_addr);
                self.handle_peer_disconnection(mining_addr);
            }
        }
    }

    fn update_orchestrator_peers(&mut self) {
        // PeerUpdated and resync do not rebuild an existing manager. The
        // lookup may now name a different API for the same mining address.
        self.reconcile_bandwidth_managers();
        let storage_modules = self.storage_modules.read().unwrap().clone();
        let sm_ids: Vec<StorageModuleId> = self.chunk_orchestrators.keys().copied().collect();

        for sm_id in sm_ids {
            let Some(storage_module) = storage_module_by_id(&storage_modules, sm_id) else {
                continue;
            };
            let best_peers = self.get_best_available_peers(&storage_module, 4);

            // data_sync_probe: a data-assigned SM with entropy still to sync but
            // zero selectable peers. `matching_assignments` distinguishes "no
            // peer advertises this ledger/slot" (=0, peer-side gap) from "peers
            // advertise it but selection failed" (>0, local lookup/selection bug).
            if best_peers.is_empty()
                && let Some(pa) = storage_module.partition_assignment()
                && let Some(ledger_id) = pa.ledger_id
                && let Some((max_offset, _)) = self
                    .chunk_orchestrators
                    .get(&sm_id)
                    .and_then(ChunkOrchestrator::get_max_chunk_offset)
                && storage_module_has_entropy_at_or_below(&storage_module, max_offset)
            {
                let managers = self.active_peer_bandwidth_managers.read().unwrap();
                let matching = managers
                    .values()
                    .filter(|m| m.is_assigned_to(ledger_id, pa.slot_index))
                    .count();
                tracing::trace!(
                    "data_sync_probe empty_peers sm_id={} ledger={:?} slot={:?} managers={} matching_assignments={}",
                    sm_id,
                    pa.ledger_id,
                    pa.slot_index,
                    managers.len(),
                    matching
                );
            }

            if let Some(orchestrator) = self.chunk_orchestrators.get_mut(&sm_id) {
                orchestrator.current_peers = best_peers;
            }
        }
    }

    pub fn get_best_available_peers(
        &self,
        storage_module: &StorageModule,
        desired_count: usize,
    ) -> Vec<IrysAddress> {
        // Only return peers for storage modules that have active chunk orchestrators,
        // and only while still assigned to a data ledger (not capacity/unassigned).
        if !self.chunk_orchestrators.contains_key(&storage_module.id) {
            return Vec::new();
        }
        let Some(pa) = storage_module.partition_assignment() else {
            return Vec::new();
        };
        let Some(ledger_id) = pa.ledger_id else {
            return Vec::new();
        };
        let slot_index = pa.slot_index;

        // Find all peers that are assigned to store data for the same ledger slot
        let mut peers: Vec<IrysAddress> = {
            let active_peers = self.active_peer_bandwidth_managers.read().unwrap();
            let mut candidates: Vec<&PeerBandwidthManager> = active_peers
                .values()
                .filter(|pm| pm.is_assigned_to(ledger_id, slot_index))
                .collect();

            // Prioritize healthy peers with available bandwidth capacity
            candidates.sort_by(|a, b| {
                (b.stats.health_score(), b.stats.available_concurrency())
                    .partial_cmp(&(a.stats.health_score(), a.stats.available_concurrency()))
                    .unwrap_or(std::cmp::Ordering::Equal)
            });

            candidates
                .into_iter()
                .take(desired_count)
                .map(|pm| pm.miner_address)
                .collect()
        };

        // Expand with online ingress-proof signers for residual holes that already
        // have a data_commitment indexed. Assignees stay first (preferred path);
        // orchestrator `find_best_peer` also prefers assignees until excluded.
        //
        // Without this, empty×empty assignee loops never consult the upload/proof
        // node that still holds the body in cache (proof gossip ≠ chunk replication).
        for addr in self.collect_ingress_proof_signer_peers(storage_module) {
            if !peers.contains(&addr) {
                peers.push(addr);
            }
        }
        peers
    }
}

pub(crate) fn unique_cached_tx_ids(
    tx: &irys_database::ScopedTx<irys_database::Cache>,
    data_commitment: DataCommitment,
) -> eyre::Result<Vec<irys_types::IrysTransactionId>> {
    let Some(cdr) = irys_database::cached_data_root_by_commitment(tx, data_commitment)? else {
        return Ok(Vec::new());
    };
    let mut tx_ids = cdr.txid_set;
    tx_ids.sort_unstable();
    tx_ids.dedup();
    Ok(tx_ids)
}

fn storage_module_has_entropy(storage_module: &StorageModule) -> bool {
    storage_module_has_entropy_at_or_below(storage_module, PartitionChunkOffset::from(u32::MAX))
}

fn storage_module_has_entropy_at_or_below(
    storage_module: &StorageModule,
    max_offset: PartitionChunkOffset,
) -> bool {
    let limit = storage_module.partition_chunks();
    storage_module
        .label_runs()
        .iter()
        .take_while(|(interval, _)| u64::from(*interval.start()) < limit)
        .any(|(interval, chunk_type)| {
            *chunk_type == ChunkType::Entropy && *interval.start() <= *max_offset
        })
}

/// At most [`MAX_RESIDUAL_OFFSETS_FOR_PROOF_SCAN`] entropy offsets. Low offsets
/// come first. A span wider than the remaining budget contributes only its
/// prefix, never one step per chunk.
fn sample_residual_entropy_offsets(storage_module: &StorageModule) -> (Vec<u32>, Vec<u32>) {
    let Some(last_valid) = storage_module
        .partition_chunks()
        .checked_sub(1)
        .map(|v| u32::try_from(v).unwrap_or(u32::MAX))
    else {
        return (Vec::new(), Vec::new());
    };
    let mut low = Vec::new();
    let mut high = Vec::new();
    let mut sampled = 0_usize;
    let threshold = chunk_orchestrator::LOW_OFFSET_PROBE_THRESHOLD;
    let take_prefix = |start: u32, end: u32, sampled: &mut usize, out: &mut Vec<u32>| {
        if start <= end {
            let take = MAX_RESIDUAL_OFFSETS_FOR_PROOF_SCAN.saturating_sub(*sampled);
            let before = out.len();
            out.extend((start..=end).take(take));
            *sampled += out.len() - before;
        }
    };
    for (interval, chunk_type) in storage_module.label_runs().iter() {
        if sampled >= MAX_RESIDUAL_OFFSETS_FOR_PROOF_SCAN {
            break;
        }
        let start = *interval.start();
        if start > last_valid {
            break;
        }
        if *chunk_type != ChunkType::Entropy {
            continue;
        }
        let end = (*interval.end()).min(last_valid);
        if start < threshold {
            take_prefix(start, end.min(threshold - 1), &mut sampled, &mut low);
        }
        if sampled < MAX_RESIDUAL_OFFSETS_FOR_PROOF_SCAN && end >= threshold {
            take_prefix(start.max(threshold), end, &mut sampled, &mut high);
        }
    }
    (low, high)
}

/// A failed peer-event receive. `Closed` stays ready on every `select`.
/// Continuing the loop busy-spins, and a new subscribe cannot reopen a
/// channel whose senders are already gone.
enum PeerEventChannelFault {
    /// Missed events. The caller resyncs membership.
    Lagged,
    /// Every sender is gone. The caller stops the service.
    Closed,
}

fn peer_event_channel_fault(
    error: tokio::sync::broadcast::error::RecvError,
) -> PeerEventChannelFault {
    match error {
        tokio::sync::broadcast::error::RecvError::Lagged(_) => PeerEventChannelFault::Lagged,
        tokio::sync::broadcast::error::RecvError::Closed => PeerEventChannelFault::Closed,
    }
}

impl DataSyncService {
    pub fn spawn_service(
        rx: UnboundedReceiver<Traced<DataSyncServiceMessage>>,
        block_tree: BlockTreeReadGuard,
        storage_modules: Arc<RwLock<Vec<Arc<StorageModule>>>>,
        peer_list: PeerList,
        db: DatabaseProvider,
        chunk_fetcher_factory: ChunkFetcherFactory,
        service_senders: &ServiceSenders,
        config: &Config,
        runtime_handle: tokio::runtime::Handle,
        chain_sync_state: ChainSyncState,
    ) -> TokioServiceHandle {
        let config = config.clone();
        let service_senders = service_senders.clone();
        let runtime_handle_clone = runtime_handle.clone();

        crate::services::spawn_service_task(
            "data_sync_service",
            &runtime_handle,
            |shutdown| async move {
                Self {
                    shutdown,
                    msg_rx: rx,
                    inner: DataSyncServiceInner::new(
                        block_tree,
                        storage_modules,
                        peer_list,
                        db,
                        chunk_fetcher_factory,
                        service_senders,
                        config,
                        runtime_handle_clone,
                        chain_sync_state,
                    ),
                }
                .start()
                .await
                .expect("DataSync Service encountered an irrecoverable error")
            },
        )
    }

    #[tracing::instrument(name = "data_sync_service_start", level = "trace", skip_all)]
    async fn start(mut self) -> eyre::Result<()> {
        tracing::info!("starting DataSync Service");

        // Subscribe to peer lifecycle events for event-driven synchronization
        let mut peer_events_rx = self.inner.peer_list.subscribe_to_peer_events();
        self.run_until_stopped(&mut peer_events_rx).await
    }

    /// Runs until shutdown, a closed message channel, a tick error, or a
    /// closed peer-event channel. The receiver is a parameter so a test can
    /// close it. `PeerList` keeps the production sender alive.
    async fn run_until_stopped(
        &mut self,
        peer_events_rx: &mut tokio::sync::broadcast::Receiver<irys_domain::PeerEvent>,
    ) -> eyre::Result<()> {
        let mut interval = tokio::time::interval(Duration::from_millis(250));
        interval.tick().await; // Skip first immediate tick

        loop {
            tokio::select! {
                biased;

                _ = &mut self.shutdown => {
                    tracing::info!("Shutdown signal received for DataSync Service");
                    break;
                }

                msg = self.msg_rx.recv() => {
                    match msg {
                        Some(traced) => {
                            let (msg, span) = traced.into_parts();
                            self.inner.handle_message(msg).instrument(span).await?;
                        }
                        None => {
                            tracing::warn!("Message channel closed unexpectedly");
                            break;
                        }
                    }
                }

                _ = interval.tick() => {
                    if let Err(e) = self.inner.tick() {
                        tracing::error!("Error during tick: {}", e);
                        break;
                    }
                }

                evt = peer_events_rx.recv() => {
                    match evt {
                        Ok(event) => self.inner.on_peer_event(event),
                        Err(error) => match peer_event_channel_fault(error) {
                            PeerEventChannelFault::Lagged => {
                                // Missed events; do a conservative resync
                                self.inner.synchronize_peers_and_orchestrators();
                            }
                            PeerEventChannelFault::Closed => {
                                warn!(
                                    "peer events channel closed in DataSyncService; stopping"
                                );
                                break;
                            }
                        }
                    }
                }
            }
        }

        // Process remaining messages before shutdown
        while let Ok(traced) = self.msg_rx.try_recv() {
            let (msg, span) = traced.into_parts();
            self.inner.handle_message(msg).instrument(span).await?;
        }

        tracing::info!("shutting down DataSync Service gracefully");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::chunk_orchestrator::{ChunkRequest, ChunkRequestState, LOW_OFFSET_PROBE_THRESHOLD};
    use super::peer_bandwidth_manager::PeerBandwidthManager;
    use super::{
        ChunkBlockReason, DataSyncService, DataSyncServiceInner, DataSyncServiceMessage,
        DataSyncWriteOutcome, DeliveryError, DeliveryPipeline, DeliveryRoute,
        PeerEventChannelFault, dispatch_refill, dispatch_term_then_publish,
        forward_chunk_to_ingress, ingress_error_is_invalid_peer_data, peer_event_channel_fault,
        reject_unopened_packed_path, sample_residual_entropy_offsets, settle_delivery,
        storage_module_by_id, storage_module_has_entropy, storage_module_has_entropy_at_or_below,
        unpack_off_loop,
    };
    use crate::chunk_fetcher::{
        ChunkFetchFailureKind, ChunkFetcher, ChunkFetcherFactory, MockChunkFetcher,
    };
    use crate::chunk_ingress_service::{
        AdvisoryChunkIngressError, ChunkIngressError, ChunkIngressMessage, ChunkIngressSource,
        CriticalChunkIngressError,
    };
    use crate::services::ServiceSenders;
    use irys_database::db::DatabaseProviderCacheExt as _;
    use irys_database::{
        DatabaseProvider, DatabaseProviderTestExt as _, cache_data_root,
        store_external_ingress_proof_checked,
    };
    use irys_domain::{
        BlockTree, BlockTreeReadGuard, ChainSyncState, ChunkType, EpochSnapshot, PeerEvent,
        PeerList, StorageModule, StorageModuleInfo, WriteDataChunkError,
    };
    use irys_testing_utils::{IrysBlockHeaderTestExt as _, TempDirBuilder};
    use irys_types::data_tree::Geometry;
    use irys_types::ingress::{IngressProof, IngressProofV2};
    use irys_types::irys::IrysSigner;
    use irys_types::partition::PartitionAssignment;
    use irys_types::partition_packing::PartitionPacking;
    use irys_types::{
        Base64, ChunkFormat, Config, ConsensusConfig, ConsensusOptions, DataLedger, DataRoot,
        DataTransaction, DataTransactionLedger, H256, IngressRoot, IrysAddress, IrysBlockHeader,
        IrysPeerId, LedgerChunkOffset, LedgerChunkRange, NodeConfig, PackedChunk,
        PartitionChunkOffset, PeerAddress, PeerListItem, PeerScore, ProtocolVersion, ReplicaCount,
        StorageSyncConfig, Traced, TxChunkOffset, UnpackedChunk, ledger_chunk_offset_ii,
        partition_chunk_offset_ie,
    };
    use nodit::interval::ii;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, RwLock};
    use std::time::{Duration, Instant};
    use tokio::sync::mpsc::UnboundedReceiver;

    const WAIT: Duration = Duration::from_secs(5);

    // -------------------------------------------------------------------------
    // Shared compact test harness & builders
    // -------------------------------------------------------------------------

    /// Chunk size 32, one partition per slot, packing iterations 1, chain id 1.
    fn sync_test_node_config(base: &Path, num_chunks: u64) -> NodeConfig {
        NodeConfig {
            consensus: ConsensusOptions::Custom(ConsensusConfig {
                chunk_size: 32,
                num_chunks_in_partition: num_chunks,
                num_chunks_in_recall_range: 2,
                num_partitions_per_slot: ReplicaCount::new(1),
                entropy_packing_iterations: 1,
                chain_id: 1,
                ..ConsensusConfig::testing()
            }),
            base_directory: base.to_path_buf(),
            ..NodeConfig::testing()
        }
    }

    fn test_config(base: &Path, num_chunks: u64) -> Config {
        Config::new_with_random_peer_id(sync_test_node_config(base, num_chunks))
    }

    fn open_db(base: &Path) -> DatabaseProvider {
        DatabaseProvider::for_testing(&base.join("db"), &base.join("db").join("cache")).expect("db")
    }

    fn signed_genesis() -> IrysBlockHeader {
        let mut genesis = IrysBlockHeader::new_mock_header();
        genesis.test_sign();
        genesis
    }

    fn block_tree_guard(consensus: &ConsensusConfig) -> BlockTreeReadGuard {
        let tree = BlockTree::new(&signed_genesis(), consensus.clone());
        BlockTreeReadGuard::new(Arc::new(RwLock::new(tree)))
    }

    fn install_epoch(
        guard: &BlockTreeReadGuard,
        data_pas: &[PartitionAssignment],
        cap_pas: &[PartitionAssignment],
    ) {
        let tip = guard.read().tip;
        let mut tree = guard.write();
        let entry = tree.blocks.get_mut(&tip).expect("genesis entry");
        let mut snapshot = EpochSnapshot::default();
        for &pa in data_pas {
            snapshot
                .partition_assignments
                .data_partitions
                .insert(pa.partition_hash, pa);
        }
        for &pa in cap_pas {
            snapshot
                .partition_assignments
                .capacity_partitions
                .insert(pa.partition_hash, pa);
        }
        entry.epoch_snapshot = Arc::new(snapshot);
    }

    fn make_pa(
        config: &Config,
        ledger: Option<u32>,
        slot: Option<usize>,
        miner: IrysAddress,
        hash: H256,
    ) -> PartitionAssignment {
        PartitionAssignment {
            ledger_id: ledger,
            slot_index: slot,
            miner_address: miner,
            partition_hash: hash,
            packing: PartitionPacking::legacy(&config.consensus),
        }
    }

    fn make_sm(
        config: &Config,
        id: usize,
        num_chunks: u32,
        pa: Option<PartitionAssignment>,
        sub_path: PathBuf,
        pack: bool,
    ) -> Arc<StorageModule> {
        let sm = Arc::new(
            StorageModule::new(
                &StorageModuleInfo {
                    id,
                    partition_assignment: pa,
                    submodules: vec![(partition_chunk_offset_ie!(0, num_chunks), sub_path)],
                },
                config,
            )
            .expect("storage module"),
        );
        if pack {
            sm.pack_with_zeros();
        }
        sm
    }

    fn peer_item(
        peer_id: IrysPeerId,
        mining: IrysAddress,
        api: SocketAddr,
        last_seen: u64,
    ) -> PeerListItem {
        PeerListItem {
            peer_id,
            mining_address: mining,
            address: PeerAddress {
                gossip: api,
                api,
                ..Default::default()
            },
            reputation_score: PeerScore::new(PeerScore::INITIAL),
            is_online: true,
            protocol_version: ProtocolVersion::V2,
            last_seen,
            ..Default::default()
        }
    }

    fn local_peer(mining: IrysAddress, port: u16) -> PeerListItem {
        peer_item(
            IrysPeerId::from(mining),
            mining,
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port),
            0,
        )
    }

    fn mock_fetcher_factory() -> ChunkFetcherFactory {
        Box::new(|ledger_id| {
            Arc::new(MockChunkFetcher::new(
                usize::try_from(ledger_id).expect("ledger ID fits usize"),
            ))
        })
    }

    fn new_inner(
        base: &Path,
        config: Config,
        modules: Vec<Arc<StorageModule>>,
        peers: Vec<PeerListItem>,
        data_pas: &[PartitionAssignment],
        cap_pas: &[PartitionAssignment],
        factory: ChunkFetcherFactory,
    ) -> (
        DataSyncServiceInner,
        crate::services::ServiceReceivers,
        BlockTreeReadGuard,
        PeerList,
    ) {
        let (service_senders, receivers) = ServiceSenders::new();
        let peer_list = PeerList::from_peers(
            peers,
            service_senders.peer_network.clone(),
            &config,
            tokio::sync::broadcast::channel(8).0,
        )
        .expect("peer list");
        let guard = block_tree_guard(&config.consensus);
        if !data_pas.is_empty() || !cap_pas.is_empty() {
            install_epoch(&guard, data_pas, cap_pas);
        }
        let inner = DataSyncServiceInner::new(
            guard.clone(),
            Arc::new(RwLock::new(modules)),
            peer_list.clone(),
            open_db(base),
            factory,
            service_senders,
            config,
            tokio::runtime::Handle::current(),
            ChainSyncState::new(false, false),
        );
        (inner, receivers, guard, peer_list)
    }

    fn signed_tx(config: &Config, data: Vec<u8>) -> DataTransaction {
        let signer = IrysSigner::random_signer(&config.consensus);
        let tx = signer
            .create_transaction(data, H256::zero())
            .expect("create tx");
        signer.sign_transaction(tx).expect("sign tx")
    }

    fn index_tx_at(
        sm: &StorageModule,
        config: &Config,
        tx: &DataTransaction,
        ledger: DataLedger,
        start: u64,
        end: u64,
        height: u64,
        size_override: Option<u64>,
    ) {
        // The path leaf must name this module's ledger, not the header default.
        let mut header = tx.header.clone();
        header.ledger_id = u32::from(ledger);
        if let Some(size) = size_override {
            header.data_size = size;
        }
        let (_root, proofs) = DataTransactionLedger::merklize_tx_root(
            header.ledger_id,
            std::slice::from_ref(&header),
            config.consensus.chunk_size,
        )
        .unwrap();
        sm.index_transaction_data(
            &header,
            &proofs[0].proof,
            LedgerChunkRange(ledger_chunk_offset_ii!(start, end)),
            height,
            ledger,
        )
        .expect("index tx");
    }

    fn insert_request(
        inner: &mut DataSyncServiceInner,
        sm_id: usize,
        offset: u32,
        state: ChunkRequestState,
        expected_placement: Option<(DataRoot, TxChunkOffset, u64)>,
    ) {
        inner
            .chunk_orchestrators
            .get_mut(&sm_id)
            .expect("orchestrator")
            .chunk_requests
            .insert(
                PartitionChunkOffset::from(offset),
                ChunkRequest {
                    excluded: Default::default(),
                    request_state: state,
                    attempt_count: 1,
                    retry_round: 0,
                    ready_since: Instant::now(),
                    local_cache_miss: false,
                    local_miss_retry_at: None,
                    body_in_ingress: false,
                    expected_placement,
                    deferred_peer_retry_at: None,
                },
            );
    }

    fn mark_requested(
        inner: &mut DataSyncServiceInner,
        sm_id: usize,
        offset: PartitionChunkOffset,
        peer: IrysAddress,
    ) {
        let expected_placement =
            storage_module_by_id(&inner.storage_modules.read().unwrap(), sm_id)
                .and_then(|sm| DataSyncServiceInner::local_placement_in(&sm, offset));
        insert_request(
            inner,
            sm_id,
            *offset,
            ChunkRequestState::Requested(peer, Instant::now()),
            expected_placement,
        );
    }

    fn add_bandwidth_manager(
        inner: &DataSyncServiceInner,
        peer: IrysAddress,
        api: SocketAddr,
        assignments: Vec<PartitionAssignment>,
        max_concurrency: Option<usize>,
    ) {
        let mut manager = PeerBandwidthManager::new(
            &peer,
            &PeerListItem {
                mining_address: peer,
                address: PeerAddress {
                    api,
                    gossip: api,
                    ..Default::default()
                },
                is_online: true,
                ..Default::default()
            },
            &inner.config,
        );
        manager.partition_assignments = assignments;
        if let Some(max) = max_concurrency {
            manager.set_max_concurrency(max);
        }
        inner
            .active_peer_bandwidth_managers
            .write()
            .unwrap()
            .insert(peer, manager);
    }

    fn peer_health(inner: &DataSyncServiceInner, peer: IrysAddress) -> (u32, u64, f64) {
        let managers = inner.active_peer_bandwidth_managers.read().unwrap();
        let m = &managers[&peer];
        (
            m.stats.consecutive_failures,
            m.stats.total_failures,
            m.stats.health_score(),
        )
    }

    fn peer_slot_counts(inner: &DataSyncServiceInner, peer: IrysAddress) -> (usize, u32, u32, u64) {
        let managers = inner.active_peer_bandwidth_managers.read().unwrap();
        let m = managers.get(&peer).expect("peer bandwidth manager");
        (
            m.stats.active_requests,
            m.stats.available_concurrency(),
            m.stats.consecutive_failures,
            m.stats.total_failures,
        )
    }

    async fn deliver(
        inner: &mut DataSyncServiceInner,
        data_sync_rx: &mut UnboundedReceiver<Traced<DataSyncServiceMessage>>,
        sm_id: usize,
        offset: PartitionChunkOffset,
        peer: IrysAddress,
        chunk: ChunkFormat,
    ) -> eyre::Result<()> {
        inner.on_chunk_completed(sm_id, offset, peer, chunk)?;
        let (msg, _span) = data_sync_rx
            .recv()
            .await
            .expect("ingress result")
            .into_parts();
        let DataSyncServiceMessage::ChunkIngressed {
            storage_module_id,
            chunk_offset,
            peer_address,
            requested_at,
            result,
        } = msg
        else {
            panic!("expected ChunkIngressed");
        };
        inner.on_chunk_ingressed(
            storage_module_id,
            chunk_offset,
            peer_address,
            requested_at,
            result,
        )
    }

    async fn attempt_data_sync_write(
        sm: &StorageModule,
        unpacked: &UnpackedChunk,
        expected_offset: PartitionChunkOffset,
    ) -> DataSyncWriteOutcome {
        match sm.write_data_chunk_queued(unpacked).await {
            Err(WriteDataChunkError::DataRootNotFound) => {
                DataSyncWriteOutcome::MissingDataRootIndex
            }
            Err(e) => DataSyncWriteOutcome::Other(e.to_string()),
            Ok(_) => {
                if matches!(sm.get_chunk_type(&expected_offset), Some(ChunkType::Data)) {
                    if sm.is_data_chunk_durable_at(expected_offset) {
                        DataSyncWriteOutcome::AlreadyDurable
                    } else {
                        DataSyncWriteOutcome::AwaitingDurability
                    }
                } else if matches!(
                    sm.collect_data_root_infos(
                        unpacked.data_commitment(&sm.config.data_tree_geometry())
                    ),
                    Ok(infos) if infos.0.is_empty()
                ) {
                    DataSyncWriteOutcome::MissingDataRootIndex
                } else {
                    DataSyncWriteOutcome::NoWriteableOffset
                }
            }
        }
    }

    // -------------------------------------------------------------------------
    // Packed path, scheduler fairness & peer-event channel checks
    // -------------------------------------------------------------------------

    #[test]
    fn packed_path_rejects_rewritten_index_and_oversized_path_before_hashing() {
        let geometry = Geometry::TESTING;
        let data = vec![7_u8; 32];
        let tree = irys_data_tree::DataTree::from_bytes(geometry, &data).expect("one chunk");
        let proof = tree.chunk_proof(0).expect("chunk 0").into_bytes();
        let root = DataRoot(H256(*tree.data_root().as_bytes()));

        reject_unopened_packed_path(&geometry, root, 32, TxChunkOffset::from(0), &proof)
            .expect("the honest path opens chunk 0");

        let mut forged = proof;
        forged[..4].copy_from_slice(&1_u32.to_be_bytes());
        let err = reject_unopened_packed_path(&geometry, root, 32, TxChunkOffset::from(0), &forged)
            .expect_err("rewritten embedded index fails");
        assert!(err.contains("before unpack"), "{err}");

        let max_len = irys_data_tree::max_chunk_path_len();
        assert_eq!(max_len, 1060);
        let expected_len = irys_data_tree::CHUNK_ROOT_ITEM_SIZE;
        let oversized = vec![0_u8; max_len + irys_data_tree::HASH_SIZE];
        let err =
            reject_unopened_packed_path(&geometry, root, 32, TxChunkOffset::from(0), &oversized)
                .expect_err("oversized path fails");
        assert_eq!(
            err,
            format!(
                "peer chunk data path failed before unpack: proof length {} does not match {expected_len}",
                oversized.len()
            )
        );
        let commitment = irys_types::data_tree::data_commitment(&geometry, root, 32);
        assert_eq!(
            irys_types::data_tree::verify_data_chunk(
                &geometry,
                commitment,
                32,
                TxChunkOffset::from(0),
                &data,
                &oversized,
            ),
            Err(irys_data_tree::VerifyError::InvalidProofLength {
                expected: expected_len,
                actual: oversized.len(),
            })
        );
    }

    #[test]
    fn scheduler_fairness_prioritizes_term_rotates_and_alternates_refill() {
        let run = |term: &mut [u8], publish: &mut [u8], tc: usize, pc: usize, mut budget: usize| {
            let mut order = Vec::new();
            let cursors = dispatch_term_then_publish(term, publish, tc, pc, |id| {
                if budget == 0 {
                    return false;
                }
                budget -= 1;
                order.push(id);
                true
            });
            (order, cursors)
        };

        // 1 Submit + 3 Publish with 3 permits: Submit must not wait behind Publish.
        let (order, _) = run(&mut [1], &mut [0, 2, 3], 0, 0, 3);
        assert_eq!(order, vec![1, 0, 2]);
        assert!(!order.contains(&3));

        // Two term ledgers rotate fairly ahead of Publish across consecutive ticks.
        let (order1, (nt, np)) = run(&mut [1, 4], &mut [0], 0, 0, 3);
        assert_eq!((order1, nt, np), (vec![1, 4, 0], 1, 0));
        let (order2, _) = run(&mut [1, 4], &mut [0], nt, np, 3);
        assert_eq!(order2, vec![4, 1, 0]);

        // Each pass gives every module one dispatch (no term monopoly).
        assert_eq!(run(&mut [1, 4], &mut [0], 0, 0, 5).0, vec![1, 4, 0, 1, 4]);

        // Publish still dispatches when three term modules share a budget of 10.
        assert_eq!(
            run(&mut [1, 2, 3], &mut [0], 0, 0, 10).0,
            vec![1, 2, 3, 0, 1, 2, 3, 0, 1, 2]
        );

        // Release refill alternates between term and Publish while term work is endless.
        let mut last_was_term = false;
        let mut refill_order = Vec::new();
        for _ in 0..4 {
            let mut budget = 1_usize;
            last_was_term = dispatch_refill(&[1_u8, 2], &[0_u8], last_was_term, |id| {
                if budget == 0 {
                    return false;
                }
                budget -= 1;
                refill_order.push(id);
                true
            })
            .expect("a module accepted the slot");
        }
        assert_eq!(refill_order, vec![1, 0, 1, 0]);
    }

    #[tokio::test]
    async fn peer_event_channel_closed_stops_and_lagged_continues() {
        assert!(matches!(
            peer_event_channel_fault(tokio::sync::broadcast::error::RecvError::Lagged(3)),
            PeerEventChannelFault::Lagged
        ));

        let tmp = TempDirBuilder::new().with_tracing().build();
        let config = test_config(tmp.path(), 4);
        let (inner, _, _, _) = new_inner(
            tmp.path(),
            config,
            Vec::new(),
            Vec::new(),
            &[],
            &[],
            mock_fetcher_factory(),
        );
        let (msg_tx, msg_rx) = tokio::sync::mpsc::unbounded_channel();
        let (shutdown_tx, shutdown_rx) = reth::tasks::shutdown::signal();
        let (peer_tx, mut peer_rx) = tokio::sync::broadcast::channel(1);
        drop(peer_tx);
        let mut service = DataSyncService {
            shutdown: shutdown_rx,
            msg_rx,
            inner,
        };

        // Keep msg_tx and shutdown_tx alive so only the closed broadcast exits the loop.
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let started = Instant::now();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
                .expect("runtime");
            let _ = done_tx.send(runtime.block_on(service.run_until_stopped(&mut peer_rx)));
        });
        let report = done_rx.recv_timeout(Duration::from_millis(500));
        let elapsed = started.elapsed();
        drop(msg_tx);
        drop(shutdown_tx);
        match report {
            Ok(Ok(())) => {}
            Ok(Err(err)) => panic!("closed peer-event channel stopped with an error: {err:#}"),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                eprintln!("closed peer-event channel did not stop the service");
                std::process::exit(101);
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                panic!("service thread ended without a result");
            }
        }
        assert!(elapsed < Duration::from_millis(500), "elapsed {elapsed:?}");
    }

    // -------------------------------------------------------------------------
    // Delivery pipeline & ingress handoff tests
    // -------------------------------------------------------------------------

    fn capacity_assignment(
        partition_hash: H256,
        miner_address: IrysAddress,
        iterations: u32,
    ) -> PartitionAssignment {
        PartitionAssignment {
            partition_hash,
            miner_address,
            ledger_id: None,
            slot_index: None,
            packing: PartitionPacking::Sha256Matrix { iterations },
        }
    }

    fn pipeline_for(
        unpack_permits: usize,
        chunk_size: u64,
        cap_pa: PartitionAssignment,
    ) -> DeliveryPipeline {
        let (service_senders, _receivers) = ServiceSenders::new();
        let guard = block_tree_guard(&ConsensusConfig::testing());
        install_epoch(&guard, &[], &[cap_pa]);
        DeliveryPipeline {
            service_senders,
            unpack_permits: Arc::new(tokio::sync::Semaphore::new(unpack_permits)),
            ingress_permits: Arc::new(tokio::sync::Semaphore::new(1)),
            held_bodies: Arc::default(),
            data_tree_geometry: Geometry::new(chunk_size, 1).expect("valid test geometry"),
            chain_id: 7,
            block_tree: guard,
            chain_sync_state: ChainSyncState::new(false, false),
            timeout: WAIT,
        }
    }

    fn default_pipeline(unpack_permits: usize, chunk_size: u64) -> DeliveryPipeline {
        pipeline_for(
            unpack_permits,
            chunk_size,
            capacity_assignment(
                H256::repeat_byte(0x21),
                IrysAddress::from([3_u8; 20]),
                1_000,
            ),
        )
    }

    fn test_packed_chunk(data: &[u8], chunk_size: usize) -> PackedChunk {
        let packing_address = IrysAddress::from([3_u8; 20]);
        let partition_hash = H256::repeat_byte(0x21);
        let partition_offset = PartitionChunkOffset::from(5_u32);
        let mut entropy = Vec::with_capacity(chunk_size);
        irys_packing::capacity_single::compute_entropy_chunk(
            packing_address,
            u64::from(*partition_offset),
            partition_hash.0,
            1_000,
            chunk_size,
            &mut entropy,
            7,
        );
        let geometry = Geometry::new(chunk_size as u64, 1).expect("one segment per chunk");
        let tree = irys_data_tree::DataTree::from_bytes(geometry, data).expect("test data tree");
        PackedChunk {
            data_root: DataRoot(H256(*tree.data_root().as_bytes())),
            data_size: u64::try_from(data.len()).expect("data length"),
            data_path: Base64(tree.chunk_proof(0).expect("chunk 0").into_bytes()),
            bytes: Base64(
                irys_packing::packing_xor_vec_u8(entropy, data).expect("data fits entropy"),
            ),
            tx_offset: TxChunkOffset::from(0_u32),
            packing_address,
            partition_offset,
            partition_hash,
            packing: PartitionPacking::Sha256Matrix { iterations: 1_000 },
        }
    }

    fn mismatched_packed_chunk() -> PackedChunk {
        PackedChunk {
            partition_hash: H256::repeat_byte(0x44),
            packing_address: IrysAddress::repeat_byte(0xA1),
            bytes: Base64(vec![1_u8; 32]),
            data_size: 32,
            ..PackedChunk::for_test(PartitionPacking::Sha256Matrix {
                iterations: u32::MAX,
            })
        }
    }

    #[tokio::test]
    async fn delivery_settle_oversize_and_handoff_fault_classification() {
        // Panic and timeout both settle to DeliveryError::Local (non-peer-fault).
        let panicked = settle_delivery(
            async {
                if true {
                    panic!("injected delivery panic");
                }
                Err(DeliveryError::Local("unreachable".into()))
            },
            WAIT,
        )
        .await;
        assert!(
            matches!(&panicked, Err(DeliveryError::Local(m)) if m.contains("delivery task panicked: injected delivery panic")),
            "{panicked:?}"
        );

        let timed_out = settle_delivery(
            std::future::pending::<Result<UnpackedChunk, DeliveryError>>(),
            Duration::from_millis(10),
        )
        .await;
        assert!(
            matches!(&timed_out, Err(DeliveryError::Local(m)) if m.contains("longer than")),
            "{timed_out:?}"
        );
        assert!(!DeliveryError::Local("timeout".into()).is_peer_fault());

        // Oversized packed and unpacked bodies are peer faults rejected before unpack.
        let mut oversized_packed = test_packed_chunk(&[0_u8; 64], 64);
        oversized_packed.bytes.0.push(0);
        let err = unpack_off_loop(
            ChunkFormat::Packed(oversized_packed),
            None,
            &default_pipeline(1, 64),
        )
        .await
        .expect_err("oversized packed body rejected");
        assert!(matches!(err, DeliveryError::InvalidBody(_)) && err.is_peer_fault());

        let oversized_unpacked = UnpackedChunk {
            bytes: Base64(vec![0_u8; 65]),
            ..UnpackedChunk::default()
        };
        let err = unpack_off_loop(
            ChunkFormat::Unpacked(oversized_unpacked),
            None,
            &default_pipeline(0, 64),
        )
        .await
        .expect_err("oversized unpacked body rejected without needing a permit");
        assert!(matches!(err, DeliveryError::InvalidBody(_)) && err.is_peer_fault());

        // Closed ingress channel fails handoff; live handoff marks ChunkIngressSource::Fetched.
        let (senders, receivers) = ServiceSenders::new();
        drop(receivers.chunk_ingress);
        assert!(
            forward_chunk_to_ingress(&senders, UnpackedChunk::default())
                .await
                .is_err()
        );

        let (senders, mut receivers) = ServiceSenders::new();
        let forward = tokio::spawn(async move {
            forward_chunk_to_ingress(&senders, UnpackedChunk::default()).await
        });
        let (msg, _) = receivers.chunk_ingress.recv().await.unwrap().into_parts();
        let ChunkIngressMessage::IngestChunk(_, Some(reply), None, source) = msg else {
            panic!("expected IngestChunk with reply, got {msg:?}");
        };
        assert_eq!(source, ChunkIngressSource::Fetched);
        reply.send(Ok(())).unwrap();
        forward.await.unwrap().unwrap();

        // Only validation failures penalize the source peer.
        assert!(ingress_error_is_invalid_peer_data(
            &ChunkIngressError::Critical(CriticalChunkIngressError::InvalidProof)
        ));
        assert!(!ingress_error_is_invalid_peer_data(
            &ChunkIngressError::Critical(CriticalChunkIngressError::DatabaseError)
        ));
        assert!(!ingress_error_is_invalid_peer_data(
            &ChunkIngressError::Advisory(AdvisoryChunkIngressError::PartialWrite)
        ));
    }

    #[tokio::test]
    async fn pre_unpack_checks_reject_packing_placement_and_path_before_permit() {
        let pipe_mismatched = pipeline_for(
            0,
            32,
            capacity_assignment(H256::repeat_byte(0x44), IrysAddress::repeat_byte(0xA1), 3),
        );

        // 1. Wrong packing iterations rejected inside timeout without a permit.
        let err = tokio::time::timeout(
            super::DELIVERY_TIMEOUT,
            unpack_off_loop(
                ChunkFormat::Packed(mismatched_packed_chunk()),
                None,
                &pipe_mismatched,
            ),
        )
        .await
        .expect("packing check returns before unpack")
        .expect_err("wrong packing rejected");
        let DeliveryError::InvalidBody(msg) = err else {
            panic!("expected InvalidBody, got {err:?}");
        };
        assert!(
            msg.contains("chunk packing Sha256Matrix { iterations: 4294967295 }")
                && msg.contains("assignment packing Sha256Matrix { iterations: 3 }"),
            "{msg}"
        );

        // 2. Wrong packing + placement mismatch: packing check runs first.
        let wrong_placement = Some((
            DataRoot(H256::repeat_byte(0x99)),
            TxChunkOffset::from(1),
            64,
        ));
        let err = tokio::time::timeout(
            Duration::from_secs(2),
            unpack_off_loop(
                ChunkFormat::Packed(mismatched_packed_chunk()),
                wrong_placement,
                &pipe_mismatched,
            ),
        )
        .await
        .expect("packing check returns before permit")
        .expect_err("packing checked before placement");
        assert!(
            matches!(&err, DeliveryError::InvalidBody(m) if m.contains("assignment packing")),
            "{err:?}"
        );

        // 3. Valid packing for another placement -> PlacementMismatch before permit.
        let packed = test_packed_chunk(&[7_u8; 32], 32);
        let pipe_zero = default_pipeline(0, 32);
        let other = Some((
            DataRoot(H256::repeat_byte(0x99)),
            packed.tx_offset,
            packed.data_size,
        ));
        let res = tokio::time::timeout(
            Duration::from_secs(2),
            unpack_off_loop(ChunkFormat::Packed(packed.clone()), other, &pipe_zero),
        )
        .await
        .expect("placement mismatch returns before permit");
        assert!(
            matches!(res, Err(DeliveryError::PlacementMismatch { .. })),
            "{res:?}"
        );

        // 4. Matching placement with a broken data path -> InvalidBody before permit.
        let mut bad_path = packed;
        bad_path.data_path.0[4] ^= 1;
        let same = Some((bad_path.data_root, bad_path.tx_offset, bad_path.data_size));
        let res = tokio::time::timeout(
            Duration::from_secs(2),
            unpack_off_loop(ChunkFormat::Packed(bad_path), same, &pipe_zero),
        )
        .await
        .expect("bad path returns before permit");
        assert!(
            matches!(&res, Err(DeliveryError::InvalidBody(m)) if m.contains("before unpack")),
            "{res:?}"
        );
    }

    #[tokio::test]
    async fn packed_body_is_unpacked_off_the_loop_under_the_permit_bound() {
        let chunk_size = 64_usize;
        let data: Vec<u8> = (0..chunk_size as u8).collect();
        let packed = test_packed_chunk(&data, chunk_size);
        let blocked = default_pipeline(0, chunk_size as u64);
        let permits = Arc::clone(&blocked.unpack_permits);
        let waiting = tokio::spawn({
            let packed = packed.clone();
            async move { unpack_off_loop(ChunkFormat::Packed(packed), None, &blocked).await }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!waiting.is_finished(), "no permit, so no unpack");
        permits.add_permits(1);
        let unpacked = tokio::time::timeout(WAIT, waiting)
            .await
            .expect("permit lets unpack run")
            .expect("task")
            .expect("unpack");
        assert_eq!(unpacked.bytes.0, data);
        assert_eq!(unpacked.data_root, packed.data_root);
        assert_eq!(unpacked.data_path, packed.data_path);
        assert_eq!(permits.available_permits(), 1);

        let already = UnpackedChunk {
            bytes: Base64(data),
            ..UnpackedChunk::default()
        };
        let passed = unpack_off_loop(
            ChunkFormat::Unpacked(already.clone()),
            None,
            &default_pipeline(0, chunk_size as u64),
        )
        .await
        .expect("unpacked body needs no permit");
        assert_eq!(passed, already);
    }

    // -------------------------------------------------------------------------
    // Storage module lookup, write outcome, signer-peer & residual scan tests
    // -------------------------------------------------------------------------

    #[test]
    fn storage_module_by_id_ignores_vec_index() {
        let tmp = TempDirBuilder::new().with_tracing().build();
        let sm_for = |id: usize, ledger: DataLedger| {
            let cfg = test_config(&tmp.path().join(format!("sm-{id}")), 4);
            let pa = make_pa(
                &cfg,
                Some(ledger.into()),
                Some(0),
                IrysAddress::from([1; 20]),
                H256::random(),
            );
            make_sm(&cfg, id, 4, Some(pa), "chunks".into(), false)
        };
        let modules = vec![
            sm_for(0, DataLedger::Publish),
            sm_for(1, DataLedger::Submit),
            sm_for(7, DataLedger::OneYear),
            sm_for(6, DataLedger::ThirtyDay),
        ];

        for id in [0, 1, 7, 6] {
            assert_eq!(storage_module_by_id(&modules, id).unwrap().id, id);
        }
        assert!(storage_module_by_id(&modules, 2).is_none());
        assert_eq!(
            storage_module_by_id(&modules, 7)
                .unwrap()
                .partition_assignment()
                .unwrap()
                .ledger_id,
            Some(DataLedger::OneYear.into())
        );
    }

    #[tokio::test]
    async fn attempt_data_sync_write_classifies_missing_index_and_stays_buffered() {
        let tmp = TempDirBuilder::new().with_tracing().build();
        let mut node_config = sync_test_node_config(tmp.path(), 10);
        node_config.storage = StorageSyncConfig {
            num_writes_before_sync: 10,
            max_pending_write_bytes: None,
            entropy_sweep_interval_millis: 0,
            min_durable_interval_ms: 0,
            ..StorageSyncConfig::default()
        };
        let config = Config::new_with_random_peer_id(node_config);
        let pa = make_pa(
            &config,
            Some(DataLedger::Publish.into()),
            Some(0),
            IrysAddress::from([7_u8; 20]),
            H256::random(),
        );
        let sm = make_sm(&config, 0, 10, Some(pa), "chunks".into(), true);
        let offset = PartitionChunkOffset::from(0_u32);

        // Unindexed data_root -> DataRootNotFound / MissingDataRootIndex.
        let unindexed = UnpackedChunk {
            data_root: DataRoot(H256::random()),
            data_size: 32,
            data_path: vec![1, 2, 3, 4].into(),
            bytes: vec![0xcd; 32].into(),
            tx_offset: TxChunkOffset::from(0_u32),
        };
        assert!(matches!(
            sm.write_data_chunk(&unindexed),
            Err(WriteDataChunkError::DataRootNotFound)
        ));
        assert_eq!(
            attempt_data_sync_write(&sm, &unindexed, offset).await,
            DataSyncWriteOutcome::MissingDataRootIndex
        );

        // Indexed chunk writes buffered (AwaitingDurability) without forcing fsync.
        let tx = signed_tx(&config, vec![0xcd; 32]);
        index_tx_at(&sm, &config, &tx, DataLedger::Publish, 0, 0, 0, None);
        let chunk = tx.data_chunks().expect("chunk").remove(0);
        assert_eq!(
            attempt_data_sync_write(&sm, &chunk, offset).await,
            DataSyncWriteOutcome::AwaitingDurability
        );
        assert!(sm.has_pending_writes());
        assert!(!sm.is_data_chunk_durable_at(offset));
    }

    #[tokio::test]
    async fn data_sync_uses_a_signer_only_for_chunks_in_its_range() {
        let tmp = TempDirBuilder::new().with_tracing().build();
        let config = test_config(tmp.path(), 20);
        let assignee = IrysAddress::from([0xAA; 20]);
        let prover = IrysAddress::from([0xBB; 20]);
        let pa = make_pa(
            &config,
            Some(DataLedger::Submit.into()),
            Some(0),
            assignee,
            H256::random(),
        );
        let sm = make_sm(&config, 0, 20, Some(pa), "hdd0".into(), true);

        let tx = signed_tx(&config, vec![7_u8; 64]);
        index_tx_at(&sm, &config, &tx, DataLedger::Submit, 0, 1, 0, None);
        assert!(sm.write_chunk(
            PartitionChunkOffset::from(1),
            vec![9_u8; 32],
            ChunkType::Data,
        ));
        sm.force_sync_pending_chunks().expect("persist chunk 1");

        let (inner, _, _, _) = new_inner(
            tmp.path(),
            config.clone(),
            vec![sm.clone()],
            vec![local_peer(assignee, 9998), local_peer(prover, 9999)],
            &[],
            &[],
            mock_fetcher_factory(),
        );
        add_bandwidth_manager(
            &inner,
            assignee,
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9998),
            vec![pa],
            None,
        );
        assert!(inner.chunk_orchestrators.contains_key(&sm.id));

        let store_range_proof = |chunk_start: u32, chunk_end: u32, cache_root: bool| {
            inner
                .db
                .update_cache_eyre(|wtx| {
                    if cache_root {
                        cache_data_root(wtx, &tx.header, None, &config.data_tree_geometry())?;
                    }
                    let proof = IngressProof::V2(IngressProofV2 {
                        signature: Default::default(),
                        tx_id: tx.header.id,
                        data_root: tx.header.data_root,
                        data_size: tx.header.data_size,
                        chunk_start,
                        chunk_end,
                        ingress_root: IngressRoot(H256::random()),
                        chain_id: config.consensus.chain_id,
                        anchor: H256::zero(),
                    });
                    store_external_ingress_proof_checked(
                        wtx,
                        &proof,
                        prover,
                        &config.data_tree_geometry(),
                        Some(u64::MAX),
                        0,
                        0,
                        |_| Ok(Some(0)),
                    )?;
                    Ok(())
                })
                .expect("store range proof");
        };

        // Prover only proves chunk 1 while the residual hole is chunk 0.
        store_range_proof(1, 2, true);
        assert!(!inner.get_best_available_peers(&sm, 4).contains(&prover));

        // Once prover covers chunk 0, it joins the peer set for the residual hole.
        store_range_proof(0, 1, false);
        assert!(inner.get_best_available_peers(&sm, 4).contains(&prover));
    }

    #[test]
    fn residual_root_scan_skips_high_entropy_span_and_respects_logical_partition_size()
    -> eyre::Result<()> {
        let tmp = TempDirBuilder::new().with_tracing().build();
        let config = test_config(tmp.path(), 4);
        let sm = make_sm(
            &config,
            0,
            4,
            Some(PartitionAssignment::default()),
            "chunks".into(),
            true,
        );
        let tx = signed_tx(&config, vec![7_u8; 32]);
        index_tx_at(&sm, &config, &tx, DataLedger::Publish, 0, 0, 0, None);

        let tail_end = LOW_OFFSET_PROBE_THRESHOLD.saturating_add(100_000_000);
        sm.intervals()
            .write()
            .unwrap()
            .insert_strict(
                ii(
                    PartitionChunkOffset::from(LOW_OFFSET_PROBE_THRESHOLD),
                    PartitionChunkOffset::from(tail_end),
                ),
                ChunkType::Entropy,
            )
            .expect("high entropy span");

        let started = Instant::now();
        let roots = DataSyncServiceInner::residual_data_commitments_for_proof_lookup(&sm);
        let elapsed = started.elapsed();
        assert!(
            roots
                .iter()
                .any(|(c, _)| { *c == tx.header.data_commitment(&config.data_tree_geometry()) })
        );
        assert!(
            elapsed < Duration::from_millis(200),
            "high entropy span took {elapsed:?}"
        );

        // Entropy helpers ignore tail past logical partition_chunks (Fission shrink).
        let dir2 = TempDirBuilder::new().prefix("sync_fission_clamp").build();
        let cfg2 = test_config(dir2.path(), 8);
        let sm2 = make_sm(&cfg2, 0, 8, None, "hdd0".into(), false);
        for offset in 0..4_u32 {
            assert!(sm2.write_chunk(
                PartitionChunkOffset::from(offset),
                vec![1; 32],
                ChunkType::Data
            ));
        }
        for offset in 4..8_u32 {
            assert!(sm2.write_chunk(
                PartitionChunkOffset::from(offset),
                vec![2; 32],
                ChunkType::Entropy
            ));
        }
        sm2.force_sync_pending_chunks()?;
        assert!(storage_module_has_entropy(&sm2));
        assert_eq!(sample_residual_entropy_offsets(&sm2).0, vec![4, 5, 6, 7]);

        sm2.set_partition_chunks(4)?;
        assert!(!storage_module_has_entropy(&sm2));
        assert!(!storage_module_has_entropy_at_or_below(
            &sm2,
            PartitionChunkOffset::from(7)
        ));
        assert_eq!(sample_residual_entropy_offsets(&sm2), (vec![], vec![]));
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Peer chunk validation, delivery routes & packing-miss tests
    // -------------------------------------------------------------------------

    struct RouteHarness {
        inner: DataSyncServiceInner,
        sm: Arc<StorageModule>,
        data_sync_rx: UnboundedReceiver<Traced<DataSyncServiceMessage>>,
        ingested: Arc<AtomicUsize>,
        reject_ingress: Arc<AtomicBool>,
        chunk: UnpackedChunk,
        _tmp: irys_testing_utils::tempfile::TempDir,
    }

    fn route_harness(ledger: DataLedger, index: bool) -> RouteHarness {
        let tmp = TempDirBuilder::new().with_tracing().build();
        let config = test_config(tmp.path(), 4);
        let pa = make_pa(
            &config,
            Some(ledger.into()),
            Some(0),
            IrysAddress::from([1_u8; 20]),
            H256::random(),
        );
        let sm = make_sm(&config, 0, 4, Some(pa), "chunks".into(), true);
        let tx = signed_tx(&config, vec![3_u8; 32]);
        let chunk = tx.data_chunks().expect("chunk").remove(0);
        if index {
            index_tx_at(&sm, &config, &tx, ledger, 0, 0, 0, None);
        }

        let (inner, mut receivers, _, _) = new_inner(
            tmp.path(),
            config,
            vec![sm.clone()],
            Vec::new(),
            &[],
            &[],
            mock_fetcher_factory(),
        );
        let ingested = Arc::new(AtomicUsize::new(0));
        let reject_ingress = Arc::new(AtomicBool::new(false));
        let counter = Arc::clone(&ingested);
        let reject = Arc::clone(&reject_ingress);
        tokio::spawn(async move {
            while let Some(traced) = receivers.chunk_ingress.recv().await {
                if let ChunkIngressMessage::IngestChunk(_, Some(reply), ..) = traced.into_parts().0
                {
                    counter.fetch_add(1, Ordering::SeqCst);
                    let res = if reject.load(Ordering::SeqCst) {
                        Err(ChunkIngressError::Advisory(
                            AdvisoryChunkIngressError::NoLocalPlacement,
                        ))
                    } else {
                        Ok(())
                    };
                    let _ = reply.send(res);
                }
            }
        });
        RouteHarness {
            inner,
            sm,
            data_sync_rx: receivers.data_sync,
            ingested,
            reject_ingress,
            chunk,
            _tmp: tmp,
        }
    }

    #[tokio::test]
    async fn peer_body_validation_rejects_bad_bytes_foreign_root_and_other_size() {
        let offset0 = PartitionChunkOffset::from(0_u32);
        let offset1 = PartitionChunkOffset::from(1_u32);
        let peer = IrysAddress::from([9_u8; 20]);

        // 1. Short body and mismatched bytes fail before enqueue; good chunk persists.
        {
            let mut h = route_harness(DataLedger::Publish, true);
            for (bad, expected_substrs) in [
                (
                    UnpackedChunk {
                        bytes: Base64(vec![7_u8; 4]),
                        ..h.chunk.clone()
                    },
                    &["data path", "length"][..],
                ),
                (
                    UnpackedChunk {
                        bytes: Base64(vec![0_u8; 32]),
                        ..h.chunk.clone()
                    },
                    &["proven chunk root"][..],
                ),
            ] {
                mark_requested(&mut h.inner, h.sm.id, offset0, peer);
                let err = deliver(
                    &mut h.inner,
                    &mut h.data_sync_rx,
                    h.sm.id,
                    offset0,
                    peer,
                    ChunkFormat::Unpacked(bad),
                )
                .await
                .expect_err("bad body rejected");
                assert!(
                    expected_substrs.iter().any(|s| err.to_string().contains(s)),
                    "{err}"
                );
                assert!(!h.sm.is_data_write_pending_at(offset0));
                assert_eq!(h.sm.get_chunk_type(&offset0), Some(ChunkType::Entropy));
                assert!(
                    h.inner.chunk_orchestrators[&h.sm.id].chunk_requests[&offset0]
                        .excluded
                        .contains(&peer)
                );
            }

            mark_requested(&mut h.inner, h.sm.id, offset0, peer);
            deliver(
                &mut h.inner,
                &mut h.data_sync_rx,
                h.sm.id,
                offset0,
                peer,
                ChunkFormat::Unpacked(h.chunk.clone()),
            )
            .await
            .expect("matching chunk stored");
            h.sm.pump_entropy_reads();
            h.sm.force_sync_pending_chunks().expect("durable");
            assert!(h.sm.is_data_chunk_durable_at(offset0));
            assert_eq!(h.sm.get_chunk_type(&offset0), Some(ChunkType::Data));
        }

        // 2. Foreign self-consistent chunk (for offset 1) does not fill offset 0 or block it.
        {
            let mut h = route_harness(DataLedger::Publish, true);
            let foreign_tx = signed_tx(&h.inner.config, vec![2_u8; 32]);
            index_tx_at(
                &h.sm,
                &h.inner.config,
                &foreign_tx,
                DataLedger::Publish,
                1,
                1,
                0,
                None,
            );
            let foreign = foreign_tx.data_chunks().expect("foreign").remove(0);
            mark_requested(&mut h.inner, h.sm.id, offset0, peer);
            let err = deliver(
                &mut h.inner,
                &mut h.data_sync_rx,
                h.sm.id,
                offset0,
                peer,
                ChunkFormat::Unpacked(foreign),
            )
            .await
            .expect_err("foreign chunk rejected");
            assert!(
                err.to_string().contains("data commitment")
                    || err.to_string().contains("tx_offset"),
                "{err}"
            );
            assert_eq!(h.sm.get_chunk_type(&offset0), Some(ChunkType::Entropy));
            assert_eq!(h.sm.get_chunk_type(&offset1), Some(ChunkType::Entropy));
            assert!(!h.sm.is_data_write_pending_at(offset0));
            assert!(!h.sm.is_data_write_pending_at(offset1));
            let req = &h.inner.chunk_orchestrators[&h.sm.id].chunk_requests[&offset0];
            assert!(req.excluded.contains(&peer));
            assert!(!matches!(req.request_state, ChunkRequestState::Blocked(_)));
        }

        // 3. Same root & tx_offset under another data_size is rejected on Submit before ingress.
        {
            let mut h = route_harness(DataLedger::Submit, false);
            let delivered_tx = signed_tx(&h.inner.config, vec![1_u8; 64]);
            index_tx_at(
                &h.sm,
                &h.inner.config,
                &delivered_tx,
                DataLedger::Submit,
                0,
                2,
                0,
                Some(96),
            );
            let delivered = delivered_tx.data_chunks().expect("chunks").remove(0);
            let (placed_commitment, placed_root, placed_tx_offset) =
                h.sm.data_root_and_tx_offset_at(offset0)
                    .unwrap()
                    .expect("indexed");
            assert_eq!(
                (delivered.data_root, delivered.tx_offset),
                (placed_root, placed_tx_offset)
            );
            assert_ne!(
                delivered.data_commitment(&h.inner.config.data_tree_geometry()),
                placed_commitment
            );

            mark_requested(&mut h.inner, h.sm.id, offset0, peer);
            let err = deliver(
                &mut h.inner,
                &mut h.data_sync_rx,
                h.sm.id,
                offset0,
                peer,
                ChunkFormat::Unpacked(delivered),
            )
            .await
            .expect_err("other-size chunk rejected");
            assert!(err.to_string().contains("data_size"), "{err}");
            assert_eq!(h.sm.get_chunk_type(&offset0), Some(ChunkType::Entropy));
            assert!(!h.sm.is_data_write_pending_at(offset0));
            let req = &h.inner.chunk_orchestrators[&h.sm.id].chunk_requests[&offset0];
            assert!(req.excluded.contains(&peer));
            assert!(!matches!(req.request_state, ChunkRequestState::Blocked(_)));
        }
    }

    #[tokio::test]
    async fn delivery_route_follows_ledger_placement_and_rejects_mismatches() {
        let offset = PartitionChunkOffset::from(0_u32);
        let peer = IrysAddress::from([9_u8; 20]);

        // Route selection: Publish/OneYear/ThirtyDay w/ placement -> Direct; Submit & unplaced -> Ingress.
        for ledger in [
            DataLedger::Publish,
            DataLedger::OneYear,
            DataLedger::ThirtyDay,
        ] {
            let h = route_harness(ledger, true);
            let expected = DataSyncServiceInner::local_placement_in(&h.sm, offset);
            assert_eq!(
                expected,
                Some((
                    DataRoot(h.chunk.data_root.0),
                    h.chunk.tx_offset,
                    h.chunk.data_size
                ))
            );
            assert_eq!(h.inner.delivery_route(h.sm.id, true), DeliveryRoute::Direct);
        }
        let submit = route_harness(DataLedger::Submit, true);
        assert_eq!(
            submit.inner.delivery_route(submit.sm.id, true),
            DeliveryRoute::Ingress
        );
        let unplaced = route_harness(DataLedger::ThirtyDay, false);
        assert_eq!(
            unplaced.inner.delivery_route(unplaced.sm.id, false),
            DeliveryRoute::Ingress
        );

        // ThirtyDay writes directly (0 ingress msgs); Submit goes through ingress (1 ingress msg).
        for (ledger, expected_ingress) in [(DataLedger::ThirtyDay, 0), (DataLedger::Submit, 1)] {
            let mut h = route_harness(ledger, true);
            mark_requested(&mut h.inner, h.sm.id, offset, peer);
            deliver(
                &mut h.inner,
                &mut h.data_sync_rx,
                h.sm.id,
                offset,
                peer,
                ChunkFormat::Unpacked(h.chunk.clone()),
            )
            .await
            .unwrap_or_else(|e| panic!("{ledger:?}: {e}"));
            assert!(h.sm.is_data_write_pending_at(offset));
            assert_eq!(h.ingested.load(Ordering::SeqCst), expected_ingress);
        }

        // Ingress route rejects commitment and tx_offset mismatches before reaching ingress.
        for mismatch in ["commitment", "tx_offset"] {
            let mut h = route_harness(DataLedger::Submit, true);
            let wrong = if mismatch == "commitment" {
                signed_tx(&h.inner.config, vec![4_u8; 32])
                    .data_chunks()
                    .unwrap()
                    .remove(0)
            } else {
                UnpackedChunk {
                    tx_offset: TxChunkOffset::from(1),
                    ..h.chunk.clone()
                }
            };
            mark_requested(&mut h.inner, h.sm.id, offset, peer);
            let err = deliver(
                &mut h.inner,
                &mut h.data_sync_rx,
                h.sm.id,
                offset,
                peer,
                ChunkFormat::Unpacked(wrong),
            )
            .await
            .unwrap_err();
            assert!(err.to_string().contains("does not match"), "{err}");
            assert_eq!(h.ingested.load(Ordering::SeqCst), 0);
            assert!(!h.sm.is_data_write_pending_at(offset));
            assert!(
                h.inner.chunk_orchestrators[&h.sm.id].chunk_requests[&offset]
                    .excluded
                    .contains(&peer)
            );
        }

        // Direct route rejects data_size mismatch and bad bytes without touching ingress.
        let mut h = route_harness(DataLedger::ThirtyDay, true);
        for (bad, expected) in [
            (
                UnpackedChunk {
                    data_size: h.chunk.data_size + 1,
                    ..h.chunk.clone()
                },
                "data_size",
            ),
            (
                UnpackedChunk {
                    bytes: Base64(vec![0_u8; 32]),
                    ..h.chunk.clone()
                },
                "proven chunk root",
            ),
        ] {
            mark_requested(&mut h.inner, h.sm.id, offset, peer);
            let err = deliver(
                &mut h.inner,
                &mut h.data_sync_rx,
                h.sm.id,
                offset,
                peer,
                ChunkFormat::Unpacked(bad),
            )
            .await
            .unwrap_err();
            assert!(err.to_string().contains(expected), "{err}");
            assert!(!h.sm.is_data_write_pending_at(offset));
            assert!(
                h.inner.chunk_orchestrators[&h.sm.id].chunk_requests[&offset]
                    .excluded
                    .contains(&peer)
            );
        }
        assert_eq!(h.ingested.load(Ordering::SeqCst), 0);
    }

    /// W4-D2 typed `NoLocalPlacement`: blocks unindexed offset without crediting
    /// or blaming the peer, and on a 1-slot peered orchestrator advances refill
    /// to offset 1 instead of spinning on offset 0.
    #[tokio::test]
    async fn missing_local_placement_blocks_without_credit_or_refill_spin() {
        let offset0 = PartitionChunkOffset::from(0_u32);
        let offset1 = PartitionChunkOffset::from(1_u32);

        // Phase 1: unpeered credit/error/exclusion check.
        {
            let peer = IrysAddress::from([9_u8; 20]);
            let mut h = route_harness(DataLedger::Submit, false);
            add_bandwidth_manager(
                &h.inner,
                peer,
                SocketAddr::from(([127, 0, 0, 1], 9)),
                vec![],
                None,
            );
            h.reject_ingress.store(true, Ordering::SeqCst);
            mark_requested(&mut h.inner, h.sm.id, offset0, peer);

            let error = deliver(
                &mut h.inner,
                &mut h.data_sync_rx,
                h.sm.id,
                offset0,
                peer,
                ChunkFormat::Unpacked(h.chunk.clone()),
            )
            .await
            .expect_err("ingress rejected fetched body");
            assert!(matches!(
                error.downcast_ref::<DeliveryError>(),
                Some(DeliveryError::Ingress(ChunkIngressError::Advisory(
                    AdvisoryChunkIngressError::NoLocalPlacement
                )))
            ));
            assert_eq!(h.ingested.load(Ordering::SeqCst), 1);
            assert!(!h.sm.is_data_write_pending_at(offset0));
            let req = &h.inner.chunk_orchestrators[&h.sm.id].chunk_requests[&offset0];
            assert!(matches!(
                req.request_state,
                ChunkRequestState::Blocked(ChunkBlockReason::MissingDataRootIndex)
            ));
            assert!(!req.excluded.contains(&peer));
            let peers = h.inner.active_peer_bandwidth_managers.read().unwrap();
            assert_eq!(peers[&peer].stats.short_term_bandwidth_bps(), 0);
            assert_eq!(peers[&peer].stats.consecutive_failures, 0);
        }

        // Phase 2: 1-slot peered orchestrator with refill_on_release advances to offset 1.
        {
            let peer = IrysAddress::from([10_u8; 20]);
            let mut h = route_harness(DataLedger::Submit, false);
            h.inner.refill_on_release = true;
            add_bandwidth_manager(
                &h.inner,
                peer,
                SocketAddr::from(([127, 0, 0, 1], 10)),
                h.sm.partition_assignment().into_iter().collect(),
                Some(1),
            );
            let orch = h.inner.chunk_orchestrators.get_mut(&h.sm.id).unwrap();
            orch.add_peer(peer);
            orch.queue_pending_for_test(offset1);
            mark_requested(&mut h.inner, h.sm.id, offset0, peer);
            h.inner
                .active_peer_bandwidth_managers
                .write()
                .unwrap()
                .get_mut(&peer)
                .unwrap()
                .stats
                .record_request_started();

            h.reject_ingress.store(true, Ordering::SeqCst);
            h.inner
                .on_chunk_completed(
                    h.sm.id,
                    offset0,
                    peer,
                    ChunkFormat::Unpacked(h.chunk.clone()),
                )
                .expect("on_chunk_completed");
            let (msg, _) = tokio::time::timeout(WAIT, h.data_sync_rx.recv())
                .await
                .expect("ChunkIngressed")
                .expect("open")
                .into_parts();
            h.inner.handle_message(msg).await.expect("handle_message");

            let orch = &h.inner.chunk_orchestrators[&h.sm.id];
            assert!(matches!(
                orch.chunk_requests[&offset0].request_state,
                ChunkRequestState::Blocked(ChunkBlockReason::MissingDataRootIndex)
            ));
            assert!(matches!(
                orch.chunk_requests[&offset1].request_state,
                ChunkRequestState::Requested(addr, _) if addr == peer
            ));
        }
    }

    #[tokio::test]
    async fn failed_occupying_write_and_placement_change_during_delivery() {
        let offset = PartitionChunkOffset::from(0_u32);
        let peer = IrysAddress::from([9_u8; 20]);

        // 1. Submit offset left empty by a failed occupying write is still written by data sync.
        {
            let mut h = route_harness(DataLedger::Submit, true);
            h.sm.hold_ingress_after_occupy_for_test();
            let module = Arc::clone(&h.sm);
            let queued = h.chunk.clone();
            let writer = std::thread::spawn(move || module.write_data_chunk(&queued));
            assert!(h.sm.ingress_occupy_hold_arrived_for_test(WAIT));
            assert!(h.sm.has_in_flight_index_for(&h.chunk));
            h.sm.pause_data_writes();
            h.sm.resume_data_writes();
            h.sm.release_ingress_occupy_hold_for_test();
            assert!(matches!(
                writer.join().expect("writer"),
                Err(WriteDataChunkError::WritesPaused)
            ));
            assert!(!h.sm.has_in_flight_index_for(&h.chunk));
            assert!(!h.sm.is_data_write_pending_at(offset));
            assert!(!h.sm.is_data_chunk_durable_at(offset));

            mark_requested(&mut h.inner, h.sm.id, offset, peer);
            deliver(
                &mut h.inner,
                &mut h.data_sync_rx,
                h.sm.id,
                offset,
                peer,
                ChunkFormat::Unpacked(h.chunk.clone()),
            )
            .await
            .expect("data sync stores the body");
            assert_eq!(h.ingested.load(Ordering::SeqCst), 1);
            assert!(h.sm.is_data_write_pending_at(offset));
        }

        // 2. Rollback replaces placement during delivery: requeue without blaming the peer.
        {
            let mut h = route_harness(DataLedger::ThirtyDay, true);
            add_bandwidth_manager(
                &h.inner,
                peer,
                "127.0.0.1:19009".parse().unwrap(),
                vec![],
                None,
            );
            h.inner
                .active_peer_bandwidth_managers
                .write()
                .unwrap()
                .get_mut(&peer)
                .unwrap()
                .stats
                .record_request_started();
            mark_requested(&mut h.inner, h.sm.id, offset, peer);
            let old_placement = DataSyncServiceInner::local_placement_in(&h.sm, offset);

            let replacement_tx = signed_tx(&h.inner.config, vec![8_u8; 32]);
            h.sm.rollback_unassigned_range(
                offset,
                offset,
                &[h.chunk
                    .data_commitment(&h.inner.config.data_tree_geometry())],
            )
            .expect("rollback");
            index_tx_at(
                &h.sm,
                &h.inner.config,
                &replacement_tx,
                DataLedger::ThirtyDay,
                0,
                0,
                1,
                None,
            );
            assert_ne!(
                DataSyncServiceInner::local_placement_in(&h.sm, offset),
                old_placement
            );

            let err = deliver(
                &mut h.inner,
                &mut h.data_sync_rx,
                h.sm.id,
                offset,
                peer,
                ChunkFormat::Unpacked(h.chunk.clone()),
            )
            .await
            .expect_err("body not stored after placement moved");
            assert!(err.to_string().contains("placement"), "{err}");
            let req = &h.inner.chunk_orchestrators[&h.sm.id].chunk_requests[&offset];
            assert!(!req.excluded.contains(&peer));
            assert!(matches!(req.request_state, ChunkRequestState::Pending));
            assert_eq!(peer_health(&h.inner, peer).0, 0);
            assert_eq!(peer_health(&h.inner, peer).1, 0);
        }
    }

    #[rstest::rstest]
    #[case::packing_miss_syncing(true, true)]
    #[case::packing_miss_caught_up(false, true)]
    #[case::data_path_failure_syncing(true, false)]
    #[tokio::test]
    async fn packing_miss_and_data_path_fault_handling(
        #[case] syncing: bool,
        #[case] packed_mismatch: bool,
    ) {
        let tmp = TempDirBuilder::new().with_tracing().build();
        let config = test_config(tmp.path(), 4);
        let pa = make_pa(
            &config,
            Some(DataLedger::Publish.into()),
            Some(0),
            IrysAddress::from([1_u8; 20]),
            H256::random(),
        );
        let sm = make_sm(&config, 0, 4, Some(pa), "chunks".into(), true);
        let cap = capacity_assignment(H256::repeat_byte(0x44), IrysAddress::repeat_byte(0xA1), 3);
        let (mut inner, mut receivers, _, _) = new_inner(
            tmp.path(),
            config,
            vec![sm.clone()],
            Vec::new(),
            &[],
            &[cap],
            mock_fetcher_factory(),
        );
        inner.delivery.chain_sync_state.set_is_syncing(syncing);
        inner.delivery.timeout = Duration::from_secs(2);

        let offset = PartitionChunkOffset::from(0_u32);
        let peer = IrysAddress::from([9_u8; 20]);
        let faulted_peer = IrysAddress::repeat_byte(0xB2);
        add_bandwidth_manager(
            &inner,
            peer,
            SocketAddr::from(([127, 0, 0, 1], 9)),
            vec![],
            None,
        );
        let health_before = peer_health(&inner, peer);
        mark_requested(&mut inner, sm.id, offset, peer);
        if syncing && packed_mismatch {
            let orch = inner.chunk_orchestrators.get_mut(&sm.id).unwrap();
            orch.add_peer(peer);
            orch.add_peer(faulted_peer);
            orch.chunk_requests
                .get_mut(&offset)
                .unwrap()
                .excluded
                .insert(faulted_peer);
        }

        let chunk = if packed_mismatch {
            ChunkFormat::Packed(mismatched_packed_chunk())
        } else {
            ChunkFormat::Unpacked(UnpackedChunk {
                bytes: Base64(vec![1_u8; 4]),
                data_size: 32,
                ..UnpackedChunk::default()
            })
        };
        inner
            .on_chunk_completed(sm.id, offset, peer, chunk)
            .expect("requested");
        let (msg, _) = tokio::time::timeout(Duration::from_secs(2), receivers.data_sync.recv())
            .await
            .expect("returns before unpack")
            .expect("open")
            .into_parts();
        let DataSyncServiceMessage::ChunkIngressed {
            storage_module_id,
            chunk_offset,
            peer_address,
            requested_at,
            result,
        } = msg
        else {
            panic!("expected ChunkIngressed");
        };
        let message = result
            .as_ref()
            .err()
            .map(ToString::to_string)
            .unwrap_or_default();
        let unconfirmed = matches!(result, Err(DeliveryError::UnconfirmedPacking(_)));
        let peer_fault = result
            .as_ref()
            .err()
            .is_some_and(DeliveryError::is_peer_fault);
        let apply = inner.on_chunk_ingressed(
            storage_module_id,
            chunk_offset,
            peer_address,
            requested_at,
            result,
        );

        let req = &inner.chunk_orchestrators[&sm.id].chunk_requests[&offset];
        assert!(req.excluded.contains(&peer));
        assert_eq!(sm.get_chunk_type(&offset), Some(ChunkType::Entropy));
        assert!(!sm.is_data_write_pending_at(offset));

        if syncing && packed_mismatch {
            assert!(unconfirmed && !peer_fault, "{message}");
            assert!(
                message.contains("iterations: 4294967295") && message.contains("iterations: 3")
            );
            apply.expect("unconfirmed packing retry is not an error");
            assert!(matches!(
                req.request_state,
                ChunkRequestState::Delayed { .. }
            ));
            assert!(req.excluded.contains(&faulted_peer));
            assert_eq!(peer_health(&inner, peer), health_before);
        } else {
            assert!(!unconfirmed && peer_fault, "{message}");
            if packed_mismatch {
                assert!(
                    message.contains("iterations: 4294967295") && message.contains("iterations: 3")
                );
            } else {
                assert!(
                    message.contains("data path")
                        || message.contains("length")
                        || message.contains("hash"),
                    "{message}"
                );
            }
            let err = apply.expect_err("peer fault reported");
            assert!(err.to_string().contains("did not accept"), "{err}");
            let health_after = peer_health(&inner, peer);
            assert_eq!(health_after.0, 1);
            assert!(health_after.2 < health_before.2);
        }
    }

    // -------------------------------------------------------------------------
    // Entropy peer sync & bandwidth manager reconciliation tests
    // -------------------------------------------------------------------------

    #[tokio::test]
    async fn new_entropy_interval_syncs_peers_when_the_module_has_none() {
        let tmp = TempDirBuilder::new().with_tracing().build();
        let config = test_config(tmp.path(), 4);
        let assignee = IrysAddress::from([0xA1; 20]);
        let pa = make_pa(
            &config,
            Some(DataLedger::Submit.into()),
            Some(0),
            assignee,
            H256::from([0x31; 32]),
        );
        // Absolute path so clear_assignment rewrites the same packing_params.toml open read.
        let sm = make_sm(&config, 2, 4, Some(pa), tmp.path().join("chunks"), false);
        assert!(sm.get_intervals(ChunkType::Entropy).is_empty());

        let (mut inner, _, _, _) = new_inner(
            tmp.path(),
            config,
            vec![sm.clone()],
            vec![local_peer(assignee, 19091)],
            &[pa],
            &[],
            mock_fetcher_factory(),
        );
        assert!(
            inner
                .active_peer_bandwidth_managers
                .read()
                .unwrap()
                .is_empty()
        );
        assert!(inner.chunk_orchestrators[&sm.id].current_peers.is_empty());

        sm.pack_with_zeros();
        inner.tick().expect("tick");

        let managers = inner.active_peer_bandwidth_managers.read().unwrap();
        assert!(managers[&assignee].partition_assignments.contains(&pa));
        drop(managers);
        assert!(
            inner.chunk_orchestrators[&sm.id]
                .current_peers
                .contains(&assignee)
        );

        // Clearing the assignment before SyncPartitions must not panic peer lookups or frontier.
        sm.clear_assignment(1).expect("clear assignment");
        assert!(inner.get_best_available_peers(&sm, 4).is_empty());
        assert!(
            inner.chunk_orchestrators[&sm.id]
                .get_max_chunk_offset()
                .is_none()
        );
    }

    struct SharedMining {
        inner: DataSyncServiceInner,
        request_log: Arc<RwLock<Vec<(LedgerChunkOffset, SocketAddr)>>>,
        peer_list: PeerList,
        mining: IrysAddress,
        peer_a: IrysPeerId,
        peer_b: IrysPeerId,
        api_a: SocketAddr,
        api_b: SocketAddr,
        sm_id: usize,
        _tmp: irys_testing_utils::tempfile::TempDir,
    }

    impl SharedMining {
        fn open() -> Self {
            let tmp = TempDirBuilder::new().with_tracing().build();
            let config = test_config(tmp.path(), 4);
            let mining = IrysAddress::from([0x11; 20]);
            let api_a = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 1, 0, 1)), 19001);
            let api_b = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 2, 0, 2)), 19002);
            let peer_a = IrysPeerId::from([0xA1; 20]);
            let peer_b = IrysPeerId::from([0xB1; 20]);
            let pa = make_pa(
                &config,
                Some(DataLedger::Submit.into()),
                Some(0),
                mining,
                H256::from([0x44; 32]),
            );
            let sm = make_sm(&config, 7, 4, Some(pa), tmp.path().join("chunks"), true);
            let mock = Arc::new(MockChunkFetcher::new(u32::from(DataLedger::Submit) as usize));
            let request_log = Arc::clone(&mock.request_log);
            let (mut inner, _, _, peer_list) = new_inner(
                tmp.path(),
                config,
                vec![sm],
                Vec::new(),
                &[pa],
                &[],
                Box::new(move |_| mock.clone()),
            );
            // Later insert owns the mining lookup; resync builds the manager on peer_b.
            peer_list.add_or_update_peer(peer_item(peer_a, mining, api_a, 1), true);
            peer_list.add_or_update_peer(peer_item(peer_b, mining, api_b, 2), true);
            inner.synchronize_peers_and_orchestrators();
            assert_eq!(
                peer_list.peer_by_mining_address(&mining).unwrap().peer_id,
                peer_b
            );
            assert_eq!(
                inner.active_peer_bandwidth_managers.read().unwrap()[&mining]
                    .peer_address
                    .api,
                api_b
            );
            Self {
                inner,
                request_log,
                peer_list,
                mining,
                peer_a,
                peer_b,
                api_a,
                api_b,
                sm_id: 7,
                _tmp: tmp,
            }
        }

        fn block_with_empty_answer(&mut self) {
            self.inner
                .chunk_orchestrators
                .get_mut(&self.sm_id)
                .unwrap()
                .assignee_intervals
                .insert_known(self.mining, (0, 3), Vec::new(), Instant::now());
        }

        async fn fetch(&mut self, partition_offset: u32) -> Option<SocketAddr> {
            let before = self.request_log.read().unwrap().len();
            let started = {
                let orch = self.inner.chunk_orchestrators.get_mut(&self.sm_id).unwrap();
                let offset = PartitionChunkOffset::from(partition_offset);
                orch.queue_pending_for_test(offset);
                orch.chunk_requests
                    .get_mut(&offset)
                    .unwrap()
                    .local_cache_miss = true;
                orch.dispatch_next()
            };
            if !started {
                return None;
            }
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            loop {
                let observed = {
                    let log = self.request_log.read().unwrap();
                    (log.len() > before).then(|| log[before].1)
                };
                if observed.is_some() || tokio::time::Instant::now() >= deadline {
                    return observed;
                }
                tokio::task::yield_now().await;
            }
        }
    }

    #[tokio::test]
    async fn bandwidth_manager_reconciles_mining_key_changes_removals_and_resync() {
        // 1. Lookup owner changes mining key -> PeerUpdated path follows surviving peer_a.
        {
            let mut s = SharedMining::open();
            assert_eq!(s.fetch(0).await, Some(s.api_b));
            s.block_with_empty_answer();
            let mut moved = s.peer_list.peer_by_id(&s.peer_b).unwrap();
            moved.mining_address = IrysAddress::from([0x22; 20]);
            s.peer_list.add_or_update_peer(moved, true);
            assert_eq!(
                s.peer_list
                    .peer_by_mining_address(&s.mining)
                    .unwrap()
                    .peer_id,
                s.peer_a
            );
            s.inner.update_orchestrator_peers();
            assert_eq!(s.fetch(1).await, Some(s.api_a));
        }

        // 2. PeerUpdated for a newly assigned key creates its manager and fetches from it.
        {
            let mut s = SharedMining::open();
            let new_mining = IrysAddress::from([0x22; 20]);
            let new_pa = make_pa(
                &s.inner.config,
                Some(DataLedger::Submit.into()),
                Some(0),
                new_mining,
                H256::from([0x45; 32]),
            );
            {
                let tip = s.inner.block_tree.read().tip;
                let mut tree = s.inner.block_tree.write();
                let entry = tree.blocks.get_mut(&tip).unwrap();
                let mut snap = (*entry.epoch_snapshot).clone();
                snap.partition_assignments
                    .data_partitions
                    .insert(new_pa.partition_hash, new_pa);
                entry.epoch_snapshot = Arc::new(snap);
            }
            assert!(
                !s.inner
                    .active_peer_bandwidth_managers
                    .read()
                    .unwrap()
                    .contains_key(&new_mining)
            );
            let mut moved = s.peer_list.peer_by_id(&s.peer_b).unwrap();
            moved.mining_address = new_mining;
            s.peer_list.add_or_update_peer(moved, true);
            let updated = s.peer_list.peer_by_id(&s.peer_b).unwrap();
            assert!(updated.is_active() && s.peer_list.peer_by_id(&s.peer_a).unwrap().is_active());
            s.inner.on_peer_event(PeerEvent::PeerUpdated {
                mining_addr: new_mining,
                peer: updated,
            });
            s.block_with_empty_answer();
            assert_eq!(s.fetch(1).await, Some(s.api_b));
        }

        // 3. Lookup owner removed -> follows surviving peer_a.
        {
            let mut s = SharedMining::open();
            assert_eq!(s.fetch(0).await, Some(s.api_b));
            s.block_with_empty_answer();
            s.peer_list.remove_peer_by_api_address(&s.api_b).unwrap();
            s.inner.handle_peer_disconnection(s.mining);
            assert_eq!(s.fetch(1).await, Some(s.api_a));
        }

        // 4. Non-owner peer removed -> keeps lookup owner peer_b.
        {
            let mut s = SharedMining::open();
            assert_eq!(s.fetch(0).await, Some(s.api_b));
            s.peer_list.remove_peer_by_api_address(&s.api_a).unwrap();
            s.inner.handle_peer_disconnection(s.mining);
            assert_eq!(s.fetch(1).await, Some(s.api_b));
        }

        // 5. Partition resync refreshes API and drops stale interval hints.
        {
            let mut s = SharedMining::open();
            assert_eq!(s.fetch(0).await, Some(s.api_b));
            s.block_with_empty_answer();
            let new_api = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 2, 0, 2)), 19099);
            let mut peer_b = s.peer_list.peer_by_id(&s.peer_b).unwrap();
            peer_b.address.api = new_api;
            s.peer_list.add_or_update_peer(peer_b, true);
            s.inner
                .handle_message(DataSyncServiceMessage::SyncPartitions)
                .await
                .unwrap();
            assert_eq!(s.fetch(1).await, Some(new_api));
        }
    }

    // -------------------------------------------------------------------------
    // Assignment follow & slot lifecycle tests
    // -------------------------------------------------------------------------

    fn set_live_assignment(sm: &StorageModule, ledger_id: Option<u32>, slot_index: Option<usize>) {
        let mut assignment = sm.partition_assignment().expect("assignment");
        assignment.ledger_id = ledger_id;
        assignment.slot_index = slot_index;
        sm.assign_partition(assignment, 0).expect("assign");
    }

    #[tokio::test]
    async fn orchestrator_and_peer_assignments_follow_ledger_and_epoch_changes() {
        let submit = u32::from(DataLedger::Submit);
        let publish = u32::from(DataLedger::Publish);

        // 1. Same-ledger slot change keeps orchestrator/fetcher; ledger change rebuilds; capacity drops.
        {
            let tmp = TempDirBuilder::new().with_tracing().build();
            let config = test_config(tmp.path(), 4);
            let pa = make_pa(
                &config,
                Some(submit),
                Some(0),
                IrysAddress::from([0x11; 20]),
                H256::repeat_byte(0x44),
            );
            let sm = make_sm(&config, 3, 4, Some(pa), tmp.path().join("chunks"), false);
            let built: Arc<Mutex<Vec<(u32, usize)>>> = Arc::default();
            let seen = Arc::clone(&built);
            let factory: ChunkFetcherFactory = Box::new(move |ledger| {
                let fetcher: Arc<dyn ChunkFetcher> =
                    Arc::new(MockChunkFetcher::new(ledger as usize));
                seen.lock()
                    .unwrap()
                    .push((ledger, Arc::as_ptr(&fetcher) as *const () as usize));
                fetcher
            });
            let (mut inner, _, _, _) = new_inner(
                tmp.path(),
                config,
                vec![sm.clone()],
                Vec::new(),
                &[],
                &[],
                factory,
            );
            let original = inner.chunk_orchestrators[&sm.id].test_fetcher_addr();
            assert_eq!(built.lock().unwrap().as_slice(), &[(submit, original)]);

            let offset = PartitionChunkOffset::from(2);
            insert_request(&mut inner, sm.id, 2, ChunkRequestState::Pending, None);

            set_live_assignment(&sm, Some(submit), Some(1));
            inner
                .handle_message(DataSyncServiceMessage::SyncPartitions)
                .await
                .unwrap();
            assert_eq!(inner.chunk_orchestrators[&sm.id].ledger_id(), submit);
            assert!(
                inner.chunk_orchestrators[&sm.id]
                    .chunk_requests
                    .contains_key(&offset)
            );
            assert_eq!(
                inner.chunk_orchestrators[&sm.id].test_fetcher_addr(),
                original
            );

            set_live_assignment(&sm, Some(publish), Some(1));
            inner
                .handle_message(DataSyncServiceMessage::SyncPartitions)
                .await
                .unwrap();
            assert_eq!(inner.chunk_orchestrators[&sm.id].ledger_id(), publish);
            assert!(
                !inner.chunk_orchestrators[&sm.id]
                    .chunk_requests
                    .contains_key(&offset)
            );
            let made = built.lock().unwrap().clone();
            assert_eq!(made.len(), 2);
            assert_eq!(made[1].0, publish);
            assert_eq!(
                inner.chunk_orchestrators[&sm.id].test_fetcher_addr(),
                made[1].1
            );

            set_live_assignment(&sm, None, None);
            inner
                .handle_message(DataSyncServiceMessage::SyncPartitions)
                .await
                .unwrap();
            assert!(!inner.chunk_orchestrators.contains_key(&sm.id));
        }

        // 2. Connected peer keeps only slots in the current epoch snapshot.
        {
            let tmp = TempDirBuilder::new().with_tracing().build();
            let config = test_config(tmp.path(), 4);
            let assignee = IrysAddress::from([0xA5; 20]);
            let slot0 = make_pa(
                &config,
                Some(submit),
                Some(0),
                assignee,
                H256::repeat_byte(0x21),
            );
            let sm = make_sm(&config, 4, 4, Some(slot0), tmp.path().join("chunks"), true);
            let (mut inner, _, guard, _) = new_inner(
                tmp.path(),
                config.clone(),
                vec![sm],
                vec![local_peer(assignee, 19191)],
                &[slot0],
                &[],
                mock_fetcher_factory(),
            );
            {
                let m = &inner.active_peer_bandwidth_managers.read().unwrap()[&assignee];
                assert!(m.is_assigned_to(submit, Some(0)) && !m.is_assigned_to(submit, Some(1)));
            }
            let slot1 = make_pa(
                &config,
                Some(submit),
                Some(1),
                assignee,
                H256::repeat_byte(0x22),
            );
            install_epoch(&guard, &[slot1], &[]);
            inner
                .handle_message(DataSyncServiceMessage::SyncPartitions)
                .await
                .unwrap();
            let m = &inner.active_peer_bandwidth_managers.read().unwrap()[&assignee];
            assert!(!m.is_assigned_to(submit, Some(0)) && m.is_assigned_to(submit, Some(1)));
            assert_eq!(m.partition_assignments.len(), 1);
        }
    }

    #[tokio::test]
    async fn ledger_change_releases_in_flight_peer_slots() {
        let tmp = TempDirBuilder::new().with_tracing().build();
        let config = test_config(tmp.path(), 4);
        let assignee = IrysAddress::from([0xA6; 20]);
        let unknown = IrysAddress::from([0xA7; 20]);
        let submit = u32::from(DataLedger::Submit);
        let publish = u32::from(DataLedger::Publish);
        let slot0 = make_pa(
            &config,
            Some(submit),
            Some(0),
            assignee,
            H256::repeat_byte(0x31),
        );
        let sm = make_sm(&config, 5, 4, Some(slot0), tmp.path().join("chunks"), true);
        let (mut inner, _, guard, _) = new_inner(
            tmp.path(),
            config.clone(),
            vec![sm.clone()],
            vec![local_peer(assignee, 19192)],
            &[slot0],
            &[],
            mock_fetcher_factory(),
        );
        let sm_id = sm.id;
        let record_started = |inner: &DataSyncServiceInner| {
            inner
                .active_peer_bandwidth_managers
                .write()
                .unwrap()
                .get_mut(&assignee)
                .unwrap()
                .stats
                .record_request_started();
        };

        // Live transport failure releases its slot and penalizes the peer.
        insert_request(
            &mut inner,
            sm_id,
            0,
            ChunkRequestState::Requested(assignee, Instant::now()),
            None,
        );
        record_started(&inner);
        inner
            .chunk_orchestrators
            .get_mut(&sm_id)
            .unwrap()
            .on_chunk_failed(
                PartitionChunkOffset::from(0),
                assignee,
                ChunkFetchFailureKind::Timeout,
            )
            .unwrap();
        assert!(matches!(
            inner.chunk_orchestrators[&sm_id].chunk_requests[&PartitionChunkOffset::from(0)]
                .request_state,
            ChunkRequestState::Delayed { .. }
        ));
        let (active, allowance, failures, total) = peer_slot_counts(&inner, assignee);
        assert_eq!((active, failures, total), (0, 1, 1));
        assert!(allowance > 1);

        // Fill allowance + 1 sibling slot held by another module.
        for offset in 1..=allowance {
            insert_request(
                &mut inner,
                sm_id,
                offset,
                ChunkRequestState::Requested(assignee, Instant::now()),
                None,
            );
            record_started(&inner);
        }
        record_started(&inner);
        let saturated = usize::try_from(allowance).unwrap() + 1;
        assert_eq!(peer_slot_counts(&inner, assignee), (saturated, 0, 1, 1));

        // Same-ledger slot move keeps requests and slots.
        set_live_assignment(&sm, Some(submit), Some(1));
        inner
            .handle_message(DataSyncServiceMessage::SyncPartitions)
            .await
            .unwrap();
        assert!(
            inner.chunk_orchestrators[&sm_id]
                .chunk_requests
                .contains_key(&PartitionChunkOffset::from(1))
        );
        assert_eq!(peer_slot_counts(&inner, assignee), (saturated, 0, 1, 1));

        // Non-slot-holding rows must not release extra slots on drop.
        for (off, state) in [
            (1_000, ChunkRequestState::AwaitingDurability(Instant::now())),
            (1_005, ChunkRequestState::Requested(unknown, Instant::now())),
            (1_001, ChunkRequestState::Completed),
            (
                1_002,
                ChunkRequestState::Delayed {
                    retry_at: Instant::now(),
                },
            ),
            (
                1_003,
                ChunkRequestState::Blocked(ChunkBlockReason::MissingDataRootIndex),
            ),
        ] {
            insert_request(&mut inner, sm_id, off, state, None);
        }

        // Ledger change drops orchestrator and releases only its own Requested slots.
        let pub_slot = make_pa(
            &config,
            Some(publish),
            Some(1),
            assignee,
            H256::repeat_byte(0x32),
        );
        install_epoch(&guard, &[pub_slot], &[]);
        set_live_assignment(&sm, Some(publish), Some(1));
        inner
            .handle_message(DataSyncServiceMessage::SyncPartitions)
            .await
            .unwrap();
        assert!(inner.chunk_orchestrators[&sm_id].chunk_requests.is_empty());
        assert_eq!(peer_slot_counts(&inner, assignee), (1, allowance - 1, 1, 1));

        // Late completions against replacement orchestrator must not touch sibling slot or score.
        let late = PartitionChunkOffset::from(2);
        assert!(
            inner
                .chunk_orchestrators
                .get_mut(&sm_id)
                .unwrap()
                .on_chunk_fetched(late, assignee)
                .is_err()
        );
        assert!(
            inner
                .chunk_orchestrators
                .get_mut(&sm_id)
                .unwrap()
                .on_chunk_failed(late, assignee, ChunkFetchFailureKind::Timeout)
                .is_err()
        );
        assert_eq!(peer_slot_counts(&inner, assignee), (1, allowance - 1, 1, 1));

        // Capacity drop releases in-flight slot; late ChunkFailed with no orchestrator is ignored.
        insert_request(
            &mut inner,
            sm_id,
            7,
            ChunkRequestState::Requested(assignee, Instant::now()),
            None,
        );
        record_started(&inner);
        assert_eq!(peer_slot_counts(&inner, assignee).0, 2);
        set_live_assignment(&sm, None, None);
        inner
            .handle_message(DataSyncServiceMessage::SyncPartitions)
            .await
            .unwrap();
        assert!(!inner.chunk_orchestrators.contains_key(&sm_id));
        assert_eq!(peer_slot_counts(&inner, assignee), (1, allowance - 1, 1, 1));

        inner
            .handle_message(DataSyncServiceMessage::ChunkFailed {
                storage_module_id: sm_id,
                chunk_offset: PartitionChunkOffset::from(7),
                peer_addr: assignee,
                failure_kind: ChunkFetchFailureKind::Timeout,
            })
            .await
            .unwrap();
        assert_eq!(peer_slot_counts(&inner, assignee), (1, allowance - 1, 1, 1));
    }

    // -------------------------------------------------------------------------
    // Pipelined ingress & immediate slot-refill tests
    // -------------------------------------------------------------------------

    type IngressReply = tokio::sync::oneshot::Sender<Result<(), ChunkIngressError>>;

    struct Pipelined {
        _tmp: irys_testing_utils::tempfile::TempDir,
        inner: DataSyncServiceInner,
        sm_id: usize,
        assignee: IrysAddress,
        held_rx: UnboundedReceiver<(UnpackedChunk, IngressReply)>,
        data_sync_rx: UnboundedReceiver<Traced<DataSyncServiceMessage>>,
        chunks: Vec<UnpackedChunk>,
    }

    fn pipelined() -> Pipelined {
        pipelined_with_fetcher(|_| mock_fetcher_factory())
    }

    fn pipelined_with_fetcher(
        factory: impl FnOnce(&[UnpackedChunk]) -> ChunkFetcherFactory,
    ) -> Pipelined {
        let tmp = TempDirBuilder::new().with_tracing().build();
        let config = test_config(tmp.path(), 64);
        let assignee = IrysAddress::from([0xB1; 20]);
        let slot0 = make_pa(
            &config,
            Some(DataLedger::Submit.into()),
            Some(0),
            assignee,
            H256::repeat_byte(0x51),
        );
        let sm = make_sm(&config, 6, 64, Some(slot0), tmp.path().join("chunks"), true);
        let data: Vec<u8> = (0..8 * config.consensus.chunk_size)
            .map(|i| u8::try_from(i % 251).unwrap())
            .collect();
        let chunks = signed_tx(&config, data).data_chunks().expect("chunks");

        let (mut inner, mut receivers, _, _) = new_inner(
            tmp.path(),
            config,
            vec![sm.clone()],
            vec![local_peer(assignee, 19193)],
            &[slot0],
            &[],
            factory(&chunks),
        );
        let (held_tx, held_rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Some(traced) = receivers.chunk_ingress.recv().await {
                if let ChunkIngressMessage::IngestChunk(chunk, Some(reply), ..) =
                    traced.into_parts().0
                {
                    let _ = held_tx.send((chunk, reply));
                }
            }
        });
        let orch = inner.chunk_orchestrators.get_mut(&sm.id).unwrap();
        for offset in 0..64_u32 {
            orch.queue_pending_for_test(PartitionChunkOffset::from(offset));
        }
        Pipelined {
            _tmp: tmp,
            inner,
            sm_id: sm.id,
            assignee,
            held_rx,
            data_sync_rx: receivers.data_sync,
            chunks,
        }
    }

    impl Pipelined {
        fn slots(&self) -> (usize, u32, u32, u64) {
            peer_slot_counts(&self.inner, self.assignee)
        }

        fn requested(&self) -> Vec<PartitionChunkOffset> {
            let mut offsets: Vec<_> = self.inner.chunk_orchestrators[&self.sm_id]
                .chunk_requests
                .iter()
                .filter(|(_, r)| matches!(r.request_state, ChunkRequestState::Requested(..)))
                .map(|(o, _)| *o)
                .collect();
            offsets.sort();
            offsets
        }

        fn state(&self, offset: PartitionChunkOffset) -> (&ChunkRequestState, bool) {
            let r = &self.inner.chunk_orchestrators[&self.sm_id].chunk_requests[&offset];
            (&r.request_state, r.body_in_ingress)
        }

        async fn complete(&mut self, offset: PartitionChunkOffset, body: UnpackedChunk) {
            tokio::time::timeout(
                WAIT,
                self.inner
                    .handle_message(DataSyncServiceMessage::ChunkCompleted {
                        storage_module_id: self.sm_id,
                        chunk_offset: offset,
                        peer_address: self.assignee,
                        chunk: ChunkFormat::Unpacked(body),
                    }),
            )
            .await
            .expect("ChunkCompleted must not wait for ingress")
            .expect("completion");
        }

        async fn next_ingress(&mut self) -> (UnpackedChunk, IngressReply) {
            tokio::time::timeout(WAIT, self.held_rx.recv())
                .await
                .expect("ingress received a body")
                .expect("ingress task")
        }

        async fn no_more_ingress(&mut self) {
            assert!(
                tokio::time::timeout(Duration::from_millis(150), self.held_rx.recv())
                    .await
                    .is_err(),
                "no further body may reach ingress"
            );
        }

        async fn apply_results(&mut self, n: usize) {
            let mut applied = 0;
            while applied < n {
                let (msg, _) = tokio::time::timeout(WAIT, self.data_sync_rx.recv())
                    .await
                    .expect("result message")
                    .expect("channel")
                    .into_parts();
                if matches!(msg, DataSyncServiceMessage::ChunkIngressed { .. }) {
                    let _ = self.inner.handle_message(msg).await;
                    applied += 1;
                }
            }
        }

        async fn wait_held_below(&self, limit: usize) {
            let held = &self.inner.delivery.held_bodies;
            tokio::time::timeout(WAIT, async {
                while held.load(Ordering::SeqCst) >= limit {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("held bodies drain");
        }
    }

    #[tokio::test]
    async fn chunk_completed_does_not_wait_for_ingress() {
        let mut t = pipelined();
        t.inner.refill_on_release = false;
        assert_eq!(t.slots(), (0, 20, 0, 0));
        t.inner.tick().unwrap();
        assert_eq!(t.slots().0, 20);
        let req = t.requested();
        assert_eq!(req.len(), 20);
        let [local, refused, invalid, stored] = [req[0], req[1], req[2], req[3]];

        let bad = UnpackedChunk {
            bytes: Base64(vec![0_u8; t.chunks[3].bytes.0.len()]),
            ..t.chunks[3].clone()
        };
        for (offset, body) in [
            (local, t.chunks[0].clone()),
            (refused, t.chunks[1].clone()),
            (invalid, bad),
            (stored, t.chunks[2].clone()),
        ] {
            t.complete(offset, body).await;
            let (state, in_ingress) = t.state(offset);
            assert!(matches!(state, ChunkRequestState::Requested(p, _) if *p == t.assignee));
            assert!(in_ingress);
        }
        assert_eq!(t.slots().0, 16);

        let mut held = Vec::new();
        for _ in 0..3 {
            held.push(t.next_ingress().await);
        }
        t.no_more_ingress().await;

        t.inner.tick().unwrap();
        assert_eq!(t.slots().0, 20);
        for offset in [local, refused, invalid, stored] {
            let (state, in_ingress) = t.state(offset);
            assert!(matches!(state, ChunkRequestState::Requested(..)) && in_ingress);
        }
        assert_eq!(t.requested().len(), 24);

        for (chunk, reply) in held {
            let res = match u32::from(chunk.tx_offset) {
                0 => Err(ChunkIngressError::Critical(
                    CriticalChunkIngressError::DatabaseError,
                )),
                1 => Err(ChunkIngressError::Critical(
                    CriticalChunkIngressError::InvalidProof,
                )),
                _ => Ok(()),
            };
            reply.send(res).unwrap();
        }
        t.apply_results(4).await;

        let local_req = &t.inner.chunk_orchestrators[&t.sm_id].chunk_requests[&local];
        assert!(matches!(
            local_req.request_state,
            ChunkRequestState::Pending
        ));
        assert!(!local_req.excluded.contains(&t.assignee));
        for offset in [refused, invalid] {
            let r = &t.inner.chunk_orchestrators[&t.sm_id].chunk_requests[&offset];
            assert!(matches!(r.request_state, ChunkRequestState::Delayed { .. }));
            assert!(r.excluded.contains(&t.assignee));
        }
        assert!(!matches!(
            t.state(stored).0,
            ChunkRequestState::Requested(..)
                | ChunkRequestState::Pending
                | ChunkRequestState::Delayed { .. }
        ));
        let (active, _, _, total) = t.slots();
        assert_eq!((active, total), (20, 2));
    }

    #[tokio::test]
    async fn overloaded_partial_timeout_and_untracked_ingress_outcomes() {
        // 1. Overloaded resends the same body without blaming peer.
        {
            let mut t = pipelined();
            t.inner.tick().unwrap();
            let offset = t.requested()[0];
            let body = t.chunks[0].clone();
            t.complete(offset, body.clone()).await;

            let (first, reply) = t.next_ingress().await;
            assert_eq!(first, body);
            reply
                .send(Err(AdvisoryChunkIngressError::Overloaded.into()))
                .unwrap();
            let (again, reply) = t.next_ingress().await;
            assert_eq!(again, body);
            assert!(t.state(offset).1);
            reply.send(Ok(())).unwrap();
            t.apply_results(1).await;
            assert!(!matches!(
                t.state(offset).0,
                ChunkRequestState::Requested(..) | ChunkRequestState::Pending
            ));
            assert_eq!(t.slots().3, 0);
        }

        // 2. PartialWrite requeues without resending and without blaming peer.
        {
            let mut t = pipelined();
            t.inner.tick().unwrap();
            let offset = t.requested()[0];
            let body = t.chunks[0].clone();
            t.complete(offset, body.clone()).await;

            let (first, reply) = t.next_ingress().await;
            assert_eq!(first, body);
            reply
                .send(Err(AdvisoryChunkIngressError::PartialWrite.into()))
                .unwrap();
            t.no_more_ingress().await;
            t.apply_results(1).await;
            let req = &t.inner.chunk_orchestrators[&t.sm_id].chunk_requests[&offset];
            assert!(matches!(req.request_state, ChunkRequestState::Pending));
            assert!(!req.excluded.contains(&t.assignee));
        }

        // 3. Body stuck in ingress times out back to Pending without blaming peer.
        {
            let mut t = pipelined();
            t.inner.delivery.timeout = Duration::from_millis(100);
            t.inner.tick().unwrap();
            let offset = t.requested()[0];
            let body = t.chunks[0].clone();
            t.complete(offset, body).await;
            let _never_answered = t.next_ingress().await;
            t.apply_results(1).await;
            let req = &t.inner.chunk_orchestrators[&t.sm_id].chunk_requests[&offset];
            assert!(matches!(req.request_state, ChunkRequestState::Pending));
            assert!(!req.excluded.contains(&t.assignee));
            assert_eq!(t.slots().3, 0);
        }

        // 4. Untracked body still reaches ingress and sends no ChunkIngressed back.
        {
            let mut t = pipelined();
            let offset = PartitionChunkOffset::from(0_u32);
            assert!(matches!(t.state(offset).0, ChunkRequestState::Pending));
            let body = t.chunks[0].clone();
            t.complete(offset, body.clone()).await;
            let (received, reply) = t.next_ingress().await;
            assert_eq!(received, body);
            reply.send(Ok(())).unwrap();
            t.wait_held_below(1).await;
            assert!(t.data_sync_rx.try_recv().is_err());
            assert!(matches!(t.state(offset).0, ChunkRequestState::Pending));
        }
    }

    #[tokio::test]
    async fn pipeline_bounds_and_immediate_slot_refill() {
        // 1. Ingress permits + held-body limit bound dispatch until a body finishes.
        {
            let mut t = pipelined();
            t.inner.refill_on_release = false;
            t.inner.delivery.ingress_permits = Arc::new(tokio::sync::Semaphore::new(2));
            t.inner.max_delivered_bodies = 3;
            t.inner.tick().unwrap();
            let req = t.requested();
            for (i, offset) in req.iter().take(3).enumerate() {
                let body = t.chunks[i].clone();
                t.complete(*offset, body).await;
            }
            assert_eq!(t.slots().0, 17);
            let (_, first_reply) = t.next_ingress().await;
            let _second = t.next_ingress().await;
            t.no_more_ingress().await;

            t.inner.tick().unwrap();
            assert_eq!(t.slots().0, 17, "no fetch starts at the held-body limit");

            first_reply.send(Ok(())).unwrap();
            let _third = t.next_ingress().await;
            t.apply_results(1).await;
            t.wait_held_below(3).await;
            // Pin ceiling so bandwidth-window ramp does not mask the held-body bound.
            t.inner
                .active_peer_bandwidth_managers
                .write()
                .unwrap()
                .get_mut(&t.assignee)
                .unwrap()
                .set_max_concurrency(20);
            t.inner.tick().unwrap();
            assert_eq!(t.slots().0, 20);
        }

        // 2. A finished body refills a slot that the held-body limit held back.
        {
            let mut t = pipelined();
            t.inner.max_delivered_bodies = 1;
            t.inner.tick().unwrap();
            let first = t.requested();
            assert_eq!(first.len(), 20);
            let body = t.chunks[0].clone();
            t.complete(first[0], body).await;
            assert_eq!(t.slots().0, 19);
            let (_, reply) = t.next_ingress().await;
            reply.send(Ok(())).unwrap();
            t.apply_results(1).await;
            assert_eq!(t.slots().0, 20);
        }

        // 3. A 404 or delivered body refills its freed slot without waiting for the tick.
        {
            let mut t = pipelined();
            t.inner.tick().unwrap();
            let first = t.requested();
            assert_eq!(first.len(), 20);

            t.inner
                .handle_message(DataSyncServiceMessage::ChunkFailed {
                    storage_module_id: t.sm_id,
                    chunk_offset: first[0],
                    peer_addr: t.assignee,
                    failure_kind: ChunkFetchFailureKind::NotFound,
                })
                .await
                .unwrap();
            let after_404 = t.requested();
            assert_eq!(after_404.len(), 20);
            assert!(!after_404.contains(&first[0]));
            assert_eq!(t.slots().0, 20);

            let body = t.chunks[1].clone();
            t.complete(first[1], body).await;
            assert_eq!(t.requested().len(), 21);
            assert!(t.state(first[1]).1);
            assert_eq!(t.slots().0, 20);
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum RefillTrigger {
        Failed,
        Fetched,
        Ingressed,
    }

    #[derive(Debug)]
    struct RefillFetcher {
        body: UnpackedChunk,
    }

    #[async_trait::async_trait]
    impl ChunkFetcher for RefillFetcher {
        async fn fetch_chunk_by_ledger_offset(
            &self,
            _offset: LedgerChunkOffset,
            _api_addr: SocketAddr,
            _timeout: Duration,
        ) -> Result<ChunkFormat, super::chunk_fetcher::ChunkFetchError> {
            Ok(ChunkFormat::Unpacked(self.body.clone()))
        }

        async fn fetch_chunk_by_commitment(
            &self,
            _data_commitment: irys_types::DataCommitment,
            _tx_offset: TxChunkOffset,
            _api_addr: SocketAddr,
            _timeout: Duration,
        ) -> Result<ChunkFormat, super::chunk_fetcher::ChunkFetchError> {
            Err(super::chunk_fetcher::ChunkFetchError::InvalidResponse {
                message: "the assigned peer must be queried by ledger offset".into(),
            })
        }
    }

    #[rstest::rstest]
    #[case::info(tracing_subscriber::filter::LevelFilter::INFO)]
    #[case::trace(tracing_subscriber::filter::LevelFilter::TRACE)]
    fn repeated_refills_keep_trace_ancestry_bounded(
        #[case] level: tracing_subscriber::filter::LevelFilter,
        #[values(
            RefillTrigger::Failed,
            RefillTrigger::Fetched,
            RefillTrigger::Ingressed
        )]
        trigger: RefillTrigger,
    ) -> eyre::Result<()> {
        use tracing_subscriber::{layer::SubscriberExt as _, registry::LookupSpan as _};

        let dispatch = tracing::Dispatch::new(tracing_subscriber::registry().with(level));
        let registry = dispatch
            .downcast_ref::<tracing_subscriber::Registry>()
            .ok_or_else(|| eyre::eyre!("subscriber has no registry"))?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()?;

        tracing::dispatcher::with_default(&dispatch, || {
            runtime.block_on(async {
                let mut t = match trigger {
                    RefillTrigger::Failed => pipelined(),
                    RefillTrigger::Fetched | RefillTrigger::Ingressed => {
                        pipelined_with_fetcher(|chunks| {
                            let fetcher = Arc::new(RefillFetcher {
                                body: chunks[0].clone(),
                            });
                            Box::new(move |_| Arc::clone(&fetcher) as Arc<dyn ChunkFetcher>)
                        })
                    }
                };
                t.inner
                    .active_peer_bandwidth_managers
                    .write()
                    .map_err(|e| eyre::eyre!("peer manager lock: {e}"))?
                    .get_mut(&t.assignee)
                    .ok_or_else(|| eyre::eyre!("missing assignee"))?
                    .set_max_concurrency(1);
                t.inner.max_delivered_bodies = match trigger {
                    RefillTrigger::Ingressed => 1,
                    RefillTrigger::Failed | RefillTrigger::Fetched => 64,
                };
                t.inner.dispatch_after_release();

                let (actor_tx, actor_rx) = tokio::sync::mpsc::unbounded_channel();
                let (shutdown_tx, shutdown_rx) = reth::tasks::shutdown::signal();
                let mut peer_rx = t.inner.peer_list.subscribe_to_peer_events();
                let mut service = DataSyncService {
                    shutdown: shutdown_rx,
                    msg_rx: actor_rx,
                    inner: t.inner,
                };
                let ingress_count = match trigger {
                    RefillTrigger::Failed => 0,
                    RefillTrigger::Fetched | RefillTrigger::Ingressed => 64,
                };
                let started = tokio::time::Instant::now();
                let observe = async {
                    let (mut fetched, mut ingressed, mut max_depth) = (0, 0, 0);
                    let mut span_ids = Vec::new();
                    while fetched < 64 || ingressed < ingress_count {
                        let traced = tokio::time::timeout(WAIT, t.data_sync_rx.recv())
                            .await?
                            .ok_or_else(|| eyre::eyre!("data-sync channel closed"))?;
                        match (&traced.inner, trigger) {
                            (
                                DataSyncServiceMessage::ChunkFailed {
                                    failure_kind: ChunkFetchFailureKind::NotFound,
                                    ..
                                },
                                RefillTrigger::Failed,
                            )
                            | (
                                DataSyncServiceMessage::ChunkCompleted { .. },
                                RefillTrigger::Fetched | RefillTrigger::Ingressed,
                            ) => fetched += 1,
                            (DataSyncServiceMessage::ChunkIngressed { result: Ok(_), .. }, _) => {
                                ingressed += 1;
                            }
                            _ => eyre::bail!("unexpected completion for {trigger:?}"),
                        }
                        let id = traced
                            .span
                            .id()
                            .ok_or_else(|| eyre::eyre!("missing span"))?;
                        let depth = registry
                            .span(&id)
                            .ok_or_else(|| eyre::eyre!("span not registered"))?
                            .scope()
                            .count();
                        max_depth = max_depth.max(depth);
                        span_ids.push(id);

                        actor_tx.send(traced)?;
                        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
                        actor_tx.send(Traced::new(DataSyncServiceMessage::GetActivePeersList(
                            ack_tx,
                        )))?;
                        ack_rx.await?;
                    }
                    drop(shutdown_tx);
                    Ok::<_, eyre::Report>((max_depth, span_ids))
                };
                let ingress = async {
                    for _ in 0..ingress_count {
                        let (_, reply) = tokio::time::timeout(WAIT, t.held_rx.recv())
                            .await?
                            .ok_or_else(|| eyre::eyre!("ingress channel closed"))?;
                        reply
                            .send(Ok(()))
                            .map_err(|_| eyre::eyre!("delivery stopped"))?;
                    }
                    Ok::<_, eyre::Report>(())
                };
                let ((), (max_depth, span_ids), ()) =
                    tokio::try_join!(service.run_until_stopped(&mut peer_rx), observe, ingress)?;
                assert!(max_depth <= 5, "depth {max_depth}");
                assert_eq!(
                    tokio::time::Instant::now(),
                    started,
                    "refill waited for tick"
                );
                assert_eq!(peer_slot_counts(&service.inner, t.assignee).0, 0);
                assert!(span_ids.iter().all(|id| registry.span(id).is_none()));
                Ok(())
            })
        })
    }
}
