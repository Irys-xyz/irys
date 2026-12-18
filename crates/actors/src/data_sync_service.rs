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

#[cfg(test)]
async fn attempt_data_sync_write(
    sm: &StorageModule,
    unpacked: &UnpackedChunk,
    expected_offset: PartitionChunkOffset,
) -> DataSyncWriteOutcome {
    match sm.write_data_chunk_queued(unpacked).await {
        Err(irys_domain::WriteDataChunkError::DataRootNotFound) => {
            DataSyncWriteOutcome::MissingDataRootIndex
        }
        Err(e) => DataSyncWriteOutcome::Other(e.to_string()),
        Ok(()) => {
            // write_data_chunk only enqueues into pending_writes; get_chunk_type
            // can report Data before persistence. Keep the request in an
            // explicit awaiting-durability state until the normal batched sync
            // becomes durably visible after a completed fsync.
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
                // Defensive: empty infos should have been DataRootNotFound Err.
                DataSyncWriteOutcome::MissingDataRootIndex
            } else {
                DataSyncWriteOutcome::NoWriteableOffset
            }
        }
    }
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
#[derive(Debug)]
pub enum DeliveryError {
    /// The peer's bytes are wrong for this chunk. The peer is penalized.
    InvalidBody(String),
    /// Ingress rejected the body. [`ingress_error_is_invalid_peer_data`]
    /// decides whether the peer is at fault.
    Ingress(ChunkIngressError),
    /// The node failed, not the peer: an unpack panic or a timeout. The
    /// offset is requeued without blaming the peer.
    Local(String),
    /// The packing check failed while the node is syncing. The canonical
    /// snapshot can lag the chain, so the peer is not at fault. The body is
    /// dropped and the offset is retried.
    UnconfirmedPacking(String),
    /// Direct route: the body names a different data root, tx offset, or data
    /// size than the placement captured when the request was dispatched. The peer is at fault
    /// only if that placement is still current; a rollback in between means
    /// the peer may have served the new chunk correctly.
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

impl std::fmt::Display for DeliveryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidBody(error) => write!(f, "invalid peer chunk: {error}"),
            Self::Ingress(error) => write!(f, "chunk ingress rejected the body: {error}"),
            Self::Local(error) => write!(f, "{error}"),
            Self::UnconfirmedPacking(error) => {
                write!(
                    f,
                    "peer chunk packing is unconfirmed while syncing: {error}"
                )
            }
            Self::PlacementMismatch { detail, .. } => write!(f, "invalid peer chunk: {detail}"),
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
    /// and writes it to the modules only. It caches no body and writes no
    /// leaf: those belong to the cache row.
    Ingress {
        /// The placement captured before delivery, when the local index had
        /// one. Checking it before ingress prevents a valid chunk for another
        /// placement from being stored and credited for this offset.
        expected_placement: Option<(DataRoot, TxChunkOffset, u64)>,
    },
    /// Straight to the storage-module write, skipping the ingress lane, the
    /// chunk cache, gossip, and the ingress-proof attempt. No ingress proof
    /// can be needed: term-ledger data never takes one, and Publish data is
    /// already promoted. The body must match this offset's local placement.
    Direct {
        data_root: DataRoot,
        tx_offset: TxChunkOffset,
        data_size: u64,
    },
}

/// Check a body for the direct route: it must be the chunk indexed at the
/// requested offset, and its bytes must match its data path. With the
/// placement fields equal, the data-path check runs against the requested data
/// root, tx offset, and data size.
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

/// Counts one held body until dropped, including when its task is dropped.
struct HeldBody(Arc<AtomicUsize>);

impl HeldBody {
    fn new(count: &Arc<AtomicUsize>) -> Self {
        count.fetch_add(1, Ordering::SeqCst);
        Self(Arc::clone(count))
    }
}

impl Drop for HeldBody {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Unpack a peer body on the blocking pool. At mainnet packing iterations
/// one 256 KiB chunk is tens of milliseconds of hashing, which must not hold
/// the data-sync loop.
async fn unpack_off_loop(
    chunk: ChunkFormat,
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
    pipeline: &DeliveryPipeline,
) -> Result<UnpackedChunk, DeliveryError> {
    let unpacked = unpack_off_loop(chunk, pipeline).await?;
    let unpacked = match route {
        DeliveryRoute::Direct {
            data_root,
            tx_offset,
            data_size,
        } => {
            return check_against_placement(
                unpacked,
                data_root,
                tx_offset,
                data_size,
                &pipeline.data_tree_geometry,
            );
        }
        DeliveryRoute::Ingress {
            expected_placement: Some((data_root, tx_offset, data_size)),
        } => check_against_placement(
            unpacked,
            data_root,
            tx_offset,
            data_size,
            &pipeline.data_tree_geometry,
        )?,
        DeliveryRoute::Ingress {
            expected_placement: None,
        } => {
            irys_types::validate_unpacked_chunk(&unpacked, &pipeline.data_tree_geometry)
                .map_err(|error| DeliveryError::InvalidBody(error.to_string()))?;
            unpacked
        }
    };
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
    /// Runs after the disconnect path has read the peer list and before
    /// reconciliation reads it again. A handshake can restore a miner in
    /// that window.
    #[cfg(test)]
    between_peer_list_reads: Option<Box<dyn FnOnce() + Send>>,
}

/// Re-arm `Blocked(MissingDataRootIndex)` when the local index looks ready.
/// Dispatch runs on 250ms; re-arm is ~1s so probe cost stays off the hot path.
const REARM_EVERY_N_TICKS: u64 = 4;

/// Max readiness probes per orchestrator per re-arm = free_slots × this.
/// Stops a large still-unindexed Blocked map from becoming a full index walk
/// every second while still searching a few candidates past free-slot budget
/// for holes that are not at the lowest offsets.
const REARM_PROBE_MULTIPLIER: usize = 4;

/// After a zero-yield re-arm that actually probed Blocked offsets, skip this
/// many subsequent re-arm passes (then grow up to [`REARM_BACKOFF_MAX_SKIPS`]).
const REARM_BACKOFF_INITIAL_SKIPS: u64 = 1;

/// Cap zero-yield skip budget (~16s at 1s re-arm cadence).
const REARM_BACKOFF_MAX_SKIPS: u64 = 16;

/// Chunk size 32, one partition per slot, packing iterations 1, chain id 1.
/// Callers that need a different storage sync overlay mutate the result.
#[cfg(test)]
fn sync_test_node_config(base: &std::path::Path, num_chunks: u64) -> irys_types::NodeConfig {
    irys_types::NodeConfig {
        consensus: irys_types::ConsensusOptions::Custom(irys_types::ConsensusConfig {
            chunk_size: 32,
            num_chunks_in_partition: num_chunks,
            num_chunks_in_recall_range: 2,
            num_partitions_per_slot: irys_types::ReplicaCount::new(1),
            entropy_packing_iterations: 1,
            chain_id: 1,
            ..irys_types::ConsensusConfig::testing()
        }),
        base_directory: base.to_path_buf(),
        ..irys_types::NodeConfig::testing()
    }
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
    let next_term = if term_ids.is_empty() {
        0
    } else {
        let start = term_cursor % term_ids.len();
        term_ids.rotate_left(start);
        (term_cursor + 1) % term_ids.len()
    };
    let next_publish = if publish_ids.is_empty() {
        0
    } else {
        let start = publish_cursor % publish_ids.len();
        publish_ids.rotate_left(start);
        (publish_cursor + 1) % publish_ids.len()
    };

    loop {
        let mut dispatched = false;
        for id in term_ids.iter().copied() {
            if dispatch(id) {
                dispatched = true;
            }
        }
        for id in publish_ids.iter().copied() {
            if dispatch(id) {
                dispatched = true;
            }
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
    for (ids, is_term) in groups {
        for id in ids.iter().copied() {
            if dispatch(id) {
                return Some(is_term);
            }
        }
    }
    None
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

#[cfg(test)]
mod scheduler_fairness_tests {
    use super::{dispatch_refill, dispatch_term_then_publish};

    #[test]
    fn term_ledgers_take_permits_before_publish_when_capacity_is_scarce() {
        // 1 Submit + 3 Publish, only 3 shared permits: Submit must not be the
        // SM left out, or the term write head waits behind a permanent backlog.
        let mut term = [1_u8];
        let mut publish = [0_u8, 2_u8, 3_u8];
        let mut permits = 3_usize;
        let mut order = Vec::new();
        let _ = dispatch_term_then_publish(&mut term, &mut publish, 0, 0, |id| {
            if permits == 0 {
                return false;
            }
            permits -= 1;
            order.push(id);
            true
        });
        assert_eq!(order, vec![1, 0, 2]);
        assert!(!order.contains(&3), "a Publish SM is the one that waits");
    }

    #[test]
    fn two_term_ledgers_rotate_fairly_ahead_of_publish() {
        let mut term = [1_u8, 4_u8];
        let mut publish = [0_u8];
        let mut permits = 3_usize;
        let mut order = Vec::new();
        let (next_term, next_publish) =
            dispatch_term_then_publish(&mut term, &mut publish, 0, 0, |id| {
                if permits == 0 {
                    return false;
                }
                permits -= 1;
                order.push(id);
                true
            });
        assert_eq!(order, vec![1, 4, 0]);
        assert_eq!(next_term, 1);
        assert_eq!(next_publish, 0);

        let mut term = [1_u8, 4_u8];
        let mut publish = [0_u8];
        let mut permits = 3_usize;
        let mut order = Vec::new();
        let _ =
            dispatch_term_then_publish(&mut term, &mut publish, next_term, next_publish, |id| {
                if permits == 0 {
                    return false;
                }
                permits -= 1;
                order.push(id);
                true
            });
        assert_eq!(order, vec![4, 1, 0]);
    }

    #[test]
    fn each_pass_gives_every_module_one_dispatch() {
        // Two term modules and one Publish module, five shared permits.
        // Each pass gives every module one start, term before Publish.
        // The first term module must not take a run of those permits.
        let mut term = [1_u8, 4_u8];
        let mut publish = [0_u8];
        let mut permits = 5_usize;
        let mut order = Vec::new();
        let _ = dispatch_term_then_publish(&mut term, &mut publish, 0, 0, |id| {
            if permits == 0 {
                return false;
            }
            permits -= 1;
            order.push(id);
            true
        });
        assert_eq!(order, vec![1, 4, 0, 1, 4]);
    }

    #[test]
    fn publish_gets_a_dispatch_when_three_term_modules_exhaust_the_budget() {
        // Three term modules with endless work and one Publish module. The
        // shared budget is 10. Publish must be dispatched before it runs out.
        let mut term = [1_u8, 2_u8, 3_u8];
        let mut publish = [0_u8];
        let mut budget = 10_usize;
        let mut order = Vec::new();
        let _ = dispatch_term_then_publish(&mut term, &mut publish, 0, 0, |id| {
            if budget == 0 {
                return false;
            }
            budget -= 1;
            order.push(id);
            true
        });
        assert_eq!(order, vec![1, 2, 3, 0, 1, 2, 3, 0, 1, 2]);
    }

    #[test]
    fn release_refill_dispatches_publish_while_term_work_is_endless() {
        // One shared slot. Each call is one refill: the release path starts
        // one fetch and returns. Term modules always accept. Publish must
        // still be started across those refills.
        let term = [1_u8, 2_u8];
        let publish = [0_u8];
        let mut last_was_term = false;
        let mut order = Vec::new();
        for _ in 0..4 {
            let mut budget = 1_usize;
            let started = dispatch_refill(&term, &publish, last_was_term, |id| {
                if budget == 0 {
                    return false;
                }
                budget -= 1;
                order.push(id);
                true
            });
            last_was_term = started.expect("a module accepted the slot");
        }
        assert_eq!(order, vec![1, 0, 1, 0]);
    }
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
        /// API the fetch was sent to.
        api: std::net::SocketAddr,
        /// Dispatch this body answers. A different attempt does not touch the
        /// offset's current request.
        attempt: u64,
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
        /// Dispatch this result answers. A different attempt does not credit
        /// or blame the peer that serves the address now.
        attempt: u64,
        /// Start of the attempt this body answered. A result for another
        /// start is ignored.
        requested_at: Instant,
        /// Completion used the direct route, so this body has not been sent
        /// to ingress yet. A result that no longer matches its request must
        /// go there instead of writing a storage module.
        direct: bool,
        result: Result<UnpackedChunk, DeliveryError>,
    },
    ChunkFailed {
        storage_module_id: usize,
        chunk_offset: PartitionChunkOffset,
        peer_addr: IrysAddress,
        /// API the fetch was sent to.
        api: std::net::SocketAddr,
        /// Dispatch this failure answers. A different attempt does not change
        /// slots, exclusions, or peer health.
        attempt: u64,
        failure_kind: ChunkFetchFailureKind,
    },
    GetActivePeersList(oneshot::Sender<Arc<RwLock<HashMap<IrysAddress, PeerBandwidthManager>>>>),
    /// Entropy offsets a retired body-migration job left behind. The local-cache
    /// miss memo is cleared. Holes join the tail of the ready queue, and only
    /// while a hot slot is free. A blocked offset stays blocked.
    BodyMigrationHoles {
        storage_module_id: usize,
        chunk_offsets: Vec<PartitionChunkOffset>,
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
            #[cfg(test)]
            between_peer_list_reads: None,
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
                api,
                attempt,
                chunk,
            } => match self.on_chunk_completed(
                storage_module_id,
                chunk_offset,
                peer_addr,
                api,
                attempt,
                chunk,
            ) {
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
                attempt,
                requested_at,
                direct,
                result,
            } => {
                if let Err(e) = self.on_chunk_ingressed(
                    storage_module_id,
                    chunk_offset,
                    peer_addr,
                    attempt,
                    requested_at,
                    direct,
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
                api: _api,
                attempt,
                failure_kind,
            } => {
                let live = self
                    .chunk_orchestrators
                    .get(&storage_module_id)
                    .is_some_and(|orchestrator| {
                        orchestrator.attempt_matches(chunk_offset, attempt)
                    });
                if live {
                    metrics::record_data_sync_chunk_failure();
                }
                // A failure that matched a live request released its slot.
                // A retired attempt did not, so it must not start another fetch.
                match self.on_chunk_failed(
                    storage_module_id,
                    chunk_offset,
                    peer_addr,
                    attempt,
                    failure_kind,
                ) {
                    Ok(()) if live => self.dispatch_after_release(),
                    Ok(()) => {}
                    Err(e) => error!(
                        "Failed to handle chunk failure for storage_module {} chunk_offset {} from peer {}: {e:?}",
                        storage_module_id, chunk_offset, peer_addr
                    ),
                }
            }
            DataSyncServiceMessage::GetActivePeersList(tx) => self.handle_get_active_peers_list(tx),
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
            DataSyncServiceMessage::BodyMigrationHoles {
                storage_module_id,
                chunk_offsets,
            } => {
                if let Some(orchestrator) = self.chunk_orchestrators.get_mut(&storage_module_id) {
                    orchestrator.queue_body_migration_holes(&chunk_offsets);
                } else {
                    debug!(
                        storage_module.id = storage_module_id,
                        holes = chunk_offsets.len(),
                        "retired body holes have no data sync orchestrator"
                    );
                }
            }
        }
        Ok(())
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
        let (mut term, mut publish): (Vec<_>, Vec<_>) = ids.into_iter().partition(|id| {
            self.chunk_orchestrators
                .get(id)
                .is_some_and(ChunkOrchestrator::prioritizes_write_frontier)
        });
        if !term.is_empty() {
            let start = self.term_dispatch_cursor % term.len();
            term.rotate_left(start);
        }
        if !publish.is_empty() {
            let start = self.publish_dispatch_cursor % publish.len();
            publish.rotate_left(start);
        }
        let started_on_term = dispatch_refill(&term, &publish, self.last_refill_was_term, |id| {
            self.chunk_orchestrators
                .get_mut(&id)
                .is_some_and(ChunkOrchestrator::dispatch_next)
        });
        if let Some(was_term) = started_on_term {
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
            let mut term_ids = Vec::new();
            let mut publish_ids = Vec::new();
            for id in orchestrator_ids.iter().copied() {
                if self
                    .chunk_orchestrators
                    .get(&id)
                    .is_some_and(ChunkOrchestrator::prioritizes_write_frontier)
                {
                    term_ids.push(id);
                } else {
                    publish_ids.push(id);
                }
            }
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
        let max_pending = self.config.node_config.data_sync.max_pending_chunk_requests as usize;
        let mut total = 0_usize;
        // True if we ran readiness probes against at least one Blocked map entry.
        let mut probed_blocked = false;
        // Collect ids first so we can probe each SM without holding orchestrator mut.
        let sm_ids: Vec<StorageModuleId> = self.chunk_orchestrators.keys().copied().collect();
        for id in sm_ids {
            let Some(sm) = storage_module_by_id(&self.storage_modules.read().unwrap(), id) else {
                continue;
            };
            let Some(orchestrator) = self.chunk_orchestrators.get_mut(&id) else {
                continue;
            };
            let pending = orchestrator
                .chunk_requests
                .values()
                .filter(|r| matches!(r.request_state, ChunkRequestState::Pending))
                .count();
            let free_slots = max_pending.saturating_sub(pending);
            if free_slots == 0 {
                continue;
            }
            let has_blocked = orchestrator.chunk_requests.values().any(|r| {
                matches!(
                    r.request_state,
                    ChunkRequestState::Blocked(ChunkBlockReason::MissingDataRootIndex)
                )
            });
            if !has_blocked {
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
        // Get a write lock on the peer bandwidth managers list
        let Ok(mut peers) = self.active_peer_bandwidth_managers.write() else {
            return;
        };

        // Build a list of score tuples for the peer bandwidth managers (Address, health_score, active_requests, max_concurrency)
        let mut peer_scores: Vec<_> = peers
            .iter()
            .map(|(&addr, pm)| {
                (
                    addr,
                    pm.health_score(),
                    pm.active_requests(),
                    pm.max_concurrency(),
                )
            })
            .collect();

        peer_scores.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));

        for (peer_addr, health_score, active_requests, current_max) in peer_scores {
            // Only optimize healthy peers
            if health_score < 0.7 {
                continue;
            }

            // Calculate utilization ratio of max concurrency and active requests for the peer
            let utilization_ratio = if current_max > 0 {
                active_requests as f32 / current_max as f32
            } else {
                0.0
            };

            // Only increase concurrency if peer is highly utilized
            if utilization_ratio >= 0.8
                && let Some(peer_manager) = peers.get_mut(&peer_addr)
            {
                // Peers below 0.7 already continued. 0.9 and above get the larger step.
                // The step stops at the ceiling from peer construction. That ceiling
                // is the bandwidth scale or the 10 MiB sweep span, whichever is larger.
                let increase = if health_score >= 0.9 { 5 } else { 3 };
                let next = current_max
                    .saturating_add(increase)
                    .min(peer_manager.concurrency_ceiling());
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

    /// The live mining lookup for `peer` still names `api`.
    ///
    /// The bandwidth manager changes only when the peer event is applied. An
    /// unmatched reply can arrive while that event is still queued, so the
    /// peer list is the source for this check.
    fn sender_endpoint_is_current(&self, peer: IrysAddress, api: std::net::SocketAddr) -> bool {
        self.peer_list
            .peer_by_mining_address(&peer)
            .is_some_and(|item| item.address.api == api)
    }

    /// A peer delivered a body. Release its slot now and carry the body
    /// through unpack, validation, and ingress in a spawned task, so the
    /// service loop keeps ticking and `dispatch_next` can refill the slot. The
    /// offset stays `Requested` until [`DataSyncServiceMessage::ChunkIngressed`].
    ///
    /// A body no request is waiting for (its orchestrator is gone, or the
    /// offset was requeued) still goes to ingress when this sender is the
    /// current endpoint for its miner. A retired endpoint is dropped. Ingress
    /// writes a kept body to any module with a writeable offset. No result
    /// comes back for it.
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
        api: std::net::SocketAddr,
        attempt: u64,
        chunk: ChunkFormat,
    ) -> eyre::Result<bool> {
        let matched = self
            .chunk_orchestrators
            .get(&storage_module_id)
            .is_some_and(|orchestrator| orchestrator.attempt_matches(chunk_offset, attempt));
        // Every unmatched network body, including one whose orchestrator is
        // gone, is kept only when this sender is still the endpoint for its
        // own miner. A retired endpoint is dropped and takes no permit.
        if !matched && !self.sender_endpoint_is_current(peer_addr, api) {
            return Ok(false);
        }
        let tracked_request = if matched {
            match self.chunk_orchestrators.get_mut(&storage_module_id) {
                // Releases the peer slot. Validation and ingress can still reject
                // the body; that path counts the failure without a second release.
                Some(orchestrator) => {
                    match orchestrator.on_chunk_fetched(chunk_offset, peer_addr) {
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
                    }
                }
                None => None,
            }
        } else {
            None
        };

        // A body no request waits for still goes to ingress, which writes it
        // wherever it belongs. Nothing here would write a direct-route body.
        let route = if let Some((_, expected_placement)) = tracked_request {
            self.delivery_route(storage_module_id, expected_placement)
        } else {
            DeliveryRoute::Ingress {
                expected_placement: None,
            }
        };
        metrics::record_data_sync_delivery_route(match route {
            DeliveryRoute::Ingress { .. } => "ingress",
            DeliveryRoute::Direct { .. } => "direct",
        });
        let pipeline = self.delivery.clone();
        let held = HeldBody::new(&pipeline.held_bodies);
        self.runtime_handle.spawn(
            async move {
                let result = settle_delivery(
                    process_delivered_body(chunk, route, &pipeline),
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
                        attempt,
                        requested_at,
                        direct: matches!(route, DeliveryRoute::Direct { .. }),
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
    fn delivery_route(
        &self,
        storage_module_id: usize,
        expected_placement: Option<(DataRoot, TxChunkOffset, u64)>,
    ) -> DeliveryRoute {
        let Some(orchestrator) = self.chunk_orchestrators.get(&storage_module_id) else {
            return DeliveryRoute::Ingress { expected_placement };
        };
        match DataLedger::try_from(orchestrator.ledger_id()) {
            Ok(DataLedger::Publish | DataLedger::OneYear | DataLedger::ThirtyDay) => {}
            Ok(DataLedger::Submit) | Err(_) => {
                return DeliveryRoute::Ingress { expected_placement };
            }
        }
        match expected_placement {
            Some((data_root, tx_offset, data_size)) => DeliveryRoute::Direct {
                data_root,
                tx_offset,
                data_size,
            },
            None => DeliveryRoute::Ingress {
                expected_placement: None,
            },
        }
    }

    /// Data root, tx offset, and data size indexed at `chunk_offset`. `None`
    /// when nothing is placed there or the index cannot be read.
    fn local_placement(
        &self,
        storage_module_id: usize,
        chunk_offset: PartitionChunkOffset,
    ) -> Option<(DataRoot, TxChunkOffset, u64)> {
        let sm = storage_module_by_id(&self.storage_modules.read().unwrap(), storage_module_id)?;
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

    /// A direct body no current attempt owns. Ingress writes it wherever the
    /// bytes belong now, including after this module's orchestrator is gone.
    /// No result comes back, and the replacement request is left as it is.
    ///
    /// The body is already unpacked. It still takes the untracked ingress
    /// path: counted until the task ends, one shared permit, the overload
    /// backoff, and the delivery timeout.
    fn hand_unmatched_direct_body(&self, unpacked: UnpackedChunk) {
        let pipeline = self.delivery.clone();
        let held = HeldBody::new(&pipeline.held_bodies);
        let chunk = ChunkFormat::Unpacked(unpacked);
        self.runtime_handle.spawn(async move {
            let result = settle_delivery(
                process_delivered_body(
                    chunk,
                    DeliveryRoute::Ingress {
                        expected_placement: None,
                    },
                    &pipeline,
                ),
                pipeline.timeout,
            )
            .await;
            drop(held);
            if let Err(error) = result {
                debug!("untracked data-sync body was not accepted: {error}");
            }
        });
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
        attempt: u64,
        requested_at: Instant,
        direct: bool,
        result: Result<UnpackedChunk, DeliveryError>,
    ) -> eyre::Result<()> {
        let Some(orchestrator) = self.chunk_orchestrators.get(&storage_module_id) else {
            // The delivery task already sent an ingress-route body. A direct
            // body skipped that path, so it still has to reach ingress.
            if direct && let Ok(unpacked) = result {
                self.hand_unmatched_direct_body(unpacked);
            }
            debug!(
                storage_module.id = storage_module_id,
                chunk.offset = %chunk_offset,
                "chunk ingress finished for a storage module with no orchestrator"
            );
            return Ok(());
        };
        let awaiting =
            orchestrator.body_awaiting_ingress(chunk_offset, peer_addr, requested_at, attempt);
        let live = awaiting && orchestrator.attempt_matches(chunk_offset, attempt);
        if !awaiting {
            // A later dispatch owns this offset. An ingress-route body was
            // already sent. A direct body was not: send it now, and do not
            // write the module from here. The replacement request stays as it is.
            if direct && let Ok(unpacked) = result {
                self.hand_unmatched_direct_body(unpacked);
            }
            debug!(
                storage_module.id = storage_module_id,
                chunk.offset = %chunk_offset,
                peer.address = %peer_addr,
                "chunk ingress result no longer matches the request"
            );
            return Ok(());
        }
        // `awaiting` without `live` is the body that was already in ingress
        // when the attempt was retired. Its bytes are kept. The replacement
        // is not credited, excluded, or charged a slot.

        let expected_placement = orchestrator
            .chunk_requests
            .get(&chunk_offset)
            .and_then(|request| request.expected_placement);
        if expected_placement.is_some()
            && self.local_placement(storage_module_id, chunk_offset) != expected_placement
        {
            self.chunk_orchestrators
                .get_mut(&storage_module_id)
                .expect("orchestrator checked above")
                .requeue_after_local_write_failure(chunk_offset)?;
            return Err(eyre::eyre!(
                "the placement at offset {chunk_offset} changed while its body was in delivery; retrying without blaming the peer"
            ));
        }

        let unpacked_chunk = match result {
            Ok(unpacked) => unpacked,
            Err(error) => {
                // The attempt was retired while this body was in ingress.
                // Requeue the offset and leave the replacement's slots,
                // exclusions, and health alone.
                if !live {
                    self.chunk_orchestrators
                        .get_mut(&storage_module_id)
                        .expect("orchestrator checked above")
                        .requeue_retired_attempt(chunk_offset)?;
                    return Ok(());
                }
                if error.is_peer_fault() {
                    self.reject_delivered_body(storage_module_id, chunk_offset, peer_addr)?;
                } else if matches!(error, DeliveryError::UnconfirmedPacking(_)) {
                    // A packing miss while syncing is a deferred judgment, not
                    // a node failure. Every honest chunk can miss during
                    // catch-up, so this is not an error. The peer is not
                    // asked again for this offset until the retry backs off.
                    self.chunk_orchestrators
                        .get_mut(&storage_module_id)
                        .expect("orchestrator checked above")
                        .on_ingressed_chunk_unconfirmed(chunk_offset, peer_addr)?;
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
                    self.chunk_orchestrators
                        .get_mut(&storage_module_id)
                        .expect("orchestrator checked above")
                        .requeue_after_local_write_failure(chunk_offset)?;
                }
                return Err(eyre::eyre!(
                    "data sync did not accept the peer body before durable write: {error}"
                ));
            }
        };

        if let Some((data_root, tx_offset, data_size)) = expected_placement
            && (unpacked_chunk.data_root != data_root
                || unpacked_chunk.tx_offset != tx_offset
                || unpacked_chunk.data_size != data_size)
        {
            if !live {
                self.chunk_orchestrators
                    .get_mut(&storage_module_id)
                    .expect("orchestrator checked above")
                    .requeue_retired_attempt(chunk_offset)?;
                return Ok(());
            }
            self.reject_delivered_body(storage_module_id, chunk_offset, peer_addr)?;
            return Err(eyre::eyre!(
                "data sync rejected peer chunk at offset {chunk_offset}: fetched data_root {} tx_offset {} data_size {} does not match the requested data_root {data_root} tx_offset {tx_offset} data_size {data_size}",
                unpacked_chunk.data_root,
                unpacked_chunk.tx_offset,
                unpacked_chunk.data_size,
            ));
        }

        // The body matches its own data path. It still has to be the chunk
        // indexed at the offset we asked for. A self-consistent chunk for
        // another data commitment (another root, or the same root under
        // another data_size) would otherwise be written at that commitment's
        // placement, and the requested offset would be blocked or re-queued
        // with the peer still eligible. A missing local index is not a
        // mismatch: the enqueue path still classifies that write.
        let mismatched_placement = if expected_placement.is_some() {
            None
        } else {
            storage_module_by_id(&self.storage_modules.read().unwrap(), storage_module_id).and_then(
                |sm| {
                    let delivered_commitment =
                        unpacked_chunk.data_commitment(&sm.config.data_tree_geometry());
                    irys_domain::trace_index_read(irys_domain::DATA_SYNC, || {
                        sm.data_root_and_tx_offset_at(chunk_offset)
                    })
                    .ok()
                    .flatten()
                    .filter(|(placed_commitment, _, tx_offset)| {
                        *placed_commitment != delivered_commitment
                            || *tx_offset != unpacked_chunk.tx_offset
                    })
                    .map(|(placed_commitment, _, tx_offset)| {
                        (delivered_commitment, placed_commitment, tx_offset)
                    })
                },
            )
        };
        if let Some((delivered_commitment, placed_commitment, local_tx_offset)) =
            mismatched_placement
        {
            if !live {
                self.chunk_orchestrators
                    .get_mut(&storage_module_id)
                    .expect("orchestrator checked above")
                    .requeue_retired_attempt(chunk_offset)?;
                return Ok(());
            }
            self.reject_delivered_body(storage_module_id, chunk_offset, peer_addr)?;
            return Err(eyre::eyre!(
                "data sync rejected peer chunk at offset {chunk_offset}: fetched data commitment {delivered_commitment} tx_offset {} does not match the local data commitment {placed_commitment} tx_offset {local_tx_offset}",
                unpacked_chunk.tx_offset,
            ));
        }

        // The body is accepted. A live attempt earns the success credit: its
        // failure streak clears and its bytes count. A retired attempt keeps
        // the bytes and does not credit whoever serves the address now.
        metrics::record_data_sync_chunk_fetched();
        if live && let Some(orchestrator) = self.chunk_orchestrators.get(&storage_module_id) {
            orchestrator.credit_accepted_delivery(peer_addr);
        }

        let sm = storage_module_by_id(&self.storage_modules.read().unwrap(), storage_module_id)
            .ok_or_else(|| eyre::eyre!("storage_module_id {storage_module_id} not found"))?;

        let pa = sm.partition_assignment();
        let ledger_id = pa.and_then(|p| p.ledger_id);
        let slot_index = pa.and_then(|p| p.slot_index);
        let partition_hash = pa.map(|p| p.partition_hash);

        if sm.is_data_chunk_durable_at(chunk_offset) {
            return self.apply_sync_outcome(
                storage_module_id,
                chunk_offset,
                &unpacked_chunk,
                peer_addr,
                ledger_id,
                slot_index,
                partition_hash,
                DataSyncWriteOutcome::AlreadyDurable,
            );
        }
        if sm.is_data_write_pending_at(chunk_offset)
            || matches!(sm.get_chunk_type(&chunk_offset), Some(ChunkType::Data))
        {
            return self.apply_sync_outcome(
                storage_module_id,
                chunk_offset,
                &unpacked_chunk,
                peer_addr,
                ledger_id,
                slot_index,
                partition_hash,
                DataSyncWriteOutcome::AwaitingDurability,
            );
        }
        let enqueued = match sm.enqueue_ingress_batch(std::slice::from_ref(&unpacked_chunk)) {
            Ok(items) => items,
            Err(error) => {
                return self.apply_sync_outcome(
                    storage_module_id,
                    chunk_offset,
                    &unpacked_chunk,
                    peer_addr,
                    ledger_id,
                    slot_index,
                    partition_hash,
                    DataSyncWriteOutcome::Other(error.to_string()),
                );
            }
        };
        let Some(item) = enqueued.into_iter().next() else {
            return self.apply_sync_outcome(
                storage_module_id,
                chunk_offset,
                &unpacked_chunk,
                peer_addr,
                ledger_id,
                slot_index,
                partition_hash,
                DataSyncWriteOutcome::Other("data sync enqueue returned no item".to_string()),
            );
        };
        let outcome = classify_synced_chunk(&sm, &unpacked_chunk, chunk_offset, &item);
        self.apply_sync_outcome(
            storage_module_id,
            chunk_offset,
            &unpacked_chunk,
            peer_addr,
            ledger_id,
            slot_index,
            partition_hash,
            outcome,
        )
    }

    fn apply_sync_outcome(
        &mut self,
        storage_module_id: usize,
        chunk_offset: PartitionChunkOffset,
        unpacked_chunk: &UnpackedChunk,
        peer_addr: IrysAddress,
        ledger_id: Option<u32>,
        slot_index: Option<usize>,
        partition_hash: Option<irys_types::H256>,
        write_outcome: DataSyncWriteOutcome,
    ) -> eyre::Result<()> {
        match write_outcome {
            DataSyncWriteOutcome::AlreadyDurable => {
                metrics::record_data_sync_chunk_stored();
                if let Some(orchestrator) = self.chunk_orchestrators.get_mut(&storage_module_id) {
                    orchestrator.mark_chunk_already_durable(chunk_offset)?;
                }
                debug!(
                    storage_module.id = storage_module_id,
                    chunk.offset = %chunk_offset,
                    chunk.data_root = %unpacked_chunk.data_root,
                    ?ledger_id,
                    ?slot_index,
                    ?partition_hash,
                    peer.address = %peer_addr,
                    "data_sync chunk was already durably stored"
                );
            }
            DataSyncWriteOutcome::AwaitingDurability => {
                if let Some(orchestrator) = self.chunk_orchestrators.get_mut(&storage_module_id) {
                    orchestrator.note_body_buffered(chunk_offset)?;
                }
                debug!(
                    storage_module.id = storage_module_id,
                    chunk.offset = %chunk_offset,
                    chunk.data_root = %unpacked_chunk.data_root,
                    ?ledger_id,
                    ?slot_index,
                    ?partition_hash,
                    peer.address = %peer_addr,
                    "data_sync chunk buffered awaiting durable batch"
                );
            }
            DataSyncWriteOutcome::MissingDataRootIndex => {
                let reason = ChunkBlockReason::MissingDataRootIndex.as_metric_label();
                metrics::record_data_sync_chunk_write_failed(reason);
                metrics::record_data_sync_chunk_blocked(reason);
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
                    "data_sync write blocked: data_root not indexed in storage module; \
                     will re-queue when local index resolves this offset"
                );
                if let Some(orchestrator) = self.chunk_orchestrators.get_mut(&storage_module_id) {
                    orchestrator
                        .mark_chunk_blocked(chunk_offset, ChunkBlockReason::MissingDataRootIndex)?;
                }
            }
            DataSyncWriteOutcome::NoWriteableOffset => {
                metrics::record_data_sync_chunk_write_failed("no_writeable_offset");
                warn!(
                    storage_module.id = storage_module_id,
                    chunk.offset = %chunk_offset,
                    chunk.data_root = %unpacked_chunk.data_root,
                    chunk.tx_offset = %unpacked_chunk.tx_offset,
                    ?ledger_id,
                    ?slot_index,
                    ?partition_hash,
                    peer.address = %peer_addr,
                    reason = "no_writeable_offset",
                    "data_sync write had no Entropy target at expected offsets; re-queueing"
                );
                self.requeue_requested(storage_module_id, chunk_offset)?;
            }
            DataSyncWriteOutcome::Other(err) => {
                metrics::record_data_sync_chunk_write_failed("other");
                warn!(
                    storage_module.id = storage_module_id,
                    chunk.offset = %chunk_offset,
                    chunk.data_root = %unpacked_chunk.data_root,
                    chunk.tx_offset = %unpacked_chunk.tx_offset,
                    ?ledger_id,
                    ?slot_index,
                    ?partition_hash,
                    peer.address = %peer_addr,
                    reason = "other",
                    error = %err,
                    "data_sync write failed; re-queueing"
                );
                self.requeue_requested(storage_module_id, chunk_offset)?;
            }
        }
        Ok(())
    }

    /// A local write miss. A live attempt starts a new retry round. A retired
    /// attempt keeps the exclusions and the round already in progress.
    fn requeue_requested(
        &mut self,
        storage_module_id: usize,
        chunk_offset: PartitionChunkOffset,
    ) -> eyre::Result<()> {
        let Some(orchestrator) = self.chunk_orchestrators.get_mut(&storage_module_id) else {
            return Ok(());
        };
        let retired = orchestrator
            .chunk_requests
            .get(&chunk_offset)
            .and_then(|request| {
                matches!(request.request_state, ChunkRequestState::Requested(..))
                    .then_some(request.attempt_retired)
            });
        match retired {
            Some(true) => orchestrator.requeue_retired_attempt(chunk_offset)?,
            Some(false) => orchestrator.requeue_after_local_write_failure(chunk_offset)?,
            None => {}
        }
        Ok(())
    }

    #[tracing::instrument(level = "trace", skip_all, err)]
    fn on_chunk_failed(
        &mut self,
        storage_module_id: usize,
        chunk_offset: PartitionChunkOffset,
        peer_addr: IrysAddress,
        attempt: u64,
        failure_kind: ChunkFetchFailureKind,
    ) -> eyre::Result<()> {
        let live = self
            .chunk_orchestrators
            .get(&storage_module_id)
            .is_some_and(|orchestrator| orchestrator.attempt_matches(chunk_offset, attempt));
        if !live {
            return Ok(());
        }
        if let Some(orchestrator) = self.chunk_orchestrators.get_mut(&storage_module_id) {
            orchestrator.on_chunk_failed(chunk_offset, peer_addr, failure_kind)?;

            if failure_kind != ChunkFetchFailureKind::NotFound
                && let Some(pa) = orchestrator.storage_module.partition_assignment()
            {
                debug!(
                    "chunk failed: ledger:{:?}, slot_index:{:?} chunk_offset:{} peer:{} kind:{:?}",
                    pa.ledger_id, pa.slot_index, chunk_offset, peer_addr, failure_kind
                );
            }
        }
        Ok(())
    }

    fn handle_peer_disconnection(&mut self, peer_addr: IrysAddress) {
        // This read and the one inside reconciliation are not one critical
        // section. A handshake can restore the miner between them. Rows stay
        // Requested so reconciliation can release each slot before it requeues.
        // Moving them to Pending here would skip that release.
        let _still_served = self.peer_list.peer_by_mining_address(&peer_addr);
        #[cfg(test)]
        if let Some(rejoin) = self.between_peer_list_reads.take() {
            rejoin();
        }
        self.update_orchestrator_peers();
    }

    /// Point each manager at the peer the mining lookup selects now.
    /// Drop a manager when no peer serves its address. An API change drops
    /// interval hints from the previous endpoint.
    ///
    /// Outstanding attempts are retired before a manager is removed, so their
    /// slots release on that manager and not on whoever is inserted next.
    fn reconcile_bandwidth_managers(&mut self) {
        let mut forget: Vec<IrysAddress> = Vec::new();
        let mut retarget: Vec<(IrysAddress, std::net::SocketAddr)> = Vec::new();
        let mut removed: Vec<IrysAddress> = Vec::new();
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
                            retarget.push((miner, peer.address.api));
                            forget.push(miner);
                        }
                        manager.peer_address = peer.address;
                    }
                    None => {
                        // Keep the manager until its fetches have released.
                        removed.push(miner);
                        forget.push(miner);
                    }
                }
            }
        }
        // The new API does not inherit the old endpoint's failures, byte
        // window, exclusions, or in-flight fetches. Slots for fetches already
        // sent to the new API stay. The managers lock is not held here:
        // retiring writes that same lock.
        for (miner, new_api) in retarget {
            if let Some(manager) = self
                .active_peer_bandwidth_managers
                .write()
                .unwrap()
                .get_mut(&miner)
            {
                manager.reset_endpoint_health();
            }
            for orchestrator in self.chunk_orchestrators.values_mut() {
                orchestrator.retire_outstanding_attempts(miner, Some(new_api));
            }
        }
        for miner in &removed {
            for orchestrator in self.chunk_orchestrators.values_mut() {
                orchestrator.retire_outstanding_attempts(*miner, None);
            }
        }
        if !removed.is_empty() {
            let mut managers = self.active_peer_bandwidth_managers.write().unwrap();
            for miner in &removed {
                managers.remove(miner);
            }
        }
        for miner in forget {
            for orchestrator in self.chunk_orchestrators.values_mut() {
                orchestrator.assignee_intervals.forget(&miner);
            }
        }
    }

    #[tracing::instrument(level = "trace", skip_all)]
    fn handle_get_active_peers_list(
        &self,
        tx: oneshot::Sender<Arc<RwLock<HashMap<IrysAddress, PeerBandwidthManager>>>>,
    ) {
        if let Err(e) = tx.send(self.active_peer_bandwidth_managers.clone()) {
            tracing::error!("handle_get_active_peers_list() tx.send() error: {:?}", e);
        };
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
    /// For each local storage module assigned to a data ledger slot:
    /// - Checks if the module has entropy chunks requiring data
    /// - Ensures PeerBandwidthManagers exist for all peers storing relevant partition data
    ///
    /// This maintains an up-to-date mapping between peers and bandwidth managers
    /// for efficient chunk downloading across the network.
    #[tracing::instrument(level = "trace", skip_all)]
    fn sync_peer_partition_assignments(&mut self) {
        let storage_modules = self.storage_modules.read().unwrap().clone();

        // Loop though all the storage modules managed by the local node
        for storage_module in storage_modules {
            // Skip any storage modules not assigned to a data ledger
            let Some(pa) = storage_module.partition_assignment() else {
                continue;
            };

            let Some(ledger_id) = pa.ledger_id else {
                continue;
            };

            let Some(slot_index) = pa.slot_index else {
                continue;
            };

            // Check to see if the storage module has any entropy (packed) chunks that need data.
            // The live interval map is enough: rebuilding every span is the cost that
            // stalls a fragmented module, and pending-only entropy appears after the next sync.
            if !storage_module_has_entropy(&storage_module) {
                debug!("StorageModule has no entropy chunks\n{:?}", pa);
                continue;
            }

            // If it does, ensure there's a bandwidth manager for any peer storing the data for this storage module
            self.ensure_bandwidth_managers_for_peers(ledger_id, slot_index);
        }

        // Managers outlive a single slot. Replace each list with the epoch's
        // current data partitions for that miner, so a slot the peer left
        // does not stay preferred.
        self.replace_peer_assignments_from_epoch();
    }

    /// Updates the active_peers list and ensures there are PeerBandwidthManagers for
    /// any peers assigned to store the same slot data.
    #[tracing::instrument(level = "trace", skip_all)]
    fn ensure_bandwidth_managers_for_peers(&mut self, ledger_id: u32, slot_index: usize) {
        // Get the slot assignments for all partition hashes in this slot
        let epoch_snapshot = self.block_tree.read().canonical_epoch_snapshot();
        let slot_assignments: Vec<_> = epoch_snapshot
            .partition_assignments
            .data_partitions
            .values()
            .filter(|a| a.ledger_id == Some(ledger_id) && a.slot_index == Some(slot_index))
            .copied()
            .collect();

        // Loop though all of this slots assigned partition_hashes
        for pa in slot_assignments {
            // Use the mining address in the assignment to retrieve a peer from the global peer_list
            let Some(peer) = self.peer_list.peer_by_mining_address(&pa.miner_address) else {
                continue;
            };

            // Create the manager when this peer is new. Its partition list is
            // replaced from the epoch snapshot after every local slot is visited.
            let mut active_peers = self.active_peer_bandwidth_managers.write().unwrap();
            active_peers
                .entry(pa.miner_address)
                .or_insert(PeerBandwidthManager::new(
                    &pa.miner_address,
                    &peer,
                    &self.config,
                ));
        }
    }

    /// Set every live manager's partition list from the canonical epoch.
    ///
    /// The epoch read is dropped before the peer map is locked. The same
    /// order is used when a manager is created.
    fn replace_peer_assignments_from_epoch(&mut self) {
        let by_miner = {
            let epoch = self.block_tree.read().canonical_epoch_snapshot();
            let mut by_miner: HashMap<IrysAddress, Vec<_>> = HashMap::new();
            for assignment in epoch
                .partition_assignments
                .data_partitions
                .values()
                .copied()
            {
                by_miner
                    .entry(assignment.miner_address)
                    .or_default()
                    .push(assignment);
            }
            by_miner
        };
        let mut active = self.active_peer_bandwidth_managers.write().unwrap();
        for manager in active.values_mut() {
            manager.partition_assignments = by_miner
                .get(&manager.miner_address)
                .cloned()
                .unwrap_or_default();
        }
    }

    /// Ensure a PeerBandwidthManager exists for an online peer that is only a
    /// residual-hole fetch hint (ingress-proof signer), with no new partition
    /// assignment attached. Such peers are fetched via data_commitment + tx_offset.
    fn ensure_bandwidth_manager_for_peer(&mut self, miner_address: IrysAddress) -> bool {
        let Some(peer) = self.peer_list.peer_by_mining_address(&miner_address) else {
            return false;
        };
        if !peer.is_online {
            return false;
        }
        let mut active_peers = self.active_peer_bandwidth_managers.write().unwrap();
        active_peers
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
            Self::residual_data_commitments_in_caller(storage_module)
        })
    }

    fn residual_data_commitments_in_caller(
        storage_module: &StorageModule,
    ) -> Vec<(DataCommitment, u32)> {
        // Sample a bounded prefix of each entropy span. Walking a packing tail
        // offset by offset is one iteration per chunk in the partition.
        let (low, high) = sample_residual_entropy_offsets(storage_module);
        let mut roots = Vec::new();
        let mut seen = HashSet::new();
        for offset in low {
            push_residual_root(storage_module, offset, &mut roots, &mut seen);
        }
        // High samples exist only to fill the cap when the low holes produced
        // no indexed root. A root from the low holes ends the scan.
        if !roots.is_empty() {
            return roots;
        }
        for offset in high {
            push_residual_root(storage_module, offset, &mut roots, &mut seen);
        }
        roots
    }

    /// Online peers whose accepted ingress proofs cover sampled residual chunks.
    ///
    /// Ingress-proof gossip is **not** chunk replication — these addresses are
    /// hints for data_sync dual-fetch (data-commitment path). Cap at
    /// [`MAX_INGRESS_PROOF_SIGNER_PEERS`].
    fn collect_ingress_proof_signer_peers(
        &mut self,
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
                let Some(cdr) = irys_database::cached_data_root_by_commitment(tx, data_commitment)?
                else {
                    return Ok(Vec::new());
                };
                let mut tx_ids = cdr.txid_set;
                tx_ids.sort_unstable();
                tx_ids.dedup();
                let mut proofs = Vec::new();
                for tx_id in tx_ids {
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
                if address == local_miner || !seen.insert(address) {
                    continue;
                }
                if !self.ensure_bandwidth_manager_for_peer(address) {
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
        // Clone the storage modules list to avoid holding the read lock during iteration
        // This is lightweight since we're cloning Arc references, not the actual modules
        let storage_modules: Vec<Arc<StorageModule>> = {
            self.storage_modules
                .read()
                .unwrap()
                .iter()
                .cloned()
                .collect()
        };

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

            // Skip if we already have a chunk orchestrator for this storage module
            if self.chunk_orchestrators.contains_key(&sm_id) {
                continue;
            }

            // Skip unused storage modules without partition assignments (not yet capacity or data)
            let Some(pa) = sm.partition_assignment() else {
                continue;
            };

            // Skip capacity partitions - they store entropy, not data chunks that need syncing
            if pa.ledger_id.is_none() {
                continue;
            }

            // The fetcher is bound to this ledger. A second read inside the
            // constructor must still see the same ledger, or the build aborts.
            let ledger_id = pa.ledger_id.unwrap();
            let chunk_fetcher = (self.chunk_fetcher_factory)(ledger_id);

            let Some(orchestrator) = ChunkOrchestrator::try_new_for_ledger(
                sm.clone(),
                self.active_peer_bandwidth_managers.clone(),
                self.block_tree.clone(),
                &self.service_senders,
                chunk_fetcher,
                self.config.node_config.clone(),
                self.runtime_handle.clone(),
                self.db.clone(),
                ledger_id,
            ) else {
                continue;
            };

            self.chunk_orchestrators.insert(sm_id, orchestrator);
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

        // Collect storage_module IDs first to avoid borrowing conflicts
        let sm_ids: Vec<StorageModuleId> = self.chunk_orchestrators.keys().copied().collect();

        // Get a list of the best peers (by mining address) for each storage module
        let mut peer_updates: Vec<(StorageModuleId, Vec<IrysAddress>)> = Vec::new();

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
                    .filter(|m| {
                        m.partition_assignments.iter().any(|a| {
                            a.ledger_id == Some(ledger_id) && a.slot_index == pa.slot_index
                        })
                    })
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

            peer_updates.push((sm_id, best_peers));
        }

        // Add the peers to the orchestrators
        for (sm_id, best_peers) in peer_updates {
            // Skip ff we don't have an orchestrator for this storage_module
            let Some(orchestrator) = self.chunk_orchestrators.get_mut(&sm_id) else {
                warn!(
                    "Storage module with id: {sm_id} does not have a chunk_orchestrator and it should."
                );
                continue;
            };

            // Skip the add_peer() orchestrator fn and update current_peers directly
            orchestrator.current_peers = best_peers.clone();
        }
    }

    pub fn get_best_available_peers(
        &mut self,
        storage_module: &StorageModule,
        desired_count: usize,
    ) -> Vec<IrysAddress> {
        // Only return peers for storage modules that have active chunk orchestrators
        // This ensures we don't waste time finding peers for modules that aren't syncing
        if !self.chunk_orchestrators.contains_key(&storage_module.id) {
            return Vec::new();
        }

        // An epoch update can clear the assignment before SyncPartitions drops
        // this orchestrator.
        let Some(pa) = storage_module.partition_assignment() else {
            return Vec::new();
        };

        // Check to see that the partition hash hasn't been re-assigned to capacity and no longer
        // has any data to sync
        if pa.ledger_id.is_none() {
            // Capacity stores entropy, not ledger bodies. Membership sync drops
            // this orchestrator; until then there is nothing to fetch.
            return Vec::new();
        }

        let ledger_id = pa.ledger_id.unwrap();
        let slot_index = pa.slot_index;

        // Find all peers that are assigned to store data for the same ledger slot
        let assigned: Vec<IrysAddress> = {
            let active_peers = self.active_peer_bandwidth_managers.read().unwrap();
            let mut candidates: Vec<&PeerBandwidthManager> = active_peers
                .values()
                .filter(|peer_manager| peer_manager.is_assigned_to(ledger_id, slot_index))
                .collect();

            // Prioritize healthy peers with available bandwidth capacity
            candidates.sort_by(|a, b| {
                (b.health_score(), b.available_concurrency())
                    .partial_cmp(&(a.health_score(), a.available_concurrency()))
                    .unwrap_or(std::cmp::Ordering::Equal)
            });

            candidates
                .into_iter()
                .take(desired_count)
                .map(|peer_manager| peer_manager.miner_address)
                .collect()
        };

        // Expand with online ingress-proof signers for residual holes that already
        // have a data_commitment indexed. Assignees stay first (preferred path);
        // orchestrator `find_best_peer` also prefers assignees until excluded.
        //
        // Without this, empty×empty assignee loops never consult the upload/proof
        // node that still holds the body in cache (proof gossip ≠ chunk replication).
        let mut peers = assigned;
        let proof_signers = self.collect_ingress_proof_signer_peers(storage_module);
        for addr in proof_signers {
            if !peers.contains(&addr) {
                peers.push(addr);
            }
        }
        peers
    }
}

fn storage_module_has_entropy(storage_module: &StorageModule) -> bool {
    let limit = storage_module.partition_chunks();
    storage_module
        .label_runs()
        .iter()
        .take_while(|(interval, _)| u64::from(*interval.start()) < limit)
        .any(|(_, chunk_type)| *chunk_type == ChunkType::Entropy)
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

fn push_residual_root(
    storage_module: &StorageModule,
    offset: u32,
    roots: &mut Vec<(DataCommitment, u32)>,
    seen: &mut HashSet<(DataCommitment, u32)>,
) {
    let part_off = PartitionChunkOffset::from(offset);
    if let Ok(Some((data_commitment, _, tx_offset))) =
        storage_module.data_root_and_tx_offset_at(part_off)
        && seen.insert((data_commitment, tx_offset.0))
    {
        roots.push((data_commitment, tx_offset.0));
    }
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
    let intervals = storage_module.label_runs();
    let mut low = Vec::new();
    let mut high = Vec::new();
    let mut sampled = 0_usize;
    let threshold = chunk_orchestrator::LOW_OFFSET_PROBE_THRESHOLD;
    for (interval, chunk_type) in intervals.iter() {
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
            let low_end = end.min(threshold - 1);
            sampled = take_offset_prefix(start, low_end, sampled, &mut low);
        }
        if sampled >= MAX_RESIDUAL_OFFSETS_FOR_PROOF_SCAN || end < threshold {
            continue;
        }
        let high_start = start.max(threshold);
        if high_start <= end {
            sampled = take_offset_prefix(high_start, end, sampled, &mut high);
        }
    }
    (low, high)
}

fn take_offset_prefix(start: u32, end: u32, mut sampled: usize, out: &mut Vec<u32>) -> usize {
    if start > end {
        return sampled;
    }
    let mut offset = start;
    while sampled < MAX_RESIDUAL_OFFSETS_FOR_PROOF_SCAN {
        out.push(offset);
        sampled += 1;
        if offset == end {
            break;
        }
        offset += 1;
    }
    sampled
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
        let (shutdown_tx, shutdown_rx) = reth::tasks::shutdown::signal();
        let runtime_handle_clone = runtime_handle.clone();

        let handle = runtime_handle.spawn(
            async move {
                let data_sync_service = Self {
                    shutdown: shutdown_rx,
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
                };
                data_sync_service
                    .start()
                    .await
                    .expect("DataSync Service encountered an irrecoverable error")
            }
            .instrument(tracing::Span::current()),
        );

        TokioServiceHandle {
            name: "data_sync_service".to_string(),
            handle,
            shutdown_signal: shutdown_tx,
        }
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
mod peer_event_channel_tests {
    use super::{
        DataSyncService, DataSyncServiceInner, PeerEventChannelFault, peer_event_channel_fault,
    };
    use crate::chunk_fetcher::MockChunkFetcher;
    use crate::services::ServiceSenders;
    use irys_database::DatabaseProvider;
    use irys_database::DatabaseProviderTestExt as _;
    use irys_domain::{BlockTree, PeerList};
    use irys_testing_utils::TempDirBuilder;
    use irys_types::{Config, NodeConfig};
    use std::sync::{Arc, RwLock};
    use std::time::{Duration, Instant};

    #[tokio::test]
    async fn closed_peer_event_channel_stops_instead_of_spinning() {
        let tmp = TempDirBuilder::new().with_tracing().build();
        let mut node_config = NodeConfig::testing();
        node_config.base_directory = tmp.path().to_path_buf();
        let config = Config::new_with_random_peer_id(node_config);
        let env = DatabaseProvider::for_testing(
            &(tmp.path().join("db")),
            &(tmp.path().join("db")).join("cache"),
        )
        .expect("db");
        let (service_senders, _receivers) = ServiceSenders::new();
        let genesis = irys_testing_utils::new_mock_signed_header();
        let block_tree = BlockTree::new(&genesis, config.consensus.clone());
        let block_tree_guard =
            irys_domain::BlockTreeReadGuard::new(Arc::new(RwLock::new(block_tree)));
        let inner = DataSyncServiceInner::new(
            block_tree_guard,
            Arc::new(RwLock::new(Vec::new())),
            PeerList::test_mock().expect("peer list"),
            env,
            Box::new(|ledger_id| Arc::new(MockChunkFetcher::new(ledger_id as usize))),
            service_senders,
            config,
            tokio::runtime::Handle::current(),
            irys_domain::ChainSyncState::new(false, false),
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

        // The message sender and the shutdown signal stay alive. A dropped
        // message sender or a fired shutdown would leave the loop on another arm.
        // The service runs on its own thread: a closed broadcast receiver stays
        // ready, so `continue` never returns to this thread's timer.
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let started = Instant::now();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
                .expect("runtime");
            let result = runtime.block_on(service.run_until_stopped(&mut peer_rx));
            let _ = done_tx.send(result);
        });
        let report = done_rx.recv_timeout(Duration::from_millis(500));
        let elapsed = started.elapsed();
        drop(msg_tx);
        drop(shutdown_tx);
        match report {
            Ok(Ok(())) => {}
            Ok(Err(err)) => panic!("closed peer-event channel stopped with an error: {err:#}"),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                // The service thread is still inside the ready Closed receive.
                // Leave the process so the test binary does not wait on that thread.
                eprintln!("closed peer-event channel did not stop the service");
                std::process::exit(101);
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                panic!("service thread ended without a result");
            }
        }
        assert!(elapsed < Duration::from_millis(500), "elapsed {elapsed:?}");
    }

    #[test]
    fn lagged_peer_events_do_not_stop_the_loop() {
        let error = tokio::sync::broadcast::error::RecvError::Lagged(3);
        assert!(matches!(
            peer_event_channel_fault(error),
            PeerEventChannelFault::Lagged
        ));
    }
}

#[cfg(test)]
mod ingress_handoff_tests {
    use super::{
        DeliveryError, DeliveryPipeline, forward_chunk_to_ingress,
        ingress_error_is_invalid_peer_data, settle_delivery, unpack_off_loop,
    };
    use crate::chunk_ingress_service::{
        AdvisoryChunkIngressError, ChunkIngressError, CriticalChunkIngressError,
    };
    use crate::services::ServiceSenders;
    use irys_domain::{BlockTree, BlockTreeReadGuard};
    use irys_testing_utils::IrysBlockHeaderTestExt as _;
    use irys_types::DataRoot;
    use irys_types::{
        Base64, ChunkFormat, ConsensusConfig, H256, IrysAddress, IrysBlockHeader, PackedChunk,
        PartitionChunkOffset, TxChunkOffset, UnpackedChunk, partition::PartitionAssignment,
        partition_packing::PartitionPacking,
    };
    use std::{
        sync::{Arc, RwLock},
        time::Duration,
    };

    /// Canonical snapshot with one assignment, so a packed body can pass the
    /// pre-unpack check.
    fn block_tree_with_assignment(
        partition_hash: H256,
        miner_address: IrysAddress,
        iterations: u32,
    ) -> BlockTreeReadGuard {
        let mut genesis = IrysBlockHeader::new_mock_header();
        genesis.test_sign();
        let mut tree = BlockTree::new(&genesis, ConsensusConfig::testing());
        let mut snapshot = tree.canonical_epoch_snapshot().as_ref().clone();
        // Capacity, so a data-map-only lookup cannot pass.
        snapshot.partition_assignments.capacity_partitions.insert(
            partition_hash,
            PartitionAssignment {
                partition_hash,
                miner_address,
                ledger_id: None,
                slot_index: None,
                packing: PartitionPacking::Sha256Matrix { iterations },
            },
        );
        tree.blocks
            .get_mut(&genesis.block_hash)
            .expect("genesis block")
            .epoch_snapshot = Arc::new(snapshot);
        BlockTreeReadGuard::new(Arc::new(RwLock::new(tree)))
    }

    fn pipeline_for(
        unpack_permits: usize,
        chunk_size: u64,
        block_tree: BlockTreeReadGuard,
    ) -> DeliveryPipeline {
        let (service_senders, _receivers) = ServiceSenders::new();
        DeliveryPipeline {
            service_senders,
            unpack_permits: Arc::new(tokio::sync::Semaphore::new(unpack_permits)),
            ingress_permits: Arc::new(tokio::sync::Semaphore::new(1)),
            held_bodies: Arc::default(),
            // One segment per chunk: any chunk size is a valid geometry.
            data_tree_geometry: irys_types::data_tree::Geometry::new(chunk_size, 1)
                .expect("valid test geometry"),
            chain_id: 7,
            block_tree,
            chain_sync_state: irys_domain::ChainSyncState::new(false, false),
            timeout: Duration::from_secs(5),
        }
    }

    /// Same partition, miner, and iterations as [`packed_chunk`].
    fn pipeline(unpack_permits: usize, chunk_size: u64) -> DeliveryPipeline {
        pipeline_for(
            unpack_permits,
            chunk_size,
            block_tree_with_assignment(
                H256::repeat_byte(0x21),
                IrysAddress::from([3_u8; 20]),
                1_000,
            ),
        )
    }

    fn packed_chunk(data: &[u8], chunk_size: usize) -> PackedChunk {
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
        PackedChunk {
            data_root: DataRoot(H256::repeat_byte(0x31)),
            data_size: chunk_size as u64,
            data_path: Base64(vec![1, 2, 3]),
            bytes: Base64(
                irys_packing::packing_xor_vec_u8(entropy, data)
                    .expect("test data fits the entropy buffer"),
            ),
            tx_offset: TxChunkOffset::from(0_u32),
            packing_address,
            partition_offset,
            partition_hash,
            packing: irys_types::partition_packing::PartitionPacking::Sha256Matrix {
                iterations: 1_000,
            },
        }
    }

    /// A delivery that panics still yields a local error, which sends the
    /// offset back to pending instead of leaving it requested for good.
    #[tokio::test]
    async fn a_panicking_delivery_settles_to_a_local_error() {
        let delivery = async {
            if true {
                panic!("injected delivery panic");
            }
            Err(DeliveryError::Local("unreachable".to_string()))
        };
        let result = settle_delivery(delivery, Duration::from_secs(5)).await;
        assert!(
            matches!(
                &result,
                Err(DeliveryError::Local(message))
                    if message.contains("delivery task panicked: injected delivery panic")
            ),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn a_slow_delivery_settles_to_a_local_error() {
        let result = settle_delivery(
            std::future::pending::<Result<UnpackedChunk, DeliveryError>>(),
            Duration::from_millis(10),
        )
        .await;
        assert!(
            matches!(&result, Err(DeliveryError::Local(message)) if message.contains("longer than")),
            "{result:?}"
        );
    }

    /// A packed body is unpacked on the blocking pool, and only while a
    /// permit is free.
    #[tokio::test]
    async fn packed_body_is_unpacked_off_the_loop_under_the_permit_bound() {
        let chunk_size = 64_usize;
        let data: Vec<u8> = (0..chunk_size)
            .map(|i| u8::try_from(i).expect("byte"))
            .collect();
        let packed = packed_chunk(&data, chunk_size);
        let blocked = pipeline(0, chunk_size as u64);
        let permits = Arc::clone(&blocked.unpack_permits);
        let waiting = tokio::spawn({
            let packed = packed.clone();
            async move { unpack_off_loop(ChunkFormat::Packed(packed), &blocked).await }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!waiting.is_finished(), "no permit, so no unpack");
        permits.add_permits(1);
        let unpacked = tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .expect("a free permit lets the unpack run")
            .expect("task")
            .expect("unpack");
        assert_eq!(unpacked.bytes.0, data);
        assert_eq!(unpacked.data_root, packed.data_root);
        assert_eq!(unpacked.data_path, packed.data_path);
        assert_eq!(
            permits.available_permits(),
            1,
            "the permit is returned after the unpack"
        );

        let already = UnpackedChunk {
            bytes: Base64(data.clone()),
            ..UnpackedChunk::default()
        };
        let passed = unpack_off_loop(
            ChunkFormat::Unpacked(already.clone()),
            &pipeline(0, chunk_size as u64),
        )
        .await
        .expect("an unpacked body needs no permit");
        assert_eq!(passed, already);
    }

    /// A packed body whose iterations the snapshot did not assign is an invalid
    /// body. The check names both packings and returns before unpack: an unpack
    /// at `u32::MAX` would not finish inside [`DELIVERY_TIMEOUT`].
    #[tokio::test]
    async fn peer_chunk_with_wrong_packing_is_rejected_before_unpack() {
        let partition_hash = H256::repeat_byte(0x44);
        let miner_a = IrysAddress::repeat_byte(0xA1);
        // No unpack permit. A missed packing check waits instead of hashing u32::MAX.
        let pipe = pipeline_for(
            0,
            32,
            block_tree_with_assignment(partition_hash, miner_a, 3),
        );
        let packed = PackedChunk {
            partition_hash,
            packing_address: miner_a,
            bytes: Base64(vec![1_u8; 32]),
            data_size: 32,
            ..PackedChunk::for_test(PartitionPacking::Sha256Matrix {
                iterations: u32::MAX,
            })
        };
        let result = tokio::time::timeout(
            super::DELIVERY_TIMEOUT,
            unpack_off_loop(ChunkFormat::Packed(packed), &pipe),
        )
        .await
        .expect("the packing check rejects the chunk inside the delivery timeout");
        let Err(DeliveryError::InvalidBody(message)) = result else {
            panic!("expected InvalidBody from the packing check, got {result:?}");
        };
        assert!(
            message.contains("chunk packing Sha256Matrix { iterations: 4294967295 }")
                && message.contains("assignment packing Sha256Matrix { iterations: 3 }"),
            "packing check must name the mismatch, got {message}"
        );
    }

    /// A packed body longer than a chunk would index past the entropy. It is
    /// the peer's fault, not a local unpack failure.
    #[tokio::test]
    async fn oversized_packed_body_is_invalid_peer_data() {
        let chunk_size = 64_usize;
        let mut packed = packed_chunk(&[0_u8; 64], chunk_size);
        packed.bytes.0.push(0);
        let error = unpack_off_loop(ChunkFormat::Packed(packed), &pipeline(1, 64))
            .await
            .expect_err("an oversized body is rejected");
        assert!(matches!(error, DeliveryError::InvalidBody(_)), "{error}");
        assert!(error.is_peer_fault());
        assert!(!DeliveryError::Local("timeout".to_string()).is_peer_fault());
    }

    /// An unpacked body longer than a chunk is the peer's fault. It is
    /// rejected before any unpack work, including when no unpack permit is free.
    #[tokio::test]
    async fn oversized_unpacked_body_is_invalid_peer_data() {
        let chunk_size = 64_usize;
        let unpacked = UnpackedChunk {
            bytes: Base64(vec![0_u8; chunk_size + 1]),
            ..UnpackedChunk::default()
        };
        let error = unpack_off_loop(
            ChunkFormat::Unpacked(unpacked),
            &pipeline(0, chunk_size as u64),
        )
        .await
        .expect_err("an oversized unpacked body is rejected");
        assert!(matches!(error, DeliveryError::InvalidBody(_)), "{error}");
        assert!(error.is_peer_fault());
    }

    #[tokio::test]
    async fn closed_ingress_channel_fails_the_handoff() {
        let (senders, receivers) = ServiceSenders::new();
        drop(receivers.chunk_ingress);

        assert!(
            forward_chunk_to_ingress(&senders, UnpackedChunk::default())
                .await
                .is_err(),
            "data sync must not credit a body that ingress cannot durably acknowledge"
        );
    }

    #[test]
    fn only_validation_failures_penalize_the_source_peer() {
        assert!(ingress_error_is_invalid_peer_data(
            &ChunkIngressError::Critical(CriticalChunkIngressError::InvalidProof,)
        ));
        assert!(!ingress_error_is_invalid_peer_data(
            &ChunkIngressError::Critical(CriticalChunkIngressError::DatabaseError,)
        ));
        assert!(!ingress_error_is_invalid_peer_data(
            &ChunkIngressError::Advisory(AdvisoryChunkIngressError::PartialWrite,)
        ));
    }
}

#[cfg(test)]
mod storage_module_lookup_tests {
    use super::storage_module_by_id;
    use irys_domain::{StorageModule, StorageModuleInfo};
    use irys_testing_utils::TempDirBuilder;
    use irys_types::{
        Config, DataLedger, H256, IrysAddress, PartitionChunkOffset,
        partition::PartitionAssignment, partition_chunk_offset_ie,
    };
    use std::sync::Arc;

    fn test_sm(id: usize, ledger: Option<u32>, base: &std::path::Path) -> Arc<StorageModule> {
        let node_config = super::sync_test_node_config(&base.join(format!("sm-{id}")), 4);
        let config = Config::new_with_random_peer_id(node_config);
        let pa = ledger.map(|ledger_id| PartitionAssignment {
            ledger_id: Some(ledger_id),
            slot_index: Some(0),
            miner_address: IrysAddress::from([1_u8; 20]),
            partition_hash: H256::random(),
            packing: irys_types::partition_packing::PartitionPacking::legacy(&config.consensus),
        });
        let info = StorageModuleInfo {
            id,
            partition_assignment: pa,
            submodules: vec![(partition_chunk_offset_ie!(0, 4), "chunks".into())],
        };
        Arc::new(StorageModule::new(&info, &config).expect("storage module"))
    }

    /// Regression: module vec is ledger-order, not id-order. Lookup must use
    /// `StorageModule::id`, not the vec index — otherwise term-ledger SMs
    /// (high directory ids, mid insertion rank) get empty data-sync peers.
    #[test]
    fn storage_module_by_id_ignores_vec_index() {
        let tmp = TempDirBuilder::new().with_tracing().build();
        // Mimic the drive verdict placement order (ledger priority):
        // Publish(id=0), Submit(id=1), OneYear(id=7), ThirtyDay(id=6).
        let modules = vec![
            test_sm(0, Some(DataLedger::Publish.into()), tmp.path()),
            test_sm(1, Some(DataLedger::Submit.into()), tmp.path()),
            test_sm(7, Some(DataLedger::OneYear.into()), tmp.path()),
            test_sm(6, Some(DataLedger::ThirtyDay.into()), tmp.path()),
        ];

        assert_eq!(storage_module_by_id(&modules, 0).unwrap().id, 0);
        assert_eq!(storage_module_by_id(&modules, 1).unwrap().id, 1);
        assert_eq!(storage_module_by_id(&modules, 7).unwrap().id, 7);
        assert_eq!(storage_module_by_id(&modules, 6).unwrap().id, 6);
        // Vec-index 2 is OneYear (id=7) — must NOT be returned for id=2.
        assert!(storage_module_by_id(&modules, 2).is_none());
        // Old bug: modules.get(7) would be None (len=4); by-id finds id=7 at index 2.
        assert_eq!(
            storage_module_by_id(&modules, 7)
                .unwrap()
                .partition_assignment()
                .unwrap()
                .ledger_id,
            Some(DataLedger::OneYear.into())
        );
    }
}

#[cfg(test)]
mod ingress_proof_peer_tests {
    use super::DataSyncServiceInner;
    use crate::chunk_fetcher::MockChunkFetcher;
    use crate::services::ServiceSenders;
    use irys_database::DatabaseProvider;
    use irys_database::db::DatabaseProviderCacheExt as _;
    use irys_database::{
        DatabaseProviderTestExt as _, cache_data_root, store_external_ingress_proof_checked,
    };
    use irys_domain::{BlockTree, PeerList, StorageModule, StorageModuleInfo};
    use irys_testing_utils::TempDirBuilder;
    use irys_types::{
        Config, DataLedger, DataTransactionLedger, H256, IrysAddress, IrysBlockHeader, IrysPeerId,
        LedgerChunkOffset, LedgerChunkRange, PartitionChunkOffset, PeerAddress, PeerListItem,
        PeerScore, ProtocolVersion, ingress::IngressProof, irys::IrysSigner,
        ledger_chunk_offset_ii, partition::PartitionAssignment, partition_chunk_offset_ie,
    };
    use nodit::interval::ii;
    use std::{
        net::{IpAddr, Ipv4Addr, SocketAddr},
        sync::{Arc, RwLock},
    };

    /// Residual Entropy hole with an online ingress-proof signer must expand
    /// `get_best_available_peers` beyond assignees-only — otherwise empty×empty
    /// assignee loops never try the proof generator that holds the body in cache.
    #[tokio::test]
    async fn data_sync_uses_a_signer_only_for_chunks_in_its_range() {
        let tmp = TempDirBuilder::new().with_tracing().build();
        let chunk_size = 32_u64;
        let node_config = super::sync_test_node_config(tmp.path(), 20);
        let config = Config::new_with_random_peer_id(node_config);

        // Assignee SM with residual hole: tx indexed, no body written.
        let assignee = IrysAddress::from([0xAA; 20]);
        let prover = IrysAddress::from([0xBB; 20]);
        let pa = PartitionAssignment {
            ledger_id: Some(DataLedger::Submit.into()),
            slot_index: Some(0),
            miner_address: assignee,
            partition_hash: H256::random(),
            packing: irys_types::partition_packing::PartitionPacking::legacy(&config.consensus),
        };
        let sm = Arc::new(
            StorageModule::new(
                &StorageModuleInfo {
                    id: 0,
                    partition_assignment: Some(pa),
                    submodules: vec![(partition_chunk_offset_ie!(0, 20), "hdd0".into())],
                },
                &config,
            )
            .expect("sm"),
        );
        sm.pack_with_zeros();

        let data_size = (chunk_size * 2) as usize;
        let data_bytes = vec![7_u8; data_size];
        let irys = IrysSigner::random_signer(&config.consensus);
        let tx = irys.create_transaction(data_bytes, H256::zero()).unwrap();
        let tx = irys.sign_transaction(tx).unwrap();
        let (_tx_root, proofs) =
            DataTransactionLedger::merklize_tx_root(std::slice::from_ref(&tx.header));
        sm.index_transaction_data(
            &tx.header,
            &proofs[0].proof,
            LedgerChunkRange(ledger_chunk_offset_ii!(0, 1)),
            0,
        )
        .expect("index");
        assert!(sm.write_chunk(
            PartitionChunkOffset::from(1),
            vec![9_u8; chunk_size as usize],
            irys_domain::ChunkType::Data,
        ));
        sm.force_sync_pending_chunks().expect("persist chunk 1");

        // Main DB: CDR + ingress proof from prover (non-assignee).
        let db = DatabaseProvider::for_testing(
            &tmp.path().join("irys_db"),
            &tmp.path().join("irys_db").join("cache"),
        )
        .unwrap();
        db.update_cache_eyre(|wtx| {
            cache_data_root(wtx, &tx.header, None, &config.data_tree_geometry())?;
            let proof = IngressProof::V2(irys_types::ingress::IngressProofV2 {
                signature: Default::default(),
                tx_id: tx.header.id,
                data_root: tx.header.data_root,
                data_size: tx.header.data_size,
                chunk_start: 1,
                chunk_end: 2,
                ingress_root: irys_types::IngressRoot(H256::random()),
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
        .unwrap();

        // Peer list: assignee + online prover (no Submit assignment for prover).
        // Distinct gossip sockets — two processes cannot share a listen address.
        let (service_senders, _rx) = ServiceSenders::new();
        let assignee_api = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9998);
        let prover_api = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9999);
        let peers = vec![
            PeerListItem {
                peer_id: IrysPeerId::from(assignee),
                mining_address: assignee,
                address: PeerAddress {
                    gossip: assignee_api,
                    api: assignee_api,
                    ..Default::default()
                },
                reputation_score: PeerScore::new(PeerScore::INITIAL),
                response_time: 0,
                last_seen: 0,
                is_online: true,
                protocol_version: ProtocolVersion::default(),
                ..Default::default()
            },
            PeerListItem {
                peer_id: IrysPeerId::from(prover),
                mining_address: prover,
                address: PeerAddress {
                    gossip: prover_api,
                    api: prover_api,
                    ..Default::default()
                },
                reputation_score: PeerScore::new(PeerScore::INITIAL),
                response_time: 0,
                last_seen: 0,
                is_online: true,
                protocol_version: ProtocolVersion::default(),
                ..Default::default()
            },
        ];
        let peer_list = PeerList::from_peers(
            peers,
            service_senders.peer_network.clone(),
            &config,
            tokio::sync::broadcast::channel(8).0,
        )
        .expect("peer list");

        let mut genesis = IrysBlockHeader::new_mock_header();
        {
            use irys_testing_utils::IrysBlockHeaderTestExt as _;
            genesis.test_sign();
        }
        let block_tree = BlockTree::new(&genesis, config.consensus.clone());
        let block_tree_guard =
            irys_domain::BlockTreeReadGuard::new(Arc::new(RwLock::new(block_tree)));

        let storage_modules = Arc::new(RwLock::new(vec![sm.clone()]));
        let factory: crate::chunk_fetcher::ChunkFetcherFactory =
            Box::new(|ledger_id| Arc::new(MockChunkFetcher::new(ledger_id as usize)));

        let mut inner = DataSyncServiceInner::new(
            block_tree_guard,
            storage_modules,
            peer_list,
            db,
            factory,
            service_senders,
            config,
            tokio::runtime::Handle::current(),
            irys_domain::ChainSyncState::new(false, false),
        );

        // Manually ensure assignee bandwidth manager with matching PA (epoch snapshot
        // is empty in this unit fixture; production path fills this from epoch).
        {
            let peer = inner
                .peer_list
                .peer_by_mining_address(&assignee)
                .expect("assignee peer");
            let mut managers = inner.active_peer_bandwidth_managers.write().unwrap();
            let entry = managers.entry(assignee).or_insert_with(|| {
                crate::data_sync_service::peer_bandwidth_manager::PeerBandwidthManager::new(
                    &assignee,
                    &peer,
                    &inner.config,
                )
            });
            if !entry.partition_assignments.contains(&pa) {
                entry.partition_assignments.push(pa);
            }
        }

        // DataSyncServiceInner::new already creates orchestrators for data-assigned SMs.
        assert!(
            inner.chunk_orchestrators.contains_key(&sm.id),
            "orchestrator must exist for residual-hole peer selection"
        );

        let peers = inner.get_best_available_peers(&sm, 4);
        assert!(
            !peers.contains(&prover),
            "the signer proves chunk 1, but the residual hole is chunk 0"
        );

        inner
            .db
            .update_cache_eyre(|wtx| {
                let proof = IngressProof::V2(irys_types::ingress::IngressProofV2 {
                    signature: Default::default(),
                    tx_id: tx.header.id,
                    data_root: tx.header.data_root,
                    data_size: tx.header.data_size,
                    chunk_start: 0,
                    chunk_end: 1,
                    ingress_root: irys_types::IngressRoot(H256::random()),
                    chain_id: inner.config.consensus.chain_id,
                    anchor: H256::zero(),
                });
                store_external_ingress_proof_checked(
                    wtx,
                    &proof,
                    prover,
                    &inner.config.data_tree_geometry(),
                    Some(u64::MAX),
                    0,
                    0,
                    |_| Ok(Some(0)),
                )?;
                Ok(())
            })
            .expect("store matching range proof");

        let peers = inner.get_best_available_peers(&sm, 4);
        assert!(
            peers.contains(&prover),
            "online ingress-proof signer must be in peer set for residual hole; got {peers:?}"
        );
        // Assignees preferred first when present.
        if peers.contains(&assignee) {
            assert_eq!(
                peers[0], assignee,
                "assigned peers should be ordered before proof signers"
            );
        }
    }
}

#[cfg(test)]
mod write_outcome_tests {
    use super::{DataSyncWriteOutcome, attempt_data_sync_write};
    use irys_domain::{StorageModule, StorageModuleInfo, WriteDataChunkError};
    use irys_testing_utils::TempDirBuilder;
    use irys_types::DataRoot;
    use irys_types::{
        Config, DataLedger, DataTransactionLedger, H256, IrysAddress, LedgerChunkOffset,
        LedgerChunkRange, PartitionChunkOffset, StorageSyncConfig, TxChunkOffset, UnpackedChunk,
        irys::IrysSigner, ledger_chunk_offset_ii, partition::PartitionAssignment,
        partition_chunk_offset_ie,
    };
    use nodit::interval::ii;
    use std::sync::Arc;

    /// Unindexed data_commitment must classify as MissingDataRootIndex (not Other/requeue thrash).
    #[tokio::test]
    async fn unindexed_data_root_classifies_as_missing_index() {
        let tmp = TempDirBuilder::new().with_tracing().build();
        let num_chunks = 4_u64;
        let chunk_size = 32_u64;
        let node_config = super::sync_test_node_config(tmp.path(), num_chunks);
        let config = Config::new_with_random_peer_id(node_config);

        let pa = PartitionAssignment {
            ledger_id: Some(DataLedger::Publish.into()),
            slot_index: Some(0),
            miner_address: IrysAddress::from([7_u8; 20]),
            partition_hash: H256::random(),
            packing: irys_types::partition_packing::PartitionPacking::legacy(&config.consensus),
        };
        let info = StorageModuleInfo {
            id: 0,
            partition_assignment: Some(pa),
            submodules: vec![(
                partition_chunk_offset_ie!(0, num_chunks as u32),
                "chunks".into(),
            )],
        };
        let sm = Arc::new(StorageModule::new(&info, &config).expect("storage module"));
        // Packed entropy, but deliberately no index_transaction_data — peer-4 hole case.
        sm.pack_with_zeros();

        let chunk = UnpackedChunk {
            data_root: DataRoot(H256::random()),
            data_size: chunk_size,
            data_path: vec![1, 2, 3, 4].into(),
            bytes: vec![0xcd; chunk_size as usize].into(),
            tx_offset: TxChunkOffset::from(0_u32),
        };

        let err = sm
            .write_data_chunk(&chunk)
            .expect_err("unindexed data_root must fail write");
        assert!(
            matches!(err, WriteDataChunkError::DataRootNotFound),
            "expected DataRootNotFound, got: {err:?}"
        );

        let outcome = attempt_data_sync_write(&sm, &chunk, PartitionChunkOffset::from(0_u32)).await;
        assert_eq!(outcome, DataSyncWriteOutcome::MissingDataRootIndex);
    }

    #[tokio::test]
    async fn successful_data_sync_write_stays_buffered_below_sync_threshold() {
        let tmp = TempDirBuilder::new().with_tracing().build();
        let num_chunks = 10_u64;
        let chunk_size = 32_u64;
        let mut node_config = super::sync_test_node_config(tmp.path(), num_chunks);
        node_config.storage = StorageSyncConfig {
            num_writes_before_sync: num_chunks,
            max_pending_write_bytes: None,
            entropy_sweep_interval_millis: 0,
            min_durable_interval_ms: 0,
            ..StorageSyncConfig::default()
        };
        let config = Config::new_with_random_peer_id(node_config);
        let info = StorageModuleInfo {
            id: 0,
            partition_assignment: Some(PartitionAssignment {
                ledger_id: Some(DataLedger::Publish.into()),
                slot_index: Some(0),
                miner_address: IrysAddress::from([7_u8; 20]),
                partition_hash: H256::random(),
                packing: irys_types::partition_packing::PartitionPacking::legacy(&config.consensus),
            }),
            submodules: vec![(
                partition_chunk_offset_ie!(0, num_chunks as u32),
                "chunks".into(),
            )],
        };
        let sm = Arc::new(StorageModule::new(&info, &config).expect("storage module"));
        sm.pack_with_zeros();

        let offset = PartitionChunkOffset::from(0_u32);
        let signer = IrysSigner::random_signer(&config.consensus);
        let tx = signer
            .create_transaction(vec![0xcd; chunk_size as usize], H256::zero())
            .expect("tx");
        let (_, proofs) = DataTransactionLedger::merklize_tx_root(std::slice::from_ref(&tx.header));
        sm.index_transaction_data(
            &tx.header,
            &proofs[0].proof,
            LedgerChunkRange(ledger_chunk_offset_ii!(0, 0)),
            0,
        )
        .expect("index transaction");
        let chunk = tx.data_chunks().expect("chunk").remove(0);

        assert_eq!(
            attempt_data_sync_write(&sm, &chunk, offset).await,
            DataSyncWriteOutcome::AwaitingDurability
        );
        assert!(
            sm.has_pending_writes(),
            "the per-chunk data-sync path must not force a below-threshold fsync"
        );
        assert!(
            !sm.is_data_chunk_durable_at(offset),
            "buffered Data must not be reported as durable"
        );
    }
}

#[cfg(test)]
mod body_migration_holes_routing_tests {
    use super::chunk_orchestrator::ChunkRequestState;
    use super::{DataSyncServiceInner, DataSyncServiceMessage};
    use crate::chunk_fetcher::MockChunkFetcher;
    use crate::services::ServiceSenders;
    use irys_database::DatabaseProvider;
    use irys_database::DatabaseProviderTestExt as _;
    use irys_domain::{BlockTree, PeerList, StorageModule, StorageModuleInfo};
    use irys_testing_utils::TempDirBuilder;
    use irys_types::{
        Config, DataLedger, H256, IrysAddress, IrysBlockHeader, PartitionChunkOffset,
        partition::PartitionAssignment, partition_chunk_offset_ie,
    };
    use std::sync::{Arc, RwLock};

    /// The service message reaches the orchestrator for that storage-module id.
    /// An unknown id is ignored.
    #[tokio::test]
    async fn body_migration_holes_message_queues_on_that_storage_module() {
        let tmp = TempDirBuilder::new().with_tracing().build();
        let config = Config::new_with_random_peer_id(super::sync_test_node_config(tmp.path(), 4));
        let sm = Arc::new(
            StorageModule::new(
                &StorageModuleInfo {
                    id: 3,
                    partition_assignment: Some(PartitionAssignment {
                        ledger_id: Some(DataLedger::Publish.into()),
                        slot_index: Some(0),
                        miner_address: IrysAddress::from([1_u8; 20]),
                        partition_hash: H256::random(),
                        packing: irys_types::partition_packing::PartitionPacking::legacy(
                            &config.consensus,
                        ),
                    }),
                    submodules: vec![(partition_chunk_offset_ie!(0, 4), "chunks".into())],
                },
                &config,
            )
            .expect("storage module"),
        );
        sm.pack_with_zeros();

        let db = DatabaseProvider::for_testing(
            &(tmp.path().join("db")),
            &(tmp.path().join("db")).join("cache"),
        )
        .expect("db");
        let (service_senders, _receivers) = ServiceSenders::new();
        let mut genesis = IrysBlockHeader::new_mock_header();
        {
            use irys_testing_utils::IrysBlockHeaderTestExt as _;
            genesis.test_sign();
        }
        let block_tree = BlockTree::new(&genesis, config.consensus.clone());
        let block_tree_guard =
            irys_domain::BlockTreeReadGuard::new(Arc::new(RwLock::new(block_tree)));
        let peer_list = PeerList::from_peers(
            Vec::new(),
            service_senders.peer_network.clone(),
            &config,
            tokio::sync::broadcast::channel(8).0,
        )
        .expect("peer list");
        let factory: crate::chunk_fetcher::ChunkFetcherFactory =
            Box::new(|ledger_id| Arc::new(MockChunkFetcher::new(ledger_id as usize)));
        let mut inner = DataSyncServiceInner::new(
            block_tree_guard,
            Arc::new(RwLock::new(vec![sm.clone()])),
            peer_list,
            db,
            factory,
            service_senders,
            config,
            tokio::runtime::Handle::current(),
            irys_domain::ChainSyncState::new(false, false),
        );

        let orchestrator = inner
            .chunk_orchestrators
            .get(&sm.id)
            .expect("orchestrator for the assigned module");
        assert!(orchestrator.chunk_requests.is_empty());

        inner
            .handle_message(DataSyncServiceMessage::BodyMigrationHoles {
                storage_module_id: 99,
                chunk_offsets: vec![PartitionChunkOffset::from(0)],
            })
            .await
            .expect("unknown storage module is ignored");
        assert!(!inner.chunk_orchestrators.contains_key(&99));
        assert!(inner.chunk_orchestrators[&sm.id].chunk_requests.is_empty());

        inner
            .handle_message(DataSyncServiceMessage::BodyMigrationHoles {
                storage_module_id: sm.id,
                chunk_offsets: vec![PartitionChunkOffset::from(0), PartitionChunkOffset::from(1)],
            })
            .await
            .expect("holes are routed");
        let orchestrator = &inner.chunk_orchestrators[&sm.id];
        assert!(matches!(
            orchestrator.chunk_requests[&PartitionChunkOffset::from(0)].request_state,
            ChunkRequestState::Pending
        ));
        assert!(matches!(
            orchestrator.chunk_requests[&PartitionChunkOffset::from(1)].request_state,
            ChunkRequestState::Pending
        ));
    }
}

#[cfg(test)]
mod peer_chunk_validation_tests {
    use super::chunk_orchestrator::{ChunkRequest, ChunkRequestState};
    use super::peer_bandwidth_manager::PeerBandwidthManager;
    use super::{DataSyncServiceInner, DataSyncServiceMessage, DeliveryError};
    use crate::chunk_fetcher::MockChunkFetcher;
    use crate::chunk_ingress_service::{
        AdvisoryChunkIngressError, ChunkIngressError, ChunkIngressMessage, ChunkIngressSource,
    };
    use crate::services::ServiceSenders;
    use irys_database::DatabaseProvider;
    use irys_database::DatabaseProviderTestExt as _;
    use irys_database::db::DatabaseProviderCacheExt as _;
    use irys_domain::{BlockTree, ChunkType, PeerList, StorageModule, StorageModuleInfo};
    use irys_testing_utils::TempDirBuilder;
    use irys_types::DataRoot;
    use irys_types::{
        Base64, ChunkFormat, Config, DataLedger, H256, IrysAddress, IrysBlockHeader,
        LedgerChunkOffset, LedgerChunkRange, PartitionChunkOffset, PeerListItem, Traced,
        TxChunkOffset, UnpackedChunk, irys::IrysSigner, ledger_chunk_offset_ii,
        partition::PartitionAssignment, partition_chunk_offset_ie,
        partition_packing::PartitionPacking,
    };
    use nodit::interval::ii;
    use std::{
        net::SocketAddr,
        sync::{Arc, RwLock},
        time::{Duration, Instant},
    };
    use tokio::sync::mpsc::UnboundedReceiver;

    /// Data sync sends a fetched chunk to ingress marked as fetched, so a
    /// chunk that lands on a storage placement with no cache row does not
    /// park.
    #[tokio::test]
    async fn fetched_chunk_goes_to_ingress_marked_not_to_park() {
        let (service_senders, receivers) = ServiceSenders::new();
        let mut ingress_rx = receivers.chunk_ingress;
        let forward = tokio::spawn(async move {
            super::forward_chunk_to_ingress(&service_senders, UnpackedChunk::default()).await
        });
        let (msg, _span) = ingress_rx
            .recv()
            .await
            .expect("data sync sends the chunk to ingress")
            .into_parts();
        let ChunkIngressMessage::IngestChunk(_, Some(reply), None, source) = msg else {
            panic!("expected an IngestChunk with a reply, got {msg:?}");
        };
        assert_eq!(
            source,
            ChunkIngressSource::Fetched,
            "a fetched chunk must not park"
        );
        reply.send(Ok(())).expect("forward waits for the reply");
        forward
            .await
            .expect("forward task")
            .expect("ingress answered Ok");
    }

    /// Deliver `chunk` as a peer body, then apply the result the spawned
    /// ingress sends back, the way the service loop does.
    async fn deliver(
        inner: &mut DataSyncServiceInner,
        data_sync_rx: &mut UnboundedReceiver<Traced<DataSyncServiceMessage>>,
        storage_module_id: usize,
        offset: PartitionChunkOffset,
        peer: IrysAddress,
        chunk: ChunkFormat,
    ) -> eyre::Result<()> {
        inner.on_chunk_completed(
            storage_module_id,
            offset,
            peer,
            std::net::SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED), 0),
            1,
            chunk,
        )?;
        let (msg, _span) = data_sync_rx
            .recv()
            .await
            .expect("ingress result")
            .into_parts();
        let DataSyncServiceMessage::ChunkIngressed {
            storage_module_id,
            chunk_offset,
            peer_address,
            attempt,
            requested_at,
            direct,
            result,
        } = msg
        else {
            panic!("expected ChunkIngressed");
        };
        inner.on_chunk_ingressed(
            storage_module_id,
            chunk_offset,
            peer_address,
            attempt,
            requested_at,
            direct,
            result,
        )
    }

    fn mark_requested(
        inner: &mut DataSyncServiceInner,
        storage_module_id: usize,
        offset: PartitionChunkOffset,
        peer: IrysAddress,
    ) {
        let expected_placement = inner.local_placement(storage_module_id, offset);
        let orchestrator = inner
            .chunk_orchestrators
            .get_mut(&storage_module_id)
            .expect("orchestrator");
        orchestrator.chunk_requests.insert(
            offset,
            ChunkRequest {
                excluded: Default::default(),
                request_state: ChunkRequestState::Requested(peer, Instant::now()),
                attempt_count: 1,
                retry_round: 0,
                ready_since: Instant::now(),
                local_cache_miss: false,
                body_in_ingress: false,
                expected_placement,
                fetch_api: None,
                attempt_id: Some(1),
                attempt_retired: false,
            },
        );
    }

    /// Ingress answers `Ok` without looking at the bytes. Data sync must still
    /// reject a body whose length or hash does not match its own data path,
    /// and it must store a body that does match.
    #[tokio::test]
    async fn peer_bytes_must_match_their_data_path_before_enqueue() {
        let tmp = TempDirBuilder::new().with_tracing().build();
        let chunk_size = 32_u64;
        let config = Config::new_with_random_peer_id(super::sync_test_node_config(tmp.path(), 4));
        let sm = Arc::new(
            StorageModule::new(
                &StorageModuleInfo {
                    id: 0,
                    partition_assignment: Some(PartitionAssignment {
                        ledger_id: Some(DataLedger::Publish.into()),
                        slot_index: Some(0),
                        miner_address: IrysAddress::from([1_u8; 20]),
                        partition_hash: H256::random(),
                        packing: irys_types::partition_packing::PartitionPacking::legacy(
                            &config.consensus,
                        ),
                    }),
                    submodules: vec![(partition_chunk_offset_ie!(0, 4), "chunks".into())],
                },
                &config,
            )
            .expect("storage module"),
        );
        sm.pack_with_zeros();

        let signer = IrysSigner::random_signer(&config.consensus);
        let tx = signer
            .create_transaction(vec![7_u8; chunk_size as usize], H256::zero())
            .expect("tx");
        let good = tx.data_chunks().expect("chunk").remove(0);
        let offset = PartitionChunkOffset::from(0_u32);
        let (_root, proofs) =
            irys_types::DataTransactionLedger::merklize_tx_root(std::slice::from_ref(&tx.header));
        sm.index_transaction_data(
            &tx.header,
            &proofs[0].proof,
            LedgerChunkRange(ledger_chunk_offset_ii!(0, 0)),
            0,
        )
        .expect("index transaction");

        let db = DatabaseProvider::for_testing(
            &(tmp.path().join("db")),
            &(tmp.path().join("db")).join("cache"),
        )
        .expect("db");
        let (service_senders, receivers) = ServiceSenders::new();
        let mut ingress_rx = receivers.chunk_ingress;
        let mut data_sync_rx = receivers.data_sync;
        tokio::spawn(async move {
            while let Some(traced) = ingress_rx.recv().await {
                let (msg, _span) = traced.into_parts();
                if let ChunkIngressMessage::IngestChunk(_, Some(reply), ..) = msg {
                    let _ = reply.send(Ok(()));
                }
            }
        });
        let mut genesis = IrysBlockHeader::new_mock_header();
        {
            use irys_testing_utils::IrysBlockHeaderTestExt as _;
            genesis.test_sign();
        }
        let block_tree = BlockTree::new(&genesis, config.consensus.clone());
        let block_tree_guard =
            irys_domain::BlockTreeReadGuard::new(Arc::new(RwLock::new(block_tree)));
        let peer_list = PeerList::from_peers(
            Vec::new(),
            service_senders.peer_network.clone(),
            &config,
            tokio::sync::broadcast::channel(8).0,
        )
        .expect("peer list");
        let factory: crate::chunk_fetcher::ChunkFetcherFactory =
            Box::new(|ledger_id| Arc::new(MockChunkFetcher::new(ledger_id as usize)));
        let mut inner = DataSyncServiceInner::new(
            block_tree_guard,
            Arc::new(RwLock::new(vec![sm.clone()])),
            peer_list,
            db,
            factory,
            service_senders,
            config,
            tokio::runtime::Handle::current(),
            irys_domain::ChainSyncState::new(false, false),
        );

        let peer = IrysAddress::from([9_u8; 20]);
        let short = UnpackedChunk {
            bytes: Base64(vec![7_u8; 4]),
            ..good.clone()
        };
        mark_requested(&mut inner, sm.id, offset, peer);
        let err = deliver(
            &mut inner,
            &mut data_sync_rx,
            sm.id,
            offset,
            peer,
            ChunkFormat::Unpacked(short),
        )
        .await
        .expect_err("a short body must not be stored");
        assert!(
            err.to_string().contains("data path") || err.to_string().contains("length"),
            "{err}"
        );
        assert!(!sm.is_data_write_pending_at(offset));
        assert_eq!(sm.get_chunk_type(&offset), Some(ChunkType::Entropy));
        assert!(
            inner.chunk_orchestrators[&sm.id].chunk_requests[&offset]
                .excluded
                .contains(&peer)
        );

        let mismatched = UnpackedChunk {
            bytes: Base64(vec![0_u8; chunk_size as usize]),
            ..good.clone()
        };
        mark_requested(&mut inner, sm.id, offset, peer);
        let err = deliver(
            &mut inner,
            &mut data_sync_rx,
            sm.id,
            offset,
            peer,
            ChunkFormat::Unpacked(mismatched),
        )
        .await
        .expect_err("bytes the proof does not open must not be stored");
        assert!(
            err.to_string().contains("commitment does not match"),
            "{err}"
        );
        assert!(!sm.is_data_write_pending_at(offset));
        assert!(
            inner.chunk_orchestrators[&sm.id].chunk_requests[&offset]
                .excluded
                .contains(&peer)
        );

        mark_requested(&mut inner, sm.id, offset, peer);
        deliver(
            &mut inner,
            &mut data_sync_rx,
            sm.id,
            offset,
            peer,
            ChunkFormat::Unpacked(good),
        )
        .await
        .expect("a matching chunk is stored");
        sm.pump_entropy_reads();
        sm.force_sync_pending_chunks().expect("durable point");
        assert!(sm.is_data_chunk_durable_at(offset));
        assert_eq!(sm.get_chunk_type(&offset), Some(ChunkType::Data));
    }

    /// A body that matches its own data path, but not the data_root indexed at
    /// the requested offset, must not be written at the foreign placement and
    /// must not clear the peer exclusion by blocking the hole.
    #[tokio::test]
    async fn foreign_self_consistent_chunk_does_not_fill_the_requested_offset() {
        let tmp = TempDirBuilder::new().with_tracing().build();
        let chunk_size = 32_u64;
        let config = Config::new_with_random_peer_id(super::sync_test_node_config(tmp.path(), 4));
        let sm = Arc::new(
            StorageModule::new(
                &StorageModuleInfo {
                    id: 0,
                    partition_assignment: Some(PartitionAssignment {
                        ledger_id: Some(DataLedger::Publish.into()),
                        slot_index: Some(0),
                        miner_address: IrysAddress::from([1_u8; 20]),
                        partition_hash: H256::random(),
                        packing: irys_types::partition_packing::PartitionPacking::legacy(
                            &config.consensus,
                        ),
                    }),
                    submodules: vec![(partition_chunk_offset_ie!(0, 4), "chunks".into())],
                },
                &config,
            )
            .expect("storage module"),
        );
        sm.pack_with_zeros();

        let signer = IrysSigner::random_signer(&config.consensus);
        let local_tx = signer
            .create_transaction(vec![1_u8; chunk_size as usize], H256::zero())
            .expect("local tx");
        let local_tx = signer.sign_transaction(local_tx).expect("sign local");
        let foreign_tx = signer
            .create_transaction(vec![2_u8; chunk_size as usize], H256::zero())
            .expect("foreign tx");
        let foreign_tx = signer.sign_transaction(foreign_tx).expect("sign foreign");
        let (_root, local_proofs) = irys_types::DataTransactionLedger::merklize_tx_root(
            std::slice::from_ref(&local_tx.header),
        );
        let (_root, foreign_proofs) = irys_types::DataTransactionLedger::merklize_tx_root(
            std::slice::from_ref(&foreign_tx.header),
        );
        sm.index_transaction_data(
            &local_tx.header,
            &local_proofs[0].proof,
            LedgerChunkRange(ledger_chunk_offset_ii!(0, 0)),
            0,
        )
        .expect("index local tx at offset 0");
        sm.index_transaction_data(
            &foreign_tx.header,
            &foreign_proofs[0].proof,
            LedgerChunkRange(ledger_chunk_offset_ii!(1, 1)),
            0,
        )
        .expect("index foreign tx at offset 1");

        let requested = PartitionChunkOffset::from(0_u32);
        let foreign_offset = PartitionChunkOffset::from(1_u32);
        let (_, local_root, local_tx_offset) = sm
            .data_root_and_tx_offset_at(requested)
            .expect("local index read")
            .expect("offset 0 is indexed");
        let foreign = foreign_tx.data_chunks().expect("foreign chunk").remove(0);
        assert_ne!(foreign.data_root, local_root);
        assert_eq!(local_tx_offset, TxChunkOffset::from(0_u32));
        assert_eq!(sm.get_chunk_type(&requested), Some(ChunkType::Entropy));
        assert_eq!(sm.get_chunk_type(&foreign_offset), Some(ChunkType::Entropy));

        let db = DatabaseProvider::for_testing(
            &(tmp.path().join("db")),
            &(tmp.path().join("db")).join("cache"),
        )
        .expect("db");
        let (service_senders, receivers) = ServiceSenders::new();
        let mut ingress_rx = receivers.chunk_ingress;
        let mut data_sync_rx = receivers.data_sync;
        tokio::spawn(async move {
            while let Some(traced) = ingress_rx.recv().await {
                let (msg, _span) = traced.into_parts();
                if let ChunkIngressMessage::IngestChunk(_, Some(reply), ..) = msg {
                    let _ = reply.send(Ok(()));
                }
            }
        });
        let mut genesis = IrysBlockHeader::new_mock_header();
        {
            use irys_testing_utils::IrysBlockHeaderTestExt as _;
            genesis.test_sign();
        }
        let block_tree = BlockTree::new(&genesis, config.consensus.clone());
        let block_tree_guard =
            irys_domain::BlockTreeReadGuard::new(Arc::new(RwLock::new(block_tree)));
        let peer_list = PeerList::from_peers(
            Vec::new(),
            service_senders.peer_network.clone(),
            &config,
            tokio::sync::broadcast::channel(8).0,
        )
        .expect("peer list");
        let factory: crate::chunk_fetcher::ChunkFetcherFactory =
            Box::new(|ledger_id| Arc::new(MockChunkFetcher::new(ledger_id as usize)));
        let mut inner = DataSyncServiceInner::new(
            block_tree_guard,
            Arc::new(RwLock::new(vec![sm.clone()])),
            peer_list,
            db,
            factory,
            service_senders,
            config,
            tokio::runtime::Handle::current(),
            irys_domain::ChainSyncState::new(false, false),
        );

        let peer = IrysAddress::from([9_u8; 20]);
        mark_requested(&mut inner, sm.id, requested, peer);
        let err = deliver(
            &mut inner,
            &mut data_sync_rx,
            sm.id,
            requested,
            peer,
            ChunkFormat::Unpacked(foreign),
        )
        .await
        .expect_err("a chunk for another data_root must not be stored");
        assert!(
            err.to_string().contains("data commitment") || err.to_string().contains("tx_offset"),
            "{err}"
        );
        assert_eq!(sm.get_chunk_type(&requested), Some(ChunkType::Entropy));
        assert_eq!(sm.get_chunk_type(&foreign_offset), Some(ChunkType::Entropy));
        assert!(!sm.is_data_write_pending_at(requested));
        assert!(!sm.is_data_write_pending_at(foreign_offset));
        let request = &inner.chunk_orchestrators[&sm.id].chunk_requests[&requested];
        assert!(
            request.excluded.contains(&peer),
            "the peer that returned the foreign chunk must be excluded"
        );
        assert!(
            !matches!(request.request_state, ChunkRequestState::Blocked(_)),
            "a foreign chunk is not a local index miss: {:?}",
            request.request_state
        );
    }

    /// A body that matches its own data path and the data_root and tx_offset
    /// indexed at the requested offset, but was built for another data_size,
    /// has another data commitment. The Submit ledger takes the ingress route,
    /// whose captured placement rejects it before ingress.
    #[tokio::test]
    async fn same_root_chunk_of_another_size_does_not_fill_the_requested_offset() {
        let tmp = TempDirBuilder::new().with_tracing().build();
        let chunk_size = 32_u64;
        let config = Config::new_with_random_peer_id(super::sync_test_node_config(tmp.path(), 4));
        let sm = Arc::new(
            StorageModule::new(
                &StorageModuleInfo {
                    id: 0,
                    partition_assignment: Some(PartitionAssignment {
                        ledger_id: Some(DataLedger::Submit.into()),
                        slot_index: Some(0),
                        miner_address: IrysAddress::from([1_u8; 20]),
                        partition_hash: H256::random(),
                        packing: irys_types::partition_packing::PartitionPacking::legacy(
                            &config.consensus,
                        ),
                    }),
                    submodules: vec![(partition_chunk_offset_ie!(0, 4), "chunks".into())],
                },
                &config,
            )
            .expect("storage module"),
        );
        sm.pack_with_zeros();

        // `delivered_tx` holds two chunks. The placement names the same
        // data_root under a data_size of three chunks: another commitment.
        let signer = IrysSigner::random_signer(&config.consensus);
        let delivered_tx = signer
            .create_transaction(vec![1_u8; 2 * chunk_size as usize], H256::zero())
            .expect("delivered tx");
        let delivered_tx = signer
            .sign_transaction(delivered_tx)
            .expect("sign delivered");
        let mut placed_header = delivered_tx.header.clone();
        placed_header.data_size = 3 * chunk_size;
        let (_root, placed_proofs) = irys_types::DataTransactionLedger::merklize_tx_root(
            std::slice::from_ref(&placed_header),
        );
        sm.index_transaction_data(
            &placed_header,
            &placed_proofs[0].proof,
            LedgerChunkRange(ledger_chunk_offset_ii!(0, 2)),
            0,
        )
        .expect("index the placed tx at offsets 0 to 2");

        let requested = PartitionChunkOffset::from(0_u32);
        let (placed_commitment, placed_root, placed_tx_offset) = sm
            .data_root_and_tx_offset_at(requested)
            .expect("local index read")
            .expect("offset 0 is indexed");
        let delivered = delivered_tx
            .data_chunks()
            .expect("delivered chunks")
            .remove(0);
        let geometry = config.data_tree_geometry();
        assert_eq!(delivered.data_root, placed_root);
        assert_eq!(delivered.tx_offset, placed_tx_offset);
        assert_ne!(delivered.data_commitment(&geometry), placed_commitment);
        assert_eq!(sm.get_chunk_type(&requested), Some(ChunkType::Entropy));

        let db = DatabaseProvider::for_testing(
            &(tmp.path().join("db")),
            &(tmp.path().join("db")).join("cache"),
        )
        .expect("db");
        let (service_senders, receivers) = ServiceSenders::new();
        let mut ingress_rx = receivers.chunk_ingress;
        let mut data_sync_rx = receivers.data_sync;
        tokio::spawn(async move {
            while let Some(traced) = ingress_rx.recv().await {
                let (msg, _span) = traced.into_parts();
                if let ChunkIngressMessage::IngestChunk(_, Some(reply), ..) = msg {
                    let _ = reply.send(Ok(()));
                }
            }
        });
        let mut genesis = IrysBlockHeader::new_mock_header();
        {
            use irys_testing_utils::IrysBlockHeaderTestExt as _;
            genesis.test_sign();
        }
        let block_tree = BlockTree::new(&genesis, config.consensus.clone());
        let block_tree_guard =
            irys_domain::BlockTreeReadGuard::new(Arc::new(RwLock::new(block_tree)));
        let peer_list = PeerList::from_peers(
            Vec::new(),
            service_senders.peer_network.clone(),
            &config,
            tokio::sync::broadcast::channel(8).0,
        )
        .expect("peer list");
        let factory: crate::chunk_fetcher::ChunkFetcherFactory =
            Box::new(|ledger_id| Arc::new(MockChunkFetcher::new(ledger_id as usize)));
        let mut inner = DataSyncServiceInner::new(
            block_tree_guard,
            Arc::new(RwLock::new(vec![sm.clone()])),
            peer_list,
            db,
            factory,
            service_senders,
            config,
            tokio::runtime::Handle::current(),
            irys_domain::ChainSyncState::new(false, false),
        );

        let peer = IrysAddress::from([9_u8; 20]);
        mark_requested(&mut inner, sm.id, requested, peer);
        let err = deliver(
            &mut inner,
            &mut data_sync_rx,
            sm.id,
            requested,
            peer,
            ChunkFormat::Unpacked(delivered),
        )
        .await
        .expect_err("a chunk for another data commitment must not be stored");
        assert!(err.to_string().contains("data_size"), "{err}");
        assert_eq!(sm.get_chunk_type(&requested), Some(ChunkType::Entropy));
        assert!(!sm.is_data_write_pending_at(requested));
        let request = &inner.chunk_orchestrators[&sm.id].chunk_requests[&requested];
        assert!(
            request.excluded.contains(&peer),
            "the peer that returned the other-size chunk must be excluded"
        );
        assert!(
            !matches!(request.request_state, ChunkRequestState::Blocked(_)),
            "an other-size chunk is not a local index miss: {:?}",
            request.request_state
        );
    }

    struct RouteHarness {
        inner: DataSyncServiceInner,
        sm: Arc<StorageModule>,
        data_sync_rx: UnboundedReceiver<Traced<DataSyncServiceMessage>>,
        /// `IngestChunk` messages that reached ingress.
        ingested: Arc<std::sync::atomic::AtomicUsize>,
        /// Make the ingress stub report that it could not store the body.
        reject_ingress: Arc<std::sync::atomic::AtomicBool>,
        chunk: UnpackedChunk,
    }

    /// One storage module on `ledger` with a one-chunk tx at offset 0.
    /// With `index` false the offset has no placement.
    /// The second value is the temp dir; keep it alive for the test.
    fn route_harness(ledger: DataLedger, index: bool) -> (RouteHarness, impl Sized) {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let tmp = TempDirBuilder::new().with_tracing().build();
        let config = Config::new_with_random_peer_id(super::sync_test_node_config(tmp.path(), 4));
        let sm = Arc::new(
            StorageModule::new(
                &StorageModuleInfo {
                    id: 0,
                    partition_assignment: Some(PartitionAssignment {
                        ledger_id: Some(ledger.into()),
                        slot_index: Some(0),
                        miner_address: IrysAddress::from([1_u8; 20]),
                        partition_hash: H256::random(),
                        packing: irys_types::partition_packing::PartitionPacking::legacy(
                            &config.consensus,
                        ),
                    }),
                    submodules: vec![(partition_chunk_offset_ie!(0, 4), "chunks".into())],
                },
                &config,
            )
            .expect("storage module"),
        );
        sm.pack_with_zeros();
        let signer = IrysSigner::random_signer(&config.consensus);
        let tx = signer
            .create_transaction(vec![3_u8; 32], H256::zero())
            .expect("tx");
        let tx = signer.sign_transaction(tx).expect("sign");
        let chunk = tx.data_chunks().expect("chunk").remove(0);
        if index {
            let (_root, proofs) = irys_types::DataTransactionLedger::merklize_tx_root(
                std::slice::from_ref(&tx.header),
            );
            sm.index_transaction_data(
                &tx.header,
                &proofs[0].proof,
                LedgerChunkRange(ledger_chunk_offset_ii!(0, 0)),
                0,
            )
            .expect("index tx");
        }

        let env = DatabaseProvider::for_testing(
            &(tmp.path().join("db")),
            &(tmp.path().join("db")).join("cache"),
        )
        .expect("db");
        let (service_senders, receivers) = ServiceSenders::new();
        let mut ingress_rx = receivers.chunk_ingress;
        let ingested = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&ingested);
        let reject_ingress = Arc::new(AtomicBool::new(false));
        let reject = Arc::clone(&reject_ingress);
        tokio::spawn(async move {
            while let Some(traced) = ingress_rx.recv().await {
                let (msg, _span) = traced.into_parts();
                if let ChunkIngressMessage::IngestChunk(_, Some(reply), ..) = msg {
                    counter.fetch_add(1, Ordering::SeqCst);
                    let result = if reject.load(Ordering::SeqCst) {
                        Err(ChunkIngressError::Advisory(
                            AdvisoryChunkIngressError::Other(
                                "fetched chunk has no local storage placement".to_string(),
                            ),
                        ))
                    } else {
                        Ok(())
                    };
                    let _ = reply.send(result);
                }
            }
        });
        let mut genesis = IrysBlockHeader::new_mock_header();
        {
            use irys_testing_utils::IrysBlockHeaderTestExt as _;
            genesis.test_sign();
        }
        let block_tree = BlockTree::new(&genesis, config.consensus.clone());
        let peer_list = PeerList::from_peers(
            Vec::new(),
            service_senders.peer_network.clone(),
            &config,
            tokio::sync::broadcast::channel(8).0,
        )
        .expect("peer list");
        let factory: crate::chunk_fetcher::ChunkFetcherFactory =
            Box::new(|ledger_id| Arc::new(MockChunkFetcher::new(ledger_id as usize)));
        let inner = DataSyncServiceInner::new(
            irys_domain::BlockTreeReadGuard::new(Arc::new(RwLock::new(block_tree))),
            Arc::new(RwLock::new(vec![sm.clone()])),
            peer_list,
            env,
            factory,
            service_senders,
            config,
            tokio::runtime::Handle::current(),
            irys_domain::ChainSyncState::new(false, false),
        );
        let harness = RouteHarness {
            inner,
            sm,
            data_sync_rx: receivers.data_sync,
            ingested,
            reject_ingress,
            chunk,
        };
        (harness, tmp)
    }

    #[tokio::test]
    async fn the_route_follows_the_ledger_and_the_local_placement() {
        let offset = PartitionChunkOffset::from(0_u32);
        for ledger in [
            DataLedger::Publish,
            DataLedger::OneYear,
            DataLedger::ThirtyDay,
        ] {
            let (h, _tmp) = route_harness(ledger, true);
            let expected = h.inner.local_placement(h.sm.id, offset);
            assert_eq!(
                h.inner.delivery_route(h.sm.id, expected),
                super::DeliveryRoute::Direct {
                    data_root: DataRoot(h.chunk.data_root.0),
                    tx_offset: h.chunk.tx_offset,
                    data_size: h.chunk.data_size,
                },
                "{ledger:?} with a placement writes directly"
            );
        }
        let (submit, _tmp_submit) = route_harness(DataLedger::Submit, true);
        let expected = submit.inner.local_placement(submit.sm.id, offset);
        assert_eq!(
            submit.inner.delivery_route(submit.sm.id, expected),
            super::DeliveryRoute::Ingress {
                expected_placement: Some((
                    DataRoot(submit.chunk.data_root.0),
                    submit.chunk.tx_offset,
                    submit.chunk.data_size,
                )),
            },
            "Submit keeps the compact-leaf fence"
        );
        let (unplaced, _tmp_unplaced) = route_harness(DataLedger::ThirtyDay, false);
        assert_eq!(
            unplaced.inner.delivery_route(unplaced.sm.id, None),
            super::DeliveryRoute::Ingress {
                expected_placement: None,
            },
            "no placement: ingress keeps the missing-index handling"
        );
    }

    /// A ThirtyDay body is written to the storage module without touching
    /// ingress. A Submit body still goes through ingress.
    #[tokio::test]
    async fn a_term_ledger_body_is_written_without_ingress() {
        use std::sync::atomic::Ordering;

        let offset = PartitionChunkOffset::from(0_u32);
        let peer = IrysAddress::from([9_u8; 20]);
        for (ledger, expected_ingress) in [(DataLedger::ThirtyDay, 0), (DataLedger::Submit, 1)] {
            let (mut h, _tmp) = route_harness(ledger, true);
            mark_requested(&mut h.inner, h.sm.id, offset, peer);
            let chunk = ChunkFormat::Unpacked(h.chunk.clone());
            deliver(
                &mut h.inner,
                &mut h.data_sync_rx,
                h.sm.id,
                offset,
                peer,
                chunk,
            )
            .await
            .unwrap_or_else(|error| panic!("{ledger:?} body is stored: {error}"));
            assert!(
                h.sm.is_data_write_pending_at(offset),
                "{ledger:?} body reached the storage module"
            );
            assert_eq!(
                h.ingested.load(Ordering::SeqCst),
                expected_ingress,
                "{ledger:?} ingress messages"
            );
        }
    }

    /// A ThirtyDay fetch validates on the direct route. The module becomes
    /// Submit, with a cache row for the same commitment, before that result is
    /// applied. The body must take the Submit ingress path: the signer leaf is
    /// written, and the replacement request keeps the slot it already holds.
    #[tokio::test]
    async fn a_held_direct_body_writes_the_submit_leaf_and_keeps_the_new_slot() {
        let tmp = TempDirBuilder::new().with_tracing().build();
        let config = Config::new_with_random_peer_id(super::sync_test_node_config(tmp.path(), 4));
        let storage_modules = Arc::new(RwLock::new(Vec::new()));
        let sm = Arc::new(
            StorageModule::new(
                &StorageModuleInfo {
                    id: 0,
                    partition_assignment: Some(PartitionAssignment {
                        ledger_id: Some(DataLedger::ThirtyDay.into()),
                        slot_index: Some(0),
                        miner_address: IrysAddress::from([1_u8; 20]),
                        partition_hash: H256::random(),
                        packing: irys_types::partition_packing::PartitionPacking::legacy(
                            &config.consensus,
                        ),
                    }),
                    submodules: vec![(partition_chunk_offset_ie!(0, 4), tmp.path().join("chunks"))],
                },
                &config,
            )
            .expect("storage module"),
        );
        sm.pack_with_zeros();
        storage_modules.write().unwrap().push(Arc::clone(&sm));

        let signer = IrysSigner::random_signer(&config.consensus);
        let tx = signer
            .create_transaction(vec![3_u8; 32], H256::zero())
            .expect("tx");
        let tx = signer.sign_transaction(tx).expect("sign");
        let chunk = tx.data_chunks().expect("chunk").remove(0);
        let (_root, proofs) =
            irys_types::DataTransactionLedger::merklize_tx_root(std::slice::from_ref(&tx.header));
        sm.index_transaction_data(
            &tx.header,
            &proofs[0].proof,
            LedgerChunkRange(ledger_chunk_offset_ii!(0, 0)),
            0,
        )
        .expect("index tx");

        let db = DatabaseProvider::for_testing(
            &(tmp.path().join("db")),
            &(tmp.path().join("db")).join("cache"),
        )
        .expect("db");
        let geometry = config.data_tree_geometry();
        let data_key = chunk.data_commitment(&geometry);
        let ingress_address = config.irys_signer().address();
        db.update_cache_eyre(|cache_tx| {
            irys_database::cache_data_root(cache_tx, &tx.header, None, &geometry)?;
            Ok(())
        })
        .expect("cache row");

        let (service_senders, receivers) = ServiceSenders::new();
        let mut data_sync_rx = receivers.data_sync;
        let mut genesis = IrysBlockHeader::new_mock_header();
        {
            use irys_testing_utils::IrysBlockHeaderTestExt as _;
            genesis.test_sign();
        }
        let block_tree = BlockTree::new(&genesis, config.consensus.clone());
        let block_tree_guard =
            irys_domain::BlockTreeReadGuard::new(Arc::new(RwLock::new(block_tree)));
        let block_index = irys_domain::BlockIndexReadGuard::new(
            irys_domain::BlockIndex::new_for_testing(db.clone()),
        );
        let (_ingress_handle, _ingress_state) =
            crate::chunk_ingress_service::ChunkIngressService::spawn_service(
                db.clone(),
                irys_domain::StorageModulesReadGuard::new(Arc::clone(&storage_modules)),
                &block_tree_guard,
                &block_index,
                receivers.chunk_ingress,
                &config,
                &service_senders,
                crate::chunk_ingress_service::IngressProofGenerationState::default(),
                tokio::runtime::Handle::current(),
                reth::tasks::TaskExecutor::test(),
            );
        let peer_list = PeerList::from_peers(
            Vec::new(),
            service_senders.peer_network.clone(),
            &config,
            tokio::sync::broadcast::channel(8).0,
        )
        .expect("peer list");
        let mut inner = DataSyncServiceInner::new(
            block_tree_guard,
            storage_modules,
            peer_list,
            db.clone(),
            Box::new(|ledger_id| Arc::new(MockChunkFetcher::new(ledger_id as usize))),
            service_senders,
            config.clone(),
            tokio::runtime::Handle::current(),
            irys_domain::ChainSyncState::new(false, false),
        );

        let offset = PartitionChunkOffset::from(0_u32);
        let peer = IrysAddress::from([9_u8; 20]);
        mark_requested(&mut inner, sm.id, offset, peer);
        inner
            .on_chunk_completed(
                sm.id,
                offset,
                peer,
                std::net::SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED), 0),
                1,
                ChunkFormat::Unpacked(chunk.clone()),
            )
            .expect("the ThirtyDay body starts direct validation");
        let (msg, _span) = data_sync_rx.recv().await.expect("result").into_parts();
        let DataSyncServiceMessage::ChunkIngressed {
            storage_module_id,
            chunk_offset,
            peer_address,
            attempt,
            requested_at,
            direct,
            result,
        } = msg
        else {
            panic!("expected ChunkIngressed");
        };
        assert!(
            result.is_ok(),
            "direct validation accepted the body: {result:?}"
        );
        let leaf_now = db
            .view_cache_eyre(|cache_tx| {
                Ok(irys_database::cached_ingress_chunk_root(
                    cache_tx.inner(),
                    data_key,
                    ingress_address,
                    chunk.tx_offset,
                )?)
            })
            .expect("leaf read");
        assert!(
            leaf_now.is_none(),
            "the direct route must not write the Submit leaf before the result is applied"
        );

        let mut assignment = sm.partition_assignment().expect("assignment");
        assignment.ledger_id = Some(DataLedger::Submit.into());
        sm.assign_partition(assignment, 1)
            .expect("reassign to Submit");
        inner
            .handle_message(DataSyncServiceMessage::SyncPartitions)
            .await
            .expect("ledger change");
        assert_eq!(
            inner.chunk_orchestrators[&sm.id].ledger_id(),
            u32::from(DataLedger::Submit),
            "the module is Submit before the held body is applied"
        );
        let replacement_started = Instant::now();
        let replacement_placement = inner.local_placement(sm.id, offset);
        inner
            .chunk_orchestrators
            .get_mut(&sm.id)
            .expect("rebuilt orchestrator")
            .chunk_requests
            .insert(
                offset,
                ChunkRequest {
                    excluded: Default::default(),
                    request_state: ChunkRequestState::Requested(peer, replacement_started),
                    attempt_count: 1,
                    retry_round: 0,
                    ready_since: replacement_started,
                    local_cache_miss: false,
                    body_in_ingress: false,
                    expected_placement: replacement_placement,
                    fetch_api: None,
                    attempt_id: Some(2),
                    attempt_retired: false,
                },
            );
        {
            let mut managers = inner.active_peer_bandwidth_managers.write().unwrap();
            let manager = managers.entry(peer).or_insert_with(|| {
                PeerBandwidthManager::new(
                    &peer,
                    &PeerListItem {
                        mining_address: peer,
                        ..Default::default()
                    },
                    &inner.config,
                )
            });
            manager.on_chunk_request_started();
            assert_eq!(manager.active_requests(), 1);
        }

        inner
            .on_chunk_ingressed(
                storage_module_id,
                chunk_offset,
                peer_address,
                attempt,
                requested_at,
                direct,
                result,
            )
            .expect("the held body is applied");

        let request = &inner.chunk_orchestrators[&sm.id].chunk_requests[&offset];
        assert!(
            matches!(
                request.request_state,
                ChunkRequestState::Requested(addr, started)
                    if addr == peer && started == replacement_started
            ),
            "the replacement request stays in flight: {:?}",
            request.request_state
        );
        assert!(!request.body_in_ingress);
        assert_eq!(request.attempt_id, Some(2));
        assert_eq!(
            inner.active_peer_bandwidth_managers.read().unwrap()[&peer].active_requests(),
            1,
            "the replacement keeps its slot"
        );

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let mut leaf = None;
        while tokio::time::Instant::now() < deadline {
            leaf = db
                .view_cache_eyre(|cache_tx| {
                    Ok(irys_database::cached_ingress_chunk_root(
                        cache_tx.inner(),
                        data_key,
                        ingress_address,
                        chunk.tx_offset,
                    )?)
                })
                .expect("leaf read");
            if leaf.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            leaf.is_some(),
            "a direct body applied after the module becomes Submit must write the ingress leaf; pending module write is {}",
            sm.is_data_write_pending_at(offset)
        );
    }

    /// Ingress can reject a fetched body because this node has no placement
    /// for it. Data sync requeues the offset as a local failure: it neither
    /// marks the requested offset stored nor gives the peer success credit.
    #[tokio::test]
    async fn a_fetched_body_without_a_local_placement_is_not_stored_or_credited() {
        use std::sync::atomic::Ordering;

        let offset = PartitionChunkOffset::from(0_u32);
        let peer = IrysAddress::from([9_u8; 20]);
        let (mut h, _tmp) = route_harness(DataLedger::Submit, false);
        let manager = super::peer_bandwidth_manager::PeerBandwidthManager::new(
            &peer,
            &PeerListItem {
                mining_address: peer,
                ..Default::default()
            },
            &h.inner.config,
        );
        h.inner
            .active_peer_bandwidth_managers
            .write()
            .unwrap()
            .insert(peer, manager);
        h.reject_ingress.store(true, Ordering::SeqCst);
        mark_requested(&mut h.inner, h.sm.id, offset, peer);

        let error = deliver(
            &mut h.inner,
            &mut h.data_sync_rx,
            h.sm.id,
            offset,
            peer,
            ChunkFormat::Unpacked(h.chunk.clone()),
        )
        .await
        .expect_err("ingress did not store the fetched body");

        assert!(error.to_string().contains("no local storage placement"));
        assert_eq!(h.ingested.load(Ordering::SeqCst), 1);
        assert!(!h.sm.is_data_write_pending_at(offset));
        let request = &h.inner.chunk_orchestrators[&h.sm.id].chunk_requests[&offset];
        assert!(matches!(request.request_state, ChunkRequestState::Pending));
        assert!(
            !request.excluded.contains(&peer),
            "a missing local placement is not the peer's fault"
        );
        let peers = h.inner.active_peer_bandwidth_managers.read().unwrap();
        let manager = &peers[&peer];
        assert_eq!(
            manager.current_bandwidth_bps(),
            0,
            "a body ingress did not store earns no byte credit"
        );
        assert_eq!(manager.consecutive_failures(), 0);
    }

    /// Chunk ingress answers `Ok` to a duplicate while another write occupies
    /// the offset, so the duplicate's `Ok` writes nothing if that write then
    /// fails, as the stub here does. Data sync's Submit route must still
    /// write the offset.
    #[tokio::test]
    async fn a_submit_offset_left_by_a_failed_occupying_write_is_written_by_data_sync() {
        use std::sync::atomic::Ordering;
        use std::time::Duration;

        let offset = PartitionChunkOffset::from(0_u32);
        let peer = IrysAddress::from([9_u8; 20]);
        let (mut h, _tmp) = route_harness(DataLedger::Submit, true);

        h.sm.hold_ingress_after_occupy_for_test();
        let module = Arc::clone(&h.sm);
        let queued = h.chunk.clone();
        let writer = std::thread::spawn(move || module.write_data_chunk(&queued));
        assert!(
            h.sm.ingress_occupy_hold_arrived_for_test(Duration::from_secs(5)),
            "the occupying write did not stop after taking the offset"
        );
        assert!(h.sm.has_in_flight_index_for(&h.chunk));
        // A pause after occupancy makes the held write stale.
        h.sm.pause_data_writes();
        h.sm.resume_data_writes();
        h.sm.release_ingress_occupy_hold_for_test();
        let result = writer.join().expect("writer thread");
        assert!(
            matches!(result, Err(irys_domain::WriteDataChunkError::WritesPaused)),
            "the occupying write must fail after occupancy, got {result:?}"
        );
        assert!(!h.sm.has_in_flight_index_for(&h.chunk));
        assert!(!h.sm.is_data_write_pending_at(offset));
        assert!(!h.sm.is_data_chunk_durable_at(offset));

        mark_requested(&mut h.inner, h.sm.id, offset, peer);
        let chunk = ChunkFormat::Unpacked(h.chunk.clone());
        deliver(
            &mut h.inner,
            &mut h.data_sync_rx,
            h.sm.id,
            offset,
            peer,
            chunk,
        )
        .await
        .expect("data sync stores the body");
        assert_eq!(h.ingested.load(Ordering::SeqCst), 1);
        assert!(
            h.sm.is_data_write_pending_at(offset),
            "data sync wrote the offset that ingress skipped"
        );
    }

    /// A rollback can replace the placement after dispatch but before the
    /// honest response arrives. The response is checked against the request's
    /// placement, then requeued without excluding or scoring down the peer.
    #[tokio::test]
    async fn a_placement_change_during_delivery_does_not_blame_the_peer() {
        let offset = PartitionChunkOffset::from(0_u32);
        let peer = IrysAddress::from([9_u8; 20]);
        let (mut h, _tmp) = route_harness(DataLedger::ThirtyDay, true);

        let peer_item = irys_types::PeerListItem {
            mining_address: peer,
            address: irys_types::PeerAddress {
                api: "127.0.0.1:19009".parse().expect("peer address"),
                ..Default::default()
            },
            is_online: true,
            ..Default::default()
        };
        let mut manager = super::peer_bandwidth_manager::PeerBandwidthManager::new(
            &peer,
            &peer_item,
            &h.inner.config,
        );
        manager.on_chunk_request_started();
        h.inner
            .active_peer_bandwidth_managers
            .write()
            .unwrap()
            .insert(peer, manager);

        mark_requested(&mut h.inner, h.sm.id, offset, peer);
        let requested_placement = h.inner.local_placement(h.sm.id, offset);
        assert_eq!(
            requested_placement,
            Some((h.chunk.data_root, h.chunk.tx_offset, h.chunk.data_size))
        );

        let signer = IrysSigner::random_signer(&h.inner.config.consensus);
        let replacement_tx = signer
            .create_transaction(vec![8_u8; 32], H256::zero())
            .expect("replacement tx");
        let replacement_tx = signer
            .sign_transaction(replacement_tx)
            .expect("sign replacement");
        let (_root, proofs) = irys_types::DataTransactionLedger::merklize_tx_root(
            std::slice::from_ref(&replacement_tx.header),
        );
        h.sm.rollback_unassigned_range(
            offset,
            offset,
            &[h.chunk
                .data_commitment(&h.inner.config.data_tree_geometry())],
        )
        .expect("rollback old placement");
        h.sm.index_transaction_data(
            &replacement_tx.header,
            &proofs[0].proof,
            LedgerChunkRange(ledger_chunk_offset_ii!(0, 0)),
            1,
        )
        .expect("index replacement placement");
        assert_ne!(
            h.inner.local_placement(h.sm.id, offset),
            requested_placement,
            "the response arrives after the placement moved"
        );

        h.inner
            .on_chunk_completed(
                h.sm.id,
                offset,
                peer,
                std::net::SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED), 0),
                1,
                ChunkFormat::Unpacked(h.chunk.clone()),
            )
            .expect("completion");

        let (msg, _span) = h.data_sync_rx.recv().await.expect("result").into_parts();
        let DataSyncServiceMessage::ChunkIngressed {
            storage_module_id,
            chunk_offset,
            peer_address,
            attempt,
            requested_at,
            direct,
            result,
        } = msg
        else {
            panic!("expected ChunkIngressed");
        };
        let error = h
            .inner
            .on_chunk_ingressed(
                storage_module_id,
                chunk_offset,
                peer_address,
                attempt,
                requested_at,
                direct,
                result,
            )
            .expect_err("the body is not stored");
        assert!(error.to_string().contains("placement"), "{error}");
        let request = &h.inner.chunk_orchestrators[&h.sm.id].chunk_requests[&offset];
        assert!(
            !request.excluded.contains(&peer),
            "the peer is not blamed for a placement that moved"
        );
        assert!(matches!(request.request_state, ChunkRequestState::Pending));
        let managers = h.inner.active_peer_bandwidth_managers.read().unwrap();
        let manager = managers.get(&peer).expect("peer manager");
        assert_eq!(manager.consecutive_failures(), 0, "no peer score cut");
        assert_eq!(manager.total_failures(), 0, "no peer failure recorded");
    }

    /// Submit uses ingress for its compact-leaf fence, but a body still has
    /// to match the requested offset's placement before it reaches ingress.
    /// Both the commitment and tx offset are part of that identity.
    #[tokio::test]
    async fn an_ingress_body_that_misses_the_placement_is_rejected_before_ingress() {
        use std::sync::atomic::Ordering;

        let offset = PartitionChunkOffset::from(0_u32);
        let peer = IrysAddress::from([9_u8; 20]);
        for mismatch in ["commitment", "tx_offset"] {
            let (mut h, _tmp) = route_harness(DataLedger::Submit, true);
            let wrong = if mismatch == "commitment" {
                let signer = IrysSigner::random_signer(&h.inner.config.consensus);
                let tx = signer
                    .create_transaction(vec![4_u8; 32], H256::zero())
                    .expect("other tx");
                signer
                    .sign_transaction(tx)
                    .expect("sign other tx")
                    .data_chunks()
                    .expect("other chunk")
                    .remove(0)
            } else {
                UnpackedChunk {
                    tx_offset: TxChunkOffset::from(1),
                    ..h.chunk.clone()
                }
            };
            mark_requested(&mut h.inner, h.sm.id, offset, peer);

            let error = deliver(
                &mut h.inner,
                &mut h.data_sync_rx,
                h.sm.id,
                offset,
                peer,
                ChunkFormat::Unpacked(wrong),
            )
            .await
            .unwrap_err();

            assert!(error.to_string().contains("does not match"), "{error}");
            assert_eq!(
                h.ingested.load(Ordering::SeqCst),
                0,
                "the {mismatch} mismatch must not reach ingress"
            );
            assert!(!h.sm.is_data_write_pending_at(offset));
            let request = &h.inner.chunk_orchestrators[&h.sm.id].chunk_requests[&offset];
            assert!(
                request.excluded.contains(&peer),
                "the peer is blamed for the {mismatch} mismatch"
            );
        }
    }

    #[tokio::test]
    async fn a_direct_body_that_misses_the_placement_is_rejected() {
        use std::sync::atomic::Ordering;

        let offset = PartitionChunkOffset::from(0_u32);
        let peer = IrysAddress::from([9_u8; 20]);
        let (mut h, _tmp) = route_harness(DataLedger::ThirtyDay, true);
        let wrong_size = UnpackedChunk {
            data_size: h.chunk.data_size + 1,
            ..h.chunk.clone()
        };
        mark_requested(&mut h.inner, h.sm.id, offset, peer);
        let error = deliver(
            &mut h.inner,
            &mut h.data_sync_rx,
            h.sm.id,
            offset,
            peer,
            ChunkFormat::Unpacked(wrong_size),
        )
        .await
        .expect_err("a body for another data size must not be stored");
        assert!(error.to_string().contains("data_size"), "{error}");
        assert!(!h.sm.is_data_write_pending_at(offset));
        assert!(
            h.inner.chunk_orchestrators[&h.sm.id].chunk_requests[&offset]
                .excluded
                .contains(&peer),
            "the peer is penalized"
        );

        let bad_bytes = UnpackedChunk {
            bytes: Base64(vec![0_u8; 32]),
            ..h.chunk.clone()
        };
        mark_requested(&mut h.inner, h.sm.id, offset, peer);
        let error = deliver(
            &mut h.inner,
            &mut h.data_sync_rx,
            h.sm.id,
            offset,
            peer,
            ChunkFormat::Unpacked(bad_bytes),
        )
        .await
        .expect_err("bytes the proof does not open must not be stored");
        assert!(
            error.to_string().contains("commitment does not match"),
            "{error}"
        );
        assert!(!h.sm.is_data_write_pending_at(offset));
        assert_eq!(h.ingested.load(Ordering::SeqCst), 0);
    }

    struct PackingMissHarness {
        inner: DataSyncServiceInner,
        data_sync_rx: UnboundedReceiver<Traced<DataSyncServiceMessage>>,
        sm: Arc<StorageModule>,
        offset: PartitionChunkOffset,
        peer: IrysAddress,
        _tmp: irys_testing_utils::tempfile::TempDir,
    }

    /// Canonical snapshot assigns iterations 3. `syncing` is the node's flag.
    fn packing_miss_harness(syncing: bool) -> PackingMissHarness {
        let tmp = TempDirBuilder::new().with_tracing().build();
        let config = Config::new_with_random_peer_id(super::sync_test_node_config(tmp.path(), 4));
        let sm = Arc::new(
            StorageModule::new(
                &StorageModuleInfo {
                    id: 0,
                    partition_assignment: Some(PartitionAssignment {
                        ledger_id: Some(DataLedger::Publish.into()),
                        slot_index: Some(0),
                        miner_address: IrysAddress::from([1_u8; 20]),
                        partition_hash: H256::random(),
                        packing: PartitionPacking::legacy(&config.consensus),
                    }),
                    submodules: vec![(partition_chunk_offset_ie!(0, 4), "chunks".into())],
                },
                &config,
            )
            .expect("storage module"),
        );
        sm.pack_with_zeros();

        let db = DatabaseProvider::for_testing(
            &(tmp.path().join("db")),
            &(tmp.path().join("db")).join("cache"),
        )
        .expect("db");
        let (service_senders, receivers) = ServiceSenders::new();
        let mut genesis = IrysBlockHeader::new_mock_header();
        {
            use irys_testing_utils::IrysBlockHeaderTestExt as _;
            genesis.test_sign();
        }
        let block_tree = BlockTree::new(&genesis, config.consensus.clone());
        let block_tree_guard =
            irys_domain::BlockTreeReadGuard::new(Arc::new(RwLock::new(block_tree)));
        let partition_hash = H256::repeat_byte(0x44);
        let miner = IrysAddress::repeat_byte(0xA1);
        {
            let tip = block_tree_guard.read().tip;
            let mut tree = block_tree_guard.write();
            let entry = tree.blocks.get_mut(&tip).expect("genesis entry");
            let mut snapshot = irys_domain::EpochSnapshot::default();
            snapshot.partition_assignments.capacity_partitions.insert(
                partition_hash,
                PartitionAssignment {
                    partition_hash,
                    miner_address: miner,
                    ledger_id: None,
                    slot_index: None,
                    packing: PartitionPacking::Sha256Matrix { iterations: 3 },
                },
            );
            entry.epoch_snapshot = Arc::new(snapshot);
        }
        let peer_list = PeerList::from_peers(
            Vec::new(),
            service_senders.peer_network.clone(),
            &config,
            tokio::sync::broadcast::channel(8).0,
        )
        .expect("peer list");
        let mut inner = DataSyncServiceInner::new(
            block_tree_guard,
            Arc::new(RwLock::new(vec![sm.clone()])),
            peer_list,
            db,
            Box::new(|ledger_id| Arc::new(MockChunkFetcher::new(ledger_id as usize))),
            service_senders,
            config.clone(),
            tokio::runtime::Handle::current(),
            irys_domain::ChainSyncState::new(false, false),
        );
        inner.delivery.chain_sync_state.set_is_syncing(syncing);
        // An unpack at `u32::MAX` cannot finish inside this bound.
        inner.delivery.timeout = Duration::from_secs(2);

        let peer = IrysAddress::from([9_u8; 20]);
        let api = SocketAddr::from(([127, 0, 0, 1], 9));
        let item = irys_types::PeerListItem {
            mining_address: peer,
            address: irys_types::PeerAddress {
                api,
                gossip: api,
                ..Default::default()
            },
            is_online: true,
            ..Default::default()
        };
        inner
            .active_peer_bandwidth_managers
            .write()
            .unwrap()
            .insert(peer, PeerBandwidthManager::new(&peer, &item, &config));

        PackingMissHarness {
            inner,
            data_sync_rx: receivers.data_sync,
            sm,
            offset: PartitionChunkOffset::from(0_u32),
            peer,
            _tmp: tmp,
        }
    }

    fn peer_health(inner: &DataSyncServiceInner, peer: IrysAddress) -> (u32, u64, f64) {
        let managers = inner.active_peer_bandwidth_managers.read().unwrap();
        let manager = &managers[&peer];
        (
            manager.consecutive_failures(),
            manager.total_failures(),
            manager.health_score(),
        )
    }

    /// Packed under iterations the canonical snapshot did not assign.
    /// Unpacking it would not finish inside the harness timeout.
    fn mismatched_packed_chunk() -> irys_types::PackedChunk {
        irys_types::PackedChunk {
            partition_hash: H256::repeat_byte(0x44),
            packing_address: IrysAddress::repeat_byte(0xA1),
            bytes: Base64(vec![1_u8; 32]),
            data_size: 32,
            ..irys_types::PackedChunk::for_test(PartitionPacking::Sha256Matrix {
                iterations: u32::MAX,
            })
        }
    }

    struct DeliveryOutcome {
        /// `Err` text from the delivery. Empty when the body was accepted.
        message: String,
        unconfirmed_packing: bool,
        peer_fault: bool,
        apply: eyre::Result<()>,
    }

    /// The caller marks the offset requested first.
    async fn deliver_and_apply(
        harness: &mut PackingMissHarness,
        chunk: ChunkFormat,
    ) -> DeliveryOutcome {
        harness
            .inner
            .on_chunk_completed(
                harness.sm.id,
                harness.offset,
                harness.peer,
                std::net::SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED), 0),
                1,
                chunk,
            )
            .expect("the offset is requested");
        let (msg, _span) =
            tokio::time::timeout(Duration::from_secs(2), harness.data_sync_rx.recv())
                .await
                .expect("the packing check returns before unpack")
                .expect("ingress result")
                .into_parts();
        let DataSyncServiceMessage::ChunkIngressed {
            storage_module_id,
            chunk_offset,
            peer_address,
            attempt,
            requested_at,
            direct,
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
        let unconfirmed_packing = matches!(result, Err(DeliveryError::UnconfirmedPacking(_)));
        let peer_fault = result
            .as_ref()
            .err()
            .is_some_and(DeliveryError::is_peer_fault);
        let apply = harness.inner.on_chunk_ingressed(
            storage_module_id,
            chunk_offset,
            peer_address,
            attempt,
            requested_at,
            direct,
            result,
        );
        DeliveryOutcome {
            message,
            unconfirmed_packing,
            peer_fault,
            apply,
        }
    }

    fn assert_still_entropy(harness: &PackingMissHarness) {
        assert_eq!(
            harness.sm.get_chunk_type(&harness.offset),
            Some(ChunkType::Entropy)
        );
        assert!(!harness.sm.is_data_write_pending_at(harness.offset));
    }

    /// A packing miss while syncing: break this by blaming the peer, by
    /// unpacking the body, by asking the same peer again at once, or by
    /// clearing the offset's earlier exclusions.
    #[tokio::test]
    async fn packing_miss_while_syncing_requeues_without_blaming_the_peer() {
        let mut harness = packing_miss_harness(true);
        let health_before = peer_health(&harness.inner, harness.peer);
        let faulted_peer = IrysAddress::repeat_byte(0xB2);
        mark_requested(
            &mut harness.inner,
            harness.sm.id,
            harness.offset,
            harness.peer,
        );
        let orchestrator = harness
            .inner
            .chunk_orchestrators
            .get_mut(&harness.sm.id)
            .expect("orchestrator");
        orchestrator.add_peer(harness.peer);
        orchestrator.add_peer(faulted_peer);
        orchestrator
            .chunk_requests
            .get_mut(&harness.offset)
            .expect("requested offset")
            .excluded
            .insert(faulted_peer);
        let outcome =
            deliver_and_apply(&mut harness, ChunkFormat::Packed(mismatched_packed_chunk())).await;
        assert!(
            outcome.unconfirmed_packing,
            "a syncing packing miss is not a peer body error: {}",
            outcome.message
        );
        assert!(!outcome.peer_fault, "{}", outcome.message);
        assert!(
            outcome.message.contains("iterations: 4294967295")
                && outcome.message.contains("iterations: 3"),
            "the check names both packings and returns before unpack: {}",
            outcome.message
        );
        outcome
            .apply
            .expect("retrying an unconfirmed packing is not a failure");
        let request =
            &harness.inner.chunk_orchestrators[&harness.sm.id].chunk_requests[&harness.offset];
        assert!(
            matches!(request.request_state, ChunkRequestState::Delayed { .. }),
            "every peer is excluded, so the retry backs off: {:?}",
            request.request_state
        );
        assert!(
            request.excluded.contains(&harness.peer),
            "the peer is not asked again for this offset before the backoff"
        );
        assert!(
            request.excluded.contains(&faulted_peer),
            "an earlier exclusion survives"
        );
        assert_eq!(peer_health(&harness.inner, harness.peer).0, 0);
        assert_eq!(peer_health(&harness.inner, harness.peer).1, 0);
        assert_eq!(peer_health(&harness.inner, harness.peer).2, health_before.2);
        assert_still_entropy(&harness);
    }

    /// The same miss while caught up is a peer fault.
    #[tokio::test]
    async fn packing_miss_while_not_syncing_is_a_peer_fault() {
        let mut harness = packing_miss_harness(false);
        let health_before = peer_health(&harness.inner, harness.peer);
        mark_requested(
            &mut harness.inner,
            harness.sm.id,
            harness.offset,
            harness.peer,
        );
        let outcome =
            deliver_and_apply(&mut harness, ChunkFormat::Packed(mismatched_packed_chunk())).await;
        assert!(!outcome.unconfirmed_packing, "{}", outcome.message);
        assert!(outcome.peer_fault, "{}", outcome.message);
        assert!(
            outcome.message.contains("iterations: 4294967295")
                && outcome.message.contains("iterations: 3"),
            "{}",
            outcome.message
        );
        let error = outcome.apply.expect_err("a peer fault is reported");
        assert!(error.to_string().contains("did not accept"), "{error}");
        let request =
            &harness.inner.chunk_orchestrators[&harness.sm.id].chunk_requests[&harness.offset];
        assert!(request.excluded.contains(&harness.peer));
        let health_after = peer_health(&harness.inner, harness.peer);
        assert_eq!(health_after.0, 1);
        assert_eq!(health_after.1, 1);
        assert!(health_after.2 < health_before.2);
        assert_still_entropy(&harness);
    }

    /// A data-path failure is a peer fault even while the node is syncing.
    #[tokio::test]
    async fn data_path_failure_while_syncing_is_a_peer_fault() {
        let mut harness = packing_miss_harness(true);
        let health_before = peer_health(&harness.inner, harness.peer);
        let short = UnpackedChunk {
            bytes: Base64(vec![1_u8; 4]),
            data_size: 32,
            ..UnpackedChunk::default()
        };
        mark_requested(
            &mut harness.inner,
            harness.sm.id,
            harness.offset,
            harness.peer,
        );
        let outcome = deliver_and_apply(&mut harness, ChunkFormat::Unpacked(short)).await;
        assert!(!outcome.unconfirmed_packing, "{}", outcome.message);
        assert!(outcome.peer_fault, "{}", outcome.message);
        assert!(
            outcome.message.contains("data path")
                || outcome.message.contains("length")
                || outcome.message.contains("hash"),
            "{}",
            outcome.message
        );
        let error = outcome
            .apply
            .expect_err("a data-path failure is a peer fault");
        assert!(error.to_string().contains("did not accept"), "{error}");
        let request =
            &harness.inner.chunk_orchestrators[&harness.sm.id].chunk_requests[&harness.offset];
        assert!(request.excluded.contains(&harness.peer));
        let health_after = peer_health(&harness.inner, harness.peer);
        assert_eq!(health_after.0, 1);
        assert!(health_after.2 < health_before.2);
        assert_still_entropy(&harness);
    }
}

#[cfg(test)]
mod entropy_peer_sync_tests {
    use super::DataSyncServiceInner;
    use crate::chunk_fetcher::MockChunkFetcher;
    use crate::services::ServiceSenders;
    use irys_database::DatabaseProvider;
    use irys_database::DatabaseProviderTestExt as _;
    use irys_domain::{BlockTree, ChunkType, PeerList, StorageModule, StorageModuleInfo};
    use irys_testing_utils::TempDirBuilder;
    use irys_types::{
        Config, DataLedger, H256, IrysAddress, IrysBlockHeader, IrysPeerId, PartitionChunkOffset,
        PeerAddress, PeerListItem, PeerScore, ProtocolVersion, partition::PartitionAssignment,
        partition_chunk_offset_ie,
    };
    use std::{
        net::{IpAddr, Ipv4Addr, SocketAddr},
        sync::{Arc, RwLock},
    };

    /// A module that was entirely non-entropy at the last peer sync has no
    /// bandwidth managers. The first entropy interval must attach the slot's
    /// assignees, or the hole waits for the next epoch assignment update.
    #[tokio::test]
    async fn new_entropy_interval_syncs_peers_when_the_module_has_none() {
        let tmp = TempDirBuilder::new().with_tracing().build();
        let config = Config::new_with_random_peer_id(super::sync_test_node_config(tmp.path(), 4));
        let assignee = IrysAddress::from([0xA1; 20]);
        let pa = PartitionAssignment {
            ledger_id: Some(DataLedger::Submit.into()),
            slot_index: Some(0),
            miner_address: assignee,
            partition_hash: H256::from([0x31; 32]),
            packing: irys_types::partition_packing::PartitionPacking::legacy(&config.consensus),
        };
        let sm = Arc::new(
            StorageModule::new(
                &StorageModuleInfo {
                    id: 2,
                    partition_assignment: Some(pa),
                    // Absolute, so clear_assignment rewrites the same packing_params.toml
                    // that open read (a relative path resolves against the cwd).
                    submodules: vec![(partition_chunk_offset_ie!(0, 4), tmp.path().join("chunks"))],
                },
                &config,
            )
            .expect("storage module"),
        );
        assert!(
            sm.get_intervals(ChunkType::Entropy).is_empty(),
            "the module starts with no entropy, so peer sync must skip it"
        );

        let db = DatabaseProvider::for_testing(
            &(tmp.path().join("db")),
            &(tmp.path().join("db")).join("cache"),
        )
        .expect("db");
        let (service_senders, _receivers) = ServiceSenders::new();
        let api = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 19091);
        let peers = vec![PeerListItem {
            peer_id: IrysPeerId::from(assignee),
            mining_address: assignee,
            address: PeerAddress {
                gossip: api,
                api,
                ..Default::default()
            },
            reputation_score: PeerScore::new(PeerScore::INITIAL),
            is_online: true,
            protocol_version: ProtocolVersion::default(),
            ..Default::default()
        }];
        let peer_list = PeerList::from_peers(
            peers,
            service_senders.peer_network.clone(),
            &config,
            tokio::sync::broadcast::channel(8).0,
        )
        .expect("peer list");
        let mut genesis = IrysBlockHeader::new_mock_header();
        {
            use irys_testing_utils::IrysBlockHeaderTestExt as _;
            genesis.test_sign();
        }
        let block_tree = BlockTree::new(&genesis, config.consensus.clone());
        let block_tree_guard =
            irys_domain::BlockTreeReadGuard::new(Arc::new(RwLock::new(block_tree)));
        {
            let tip = block_tree_guard.read().tip;
            let mut tree = block_tree_guard.write();
            let entry = tree.blocks.get_mut(&tip).expect("genesis entry");
            let mut snapshot = irys_domain::EpochSnapshot::default();
            snapshot
                .partition_assignments
                .data_partitions
                .insert(pa.partition_hash, pa);
            entry.epoch_snapshot = Arc::new(snapshot);
        }

        let mut inner = DataSyncServiceInner::new(
            block_tree_guard,
            Arc::new(RwLock::new(vec![sm.clone()])),
            peer_list,
            db,
            Box::new(|ledger_id| Arc::new(MockChunkFetcher::new(ledger_id as usize))),
            service_senders,
            config,
            tokio::runtime::Handle::current(),
            irys_domain::ChainSyncState::new(false, false),
        );

        assert!(
            inner
                .active_peer_bandwidth_managers
                .read()
                .unwrap()
                .is_empty(),
            "no entropy at startup means no peer managers"
        );
        assert!(
            inner.chunk_orchestrators[&sm.id].current_peers.is_empty(),
            "the orchestrator has nobody to fetch from"
        );

        sm.pack_with_zeros();
        assert!(
            !sm.get_intervals(ChunkType::Entropy).is_empty(),
            "packing opens an entropy interval"
        );
        inner.tick().expect("tick");

        let managers = inner.active_peer_bandwidth_managers.read().unwrap();
        let manager = managers
            .get(&assignee)
            .expect("the slot assignee must gain a bandwidth manager");
        assert!(
            manager.partition_assignments.contains(&pa),
            "the manager must record this partition assignment"
        );
        drop(managers);
        assert!(
            inner.chunk_orchestrators[&sm.id]
                .current_peers
                .contains(&assignee),
            "discovery must publish the new manager to the orchestrator"
        );

        // An epoch update can clear the assignment before SyncPartitions drops
        // the orchestrator. Peer lookups and the frontier must not panic then.
        sm.clear_assignment(1).expect("clear assignment");
        assert!(inner.get_best_available_peers(&sm, 4).is_empty());
        assert!(
            inner.chunk_orchestrators[&sm.id]
                .get_max_chunk_offset()
                .is_none()
        );
    }
}

#[cfg(test)]
mod bandwidth_manager_reconcile_tests {
    use super::DataSyncServiceInner;
    use super::chunk_orchestrator::{ChunkRequest, ChunkRequestState};
    use super::peer_bandwidth_manager::PeerBandwidthManager;
    use crate::chunk_fetcher::{ChunkFetcherFactory, MockChunkFetcher};
    use crate::services::ServiceSenders;
    use irys_database::DatabaseProvider;
    use irys_database::DatabaseProviderTestExt as _;
    use irys_domain::{BlockTree, ChunkType, PeerList, StorageModule, StorageModuleInfo};
    use irys_testing_utils::TempDirBuilder;
    use irys_types::{
        Config, DataLedger, H256, IrysAddress, IrysBlockHeader, IrysPeerId, LedgerChunkOffset,
        PartitionChunkOffset, PeerAddress, PeerListItem, PeerScore, ProtocolVersion,
        partition::PartitionAssignment, partition_chunk_offset_ie,
    };
    use std::{
        collections::HashMap,
        net::{IpAddr, Ipv4Addr, SocketAddr},
        sync::{Arc, RwLock},
        time::{Duration, Instant},
    };

    /// Two peers share one mining address. The bandwidth manager is created
    /// while the later peer owns the lookup, so it starts on that peer's API.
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
        ingress_rx: tokio::sync::mpsc::UnboundedReceiver<
            irys_types::Traced<crate::chunk_ingress_service::ChunkIngressMessage>,
        >,
        _tmp: irys_testing_utils::tempfile::TempDir,
    }

    impl SharedMining {
        fn open() -> Self {
            let tmp = TempDirBuilder::new().with_tracing().build();
            let config =
                Config::new_with_random_peer_id(super::sync_test_node_config(tmp.path(), 4));
            let mining = IrysAddress::from([0x11; 20]);
            let api_a = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 1, 0, 1)), 19001);
            let api_b = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 2, 0, 2)), 19002);
            let peer_a = IrysPeerId::from([0xA1; 20]);
            let peer_b = IrysPeerId::from([0xB1; 20]);
            let pa = PartitionAssignment {
                ledger_id: Some(DataLedger::Submit.into()),
                slot_index: Some(0),
                miner_address: mining,
                partition_hash: H256::from([0x44; 32]),
                packing: irys_types::partition_packing::PartitionPacking::legacy(&config.consensus),
            };
            let sm_id = 7_usize;
            let sm = Arc::new(
                StorageModule::new(
                    &StorageModuleInfo {
                        id: sm_id,
                        partition_assignment: Some(pa),
                        submodules: vec![(
                            partition_chunk_offset_ie!(0, 4),
                            tmp.path().join("chunks"),
                        )],
                    },
                    &config,
                )
                .expect("storage module"),
            );
            sm.pack_with_zeros();
            assert!(
                !sm.get_intervals(ChunkType::Entropy).is_empty(),
                "the module must have entropy before peer sync, or no manager is created"
            );

            let db = DatabaseProvider::for_testing(
                &(tmp.path().join("db")),
                &(tmp.path().join("db")).join("cache"),
            )
            .expect("db");
            let (service_senders, receivers) = ServiceSenders::new();
            let ingress_rx = receivers.chunk_ingress;
            let peer_list = PeerList::from_peers(
                Vec::new(),
                service_senders.peer_network.clone(),
                &config,
                tokio::sync::broadcast::channel(8).0,
            )
            .expect("peer list");
            // The later insert owns the mining lookup.
            peer_list.add_or_update_peer(peer_item(peer_a, mining, api_a, 1), true);
            peer_list.add_or_update_peer(peer_item(peer_b, mining, api_b, 2), true);
            assert_eq!(
                peer_list
                    .peer_by_mining_address(&mining)
                    .expect("shared mining address")
                    .peer_id,
                peer_b,
                "the later peer must own the lookup before the manager is created"
            );

            let mut genesis = IrysBlockHeader::new_mock_header();
            {
                use irys_testing_utils::IrysBlockHeaderTestExt as _;
                genesis.test_sign();
            }
            let block_tree = BlockTree::new(&genesis, config.consensus.clone());
            let block_tree_guard =
                irys_domain::BlockTreeReadGuard::new(Arc::new(RwLock::new(block_tree)));
            {
                let tip = block_tree_guard.read().tip;
                let mut tree = block_tree_guard.write();
                let entry = tree.blocks.get_mut(&tip).expect("genesis entry");
                let mut snapshot = irys_domain::EpochSnapshot::default();
                snapshot
                    .partition_assignments
                    .data_partitions
                    .insert(pa.partition_hash, pa);
                entry.epoch_snapshot = Arc::new(snapshot);
            }

            let mock = Arc::new(MockChunkFetcher::new(u32::from(DataLedger::Submit) as usize));
            let request_log = Arc::clone(&mock.request_log);
            let chunk_fetcher_factory: ChunkFetcherFactory = Box::new(move |_| mock.clone());
            let inner = DataSyncServiceInner::new(
                block_tree_guard,
                Arc::new(RwLock::new(vec![sm])),
                peer_list.clone(),
                db,
                chunk_fetcher_factory,
                service_senders,
                config,
                tokio::runtime::Handle::current(),
                irys_domain::ChainSyncState::new(false, false),
            );
            {
                let managers = inner.active_peer_bandwidth_managers.read().unwrap();
                let manager = managers
                    .get(&mining)
                    .expect("a manager for the shared mining address");
                assert_eq!(
                    manager.peer_address.api, api_b,
                    "the manager must start on the lookup owner's API"
                );
            }

            Self {
                inner,
                request_log,
                peer_list,
                mining,
                peer_a,
                peer_b,
                api_a,
                api_b,
                sm_id,
                ingress_rx,
                _tmp: tmp,
            }
        }

        /// `Some` when ingress accepts a body within two seconds.
        async fn ingress_body(&mut self) -> Option<irys_types::UnpackedChunk> {
            let Ok(Some(traced)) =
                tokio::time::timeout(Duration::from_secs(2), self.ingress_rx.recv()).await
            else {
                return None;
            };
            let (msg, _) = traced.into_parts();
            match msg {
                crate::chunk_ingress_service::ChunkIngressMessage::IngestChunk(chunk, ..) => {
                    Some(chunk)
                }
                _ => None,
            }
        }

        /// The assignee answered this partition and holds nothing. Dispatch
        /// skips that miner until the hint is dropped.
        fn block_with_empty_answer(&mut self) {
            self.inner
                .chunk_orchestrators
                .get_mut(&self.sm_id)
                .expect("orchestrator")
                .assignee_intervals
                .insert_known(self.mining, (0, 3), Vec::new(), Instant::now());
        }

        /// One ledger fetch. `None` when dispatch does not start a request.
        async fn fetch(&mut self, partition_offset: u32) -> Option<SocketAddr> {
            let before = self.request_log.read().unwrap().len();
            let started = {
                let orchestrator = self
                    .inner
                    .chunk_orchestrators
                    .get_mut(&self.sm_id)
                    .expect("orchestrator");
                let offset = PartitionChunkOffset::from(partition_offset);
                orchestrator.queue_pending_for_test(offset);
                orchestrator
                    .chunk_requests
                    .get_mut(&offset)
                    .expect("queued offset")
                    .local_cache_miss = true;
                // Select this offset. A retired fetch may already be waiting
                // ahead of it, and this helper is asking for one offset.
                orchestrator.promote_ready_for_test(offset);
                orchestrator.dispatch_next()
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
                if let Some(api) = observed {
                    return Some(api);
                }
                if tokio::time::Instant::now() >= deadline {
                    return None;
                }
                tokio::task::yield_now().await;
            }
        }

        /// Ready queue after retirement, as partition offsets.
        fn queued_partition_offsets(&self) -> Vec<u32> {
            self.inner.chunk_orchestrators[&self.sm_id]
                .ready_offsets_for_test()
                .into_iter()
                .map(|offset| *offset)
                .collect()
        }

        /// Track `partition_offset` as a ledger fetch. Does not move it ahead
        /// of offsets retirement already queued.
        fn queue_untracked(&mut self, partition_offset: u32) {
            let offset = PartitionChunkOffset::from(partition_offset);
            let orchestrator = self
                .inner
                .chunk_orchestrators
                .get_mut(&self.sm_id)
                .expect("orchestrator");
            orchestrator.queue_pending_for_test(offset);
            orchestrator
                .chunk_requests
                .get_mut(&offset)
                .expect("queued offset")
                .local_cache_miss = true;
        }

        /// `dispatch_next` with no promote. The logged ledger offset and API
        /// are what the peer was asked for.
        async fn dispatch_logged(&mut self) -> Option<(u32, SocketAddr)> {
            let before = self.request_log.read().unwrap().len();
            let started = self
                .inner
                .chunk_orchestrators
                .get_mut(&self.sm_id)
                .expect("orchestrator")
                .dispatch_next();
            if !started {
                return None;
            }
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            loop {
                let observed = {
                    let log = self.request_log.read().unwrap();
                    (log.len() > before).then(|| log[before])
                };
                if let Some((ledger_offset, api)) = observed {
                    let partition = u32::try_from(*ledger_offset).expect("partition offset");
                    return Some((partition, api));
                }
                if tokio::time::Instant::now() >= deadline {
                    return None;
                }
                tokio::task::yield_now().await;
            }
        }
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

    async fn assert_starts_on_lookup_owner(shared: &mut SharedMining) {
        assert_eq!(
            shared.fetch(0).await,
            Some(shared.api_b),
            "before the peer change, the fetch must use the lookup owner's API"
        );
    }

    /// Breaks if a mining-key change leaves the manager on the old API, or
    /// refreshes the API but keeps a hint that skips the miner.
    #[tokio::test]
    async fn next_fetch_follows_the_mining_lookup_after_the_owner_changes_key() {
        let mut shared = SharedMining::open();
        assert_starts_on_lookup_owner(&mut shared).await;
        shared.block_with_empty_answer();

        let mut moved = shared.peer_list.peer_by_id(&shared.peer_b).expect("peer b");
        moved.mining_address = IrysAddress::from([0x22; 20]);
        shared.peer_list.add_or_update_peer(moved, true);
        assert_eq!(
            shared
                .peer_list
                .peer_by_mining_address(&shared.mining)
                .expect("surviving owner")
                .peer_id,
            shared.peer_a
        );
        // PeerUpdated refreshes orchestrator membership and does not rebuild
        // managers. The stale API must still be replaced on this path.
        shared.inner.update_orchestrator_peers();

        assert_eq!(
            shared.fetch(1).await,
            Some(shared.api_a),
            "the next fetch must use the peer that now serves the mining address"
        );
    }

    /// Breaks if an API change keeps the old endpoint's failures and exclusions,
    /// or if that endpoint's late timeout still penalizes the new one.
    #[tokio::test]
    async fn retired_endpoint_timeout_does_not_penalize_the_new_api() {
        let mut shared = SharedMining::open();
        assert_eq!(shared.fetch(0).await, Some(shared.api_b));
        let first_attempt = attempt_of(&shared, 0);
        {
            let mut managers = shared.inner.active_peer_bandwidth_managers.write().unwrap();
            let manager = managers.get_mut(&shared.mining).expect("manager");
            manager.on_chunk_request_started();
            manager.on_chunk_request_failure();
        }
        {
            let request = shared
                .inner
                .chunk_orchestrators
                .get_mut(&shared.sm_id)
                .expect("orchestrator")
                .chunk_requests
                .get_mut(&PartitionChunkOffset::from(0))
                .expect("in-flight request");
            request.excluded.insert(shared.mining);
        }

        let new_mining = IrysAddress::from([0x22; 20]);
        let mut moved = shared.peer_list.peer_by_id(&shared.peer_b).expect("peer b");
        moved.mining_address = new_mining;
        shared.peer_list.add_or_update_peer(moved, true);
        let updated = shared.peer_list.peer_by_id(&shared.peer_b).expect("moved");
        shared
            .inner
            .on_peer_event(irys_domain::PeerEvent::PeerUpdated {
                mining_addr: new_mining,
                peer: updated,
            });

        {
            let managers = shared.inner.active_peer_bandwidth_managers.read().unwrap();
            let manager = managers.get(&shared.mining).expect("manager stays");
            assert_eq!(manager.peer_address.api, shared.api_a);
            assert_eq!(
                manager.consecutive_failures(),
                0,
                "a new endpoint must not keep the old failure streak"
            );
            assert_eq!(
                manager.health_score(),
                1.0,
                "a new endpoint must not keep the old health penalty"
            );
            assert_eq!(
                manager.active_requests(),
                0,
                "the retired fetch must release its slot once"
            );
        }
        let request = &shared.inner.chunk_orchestrators[&shared.sm_id].chunk_requests
            [&PartitionChunkOffset::from(0)];
        assert!(
            !request.excluded.contains(&shared.mining),
            "the new endpoint must not stay excluded"
        );
        assert!(
            matches!(request.request_state, ChunkRequestState::Pending),
            "the offset must be fetched again from the new endpoint"
        );
        assert_eq!(
            shared.queued_partition_offsets(),
            vec![0],
            "retirement queues that offset once"
        );

        let (offset, api) = shared
            .dispatch_logged()
            .await
            .expect("the retired offset is dispatched from the queue");
        assert_eq!(offset, 0, "the logged offset is the retired one");
        assert_eq!(api, shared.api_a, "the retry uses the new endpoint");
        let retried = attempt_of(&shared, 0);
        assert_ne!(retried, first_attempt, "the retry is a new attempt");
        shared.queue_untracked(1);
        let (sibling, sibling_api) = shared
            .dispatch_logged()
            .await
            .expect("a second offset stays in flight for the stale reply");
        assert_eq!((sibling, sibling_api), (1, shared.api_a));

        shared
            .inner
            .handle_message(super::DataSyncServiceMessage::ChunkFailed {
                storage_module_id: shared.sm_id,
                chunk_offset: PartitionChunkOffset::from(0),
                peer_addr: shared.mining,
                api: shared.api_b,
                attempt: first_attempt,
                failure_kind: crate::chunk_fetcher::ChunkFetchFailureKind::Timeout,
            })
            .await
            .expect("a retired timeout is ignored");

        let managers = shared.inner.active_peer_bandwidth_managers.read().unwrap();
        let manager = managers.get(&shared.mining).expect("manager");
        assert_eq!(manager.consecutive_failures(), 0);
        assert_eq!(
            manager.active_requests(),
            2,
            "a retired timeout must not release the new endpoint's slots"
        );
        drop(managers);
        for offset in [0_u32, 1] {
            let request = &shared.inner.chunk_orchestrators[&shared.sm_id].chunk_requests
                [&PartitionChunkOffset::from(offset)];
            assert!(!request.excluded.contains(&shared.mining));
            assert!(
                matches!(request.request_state, ChunkRequestState::Requested(..)),
                "offset {offset} stays in flight: {:?}",
                request.request_state
            );
        }
    }

    /// Breaks if a mining-key change only refreshes managers that already
    /// exist. The new key is already assigned to this slot. The peer stays
    /// active, so only `PeerUpdated` fires. The old key has no copy of the
    /// offset. The fetch must use the peer that now serves the new key.
    #[tokio::test]
    async fn peer_update_fetches_from_a_newly_assigned_key() {
        let mut shared = SharedMining::open();
        let new_mining = IrysAddress::from([0x22; 20]);
        {
            let tip = shared.inner.block_tree.read().tip;
            let mut tree = shared.inner.block_tree.write();
            let entry = tree.blocks.get_mut(&tip).expect("genesis entry");
            let mut snapshot = (*entry.epoch_snapshot).clone();
            let pa = PartitionAssignment {
                ledger_id: Some(DataLedger::Submit.into()),
                slot_index: Some(0),
                miner_address: new_mining,
                partition_hash: H256::from([0x45; 32]),
                packing: irys_types::partition_packing::PartitionPacking::legacy(
                    &shared.inner.config.consensus,
                ),
            };
            snapshot
                .partition_assignments
                .data_partitions
                .insert(pa.partition_hash, pa);
            entry.epoch_snapshot = Arc::new(snapshot);
        }
        assert!(
            shared
                .inner
                .active_peer_bandwidth_managers
                .read()
                .unwrap()
                .get(&new_mining)
                .is_none(),
            "the new key has no manager until the update"
        );

        let mut moved = shared.peer_list.peer_by_id(&shared.peer_b).expect("peer b");
        moved.mining_address = new_mining;
        shared.peer_list.add_or_update_peer(moved, true);
        let updated = shared
            .peer_list
            .peer_by_id(&shared.peer_b)
            .expect("peer b after the key change");
        assert_eq!(updated.mining_address, new_mining);
        assert!(
            shared
                .peer_list
                .peer_by_id(&shared.peer_a)
                .expect("peer a")
                .is_active(),
            "the peer that keeps the old key stays active, so no activation resync runs"
        );
        assert!(
            updated.is_active(),
            "the peer stays active, so the update is the only event"
        );

        shared
            .inner
            .on_peer_event(irys_domain::PeerEvent::PeerUpdated {
                mining_addr: new_mining,
                peer: updated,
            });
        shared.block_with_empty_answer();

        assert_eq!(
            shared.fetch(1).await,
            Some(shared.api_b),
            "the update must fetch from the peer that serves the new assigned key"
        );
    }

    /// Breaks if removing the lookup owner drops the manager while another
    /// peer still serves the address, or excludes that address.
    #[tokio::test]
    async fn next_fetch_follows_the_mining_lookup_after_the_owner_is_removed() {
        let mut shared = SharedMining::open();
        assert_starts_on_lookup_owner(&mut shared).await;
        shared.block_with_empty_answer();

        shared
            .peer_list
            .remove_peer_by_api_address(&shared.api_b)
            .expect("removed peer b");
        assert_eq!(
            shared
                .peer_list
                .peer_by_mining_address(&shared.mining)
                .expect("surviving owner")
                .peer_id,
            shared.peer_a
        );
        shared.inner.handle_peer_disconnection(shared.mining);

        assert_eq!(
            shared.fetch(1).await,
            Some(shared.api_a),
            "the next fetch must use the peer that still serves the mining address"
        );
    }

    /// Breaks if removing a peer that shares the address drops the manager
    /// for the peer that still owns the lookup.
    #[tokio::test]
    async fn next_fetch_keeps_the_lookup_owner_after_the_other_peer_is_removed() {
        let mut shared = SharedMining::open();
        assert_starts_on_lookup_owner(&mut shared).await;

        shared
            .peer_list
            .remove_peer_by_api_address(&shared.api_a)
            .expect("removed peer a");
        assert_eq!(
            shared
                .peer_list
                .peer_by_mining_address(&shared.mining)
                .expect("lookup owner")
                .peer_id,
            shared.peer_b
        );
        shared.inner.handle_peer_disconnection(shared.mining);

        assert_eq!(
            shared.fetch(1).await,
            Some(shared.api_b),
            "the next fetch must stay on the peer that still serves the mining address"
        );
    }

    /// Breaks if a resync keeps the previous API through `or_insert`, or
    /// refreshes it but still skips the miner because of the old hint.
    #[tokio::test]
    async fn next_fetch_uses_the_new_api_after_partition_resync() {
        let mut shared = SharedMining::open();
        assert_starts_on_lookup_owner(&mut shared).await;
        shared.block_with_empty_answer();

        let new_api = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 2, 0, 2)), 19099);
        let mut peer_b = shared.peer_list.peer_by_id(&shared.peer_b).expect("peer b");
        peer_b.address.api = new_api;
        shared.peer_list.add_or_update_peer(peer_b, true);
        shared
            .inner
            .handle_message(super::DataSyncServiceMessage::SyncPartitions)
            .await
            .expect("resync");

        assert_eq!(
            shared.fetch(1).await,
            Some(new_api),
            "the next fetch must use the peer's current API"
        );
    }

    fn one_valid_chunk(config: &Config) -> irys_types::UnpackedChunk {
        let signer = irys_types::irys::IrysSigner::random_signer(&config.consensus);
        let data = vec![7_u8; usize::try_from(config.consensus.chunk_size).expect("chunk size")];
        signer
            .create_transaction(data, H256::zero())
            .expect("one-chunk transaction")
            .data_chunks()
            .expect("chunks")
            .remove(0)
    }

    /// B leaves the mining address, so A becomes the lookup and the manager
    /// follows A's API.
    fn give_lookup_to_a(shared: &mut SharedMining) {
        let moved_to = IrysAddress::from([0x22; 20]);
        let mut moved = shared.peer_list.peer_by_id(&shared.peer_b).expect("peer b");
        moved.mining_address = moved_to;
        shared.peer_list.add_or_update_peer(moved.clone(), true);
        shared
            .inner
            .on_peer_event(irys_domain::PeerEvent::PeerUpdated {
                mining_addr: moved_to,
                peer: moved,
            });
    }

    /// B takes the mining address back. Its later `last_seen` wins the lookup.
    fn give_lookup_back_to_b(shared: &mut SharedMining) {
        let mut peer_b = shared.peer_list.peer_by_id(&shared.peer_b).expect("peer b");
        peer_b.mining_address = shared.mining;
        peer_b.last_seen = 3;
        shared.peer_list.add_or_update_peer(peer_b.clone(), true);
        shared
            .inner
            .on_peer_event(irys_domain::PeerEvent::PeerUpdated {
                mining_addr: shared.mining,
                peer: peer_b,
            });
    }

    fn attempt_of(shared: &SharedMining, offset: u32) -> u64 {
        shared.inner.chunk_orchestrators[&shared.sm_id].chunk_requests
            [&PartitionChunkOffset::from(offset)]
            .attempt_id
            .expect("the fetch was dispatched")
    }

    fn manager(
        shared: &SharedMining,
    ) -> std::sync::RwLockReadGuard<'_, HashMap<IrysAddress, PeerBandwidthManager>> {
        shared
            .inner
            .active_peer_bandwidth_managers
            .read()
            .expect("peer bandwidth lock")
    }

    /// Breaks if a retarget keeps the previous endpoint's byte window. The
    /// new API would then open at the concurrency ceiling before it delivers
    /// anything.
    #[tokio::test]
    async fn retarget_starts_the_new_endpoint_at_the_fresh_allowance() {
        let mut shared = SharedMining::open();
        assert_eq!(shared.fetch(0).await, Some(shared.api_b));
        {
            let mut managers = shared.inner.active_peer_bandwidth_managers.write().unwrap();
            let peer = managers.get_mut(&shared.mining).expect("manager");
            peer.seed_previous_endpoint_throughput();
            assert!(
                peer.short_term_bandwidth_bps() > 0,
                "the seeded bytes must sit inside the short window"
            );
            assert!(
                peer.health_score() < 1.0,
                "the slow sample must lower health, got {}",
                peer.health_score()
            );
            assert!(
                peer.available_concurrency() > 20,
                "seeded throughput must raise the allowance above the fresh baseline, got {}",
                peer.available_concurrency()
            );
        }

        give_lookup_to_a(&mut shared);

        let managers = manager(&shared);
        let peer = managers.get(&shared.mining).expect("manager stays");
        assert_eq!(peer.peer_address.api, shared.api_a);
        assert_eq!(
            peer.active_requests(),
            0,
            "the retired fetch releases its slot"
        );
        assert_eq!(
            peer.available_concurrency(),
            20,
            "a new endpoint starts at the fresh allowance"
        );
        assert_eq!(peer.short_term_bandwidth_bps(), 0);
        assert_eq!(peer.health_score(), 1.0);
    }

    /// Breaks if clearing the stored API lets a body from the endpoint that
    /// left reach ingress.
    #[tokio::test]
    async fn a_body_from_the_retired_endpoint_does_not_reach_ingress() {
        let mut shared = SharedMining::open();
        assert_eq!(shared.fetch(0).await, Some(shared.api_b));
        let first_attempt = attempt_of(&shared, 0);
        give_lookup_to_a(&mut shared);
        let chunk = one_valid_chunk(&shared.inner.config);
        shared
            .inner
            .handle_message(super::DataSyncServiceMessage::ChunkCompleted {
                storage_module_id: shared.sm_id,
                chunk_offset: PartitionChunkOffset::from(0),
                peer_address: shared.mining,
                api: shared.api_b,
                attempt: first_attempt,
                chunk: irys_types::ChunkFormat::Unpacked(chunk),
            })
            .await
            .expect("completion");

        assert!(
            shared.ingress_body().await.is_none(),
            "a body from the endpoint that left must not reach ingress"
        );
    }

    /// The module has left the ledger, so no orchestrator owns the offset.
    /// A body still has to come from the sender's current endpoint. The
    /// endpoint that left must not take a delivery permit.
    #[tokio::test]
    async fn an_unmatched_body_checks_the_sender_after_the_orchestrator_is_gone() {
        let mut shared = SharedMining::open();
        give_lookup_to_a(&mut shared);
        {
            let modules = shared.inner.storage_modules.read().unwrap();
            let sm = modules
                .iter()
                .find(|module| module.id == shared.sm_id)
                .expect("module");
            let mut assignment = sm.partition_assignment().expect("assignment");
            assignment.ledger_id = None;
            assignment.slot_index = None;
            sm.assign_partition(assignment, 0).expect("capacity");
        }
        shared
            .inner
            .handle_message(super::DataSyncServiceMessage::SyncPartitions)
            .await
            .expect("capacity sync");
        assert!(
            !shared.inner.chunk_orchestrators.contains_key(&shared.sm_id),
            "capacity drops the orchestrator"
        );
        assert_eq!(
            manager(&shared)
                .get(&shared.mining)
                .expect("manager")
                .peer_address
                .api,
            shared.api_a,
            "the sender's current endpoint is A's API"
        );

        let permits = shared.inner.delivery.ingress_permits.available_permits();
        let retired = one_valid_chunk(&shared.inner.config);
        shared
            .inner
            .handle_message(super::DataSyncServiceMessage::ChunkCompleted {
                storage_module_id: shared.sm_id,
                chunk_offset: PartitionChunkOffset::from(0),
                peer_address: shared.mining,
                api: shared.api_b,
                attempt: 1,
                chunk: irys_types::ChunkFormat::Unpacked(retired),
            })
            .await
            .expect("retired completion");
        assert!(
            shared.ingress_body().await.is_none(),
            "a retired sender must not reach ingress after the orchestrator is gone"
        );
        assert_eq!(
            shared.inner.delivery.ingress_permits.available_permits(),
            permits,
            "a retired sender must not take a delivery permit"
        );

        let current = one_valid_chunk(&shared.inner.config);
        shared
            .inner
            .handle_message(super::DataSyncServiceMessage::ChunkCompleted {
                storage_module_id: shared.sm_id,
                chunk_offset: PartitionChunkOffset::from(0),
                peer_address: shared.mining,
                api: shared.api_a,
                attempt: 2,
                chunk: irys_types::ChunkFormat::Unpacked(current.clone()),
            })
            .await
            .expect("current completion");
        let received = shared
            .ingress_body()
            .await
            .expect("the current sender still reaches ingress");
        assert_eq!(received, current);
        assert_eq!(
            shared.inner.delivery.ingress_permits.available_permits(),
            permits - 1,
            "the current sender's body holds one delivery permit"
        );
    }

    /// The module is capacity, so the reply is unmatched. The manager is left
    /// as it was: `SyncPartitions` already ran.
    async fn move_to_capacity(shared: &mut SharedMining) {
        {
            let modules = shared.inner.storage_modules.read().unwrap();
            let sm = modules
                .iter()
                .find(|module| module.id == shared.sm_id)
                .expect("module");
            let mut assignment = sm.partition_assignment().expect("assignment");
            assignment.ledger_id = None;
            assignment.slot_index = None;
            sm.assign_partition(assignment, 0).expect("capacity");
        }
        shared
            .inner
            .handle_message(super::DataSyncServiceMessage::SyncPartitions)
            .await
            .expect("capacity sync");
        assert!(
            !shared.inner.chunk_orchestrators.contains_key(&shared.sm_id),
            "capacity drops the orchestrator"
        );
    }

    /// Change who owns the mining lookup. Do not tell the service. A handshake
    /// past the cooldown queues `PeerUpdated`; the manager stays on the old API
    /// until that event is applied.
    fn retarget_lookup_without_the_peer_event(shared: &mut SharedMining, owner_is_b: bool) {
        let mut peer_b = shared.peer_list.peer_by_id(&shared.peer_b).expect("peer b");
        if owner_is_b {
            peer_b.mining_address = shared.mining;
        } else {
            peer_b.mining_address = IrysAddress::from([0x22; 20]);
        }
        // Past the handshake cooldown, so the peer list queues `PeerUpdated`.
        peer_b.last_seen = 6_000;
        shared.peer_list.add_or_update_peer(peer_b, true);
    }

    /// Breaks if an unmatched reply trusts the bandwidth manager while the
    /// mining-lookup event is still queued. One direction keeps the sender
    /// that the lookup just restored. The other drops the endpoint that left.
    #[tokio::test]
    async fn an_unmatched_reply_uses_the_live_mining_lookup_while_the_peer_event_is_queued() {
        let mut returned = SharedMining::open();
        give_lookup_to_a(&mut returned);
        move_to_capacity(&mut returned).await;
        let mut queued = returned.peer_list.subscribe_to_peer_events();
        retarget_lookup_without_the_peer_event(&mut returned, true);
        assert!(
            queued.try_recv().is_ok(),
            "the lookup change is still queued"
        );
        assert_eq!(
            manager(&returned)
                .get(&returned.mining)
                .expect("manager")
                .peer_address
                .api,
            returned.api_a,
            "the manager still names the previous endpoint"
        );
        assert_eq!(
            returned
                .peer_list
                .peer_by_mining_address(&returned.mining)
                .expect("lookup")
                .address
                .api,
            returned.api_b,
            "the live lookup is B again"
        );
        let permits = returned.inner.delivery.ingress_permits.available_permits();
        let restored = one_valid_chunk(&returned.inner.config);
        returned
            .inner
            .handle_message(super::DataSyncServiceMessage::ChunkCompleted {
                storage_module_id: returned.sm_id,
                chunk_offset: PartitionChunkOffset::from(0),
                peer_address: returned.mining,
                api: returned.api_b,
                attempt: 1,
                chunk: irys_types::ChunkFormat::Unpacked(restored.clone()),
            })
            .await
            .expect("restored completion");
        let received = returned
            .ingress_body()
            .await
            .expect("the restored lookup still reaches ingress");
        assert_eq!(received, restored);
        assert_eq!(
            returned.inner.delivery.ingress_permits.available_permits(),
            permits - 1,
            "the restored sender holds one delivery permit"
        );

        let mut departed = SharedMining::open();
        move_to_capacity(&mut departed).await;
        let mut queued = departed.peer_list.subscribe_to_peer_events();
        retarget_lookup_without_the_peer_event(&mut departed, false);
        assert!(
            queued.try_recv().is_ok(),
            "the lookup change is still queued"
        );
        assert_eq!(
            manager(&departed)
                .get(&departed.mining)
                .expect("manager")
                .peer_address
                .api,
            departed.api_b,
            "the manager still names the endpoint that left"
        );
        assert_eq!(
            departed
                .peer_list
                .peer_by_mining_address(&departed.mining)
                .expect("lookup")
                .address
                .api,
            departed.api_a,
            "the live lookup is A"
        );
        let permits = departed.inner.delivery.ingress_permits.available_permits();
        let left = one_valid_chunk(&departed.inner.config);
        departed
            .inner
            .handle_message(super::DataSyncServiceMessage::ChunkCompleted {
                storage_module_id: departed.sm_id,
                chunk_offset: PartitionChunkOffset::from(0),
                peer_address: departed.mining,
                api: departed.api_b,
                attempt: 1,
                chunk: irys_types::ChunkFormat::Unpacked(left),
            })
            .await
            .expect("departed completion");
        assert!(
            departed.ingress_body().await.is_none(),
            "an endpoint the lookup has left must not reach ingress"
        );
        assert_eq!(
            departed.inner.delivery.ingress_permits.available_permits(),
            permits,
            "an endpoint the lookup has left must not take a delivery permit"
        );
    }

    /// Breaks if the first request to B matches again after A and then B.
    /// Offset 1 stays in flight so the stale timeout must not free that slot
    /// either.
    #[tokio::test]
    async fn returning_to_an_api_does_not_match_the_earlier_attempt() {
        let mut shared = SharedMining::open();
        assert_eq!(shared.fetch(0).await, Some(shared.api_b));
        assert_eq!(shared.fetch(1).await, Some(shared.api_b));
        let first_attempt = attempt_of(&shared, 0);
        let sibling_attempt = attempt_of(&shared, 1);
        give_lookup_to_a(&mut shared);
        assert_eq!(
            shared.queued_partition_offsets(),
            vec![1, 0],
            "Submit retirement queues one entry per offset, high to low"
        );
        give_lookup_back_to_b(&mut shared);
        assert_eq!(
            shared.queued_partition_offsets(),
            vec![1, 0],
            "giving the lookup back does not rebuild the queue"
        );
        let (first_offset, first_api) = shared
            .dispatch_logged()
            .await
            .expect("the first retired offset is dispatched");
        let (second_offset, second_api) = shared
            .dispatch_logged()
            .await
            .expect("the second retired offset is dispatched");
        assert_eq!(
            (first_offset, first_api, second_offset, second_api),
            (1, shared.api_b, 0, shared.api_b),
            "dispatch follows the queue and the current API"
        );
        assert_ne!(attempt_of(&shared, 0), first_attempt);
        assert_ne!(attempt_of(&shared, 1), sibling_attempt);
        {
            let managers = manager(&shared);
            let peer = managers.get(&shared.mining).expect("manager");
            assert_eq!(peer.peer_address.api, shared.api_b);
            assert_eq!(peer.active_requests(), 2, "both new fetches hold a slot");
        }

        shared
            .inner
            .handle_message(super::DataSyncServiceMessage::ChunkFailed {
                storage_module_id: shared.sm_id,
                chunk_offset: PartitionChunkOffset::from(0),
                peer_addr: shared.mining,
                api: shared.api_b,
                attempt: first_attempt,
                failure_kind: crate::chunk_fetcher::ChunkFetchFailureKind::Timeout,
            })
            .await
            .expect("stale timeout");

        {
            let managers = manager(&shared);
            let peer = managers.get(&shared.mining).expect("manager");
            assert_eq!(
                peer.active_requests(),
                2,
                "the earlier attempt must not free the slot the new attempt holds"
            );
            assert_eq!(peer.consecutive_failures(), 0);
        }
        for offset in [0_u32, 1] {
            let request = &shared.inner.chunk_orchestrators[&shared.sm_id].chunk_requests
                [&PartitionChunkOffset::from(offset)];
            assert!(
                matches!(request.request_state, ChunkRequestState::Requested(..)),
                "offset {offset} must stay in flight: {:?}",
                request.request_state
            );
            assert!(
                !request.excluded.contains(&shared.mining),
                "offset {offset} must not exclude the miner"
            );
        }

        // Same miner and the same API as the new fetch. Only the attempt id
        // separates this body from the request that is in flight.
        let replay = one_valid_chunk(&shared.inner.config);
        shared
            .inner
            .handle_message(super::DataSyncServiceMessage::ChunkCompleted {
                storage_module_id: shared.sm_id,
                chunk_offset: PartitionChunkOffset::from(0),
                peer_address: shared.mining,
                api: shared.api_b,
                attempt: first_attempt,
                chunk: irys_types::ChunkFormat::Unpacked(replay),
            })
            .await
            .expect("old success");

        let managers = manager(&shared);
        let peer = managers.get(&shared.mining).expect("manager");
        assert_eq!(
            peer.active_requests(),
            2,
            "an old success must not free either live slot"
        );
        drop(managers);
        for offset in [0_u32, 1] {
            let request = &shared.inner.chunk_orchestrators[&shared.sm_id].chunk_requests
                [&PartitionChunkOffset::from(offset)];
            assert!(
                matches!(request.request_state, ChunkRequestState::Requested(..)),
                "offset {offset} stays in flight after the old success: {:?}",
                request.request_state
            );
            assert!(
                !request.body_in_ingress,
                "the new request at {offset} is not carrying the old body"
            );
        }
    }

    /// Breaks if removing the last owner drops the manager but leaves the
    /// fetch live. A later peer's slot is then charged for that timeout.
    #[tokio::test]
    async fn removing_the_manager_does_not_charge_the_peer_that_returns() {
        let mut shared = SharedMining::open();
        assert_eq!(shared.fetch(0).await, Some(shared.api_b));
        let first_attempt = attempt_of(&shared, 0);
        let elsewhere_a = IrysAddress::from([0x31; 20]);
        let elsewhere_b = IrysAddress::from([0x32; 20]);
        for (peer_id, mining) in [(shared.peer_a, elsewhere_a), (shared.peer_b, elsewhere_b)] {
            let mut peer = shared.peer_list.peer_by_id(&peer_id).expect("peer");
            peer.mining_address = mining;
            shared.peer_list.add_or_update_peer(peer, true);
        }
        assert!(
            shared
                .peer_list
                .peer_by_mining_address(&shared.mining)
                .is_none(),
            "nobody serves the mining address"
        );
        shared.inner.update_orchestrator_peers();
        assert!(
            manager(&shared).get(&shared.mining).is_none(),
            "the manager is gone with its last owner"
        );
        assert!(
            matches!(
                shared.inner.chunk_orchestrators[&shared.sm_id].chunk_requests
                    [&PartitionChunkOffset::from(0)]
                    .request_state,
                ChunkRequestState::Pending
            ),
            "removing the manager requeues its fetch"
        );
        assert_eq!(
            shared.queued_partition_offsets(),
            vec![0],
            "retirement queues that offset once"
        );

        let mut peer_a = shared.peer_list.peer_by_id(&shared.peer_a).expect("peer a");
        peer_a.mining_address = shared.mining;
        peer_a.last_seen = 4;
        shared.peer_list.add_or_update_peer(peer_a.clone(), true);
        shared
            .inner
            .on_peer_event(irys_domain::PeerEvent::PeerUpdated {
                mining_addr: shared.mining,
                peer: peer_a,
            });
        let (offset, api) = shared
            .dispatch_logged()
            .await
            .expect("the retired offset is dispatched from the queue");
        assert_eq!(
            (offset, api),
            (0, shared.api_a),
            "the returning peer fetches the retired offset on its own API"
        );
        assert_ne!(attempt_of(&shared, 0), first_attempt);
        shared.queue_untracked(1);
        let (sibling, sibling_api) = shared
            .dispatch_logged()
            .await
            .expect("a second offset stays in flight for the stale reply");
        assert_eq!((sibling, sibling_api), (1, shared.api_a));
        {
            let managers = manager(&shared);
            let peer = managers.get(&shared.mining).expect("replacement manager");
            assert_eq!(peer.active_requests(), 2);
        }

        shared
            .inner
            .handle_message(super::DataSyncServiceMessage::ChunkFailed {
                storage_module_id: shared.sm_id,
                chunk_offset: PartitionChunkOffset::from(0),
                peer_addr: shared.mining,
                api: shared.api_b,
                attempt: first_attempt,
                failure_kind: crate::chunk_fetcher::ChunkFetchFailureKind::Timeout,
            })
            .await
            .expect("late timeout");

        let managers = manager(&shared);
        let peer = managers.get(&shared.mining).expect("replacement manager");
        assert_eq!(
            peer.active_requests(),
            2,
            "the removed manager's timeout must not free the new peer's slots"
        );
        assert_eq!(peer.consecutive_failures(), 0);
        drop(managers);
        for offset in [0_u32, 1] {
            let request = &shared.inner.chunk_orchestrators[&shared.sm_id].chunk_requests
                [&PartitionChunkOffset::from(offset)];
            assert!(
                matches!(request.request_state, ChunkRequestState::Requested(..)),
                "offset {offset} stays in flight: {:?}",
                request.request_state
            );
            assert!(!request.excluded.contains(&shared.mining));
        }
    }

    /// Breaks if a body is dropped because the offset's current API belongs
    /// to another miner. The sender is still the endpoint for its own miner,
    /// so the bytes go to ingress and the other miner's request stays put.
    #[tokio::test]
    async fn a_current_sender_still_reaches_ingress_when_another_miner_owns_the_offset() {
        let mut shared = SharedMining::open();
        let miner_c = IrysAddress::from([0xC3; 20]);
        let api_c = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 3, 0, 3)), 19003);
        let peer_c = peer_item(IrysPeerId::from([0xC4; 20]), miner_c, api_c, 1);
        {
            let mut managers = shared.inner.active_peer_bandwidth_managers.write().unwrap();
            let mut created = PeerBandwidthManager::new(&miner_c, &peer_c, &shared.inner.config);
            created.on_chunk_request_started();
            managers.insert(miner_c, created);
        }
        let offset = PartitionChunkOffset::from(0_u32);
        shared
            .inner
            .chunk_orchestrators
            .get_mut(&shared.sm_id)
            .expect("orchestrator")
            .chunk_requests
            .insert(
                offset,
                ChunkRequest {
                    excluded: Default::default(),
                    request_state: ChunkRequestState::Requested(miner_c, Instant::now()),
                    attempt_count: 1,
                    retry_round: 0,
                    ready_since: Instant::now(),
                    local_cache_miss: true,
                    body_in_ingress: false,
                    expected_placement: None,
                    fetch_api: Some(api_c),
                    attempt_id: Some(1),
                    attempt_retired: false,
                },
            );
        let chunk = one_valid_chunk(&shared.inner.config);
        shared
            .inner
            .handle_message(super::DataSyncServiceMessage::ChunkCompleted {
                storage_module_id: shared.sm_id,
                chunk_offset: offset,
                peer_address: shared.mining,
                api: shared.api_b,
                attempt: 2,
                chunk: irys_types::ChunkFormat::Unpacked(chunk.clone()),
            })
            .await
            .expect("completion");

        let received = shared
            .ingress_body()
            .await
            .expect("the current sender's body reaches ingress");
        assert_eq!(received, chunk);
        let request = &shared.inner.chunk_orchestrators[&shared.sm_id].chunk_requests[&offset];
        assert!(
            matches!(request.request_state, ChunkRequestState::Requested(peer, _) if peer == miner_c),
            "the other miner's request is unchanged: {:?}",
            request.request_state
        );
        assert!(!request.body_in_ingress);
        let managers = manager(&shared);
        assert_eq!(
            managers.get(&miner_c).expect("miner c").active_requests(),
            1
        );
        assert_eq!(
            managers
                .get(&shared.mining)
                .expect("sender")
                .active_requests(),
            0
        );
    }

    /// The same bytes still reach ingress when this offset has no attempt in
    /// flight. The waiting request and the other miner's slot stay as they are.
    #[tokio::test]
    async fn a_current_sender_reaches_ingress_when_the_offset_is_waiting() {
        let mut shared = SharedMining::open();
        let miner_c = IrysAddress::from([0xC5; 20]);
        let api_c = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 5, 0, 5)), 19005);
        let peer_c = peer_item(IrysPeerId::from([0xC6; 20]), miner_c, api_c, 1);
        {
            let mut managers = shared.inner.active_peer_bandwidth_managers.write().unwrap();
            let mut created = PeerBandwidthManager::new(&miner_c, &peer_c, &shared.inner.config);
            created.on_chunk_request_started();
            managers.insert(miner_c, created);
        }
        let offset = PartitionChunkOffset::from(2_u32);
        shared
            .inner
            .chunk_orchestrators
            .get_mut(&shared.sm_id)
            .expect("orchestrator")
            .chunk_requests
            .insert(
                offset,
                ChunkRequest {
                    excluded: Default::default(),
                    request_state: ChunkRequestState::Pending,
                    attempt_count: 0,
                    retry_round: 0,
                    ready_since: Instant::now(),
                    local_cache_miss: true,
                    body_in_ingress: false,
                    expected_placement: None,
                    fetch_api: None,
                    attempt_id: None,
                    attempt_retired: false,
                },
            );
        let chunk = one_valid_chunk(&shared.inner.config);
        shared
            .inner
            .handle_message(super::DataSyncServiceMessage::ChunkCompleted {
                storage_module_id: shared.sm_id,
                chunk_offset: offset,
                peer_address: shared.mining,
                api: shared.api_b,
                attempt: 2,
                chunk: irys_types::ChunkFormat::Unpacked(chunk.clone()),
            })
            .await
            .expect("completion");

        let received = shared
            .ingress_body()
            .await
            .expect("a waiting offset still accepts a current sender");
        assert_eq!(received, chunk);
        let request = &shared.inner.chunk_orchestrators[&shared.sm_id].chunk_requests[&offset];
        assert!(matches!(request.request_state, ChunkRequestState::Pending));
        assert!(!request.body_in_ingress);
        let managers = manager(&shared);
        assert_eq!(
            managers.get(&miner_c).expect("miner c").active_requests(),
            1
        );
        assert_eq!(
            managers
                .get(&shared.mining)
                .expect("sender")
                .active_requests(),
            0
        );
    }

    /// Two attempt ids share one start time. The rejection for the id that is
    /// not on the row must leave that row in ingress. The id that is on the
    /// row still settles it after retirement, and retirement does not clear it.
    #[tokio::test]
    async fn only_the_matching_attempt_settles_a_body_with_the_same_start_time() {
        let mut shared = SharedMining::open();
        let started = Instant::now();
        let waiting = PartitionChunkOffset::from(0_u32);
        let replacement = 2_u64;
        {
            let orchestrator = shared
                .inner
                .chunk_orchestrators
                .get_mut(&shared.sm_id)
                .expect("orchestrator");
            orchestrator.chunk_requests.insert(
                waiting,
                ChunkRequest {
                    excluded: Default::default(),
                    request_state: ChunkRequestState::Requested(shared.mining, started),
                    attempt_count: 2,
                    retry_round: 1,
                    ready_since: started,
                    local_cache_miss: true,
                    body_in_ingress: true,
                    expected_placement: None,
                    fetch_api: Some(shared.api_a),
                    attempt_id: Some(replacement),
                    attempt_retired: false,
                },
            );
        }
        shared
            .inner
            .handle_message(super::DataSyncServiceMessage::ChunkIngressed {
                storage_module_id: shared.sm_id,
                chunk_offset: waiting,
                peer_address: shared.mining,
                attempt: replacement.wrapping_sub(1),
                requested_at: started,
                direct: false,
                result: Err(super::DeliveryError::InvalidBody("other attempt".into())),
            })
            .await
            .expect("rejection for the other attempt");

        let request = &shared.inner.chunk_orchestrators[&shared.sm_id].chunk_requests[&waiting];
        assert!(
            matches!(request.request_state, ChunkRequestState::Requested(..)),
            "the other attempt must not requeue the waiting body: {:?}",
            request.request_state
        );
        assert_eq!(request.attempt_id, Some(replacement));
        assert!(request.body_in_ingress);

        let retired = PartitionChunkOffset::from(1_u32);
        let retired_id = 7_u64;
        {
            let orchestrator = shared
                .inner
                .chunk_orchestrators
                .get_mut(&shared.sm_id)
                .expect("orchestrator");
            orchestrator.chunk_requests.insert(
                retired,
                ChunkRequest {
                    excluded: Default::default(),
                    request_state: ChunkRequestState::Requested(shared.mining, started),
                    attempt_count: 1,
                    retry_round: 1,
                    ready_since: started,
                    local_cache_miss: true,
                    body_in_ingress: true,
                    expected_placement: None,
                    fetch_api: Some(shared.api_a),
                    attempt_id: Some(retired_id),
                    attempt_retired: false,
                },
            );
            orchestrator.retire_outstanding_attempts(shared.mining, None);
        }
        let request = &shared.inner.chunk_orchestrators[&shared.sm_id].chunk_requests[&retired];
        assert_eq!(
            request.attempt_id,
            Some(retired_id),
            "retirement keeps the id of a body that is still in ingress"
        );
        assert!(matches!(
            request.request_state,
            ChunkRequestState::Requested(..)
        ));

        // Apply the result directly. The service loop refills a freed slot,
        // which would hide the Pending row this rejection just wrote.
        shared
            .inner
            .on_chunk_ingressed(
                shared.sm_id,
                retired,
                shared.mining,
                retired_id,
                started,
                false,
                Err(super::DeliveryError::InvalidBody("retired attempt".into())),
            )
            .expect("rejection for the retired attempt");
        let request = &shared.inner.chunk_orchestrators[&shared.sm_id].chunk_requests[&retired];
        assert!(
            matches!(request.request_state, ChunkRequestState::Pending),
            "the matching retired attempt still settles its own row: {:?}",
            request.request_state
        );
        assert!(
            !request.excluded.contains(&shared.mining),
            "a retired rejection does not exclude the miner"
        );
    }

    /// C already missed this offset. B's body is in ingress when B is replaced.
    /// B's rejection must leave C excluded and the retry round alone, so the
    /// replacement is the peer that gets the next fetch.
    #[tokio::test]
    async fn a_retired_rejection_keeps_the_other_miners_excluded() {
        let mut shared = SharedMining::open();
        let miner_c = IrysAddress::from([0xC1; 20]);
        let replacement = IrysAddress::from([0xB2; 20]);
        let api_c = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 1, 0, 1)), 19101);
        let api_r = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 2, 0, 2)), 19102);
        let peer_c = peer_item(IrysPeerId::from([0xC2; 20]), miner_c, api_c, 1);
        let peer_r = peer_item(IrysPeerId::from([0xB3; 20]), replacement, api_r, 1);
        {
            let mut managers = shared.inner.active_peer_bandwidth_managers.write().unwrap();
            managers.insert(
                miner_c,
                PeerBandwidthManager::new(&miner_c, &peer_c, &shared.inner.config),
            );
            let mut created =
                PeerBandwidthManager::new(&replacement, &peer_r, &shared.inner.config);
            created.on_chunk_request_failure();
            managers.insert(replacement, created);
            // Both miners serve this slot. A cleared exclusion set then prefers
            // C: the replacement already has a failure, so it ranks lower.
            let packing = irys_types::partition_packing::PartitionPacking::legacy(
                &shared.inner.config.consensus,
            );
            for miner in [miner_c, replacement] {
                managers
                    .get_mut(&miner)
                    .expect("manager")
                    .partition_assignments = vec![PartitionAssignment {
                    ledger_id: Some(DataLedger::Submit.into()),
                    slot_index: Some(0),
                    miner_address: miner,
                    partition_hash: H256::from([0x55; 32]),
                    packing,
                }];
            }
        }

        let started = Instant::now();
        let offset = PartitionChunkOffset::from(0_u32);
        let attempt = 4_u64;
        let retry_round = 2_u32;
        {
            let orchestrator = shared
                .inner
                .chunk_orchestrators
                .get_mut(&shared.sm_id)
                .expect("orchestrator");
            let mut excluded = std::collections::HashSet::new();
            excluded.insert(miner_c);
            orchestrator.chunk_requests.insert(
                offset,
                ChunkRequest {
                    excluded,
                    request_state: ChunkRequestState::Requested(shared.mining, started),
                    attempt_count: 3,
                    retry_round,
                    ready_since: started,
                    local_cache_miss: true,
                    body_in_ingress: true,
                    expected_placement: None,
                    fetch_api: Some(shared.api_a),
                    attempt_id: Some(attempt),
                    attempt_retired: false,
                },
            );
            orchestrator.current_peers = vec![miner_c, replacement];
            orchestrator.retire_outstanding_attempts(shared.mining, None);
        }

        shared
            .inner
            .on_chunk_ingressed(
                shared.sm_id,
                offset,
                shared.mining,
                attempt,
                started,
                false,
                Err(super::DeliveryError::InvalidBody(
                    "retired rejection".into(),
                )),
            )
            .expect("retired rejection");

        let request = &shared.inner.chunk_orchestrators[&shared.sm_id].chunk_requests[&offset];
        assert!(
            request.excluded.contains(&miner_c),
            "C stays excluded: {:?}",
            request.excluded
        );
        assert_eq!(request.retry_round, retry_round);
        assert!(
            !request.excluded.contains(&replacement),
            "the replacement stays eligible"
        );

        let (fetched, api) = shared
            .dispatch_logged()
            .await
            .expect("the offset is fetched again");
        assert_eq!(fetched, 0);
        assert_eq!(api, api_r, "the replacement is asked, not C");
    }

    /// B's body is in ingress when B is replaced. The indexed offset then has
    /// no entropy target. That local miss must not clear C or restart the
    /// retry round. The replacement is still the next fetch.
    #[tokio::test]
    async fn a_retired_success_with_no_writeable_offset_keeps_the_other_miners_excluded() {
        let mut shared = SharedMining::open();
        let miner_c = IrysAddress::from([0xC1; 20]);
        let replacement = IrysAddress::from([0xB2; 20]);
        let api_c = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 1, 0, 1)), 19101);
        let api_r = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 2, 0, 2)), 19102);
        let peer_c = peer_item(IrysPeerId::from([0xC2; 20]), miner_c, api_c, 1);
        let peer_r = peer_item(IrysPeerId::from([0xB3; 20]), replacement, api_r, 1);
        {
            let mut managers = shared.inner.active_peer_bandwidth_managers.write().unwrap();
            managers.insert(
                miner_c,
                PeerBandwidthManager::new(&miner_c, &peer_c, &shared.inner.config),
            );
            let mut created =
                PeerBandwidthManager::new(&replacement, &peer_r, &shared.inner.config);
            created.on_chunk_request_failure();
            managers.insert(replacement, created);
            let packing = irys_types::partition_packing::PartitionPacking::legacy(
                &shared.inner.config.consensus,
            );
            for miner in [miner_c, replacement] {
                managers
                    .get_mut(&miner)
                    .expect("manager")
                    .partition_assignments = vec![PartitionAssignment {
                    ledger_id: Some(DataLedger::Submit.into()),
                    slot_index: Some(0),
                    miner_address: miner,
                    partition_hash: H256::from([0x55; 32]),
                    packing,
                }];
            }
        }

        let chunk = {
            use nodit::interval::ii;
            let modules = shared.inner.storage_modules.read().unwrap();
            let sm = modules
                .iter()
                .find(|module| module.id == shared.sm_id)
                .expect("module");
            let signer =
                irys_types::irys::IrysSigner::random_signer(&shared.inner.config.consensus);
            let bytes =
                vec![7_u8; usize::try_from(shared.inner.config.consensus.chunk_size).unwrap()];
            let tx = signer
                .create_transaction(bytes, H256::zero())
                .expect("transaction");
            let tx = signer.sign_transaction(tx).expect("signed transaction");
            let chunk = tx.data_chunks().expect("chunks").remove(0);
            let (_root, proofs) = irys_types::DataTransactionLedger::merklize_tx_root(
                std::slice::from_ref(&tx.header),
            );
            sm.index_transaction_data(
                &tx.header,
                &proofs[0].proof,
                irys_types::LedgerChunkRange(irys_types::ledger_chunk_offset_ii!(0, 0)),
                0,
            )
            .expect("index");
            {
                let mut intervals = sm.intervals().write().unwrap();
                let point = ii(
                    PartitionChunkOffset::from(0_u32),
                    PartitionChunkOffset::from(0_u32),
                );
                let _ = intervals.cut(point);
            }
            let offset = PartitionChunkOffset::from(0_u32);
            assert_eq!(
                sm.get_chunk_type(&offset),
                None,
                "the indexed offset has no entropy target"
            );
            let (placed_commitment, _, placed_tx_offset) = sm
                .data_root_and_tx_offset_at(offset)
                .expect("placement read")
                .expect("the commitment stays indexed");
            assert_eq!(
                placed_commitment,
                chunk.data_commitment(&sm.config.data_tree_geometry())
            );
            assert_eq!(placed_tx_offset, chunk.tx_offset);
            chunk
        };

        let started = Instant::now();
        let offset = PartitionChunkOffset::from(0_u32);
        let attempt = 4_u64;
        let retry_round = 2_u32;
        {
            let orchestrator = shared
                .inner
                .chunk_orchestrators
                .get_mut(&shared.sm_id)
                .expect("orchestrator");
            let mut excluded = std::collections::HashSet::new();
            excluded.insert(miner_c);
            orchestrator.chunk_requests.insert(
                offset,
                ChunkRequest {
                    excluded,
                    request_state: ChunkRequestState::Requested(shared.mining, started),
                    attempt_count: 3,
                    retry_round,
                    ready_since: started,
                    local_cache_miss: true,
                    body_in_ingress: true,
                    expected_placement: None,
                    fetch_api: Some(shared.api_a),
                    attempt_id: Some(attempt),
                    attempt_retired: false,
                },
            );
            orchestrator.current_peers = vec![miner_c, replacement];
            orchestrator.retire_outstanding_attempts(shared.mining, None);
        }

        shared
            .inner
            .on_chunk_ingressed(
                shared.sm_id,
                offset,
                shared.mining,
                attempt,
                started,
                false,
                Ok(chunk),
            )
            .expect("retired success");

        let request = &shared.inner.chunk_orchestrators[&shared.sm_id].chunk_requests[&offset];
        assert!(
            matches!(request.request_state, ChunkRequestState::Pending),
            "a missing entropy target requeues the offset: {:?}",
            request.request_state
        );
        assert!(
            request.excluded.contains(&miner_c),
            "C stays excluded: {:?}",
            request.excluded
        );
        assert_eq!(request.retry_round, retry_round);
        assert!(
            !request.excluded.contains(&replacement),
            "the replacement stays eligible"
        );
        assert_eq!(
            shared.queued_partition_offsets(),
            [0],
            "the offset stays on the ready queue"
        );
    }
}

#[cfg(test)]
mod residual_scan_tests {
    use super::DataSyncServiceInner;
    use super::chunk_orchestrator::LOW_OFFSET_PROBE_THRESHOLD;
    use irys_domain::{ChunkType, StorageModule, StorageModuleInfo};
    use irys_testing_utils::TempDirBuilder;
    use irys_types::irys::IrysSigner;
    use irys_types::{
        Config, ConsensusConfig, DataTransactionLedger, H256, LedgerChunkOffset, LedgerChunkRange,
        NodeConfig, PartitionChunkOffset, ledger_chunk_offset_ii, partition::PartitionAssignment,
        partition_chunk_offset_ie,
    };
    use nodit::interval::ii;
    use std::time::Instant;

    /// A few indexed low holes plus one packing-tail interval must not walk
    /// the tail offset by offset. The tail is what a full partition looks like.
    #[test]
    fn residual_root_scan_skips_a_high_entropy_span() {
        let tmp = TempDirBuilder::new().with_tracing().build();
        let mut node_config = NodeConfig::testing();
        node_config.base_directory = tmp.path().to_path_buf();
        node_config.consensus = irys_types::ConsensusOptions::Custom(ConsensusConfig {
            chunk_size: 32,
            num_chunks_in_partition: 4,
            num_chunks_in_recall_range: 2,
            entropy_packing_iterations: 1,
            ..ConsensusConfig::testing()
        });
        let config = Config::new_with_random_peer_id(node_config);
        let sm = StorageModule::new(
            &StorageModuleInfo {
                id: 0,
                partition_assignment: Some(PartitionAssignment::default()),
                submodules: vec![(partition_chunk_offset_ie!(0, 4), "chunks".into())],
            },
            &config,
        )
        .expect("storage module");
        sm.pack_with_zeros();

        let data = vec![7_u8; 32];
        let signer = IrysSigner::random_signer(&config.consensus);
        let tx = signer
            .create_transaction(data, H256::zero())
            .expect("transaction");
        let tx = signer.sign_transaction(tx).expect("signed transaction");
        let (_tx_root, proofs) =
            DataTransactionLedger::merklize_tx_root(std::slice::from_ref(&tx.header));
        sm.index_transaction_data(
            &tx.header,
            &proofs[0].proof,
            LedgerChunkRange(ledger_chunk_offset_ii!(0, 0)),
            0,
        )
        .expect("index");

        let tail_end = LOW_OFFSET_PROBE_THRESHOLD.saturating_add(100_000_000);
        {
            let mut intervals = sm.intervals().write().unwrap();
            intervals
                .insert_strict(
                    ii(
                        PartitionChunkOffset::from(LOW_OFFSET_PROBE_THRESHOLD),
                        PartitionChunkOffset::from(tail_end),
                    ),
                    ChunkType::Entropy,
                )
                .expect("high entropy span");
        }

        let started = Instant::now();
        let roots = DataSyncServiceInner::residual_data_commitments_in_caller(&sm);
        let elapsed = started.elapsed();
        eprintln!("scale_residual roots={} elapsed={elapsed:?}", roots.len());
        assert!(
            roots.iter().any(|(data_commitment, _)| {
                *data_commitment == tx.header.data_commitment(&config.data_tree_geometry())
            }),
            "the low indexed hole must still be reported"
        );
        assert!(
            elapsed < std::time::Duration::from_millis(200),
            "high entropy span of 100_000_000 offsets took {elapsed:?}"
        );
    }
}

#[cfg(test)]
mod assignment_follow_tests {
    use super::{DataSyncServiceInner, DataSyncServiceMessage};
    use crate::chunk_fetcher::{ChunkFetcher, ChunkFetcherFactory, MockChunkFetcher};
    use crate::data_sync_service::chunk_orchestrator::{ChunkRequest, ChunkRequestState};
    use crate::services::ServiceSenders;
    use irys_database::DatabaseProvider;
    use irys_database::DatabaseProviderTestExt as _;
    use irys_domain::{BlockTree, PeerList, StorageModule, StorageModuleInfo};
    use irys_testing_utils::TempDirBuilder;
    use irys_types::{
        Config, DataLedger, H256, IrysAddress, IrysBlockHeader, IrysPeerId, PartitionChunkOffset,
        PeerAddress, PeerListItem, PeerScore, ProtocolVersion, UnpackedChunk,
        partition::PartitionAssignment, partition_chunk_offset_ie,
    };
    use std::sync::{Arc, Mutex, RwLock};
    use std::time::Instant;

    fn test_config(base: &std::path::Path) -> Config {
        Config::new_with_random_peer_id(super::sync_test_node_config(base, 4))
    }

    fn signed_genesis() -> IrysBlockHeader {
        use irys_testing_utils::IrysBlockHeaderTestExt as _;
        let mut genesis = IrysBlockHeader::new_mock_header();
        genesis.test_sign();
        genesis
    }

    fn open_db(base: &std::path::Path) -> DatabaseProvider {
        DatabaseProvider::for_testing(&base.join("db"), &base.join("db").join("cache")).expect("db")
    }

    fn module(
        config: &Config,
        path: std::path::PathBuf,
        ledger_id: u32,
        slot_index: usize,
    ) -> Arc<StorageModule> {
        let pa = PartitionAssignment {
            ledger_id: Some(ledger_id),
            slot_index: Some(slot_index),
            miner_address: IrysAddress::from([0x11; 20]),
            partition_hash: H256::repeat_byte(0x44),
            packing: irys_types::partition_packing::PartitionPacking::legacy(&config.consensus),
        };
        Arc::new(
            StorageModule::new(
                &StorageModuleInfo {
                    id: 3,
                    partition_assignment: Some(pa),
                    submodules: vec![(partition_chunk_offset_ie!(0, 4), path)],
                },
                config,
            )
            .expect("storage module"),
        )
    }

    fn set_live_assignment(sm: &StorageModule, ledger_id: Option<u32>, slot_index: Option<usize>) {
        let mut assignment = sm.partition_assignment().expect("assignment");
        assignment.ledger_id = ledger_id;
        assignment.slot_index = slot_index;
        sm.assign_partition(assignment, 0).expect("assign");
    }

    struct Built {
        inner: DataSyncServiceInner,
        sm: Arc<StorageModule>,
        /// `(ledger, fetcher allocation)` in factory-call order.
        built: Arc<Mutex<Vec<(u32, usize)>>>,
    }

    fn build(base: &std::path::Path, ledger_id: u32, slot_index: usize) -> Built {
        let config = test_config(base);
        let sm = module(&config, base.join("chunks"), ledger_id, slot_index);
        let built = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&built);
        let factory: ChunkFetcherFactory = Box::new(move |ledger| {
            let fetcher: Arc<dyn ChunkFetcher> = Arc::new(MockChunkFetcher::new(ledger as usize));
            let addr = Arc::as_ptr(&fetcher) as *const () as usize;
            seen.lock().unwrap().push((ledger, addr));
            fetcher
        });
        let (service_senders, _receivers) = ServiceSenders::new();
        let genesis = signed_genesis();
        let block_tree = BlockTree::new(&genesis, config.consensus.clone());
        let block_tree_guard =
            irys_domain::BlockTreeReadGuard::new(Arc::new(RwLock::new(block_tree)));
        let peer_list = PeerList::test_mock().expect("peer list");
        let inner = DataSyncServiceInner::new(
            block_tree_guard,
            Arc::new(RwLock::new(vec![Arc::clone(&sm)])),
            peer_list,
            open_db(base),
            factory,
            service_senders,
            config,
            tokio::runtime::Handle::current(),
            irys_domain::ChainSyncState::new(false, false),
        );
        Built { inner, sm, built }
    }

    fn fetcher_addr(inner: &DataSyncServiceInner, sm_id: usize) -> usize {
        inner.chunk_orchestrators[&sm_id].test_fetcher_addr()
    }

    /// Same-ledger slot moves keep the orchestrator. A ledger change drops it
    /// and builds one whose fetcher uses the new ledger. Capacity drops it.
    #[tokio::test]
    async fn ledger_change_rebuilds_the_orchestrator_and_same_ledger_keeps_it() {
        let tmp = TempDirBuilder::new().with_tracing().build();
        let submit = u32::from(DataLedger::Submit);
        let publish = u32::from(DataLedger::Publish);
        let mut built = build(tmp.path(), submit, 0);
        let sm_id = built.sm.id;
        assert_eq!(built.inner.chunk_orchestrators[&sm_id].ledger_id(), submit);
        let original = fetcher_addr(&built.inner, sm_id);
        assert_eq!(
            built.built.lock().unwrap().as_slice(),
            &[(submit, original)]
        );

        let offset = PartitionChunkOffset::from(2);
        built
            .inner
            .chunk_orchestrators
            .get_mut(&sm_id)
            .unwrap()
            .chunk_requests
            .insert(
                offset,
                ChunkRequest {
                    excluded: Default::default(),
                    request_state: ChunkRequestState::Pending,
                    attempt_count: 4,
                    retry_round: 1,
                    ready_since: Instant::now(),
                    local_cache_miss: false,
                    body_in_ingress: false,
                    expected_placement: None,
                    fetch_api: None,
                    attempt_id: None,
                    attempt_retired: false,
                },
            );

        set_live_assignment(&built.sm, Some(submit), Some(1));
        built
            .inner
            .handle_message(DataSyncServiceMessage::SyncPartitions)
            .await
            .expect("same-ledger sync");
        assert_eq!(
            built.inner.chunk_orchestrators[&sm_id].ledger_id(),
            submit,
            "a same-ledger slot change keeps the orchestrator"
        );
        assert!(
            built.inner.chunk_orchestrators[&sm_id]
                .chunk_requests
                .contains_key(&offset),
            "in-flight requests survive a same-ledger slot change"
        );
        assert_eq!(
            fetcher_addr(&built.inner, sm_id),
            original,
            "a same-ledger slot change does not build a new fetcher"
        );

        set_live_assignment(&built.sm, Some(publish), Some(1));
        built
            .inner
            .handle_message(DataSyncServiceMessage::SyncPartitions)
            .await
            .expect("ledger change sync");
        assert_eq!(
            built.inner.chunk_orchestrators[&sm_id].ledger_id(),
            publish,
            "a ledger change rebuilds the orchestrator"
        );
        assert!(
            !built.inner.chunk_orchestrators[&sm_id]
                .chunk_requests
                .contains_key(&offset),
            "the previous ledger's requests are not reused"
        );
        let made = built.built.lock().unwrap().clone();
        assert_eq!(made.len(), 2, "the new ledger builds one fetcher: {made:?}");
        assert_eq!(made[1].0, publish);
        assert_eq!(fetcher_addr(&built.inner, sm_id), made[1].1);

        set_live_assignment(&built.sm, None, None);
        built
            .inner
            .handle_message(DataSyncServiceMessage::SyncPartitions)
            .await
            .expect("capacity sync");
        assert!(
            !built.inner.chunk_orchestrators.contains_key(&sm_id),
            "a ledger-to-capacity assignment drops the orchestrator"
        );
    }

    fn peer_item(address: IrysAddress, port: u16) -> PeerListItem {
        let api =
            std::net::SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), port);
        PeerListItem {
            peer_id: IrysPeerId::from(address),
            mining_address: address,
            address: PeerAddress {
                gossip: api,
                api,
                ..Default::default()
            },
            reputation_score: PeerScore::new(PeerScore::INITIAL),
            is_online: true,
            protocol_version: ProtocolVersion::default(),
            ..Default::default()
        }
    }

    fn install_epoch(guard: &irys_domain::BlockTreeReadGuard, assignments: &[PartitionAssignment]) {
        let tip = guard.read().tip;
        let mut tree = guard.write();
        let entry = tree.blocks.get_mut(&tip).expect("genesis entry");
        let mut snapshot = irys_domain::EpochSnapshot::default();
        for assignment in assignments {
            snapshot
                .partition_assignments
                .data_partitions
                .insert(assignment.partition_hash, *assignment);
        }
        entry.epoch_snapshot = Arc::new(snapshot);
    }

    /// A peer that stays connected across epochs keeps only the slots the
    /// current epoch snapshot still has for that miner.
    #[tokio::test]
    async fn peer_assignments_follow_the_current_epoch() {
        let tmp = TempDirBuilder::new().with_tracing().build();
        let config = test_config(tmp.path());
        let packing = irys_types::partition_packing::PartitionPacking::legacy(&config.consensus);
        let assignee = IrysAddress::from([0xA5; 20]);
        let ledger = u32::from(DataLedger::Submit);
        let slot0 = PartitionAssignment {
            ledger_id: Some(ledger),
            slot_index: Some(0),
            miner_address: assignee,
            partition_hash: H256::repeat_byte(0x21),
            packing: irys_types::partition_packing::PartitionPacking::legacy(&config.consensus),
        };
        let sm = Arc::new(
            StorageModule::new(
                &StorageModuleInfo {
                    id: 4,
                    partition_assignment: Some(slot0),
                    submodules: vec![(partition_chunk_offset_ie!(0, 4), tmp.path().join("chunks"))],
                },
                &config,
            )
            .expect("storage module"),
        );
        sm.pack_with_zeros();

        let (service_senders, _receivers) = ServiceSenders::new();
        let peer_list = PeerList::from_peers(
            vec![peer_item(assignee, 19191)],
            service_senders.peer_network.clone(),
            &config,
            tokio::sync::broadcast::channel(8).0,
        )
        .expect("peer list");
        let genesis = signed_genesis();
        let block_tree = BlockTree::new(&genesis, config.consensus.clone());
        let block_tree_guard =
            irys_domain::BlockTreeReadGuard::new(Arc::new(RwLock::new(block_tree)));
        install_epoch(&block_tree_guard, &[slot0]);

        let mut inner = DataSyncServiceInner::new(
            block_tree_guard.clone(),
            Arc::new(RwLock::new(vec![sm])),
            peer_list,
            open_db(tmp.path()),
            Box::new(|ledger_id| Arc::new(MockChunkFetcher::new(ledger_id as usize))),
            service_senders,
            config,
            tokio::runtime::Handle::current(),
            irys_domain::ChainSyncState::new(false, false),
        );

        {
            let managers = inner.active_peer_bandwidth_managers.read().unwrap();
            let manager = managers
                .get(&assignee)
                .expect("the current assignee has a bandwidth manager");
            assert!(manager.is_assigned_to(ledger, Some(0)));
            assert!(!manager.is_assigned_to(ledger, Some(1)));
        }

        let slot1 = PartitionAssignment {
            ledger_id: Some(ledger),
            slot_index: Some(1),
            miner_address: assignee,
            partition_hash: H256::repeat_byte(0x22),
            packing,
        };
        install_epoch(&block_tree_guard, &[slot1]);
        inner
            .handle_message(DataSyncServiceMessage::SyncPartitions)
            .await
            .expect("epoch sync");

        let managers = inner.active_peer_bandwidth_managers.read().unwrap();
        let manager = managers
            .get(&assignee)
            .expect("a connected peer keeps its bandwidth manager");
        assert!(
            !manager.is_assigned_to(ledger, Some(0)),
            "the slot the peer left must not stay preferred: {:?}",
            manager.partition_assignments
        );
        assert!(
            manager.is_assigned_to(ledger, Some(1)),
            "the slot the epoch still assigns is recorded: {:?}",
            manager.partition_assignments
        );
        assert_eq!(manager.partition_assignments.len(), 1);
    }

    fn peer_slot_counts(inner: &DataSyncServiceInner, peer: IrysAddress) -> (usize, u32, u32, u64) {
        let managers = inner.active_peer_bandwidth_managers.read().unwrap();
        let manager = managers
            .get(&peer)
            .expect("the connected peer keeps its bandwidth manager");
        (
            manager.active_requests(),
            manager.available_concurrency(),
            manager.consecutive_failures(),
            manager.total_failures(),
        )
    }

    fn insert_request(
        inner: &mut DataSyncServiceInner,
        sm_id: usize,
        offset: u32,
        state: ChunkRequestState,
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
                    body_in_ingress: false,
                    expected_placement: None,
                    fetch_api: None,
                    attempt_id: None,
                    attempt_retired: false,
                },
            );
    }

    /// A ledger change drops the orchestrator. In-flight `Requested` rows still
    /// hold peer slots. Releasing those slots must not penalize the peer, must
    /// leave a slot another module still holds, and must not release a row
    /// whose completion already left `Requested`. A same-ledger slot change
    /// keeps the orchestrator and the slots. A later completion against the
    /// replacement orchestrator must not release the slot again.
    #[tokio::test]
    async fn ledger_change_releases_in_flight_peer_slots() {
        let tmp = TempDirBuilder::new().with_tracing().build();
        let config = test_config(tmp.path());
        let packing = irys_types::partition_packing::PartitionPacking::legacy(&config.consensus);
        let assignee = IrysAddress::from([0xA6; 20]);
        let unknown = IrysAddress::from([0xA7; 20]);
        let submit = u32::from(DataLedger::Submit);
        let publish = u32::from(DataLedger::Publish);
        let slot0 = PartitionAssignment {
            ledger_id: Some(submit),
            slot_index: Some(0),
            miner_address: assignee,
            partition_hash: H256::repeat_byte(0x31),
            packing: irys_types::partition_packing::PartitionPacking::legacy(&config.consensus),
        };
        let sm = Arc::new(
            StorageModule::new(
                &StorageModuleInfo {
                    id: 5,
                    partition_assignment: Some(slot0),
                    submodules: vec![(partition_chunk_offset_ie!(0, 4), tmp.path().join("chunks"))],
                },
                &config,
            )
            .expect("storage module"),
        );
        sm.pack_with_zeros();

        let (service_senders, _receivers) = ServiceSenders::new();
        let peer_list = PeerList::from_peers(
            vec![peer_item(assignee, 19192)],
            service_senders.peer_network.clone(),
            &config,
            tokio::sync::broadcast::channel(8).0,
        )
        .expect("peer list");
        let genesis = signed_genesis();
        let block_tree = BlockTree::new(&genesis, config.consensus.clone());
        let block_tree_guard =
            irys_domain::BlockTreeReadGuard::new(Arc::new(RwLock::new(block_tree)));
        install_epoch(&block_tree_guard, &[slot0]);

        let mut inner = DataSyncServiceInner::new(
            block_tree_guard.clone(),
            Arc::new(RwLock::new(vec![Arc::clone(&sm)])),
            peer_list,
            open_db(tmp.path()),
            Box::new(|ledger_id| Arc::new(MockChunkFetcher::new(ledger_id as usize))),
            service_senders,
            config,
            tokio::runtime::Handle::current(),
            irys_domain::ChainSyncState::new(false, false),
        );
        let sm_id = sm.id;
        assert!(inner.chunk_orchestrators.contains_key(&sm_id));

        // A live failure still releases its own slot and still penalizes the peer.
        insert_request(
            &mut inner,
            sm_id,
            0,
            ChunkRequestState::Requested(assignee, Instant::now()),
        );
        inner
            .active_peer_bandwidth_managers
            .write()
            .unwrap()
            .get_mut(&assignee)
            .unwrap()
            .on_chunk_request_started();
        inner
            .chunk_orchestrators
            .get_mut(&sm_id)
            .unwrap()
            .on_chunk_failed(
                PartitionChunkOffset::from(0),
                assignee,
                super::chunk_fetcher::ChunkFetchFailureKind::Timeout,
            )
            .expect("a live failure still completes");
        assert!(
            matches!(
                inner.chunk_orchestrators[&sm_id].chunk_requests[&PartitionChunkOffset::from(0)]
                    .request_state,
                ChunkRequestState::Delayed { .. }
            ),
            "the only peer failed, so the offset waits instead of staying Requested"
        );
        let (active, allowance, failures, total_failures) = peer_slot_counts(&inner, assignee);
        assert_eq!(active, 0, "a live failure releases its slot");
        assert_eq!(
            failures, 1,
            "a live transport failure still penalizes the peer"
        );
        assert_eq!(total_failures, 1);
        assert!(
            allowance > 1,
            "the penalized allowance must still leave a sibling slot, got {allowance}"
        );

        for offset in 1..=allowance {
            insert_request(
                &mut inner,
                sm_id,
                offset,
                ChunkRequestState::Requested(assignee, Instant::now()),
            );
            inner
                .active_peer_bandwidth_managers
                .write()
                .unwrap()
                .get_mut(&assignee)
                .unwrap()
                .on_chunk_request_started();
        }
        // Another module on this node holds one slot. This orchestrator must
        // not release it.
        inner
            .active_peer_bandwidth_managers
            .write()
            .unwrap()
            .get_mut(&assignee)
            .unwrap()
            .on_chunk_request_started();
        let saturated = usize::try_from(allowance).expect("allowance fits usize") + 1;
        assert_eq!(
            peer_slot_counts(&inner, assignee),
            (saturated, 0, 1, 1),
            "the in-flight set fills the allowance"
        );

        set_live_assignment(&sm, Some(submit), Some(1));
        inner
            .handle_message(DataSyncServiceMessage::SyncPartitions)
            .await
            .expect("same-ledger sync");
        assert!(
            inner.chunk_orchestrators[&sm_id]
                .chunk_requests
                .contains_key(&PartitionChunkOffset::from(1)),
            "a same-ledger slot change keeps the in-flight requests"
        );
        assert_eq!(
            peer_slot_counts(&inner, assignee),
            (saturated, 0, 1, 1),
            "a same-ledger slot change keeps the peer slots"
        );

        // These rows do not hold a slot. A delivery that already ran has left
        // `Requested`. The drop must not release them.
        insert_request(
            &mut inner,
            sm_id,
            1_000,
            ChunkRequestState::AwaitingDurability(Instant::now()),
        );
        insert_request(
            &mut inner,
            sm_id,
            1_005,
            ChunkRequestState::Requested(unknown, Instant::now()),
        );
        insert_request(&mut inner, sm_id, 1_001, ChunkRequestState::Completed);
        insert_request(
            &mut inner,
            sm_id,
            1_002,
            ChunkRequestState::Delayed {
                retry_at: Instant::now(),
            },
        );
        insert_request(
            &mut inner,
            sm_id,
            1_003,
            ChunkRequestState::Blocked(crate::data_sync_service::chunk_orchestrator::ChunkBlockReason::MissingDataRootIndex),
        );
        insert_request(
            &mut inner,
            sm_id,
            1_004,
            ChunkRequestState::HeldByBodyWorker,
        );

        let publish_slot = PartitionAssignment {
            ledger_id: Some(publish),
            slot_index: Some(1),
            miner_address: assignee,
            partition_hash: H256::repeat_byte(0x32),
            packing,
        };
        install_epoch(&block_tree_guard, &[publish_slot]);
        set_live_assignment(&sm, Some(publish), Some(1));
        inner
            .handle_message(DataSyncServiceMessage::SyncPartitions)
            .await
            .expect("ledger change");
        assert!(
            inner.chunk_orchestrators[&sm_id].chunk_requests.is_empty(),
            "the replacement orchestrator does not keep the old requests"
        );
        assert_eq!(
            peer_slot_counts(&inner, assignee),
            (1, allowance - 1, 1, 1),
            "the dropped orchestrator releases only the slots it still held"
        );

        let late = PartitionChunkOffset::from(2);
        let fetched = inner
            .chunk_orchestrators
            .get_mut(&sm_id)
            .unwrap()
            .on_chunk_fetched(late, assignee);
        assert!(
            fetched.is_err(),
            "a late delivery does not find the dropped request"
        );
        let failed = inner
            .chunk_orchestrators
            .get_mut(&sm_id)
            .unwrap()
            .on_chunk_failed(
                late,
                assignee,
                super::chunk_fetcher::ChunkFetchFailureKind::Timeout,
            );
        assert!(
            failed.is_err(),
            "a late failure does not find the dropped request"
        );
        assert_eq!(
            peer_slot_counts(&inner, assignee),
            (1, allowance - 1, 1, 1),
            "a late completion must not release the sibling slot or add a failure"
        );

        // Capacity removes the orchestrator. The slot this replacement still
        // holds is released. A completion with no orchestrator does not
        // release anything else.
        insert_request(
            &mut inner,
            sm_id,
            7,
            ChunkRequestState::Requested(assignee, Instant::now()),
        );
        inner
            .active_peer_bandwidth_managers
            .write()
            .unwrap()
            .get_mut(&assignee)
            .unwrap()
            .on_chunk_request_started();
        assert_eq!(peer_slot_counts(&inner, assignee).0, 2);
        set_live_assignment(&sm, None, None);
        inner
            .handle_message(DataSyncServiceMessage::SyncPartitions)
            .await
            .expect("capacity sync");
        assert!(
            !inner.chunk_orchestrators.contains_key(&sm_id),
            "capacity drops the orchestrator"
        );
        assert_eq!(
            peer_slot_counts(&inner, assignee),
            (1, allowance - 1, 1, 1),
            "capacity releases the in-flight slot and leaves the sibling slot"
        );
        inner
            .handle_message(DataSyncServiceMessage::ChunkFailed {
                storage_module_id: sm_id,
                chunk_offset: PartitionChunkOffset::from(7),
                peer_addr: assignee,
                api: std::net::SocketAddr::new(
                    std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED),
                    0,
                ),
                attempt: 0,
                failure_kind: super::chunk_fetcher::ChunkFetchFailureKind::Timeout,
            })
            .await
            .expect("a completion with no orchestrator is ignored");
        assert_eq!(
            peer_slot_counts(&inner, assignee),
            (1, allowance - 1, 1, 1),
            "a late failure with no orchestrator must not change the peer"
        );
    }

    fn request_state(
        inner: &DataSyncServiceInner,
        sm_id: usize,
        offset: PartitionChunkOffset,
    ) -> (&ChunkRequestState, bool) {
        let request = &inner.chunk_orchestrators[&sm_id].chunk_requests[&offset];
        (&request.request_state, request.body_in_ingress)
    }

    type IngressReply =
        tokio::sync::oneshot::Sender<Result<(), crate::chunk_ingress_service::ChunkIngressError>>;

    /// One Submit module of 64 Entropy chunks, one assignee peer, and an
    /// ingress service that holds every reply until the test answers it.
    struct Pipelined {
        _tmp: irys_testing_utils::tempfile::TempDir,
        inner: DataSyncServiceInner,
        sm_id: usize,
        assignee: IrysAddress,
        /// API the assignee peer advertises. A dispatched fetch records it.
        api: std::net::SocketAddr,
        held_rx: tokio::sync::mpsc::UnboundedReceiver<(UnpackedChunk, IngressReply)>,
        data_sync_rx:
            tokio::sync::mpsc::UnboundedReceiver<irys_types::Traced<DataSyncServiceMessage>>,
        /// Valid chunks of one transaction, indexed by tx offset.
        chunks: Vec<UnpackedChunk>,
        tx_header: irys_types::DataTransactionHeader,
        tx_path: irys_types::TxPath,
    }

    const WAIT: std::time::Duration = std::time::Duration::from_secs(5);

    fn pipelined() -> Pipelined {
        pipelined_with_fetcher(|_| {
            Box::new(|ledger_id| {
                Arc::new(MockChunkFetcher::new(
                    usize::try_from(ledger_id).expect("ledger ID fits usize"),
                ))
            })
        })
    }

    fn pipelined_with_fetcher(
        factory: impl FnOnce(&[UnpackedChunk]) -> ChunkFetcherFactory,
    ) -> Pipelined {
        use crate::chunk_ingress_service::ChunkIngressMessage;

        let tmp = TempDirBuilder::new().with_tracing().build();
        let num_chunks = 64;
        let config =
            Config::new_with_random_peer_id(super::sync_test_node_config(tmp.path(), num_chunks));
        let assignee = IrysAddress::from([0xB1; 20]);
        let slot0 = PartitionAssignment {
            ledger_id: Some(u32::from(DataLedger::Submit)),
            slot_index: Some(0),
            miner_address: assignee,
            partition_hash: H256::repeat_byte(0x51),
            packing: irys_types::partition_packing::PartitionPacking::legacy(&config.consensus),
        };
        let sm = Arc::new(
            StorageModule::new(
                &StorageModuleInfo {
                    id: 6,
                    partition_assignment: Some(slot0),
                    submodules: vec![(
                        partition_chunk_offset_ie!(0, 64),
                        tmp.path().join("chunks"),
                    )],
                },
                &config,
            )
            .expect("storage module"),
        );
        sm.pack_with_zeros();

        let signer = irys_types::irys::IrysSigner::random_signer(&config.consensus);
        let data: Vec<u8> = (0..8 * config.consensus.chunk_size)
            .map(|i| u8::try_from(i % 251).expect("byte"))
            .collect();
        let tx = signer.create_transaction(data, H256::zero()).expect("tx");
        let (_root, proofs) =
            irys_types::DataTransactionLedger::merklize_tx_root(std::slice::from_ref(&tx.header));
        let tx_path = proofs.into_iter().next().expect("tx path").proof;
        let chunks = tx.data_chunks().expect("chunks");
        let tx_header = tx.header;

        let (service_senders, receivers) = ServiceSenders::new();
        let data_sync_rx = receivers.data_sync;
        let mut ingress_rx = receivers.chunk_ingress;
        let (held_tx, held_rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Some(traced) = ingress_rx.recv().await {
                let (msg, _span) = traced.into_parts();
                if let ChunkIngressMessage::IngestChunk(chunk, Some(reply), ..) = msg {
                    let _ = held_tx.send((chunk, reply));
                }
            }
        });
        let peer = peer_item(assignee, 19193);
        let api = peer.address.api;
        let peer_list = PeerList::from_peers(
            vec![peer],
            service_senders.peer_network.clone(),
            &config,
            tokio::sync::broadcast::channel(8).0,
        )
        .expect("peer list");
        let block_tree = BlockTree::new(&signed_genesis(), config.consensus.clone());
        let block_tree_guard =
            irys_domain::BlockTreeReadGuard::new(Arc::new(RwLock::new(block_tree)));
        install_epoch(&block_tree_guard, &[slot0]);
        let chunk_fetcher_factory = factory(&chunks);
        let mut inner = DataSyncServiceInner::new(
            block_tree_guard,
            Arc::new(RwLock::new(vec![Arc::clone(&sm)])),
            peer_list,
            open_db(tmp.path()),
            chunk_fetcher_factory,
            service_senders,
            config,
            tokio::runtime::Handle::current(),
            irys_domain::ChainSyncState::new(false, false),
        );
        let sm_id = sm.id;
        let orchestrator = inner
            .chunk_orchestrators
            .get_mut(&sm_id)
            .expect("orchestrator");
        for offset in 0..u32::try_from(num_chunks).expect("chunks") {
            orchestrator.queue_pending_for_test(PartitionChunkOffset::from(offset));
        }
        Pipelined {
            _tmp: tmp,
            inner,
            sm_id,
            assignee,
            api,
            held_rx,
            data_sync_rx,
            chunks,
            tx_header,
            tx_path,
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
                .filter(|(_, request)| {
                    matches!(request.request_state, ChunkRequestState::Requested(..))
                })
                .map(|(offset, _)| *offset)
                .collect();
            offsets.sort();
            offsets
        }

        fn state(&self, offset: PartitionChunkOffset) -> (&ChunkRequestState, bool) {
            request_state(&self.inner, self.sm_id, offset)
        }

        /// `ChunkCompleted` must return without waiting for ingress.
        async fn complete(&mut self, offset: PartitionChunkOffset, body: UnpackedChunk) {
            let attempt = self.inner.chunk_orchestrators[&self.sm_id]
                .chunk_requests
                .get(&offset)
                .and_then(|request| request.attempt_id)
                .unwrap_or(0);
            tokio::time::timeout(
                WAIT,
                self.inner
                    .handle_message(DataSyncServiceMessage::ChunkCompleted {
                        storage_module_id: self.sm_id,
                        chunk_offset: offset,
                        peer_address: self.assignee,
                        api: self.api,
                        attempt,
                        chunk: irys_types::ChunkFormat::Unpacked(body),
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
                tokio::time::timeout(std::time::Duration::from_millis(150), self.held_rx.recv())
                    .await
                    .is_err(),
                "no further body may reach ingress"
            );
        }

        /// Apply `n` `ChunkIngressed` results. A rejected body returns an
        /// error, which the service loop only logs.
        async fn apply_results(&mut self, n: usize) {
            let mut applied = 0;
            while applied < n {
                let (msg, _span) = tokio::time::timeout(WAIT, self.data_sync_rx.recv())
                    .await
                    .expect("result message")
                    .expect("data sync channel")
                    .into_parts();
                if matches!(msg, DataSyncServiceMessage::ChunkIngressed { .. }) {
                    let _ = self.inner.handle_message(msg).await;
                    applied += 1;
                }
            }
        }

        /// Place this fixture's transaction at ledger offsets 0 through 7,
        /// which are partition offsets 0 through 7 on slot 0.
        fn index_its_transaction(&self) {
            use irys_types::{LedgerChunkOffset, LedgerChunkRange, ledger_chunk_offset_ii};
            use nodit::interval::ii;
            let modules = self.inner.storage_modules.read().unwrap();
            let sm = modules
                .iter()
                .find(|module| module.id == self.sm_id)
                .expect("module");
            sm.index_transaction_data(
                &self.tx_header,
                &self.tx_path,
                LedgerChunkRange(ledger_chunk_offset_ii!(0, 7)),
                0,
            )
            .expect("index the transaction");
        }

        async fn wait_held_below(&self, limit: usize) {
            let held = &self.inner.delivery.held_bodies;
            tokio::time::timeout(WAIT, async {
                while held.load(std::sync::atomic::Ordering::SeqCst) >= limit {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("held bodies drain");
        }
    }

    /// `ChunkCompleted` returns while ingress still holds the body. The peer
    /// slot is free at once and the next tick refills it, while the delivered
    /// offsets stay `Requested` and are not fetched again. A body that fails
    /// its data path never reaches ingress. The results that come back later
    /// requeue, fail, or store the offsets without releasing a slot again.
    #[tokio::test]
    async fn chunk_completed_does_not_wait_for_ingress() {
        use crate::chunk_ingress_service::{ChunkIngressError, CriticalChunkIngressError};

        let mut t = pipelined();
        // This test counts the slots each body releases.
        t.inner.refill_on_release = false;
        assert_eq!(t.slots(), (0, 20, 0, 0), "a fresh peer may fill 20 slots");
        t.inner.tick().expect("first tick");
        assert_eq!(t.slots().0, 20);
        let requested = t.requested();
        assert_eq!(requested.len(), 20, "dispatch stops at the allowance");
        let [local, refused, invalid, stored] =
            [requested[0], requested[1], requested[2], requested[3]];

        let bad = UnpackedChunk {
            bytes: irys_types::Base64(vec![0_u8; t.chunks[3].bytes.0.len()]),
            ..t.chunks[3].clone()
        };
        let bodies = [
            (local, t.chunks[0].clone()),
            (refused, t.chunks[1].clone()),
            (invalid, bad),
            (stored, t.chunks[2].clone()),
        ];
        for (offset, body) in bodies {
            t.complete(offset, body).await;
            let (state, in_ingress) = t.state(offset);
            assert!(
                matches!(state, ChunkRequestState::Requested(peer, _) if *peer == t.assignee),
                "{state:?}"
            );
            assert!(in_ingress);
        }
        assert_eq!(t.slots().0, 16, "each delivered body released its slot");

        let mut held = Vec::new();
        for _ in 0..3 {
            held.push(t.next_ingress().await);
        }
        t.no_more_ingress().await;

        t.inner.tick().expect("tick while ingress is busy");
        assert_eq!(t.slots().0, 20, "the next tick refills the released slots");
        for offset in [local, refused, invalid, stored] {
            let (state, in_ingress) = t.state(offset);
            assert!(
                matches!(state, ChunkRequestState::Requested(..)) && in_ingress,
                "offset {offset} was dispatched again: {state:?}"
            );
        }
        assert_eq!(t.requested().len(), 24);

        for (chunk, reply) in held {
            let result = match u32::from(chunk.tx_offset) {
                0 => Err(ChunkIngressError::Critical(
                    CriticalChunkIngressError::DatabaseError,
                )),
                1 => Err(ChunkIngressError::Critical(
                    CriticalChunkIngressError::InvalidProof,
                )),
                _ => Ok(()),
            };
            reply.send(result).expect("ingress reply");
        }
        t.apply_results(4).await;

        let request = &t.inner.chunk_orchestrators[&t.sm_id].chunk_requests[&local];
        assert!(matches!(request.request_state, ChunkRequestState::Pending));
        assert!(
            !request.excluded.contains(&t.assignee),
            "a local ingress failure does not blame the peer"
        );
        for offset in [refused, invalid] {
            let request = &t.inner.chunk_orchestrators[&t.sm_id].chunk_requests[&offset];
            assert!(
                matches!(request.request_state, ChunkRequestState::Delayed { .. }),
                "the only peer failed {offset}: {:?}",
                request.request_state
            );
            assert!(request.excluded.contains(&t.assignee));
        }
        let (state, _) = t.state(stored);
        assert!(
            !matches!(
                state,
                ChunkRequestState::Requested(..)
                    | ChunkRequestState::Pending
                    | ChunkRequestState::Delayed { .. }
            ),
            "the accepted body reached the storage module: {state:?}"
        );
        let (active, _, _, total) = t.slots();
        assert_eq!(active, 20, "an ingress result must not release a slot");
        assert_eq!(total, 2, "the refused and the invalid body each count once");
    }

    /// `Overloaded` means the shared lane is full. The same body is sent to
    /// ingress again; the offset is not requeued and fetched again.
    #[tokio::test]
    async fn overloaded_ingress_keeps_the_body_and_sends_it_again() {
        use crate::chunk_ingress_service::{AdvisoryChunkIngressError, ChunkIngressError};

        let mut t = pipelined();
        t.inner.tick().expect("tick");
        let offset = t.requested()[0];
        let body = t.chunks[0].clone();
        t.complete(offset, body.clone()).await;

        let (first, reply) = t.next_ingress().await;
        assert_eq!(first, body);
        reply
            .send(Err(ChunkIngressError::from(
                AdvisoryChunkIngressError::Overloaded,
            )))
            .expect("reply");
        let (again, reply) = t.next_ingress().await;
        assert_eq!(again, body, "the same body is sent again");
        assert!(
            t.state(offset).1,
            "the offset is still waiting on that body"
        );
        reply.send(Ok(())).expect("reply");
        t.apply_results(1).await;

        let (state, _) = t.state(offset);
        assert!(
            !matches!(
                state,
                ChunkRequestState::Requested(..) | ChunkRequestState::Pending
            ),
            "{state:?}"
        );
        assert_eq!(t.slots().3, 0, "an overloaded lane is not the peer's fault");
    }

    /// A partial write leaves the healthy module's write in place. Data sync
    /// requeues the offset instead of resending while it holds the body.
    #[tokio::test]
    async fn partial_write_requeues_without_sending_the_body_again() {
        use crate::chunk_ingress_service::{AdvisoryChunkIngressError, ChunkIngressError};

        let mut t = pipelined();
        t.inner.tick().expect("tick");
        let offset = t.requested()[0];
        let body = t.chunks[0].clone();
        t.complete(offset, body.clone()).await;

        let (first, reply) = t.next_ingress().await;
        assert_eq!(first, body);
        reply
            .send(Err(ChunkIngressError::from(
                AdvisoryChunkIngressError::PartialWrite,
            )))
            .expect("reply");
        t.no_more_ingress().await;
        t.apply_results(1).await;

        let request = &t.inner.chunk_orchestrators[&t.sm_id].chunk_requests[&offset];
        assert!(matches!(request.request_state, ChunkRequestState::Pending));
        assert!(
            !request.excluded.contains(&t.assignee),
            "a partial local write is not the peer's fault"
        );
    }

    /// Data sync keeps at most its ingress permits in ingress. At the
    /// held-body limit the tick starts no fetch, so a slow ingress backs up
    /// to the network. Freeing one body lets both move again.
    #[tokio::test]
    async fn ingress_permits_and_the_held_body_limit_bound_the_pipeline() {
        let mut t = pipelined();
        // This test counts the slots that stay free across the held-body limit.
        t.inner.refill_on_release = false;
        t.inner.delivery.ingress_permits = Arc::new(tokio::sync::Semaphore::new(2));
        t.inner.max_delivered_bodies = 3;
        t.inner.tick().expect("tick");
        let requested = t.requested();
        for (i, offset) in requested.iter().take(3).enumerate() {
            let body = t.chunks[i].clone();
            t.complete(*offset, body).await;
        }
        assert_eq!(t.slots().0, 17);

        let (_, first_reply) = t.next_ingress().await;
        let _second = t.next_ingress().await;
        t.no_more_ingress().await;

        t.inner.tick().expect("tick at the limit");
        assert_eq!(t.slots().0, 17, "no fetch starts at the held-body limit");

        first_reply.send(Ok(())).expect("reply");
        let _third = t.next_ingress().await;
        t.apply_results(1).await;
        t.wait_held_below(3).await;
        // An accepted body opens the bandwidth window. Once that window is
        // past 1ms the allowance ramps to the chunk-size ceiling (30 for
        // these 32-byte chunks) and the next tick fills 30 slots. A loaded
        // host crosses that cutoff before this tick; an idle one does not.
        // Pin the ceiling so the assertion measures the held-body limit.
        {
            let mut peers = t
                .inner
                .active_peer_bandwidth_managers
                .write()
                .expect("peer bandwidth lock");
            peers
                .get_mut(&t.assignee)
                .expect("assignee")
                .set_max_concurrency(20);
        }
        t.inner.tick().expect("tick under the limit");
        assert_eq!(t.slots().0, 20, "fetching resumes under the limit");
    }

    /// A body whose ingress never answers goes back to the queue after the
    /// delivery timeout, without blaming the peer.
    #[tokio::test]
    async fn a_body_stuck_in_ingress_times_out_to_pending() {
        let mut t = pipelined();
        t.inner.delivery.timeout = std::time::Duration::from_millis(100);
        t.inner.tick().expect("tick");
        let offset = t.requested()[0];
        let body = t.chunks[0].clone();
        t.complete(offset, body).await;
        let _never_answered = t.next_ingress().await;
        t.apply_results(1).await;
        let request = &t.inner.chunk_orchestrators[&t.sm_id].chunk_requests[&offset];
        assert!(
            matches!(request.request_state, ChunkRequestState::Pending),
            "{:?}",
            request.request_state
        );
        assert!(!request.excluded.contains(&t.assignee));
        assert_eq!(t.slots().3, 0);
    }

    /// A slot freed while the held-body limit holds dispatch back is filled
    /// when a body finishes, not at the next tick.
    #[tokio::test]
    async fn a_finished_body_refills_a_slot_the_held_limit_held_back() {
        let mut t = pipelined();
        t.inner.max_delivered_bodies = 1;
        t.inner.tick().expect("tick");
        let first = t.requested();
        assert_eq!(first.len(), 20);

        let body = t.chunks[0].clone();
        t.complete(first[0], body).await;
        assert_eq!(
            t.slots().0,
            19,
            "the held-body limit keeps the freed slot idle"
        );

        let (_, reply) = t.next_ingress().await;
        reply.send(Ok(())).expect("reply");
        t.apply_results(1).await;
        assert_eq!(
            t.slots().0,
            20,
            "the finished body's result refilled the slot"
        );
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
            _offset: irys_types::LedgerChunkOffset,
            _api_addr: std::net::SocketAddr,
            _timeout: std::time::Duration,
        ) -> Result<irys_types::ChunkFormat, super::chunk_fetcher::ChunkFetchError> {
            // The fixture has no placement index; each fetch delivers a valid body.
            Ok(irys_types::ChunkFormat::Unpacked(self.body.clone()))
        }

        async fn fetch_chunk_by_commitment(
            &self,
            _data_commitment: irys_types::DataCommitment,
            _tx_offset: irys_types::TxChunkOffset,
            _api_addr: std::net::SocketAddr,
            _timeout: std::time::Duration,
        ) -> Result<irys_types::ChunkFormat, super::chunk_fetcher::ChunkFetchError> {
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
        use irys_types::Traced;
        use tracing_subscriber::{layer::SubscriberExt as _, registry::LookupSpan as _};

        let dispatch = tracing::Dispatch::new(tracing_subscriber::registry().with(level));
        let registry = dispatch
            .downcast_ref::<tracing_subscriber::Registry>()
            .ok_or_else(|| eyre::eyre!("subscriber has no registry"))?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()?;

        // Keep the subscriber installed while spawned fetches and the actor are polled.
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
                let mut service = super::DataSyncService {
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
                    let mut fetched = 0;
                    let mut ingressed = 0;
                    let mut max_depth = 0;
                    let mut span_ids = Vec::new();
                    while fetched < 64 || ingressed < ingress_count {
                        let traced = tokio::time::timeout(WAIT, t.data_sync_rx.recv())
                            .await?
                            .ok_or_else(|| eyre::eyre!("data-sync channel closed"))?;
                        match (&traced.inner, trigger) {
                            (
                                DataSyncServiceMessage::ChunkFailed {
                                    failure_kind:
                                        super::chunk_fetcher::ChunkFetchFailureKind::NotFound,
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

                        // Forward the real task result unchanged through the production loop.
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
                    tokio::try_join!(service.run_until_stopped(&mut peer_rx), observe, ingress,)?;
                assert!(
                    max_depth <= 5,
                    "successive refills retained prior request spans: depth {max_depth}"
                );
                assert_eq!(
                    tokio::time::Instant::now(),
                    started,
                    "refill waited for a tick"
                );
                assert_eq!(peer_slot_counts(&service.inner, t.assignee).0, 0);
                assert!(span_ids.iter().all(|id| registry.span(id).is_none()));
                Ok(())
            })
        })
    }

    /// A finished request's slot is used at once, not at the next tick.
    #[tokio::test]
    async fn a_released_slot_is_refilled_without_waiting_for_the_tick() {
        let mut t = pipelined();
        t.inner.tick().expect("tick");
        let first = t.requested();
        assert_eq!(first.len(), 20, "the tick fills the allowance");

        // A 404 frees its slot. The next offset goes out at once.
        let attempt = t.inner.chunk_orchestrators[&t.sm_id].chunk_requests[&first[0]]
            .attempt_id
            .expect("the fetch was dispatched");
        t.inner
            .handle_message(DataSyncServiceMessage::ChunkFailed {
                storage_module_id: t.sm_id,
                chunk_offset: first[0],
                peer_addr: t.assignee,
                api: t.api,
                attempt,
                failure_kind: super::chunk_fetcher::ChunkFetchFailureKind::NotFound,
            })
            .await
            .expect("failure");
        let after_404 = t.requested();
        assert_eq!(
            after_404.len(),
            20,
            "the freed slot was used before any tick"
        );
        assert!(!after_404.contains(&first[0]));
        assert_eq!(t.slots().0, 20);

        // A delivered body frees its slot on arrival, before ingress answers.
        let body = t.chunks[1].clone();
        t.complete(first[1], body).await;
        let after_body = t.requested();
        assert_eq!(
            after_body.len(),
            21,
            "the delivered offset waits on ingress, and its slot already went out again"
        );
        assert!(t.state(first[1]).1, "the delivered body is in ingress");
        assert_eq!(t.slots().0, 20, "the peer is back at its allowance");
    }

    /// A body no request is waiting for still reaches ingress, which writes it
    /// to any module with a writeable offset. No result comes back for it, and
    /// it frees no slot, so nothing new is dispatched.
    #[tokio::test]
    async fn an_untracked_body_still_reaches_ingress() {
        let mut t = pipelined();
        let offset = PartitionChunkOffset::from(0_u32);
        assert!(matches!(t.state(offset).0, ChunkRequestState::Pending));
        let body = t.chunks[0].clone();
        t.complete(offset, body.clone()).await;
        let (received, reply) = t.next_ingress().await;
        assert_eq!(received, body);
        reply.send(Ok(())).expect("reply");
        t.wait_held_below(1).await;
        assert!(
            t.data_sync_rx.try_recv().is_err(),
            "an untracked body sends no result"
        );
        assert!(matches!(t.state(offset).0, ChunkRequestState::Pending));
    }

    /// A direct body whose attempt is already gone still uses the untracked
    /// ingress path. It waits for a permit, and one `Overloaded` sends the
    /// same bytes again.
    ///
    /// Breaks if that handoff skips the permit or drops the body on the first
    /// `Overloaded`.
    #[tokio::test]
    async fn a_late_direct_body_waits_for_a_permit_and_retries_one_overload() {
        use crate::chunk_ingress_service::{AdvisoryChunkIngressError, ChunkIngressError};
        use std::sync::atomic::Ordering;

        let mut t = pipelined();
        let permits = Arc::clone(&t.inner.delivery.ingress_permits);
        let mut held_permits = Vec::new();
        for _ in 0..super::DATA_SYNC_INGRESS_PERMITS {
            held_permits.push(
                Arc::clone(&permits)
                    .acquire_owned()
                    .await
                    .expect("ingress permit"),
            );
        }
        assert_eq!(permits.available_permits(), 0);

        let body = t.chunks[0].clone();
        t.inner
            .on_chunk_ingressed(
                999,
                PartitionChunkOffset::from(0_u32),
                t.assignee,
                1,
                Instant::now(),
                true,
                Ok(body.clone()),
            )
            .expect("the late direct body is handed on");

        assert_eq!(
            t.inner.delivery.held_bodies.load(Ordering::SeqCst),
            1,
            "the late body is counted until ingress finishes"
        );
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(150), t.held_rx.recv())
                .await
                .is_err(),
            "a late direct body must wait while every ingress permit is held"
        );

        held_permits.pop();
        let (first, reply) = t.next_ingress().await;
        assert_eq!(first, body);
        assert_eq!(
            permits.available_permits(),
            0,
            "the late body holds the permit it waited for"
        );
        reply
            .send(Err(ChunkIngressError::from(
                AdvisoryChunkIngressError::Overloaded,
            )))
            .expect("overload reply");

        let (again, reply) = t.next_ingress().await;
        assert_eq!(again, body, "one Overloaded sends the same body again");
        reply.send(Ok(())).expect("success reply");
        t.wait_held_below(1).await;
        assert_eq!(
            permits.available_permits(),
            1,
            "the permit returns when the late body is done"
        );
    }

    /// Breaks if a body that arrived before the API change still blames or
    /// credits the replacement when ingress answers.
    #[tokio::test]
    async fn ingress_results_after_retarget_do_not_credit_or_blame_the_replacement() {
        use crate::chunk_ingress_service::{ChunkIngressError, CriticalChunkIngressError};

        let mut t = pipelined();
        t.inner.refill_on_release = false;
        t.inner.tick().expect("tick");
        let first = t.requested()[0];
        let second = t.requested()[1];
        t.complete(first, t.chunks[0].clone()).await;
        t.complete(second, t.chunks[1].clone()).await;
        let mut held = Vec::new();
        for _ in 0..2 {
            held.push(t.next_ingress().await);
        }
        assert_eq!(t.slots().0, 18, "the two deliveries released their slots");

        let new_api =
            std::net::SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 19194);
        let mut peer = t
            .inner
            .peer_list
            .peer_by_id(&irys_types::IrysPeerId::from(t.assignee))
            .expect("assignee");
        peer.address.api = new_api;
        t.inner.peer_list.add_or_update_peer(peer.clone(), true);
        t.inner.on_peer_event(irys_domain::PeerEvent::PeerUpdated {
            mining_addr: t.assignee,
            peer,
        });
        {
            let mut peers = t
                .inner
                .active_peer_bandwidth_managers
                .write()
                .expect("peer bandwidth lock");
            let assignee = peers.get_mut(&t.assignee).expect("assignee");
            assert_eq!(assignee.peer_address.api, new_api);
            assert_eq!(assignee.active_requests(), 0);
            assignee.on_delivered_chunk_rejected();
            assignee.on_delivered_chunk_rejected();
        }
        t.inner.tick().expect("tick after the switch");
        let siblings: Vec<_> = t
            .requested()
            .into_iter()
            .filter(|offset| *offset != first && *offset != second)
            .collect();
        assert_eq!(
            siblings.len(),
            5,
            "two failures leave five slots, and the replacement fills them"
        );
        assert_eq!(t.slots().0, 5);
        assert_eq!(t.slots().2, 2);

        let (rejected_body, rejected) = held
            .iter()
            .position(|(chunk, _)| chunk.tx_offset == t.chunks[0].tx_offset)
            .map(|index| held.swap_remove(index))
            .expect("the first body is held");
        let _ = rejected_body;
        rejected
            .send(Err(ChunkIngressError::Critical(
                CriticalChunkIngressError::InvalidProof,
            )))
            .expect("reject");
        t.apply_results(1).await;

        assert_eq!(
            t.slots().2,
            2,
            "a rejection of the old body must not blame the replacement"
        );
        assert_eq!(t.slots().0, 5, "the rejection must not free a new slot");
        let rejected_request = &t.inner.chunk_orchestrators[&t.sm_id].chunk_requests[&first];
        assert!(
            matches!(rejected_request.request_state, ChunkRequestState::Pending),
            "the old offset is fetched again: {:?}",
            rejected_request.request_state
        );
        assert!(!rejected_request.excluded.contains(&t.assignee));

        let (accepted_body, accepted) = held.pop().expect("the second body is held");
        t.index_its_transaction();
        accepted.send(Ok(())).expect("accept");
        t.apply_results(1).await;

        assert_eq!(
            t.slots().2,
            2,
            "a success for the old body must not clear the replacement's failures"
        );
        assert_eq!(t.slots().0, 5);
        assert_eq!(
            t.inner.active_peer_bandwidth_managers.read().unwrap()[&t.assignee]
                .short_term_bandwidth_bps(),
            0,
            "the old body must not credit the replacement"
        );
        let (accepted_state, _) = t.state(second);
        assert!(
            matches!(accepted_state, ChunkRequestState::AwaitingDurability(..)),
            "the accepted body is buffered for its indexed offset: {accepted_state:?}"
        );
        {
            use irys_types::partition_chunk_offset_ii;
            use nodit::interval::ii;
            let modules = t.inner.storage_modules.read().unwrap();
            let sm = modules
                .iter()
                .find(|module| module.id == t.sm_id)
                .expect("module");
            sm.force_sync_pending_chunks()
                .expect("flush the accepted chunk");
            let stored = sm
                .read_chunks(partition_chunk_offset_ii!(second.0, second.0))
                .expect("read the accepted chunk");
            let (bytes, _) = stored.get(&second).expect("the flushed chunk is readable");
            assert_eq!(bytes, &accepted_body.bytes.0);
        }
        for offset in siblings {
            let (state, in_ingress) = t.state(offset);
            assert!(
                matches!(state, ChunkRequestState::Requested(..)) && !in_ingress,
                "sibling {offset} changed: {state:?} in_ingress={in_ingress}"
            );
        }
    }

    /// Breaks if a disconnect moves in-flight rows to Pending before
    /// reconciliation reads the peer list again. A handshake can restore the
    /// miner, on a new API, in that window. The allowance is full, so the
    /// next dispatch starts only when those slots were released while the
    /// rows were still Requested.
    #[tokio::test]
    async fn a_miner_that_rejoins_between_the_peer_list_reads_can_dispatch_at_once() {
        let mut t = pipelined();
        t.inner.tick().expect("tick");
        assert_eq!(
            t.slots().0,
            20,
            "the only miner holds the full fresh allowance"
        );

        let mut restored = t
            .inner
            .peer_list
            .peer_by_mining_address(&t.assignee)
            .expect("the miner is connected");
        t.inner
            .peer_list
            .remove_peer_by_api_address(&t.api)
            .expect("the miner leaves");
        assert!(
            t.inner
                .peer_list
                .peer_by_mining_address(&t.assignee)
                .is_none(),
            "the first lookup must find no owner"
        );

        let new_api = std::net::SocketAddr::new(
            std::net::IpAddr::V4(std::net::Ipv4Addr::new(10, 9, 0, 9)),
            19099,
        );
        restored.address.api = new_api;
        restored.address.gossip = new_api;
        restored.last_seen = restored.last_seen.saturating_add(1);
        let peer_list = t.inner.peer_list.clone();
        t.inner.between_peer_list_reads = Some(Box::new(move || {
            peer_list.add_or_update_peer(restored, true);
        }));
        t.inner.handle_peer_disconnection(t.assignee);

        let managers = t.inner.active_peer_bandwidth_managers.read().unwrap();
        let manager = managers
            .get(&t.assignee)
            .expect("the miner that rejoined keeps its manager");
        assert_eq!(manager.peer_address.api, new_api);
        assert_eq!(
            manager.active_requests(),
            0,
            "every in-flight slot is released while its row is still Requested"
        );
        drop(managers);

        assert!(
            t.inner
                .chunk_orchestrators
                .get_mut(&t.sm_id)
                .expect("orchestrator")
                .dispatch_next(),
            "the next fetch starts on the restored allowance"
        );
        assert_eq!(t.slots().0, 1, "the new fetch holds the only slot");
        let started = t.inner.chunk_orchestrators[&t.sm_id]
            .chunk_requests
            .values()
            .find(|request| {
                matches!(request.request_state, ChunkRequestState::Requested(..))
                    && request.fetch_api == Some(new_api)
            })
            .expect("the new fetch records the restored API");
        assert!(started.attempt_id.is_some());
    }

    #[test]
    fn entropy_helpers_ignore_tail_past_logical_partition_chunks() -> eyre::Result<()> {
        use super::{
            sample_residual_entropy_offsets, storage_module_has_entropy,
            storage_module_has_entropy_at_or_below,
        };
        use irys_domain::ChunkType;
        use irys_types::NodeConfig;

        let dir = TempDirBuilder::new().prefix("sync_fission_clamp").build();
        let mut node = NodeConfig::testing();
        node.base_directory = dir.path().to_path_buf();
        node.consensus.get_mut().chunk_size = 32;
        node.consensus.get_mut().num_chunks_in_partition = 8;
        let config = Config::new_with_random_peer_id(node);
        let info = StorageModuleInfo {
            id: 0,
            partition_assignment: None,
            submodules: vec![(partition_chunk_offset_ie!(0, 8), "hdd0".into())],
        };
        let sm = StorageModule::new(&info, &config)?;
        // Only offsets 4..8 hold Entropy; offsets 0..4 hold Data.
        for offset in 0..4_u32 {
            assert!(sm.write_chunk(
                PartitionChunkOffset::from(offset),
                vec![1; 32],
                ChunkType::Data,
            ));
        }
        for offset in 4..8_u32 {
            assert!(sm.write_chunk(
                PartitionChunkOffset::from(offset),
                vec![2; 32],
                ChunkType::Entropy,
            ));
        }
        sm.force_sync_pending_chunks()?;
        assert!(storage_module_has_entropy(&sm));
        assert_eq!(sample_residual_entropy_offsets(&sm).0, vec![4, 5, 6, 7]);

        // After logical Fission shrink to 4 chunks, the tail 4..8 is hidden.
        sm.set_partition_chunks(4)?;
        assert!(!storage_module_has_entropy(&sm));
        assert!(!storage_module_has_entropy_at_or_below(
            &sm,
            PartitionChunkOffset::from(7)
        ));
        assert_eq!(sample_residual_entropy_offsets(&sm), (vec![], vec![]));
        Ok(())
    }
}
