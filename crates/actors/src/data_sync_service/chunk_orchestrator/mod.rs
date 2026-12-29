use crate::{
    DataSyncServiceMessage,
    chunk_fetcher::{ChunkFetchError, ChunkFetcher, DataIntervalsPage},
    data_sync_service::{
        assignee_intervals::{
            self, AssigneeIntervals, Coverage, HINT_FRONTIER_MARGIN, HINT_PAGE_TIMEOUT, WindowFetch,
        },
        peer_bandwidth_manager::PeerBandwidthManager,
    },
    metrics,
    services::ServiceSenders,
    storage_module_service::migration::{
        validate_chunk_for_migration, validate_chunk_parts_for_migration,
    },
};
use irys_database::{
    DatabaseProvider, cached_chunk_by_chunk_offset, db::DatabaseProviderCacheExt as _,
    ingress_proofs_by_tx_signer, tables::CachedChunksIndex,
};
use irys_domain::{
    BlockTreeReadGuard, ChunkTimeRecord, ChunkType, StorageModule, WriteDataChunkError,
};
use irys_types::{
    DataCommitment, DataLedger, DataRoot, IrysAddress, LedgerChunkOffset, NodeConfig,
    PartitionChunkOffset, SendTraced as _, TxChunkOffset, UnpackedChunk, data_tree::Geometry,
    hardfork_config::DataLedgerLookup,
};
use nodit::interval::ii;
use reth_db::cursor::{DbCursorRO as _, DbDupCursorRO as _};
use std::{
    collections::{HashMap, HashSet, VecDeque, hash_map},
    sync::{
        Arc, RwLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tracing::{Instrument as _, debug, warn};

/// Prefer residual holes below the ordinary packing tail when sampling data
/// roots for ingress-proof signer peer expansion.
pub(crate) const LOW_OFFSET_PROBE_THRESHOLD: u32 = 20_000;

/// Durability normally follows the five-second idle-tail flush. A much larger
/// monotonic deadline prevents a stalled write from parking sync forever
/// without turning ordinary buffered writes into duplicate network requests.
const DURABILITY_WAIT_TIMEOUT: Duration = Duration::from_secs(60);

/// Longest wait for a write the storage module still holds in its write path
/// (queued, buffered, or written but not fsynced). A busy disk can take longer
/// than [`DURABILITY_WAIT_TIMEOUT`] to flush, and fetching the chunk again then
/// only finds the same pending write. Past this, the chunk returns to the
/// fetch queue anyway.
const DURABILITY_PENDING_LIMIT: Duration = Duration::from_secs(10 * 60);

/// Retry an offset only after other ready work has had an opportunity to run.
/// While its in-memory request record is retained, the delay is monotonic,
/// doubles after each exhausted peer cycle, and is capped so data that appears
/// later is eventually rediscovered. Jitter adds up to a quarter of each step.
/// At the cap the window opens below it, so a capped retry waits 45 to 60
/// seconds.
const RETRY_BACKOFF_INITIAL: Duration = Duration::from_secs(1);
const RETRY_BACKOFF_MAX: Duration = Duration::from_secs(60);

/// Bound scheduler bookkeeping independently from the partition's Entropy
/// intervals, which remain the durable source of unresolved work on restart.
/// When this many delayed entries are retained, the entry with the soonest
/// retry deadline is discarded because it has the least suppression left.
/// This retains the longer backoff for repeat offenders while the rotating
/// discovery cursor eventually rediscovers the discarded Entropy offset. As
/// on restart, rediscovery resets that offset's ephemeral backoff.
const DELAYED_REQUEST_LIMIT_MULTIPLIER: usize = 1;

/// Blocked offsets are local progress blockers, not a second hot queue.
/// Keep a few budgets of the lowest offsets for re-arm. On a term ledger also
/// keep the write head: dropping it would enqueue it again on the next tick.
/// Every offset that does not fit stays in the interval map and is found again
/// when the scan cursor wraps.
const BLOCKED_REQUEST_LIMIT_MULTIPLIER: usize = 4;

/// One attempt to start a fetch for a ready offset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DispatchStart {
    /// A fetch task was spawned.
    Started,
    /// This offset cannot start now. The caller tries the next ready offset.
    Skip,
    /// The local ledger range is gone. The offset is back on the ready
    /// queue, and the same peer would be selected again this round.
    Stop,
}

/// How to request a missing body from a selected peer.
///
/// Assignees use ledger-offset; ingress-proof signers (often no SM) use the data commitment.
#[derive(Debug, Clone, Copy)]
enum FetchMode {
    LedgerOffset(LedgerChunkOffset),
    DataCommitment {
        data_commitment: irys_types::DataCommitment,
        tx_offset: irys_types::TxChunkOffset,
    },
}

/// Why a chunk offset is blocked from the hot re-fetch loop.
///
/// These are local progress blockers (not peer-delivery failures). Peers may
/// have delivered the bytes; we still cannot place them until the underlying
/// issue is repaired (e.g. SM data_commitment index rebuild).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChunkBlockReason {
    /// `write_data_chunk` failed because `DataRootInfosByDataRoot` has no entry
    /// for the chunk's data_commitment. Needs index rebuild / backfill.
    MissingDataRootIndex,
}

impl ChunkBlockReason {
    pub const fn as_metric_label(self) -> &'static str {
        match self {
            Self::MissingDataRootIndex => "missing_data_root_index",
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum ChunkRequestState {
    /// Chunk is at the back of the fair dispatch queue. `ChunkRequest::ready_since`
    /// records its monotonic queue age for observability.
    Pending,

    /// Chunk has been requested from the specified peer at the given timestamp.
    /// Used for tracking timeouts and preventing duplicate requests.
    Requested(IrysAddress, Instant),

    /// Peer delivery was accepted into the storage module's pending-write
    /// buffer. Advanced to `Completed` once the storage module reports the body
    /// as fsynced, polled every tick by `reconcile_awaiting_durability`.
    AwaitingDurability(Instant),

    /// Chunk was successfully fetched **and** durably written as [`ChunkType::Data`].
    ///
    /// Fetch alone is not enough — see [`Self::on_chunk_fetched`] then
    /// [`Self::mark_chunk_awaiting_durability`], then the durability poll in
    /// `reconcile_awaiting_durability`.
    Completed,

    /// Every currently eligible peer has failed this attempt cycle. The offset
    /// remains unresolved but cannot consume a fetch slot before `retry_at`.
    Delayed { retry_at: Instant },

    /// Locally blocked from hot re-fetch (index gap, etc.). Still retained while
    /// the offset is Entropy so we do not thrash peers. Cleared when the offset
    /// becomes Data, when a re-arm tick finds the local index ready for this
    /// offset ([`ChunkOrchestrator::unblock_missing_data_root_index_where`]), or
    /// on process restart.
    Blocked(ChunkBlockReason),

    /// Offloaded blocking read from local durable Submit replicas is in flight.
    /// Does not hold a peer slot. Completes via
    /// [`DataSyncServiceMessage::LocalSubmitReadCompleted`].
    LocalSubmitRead { started: Instant, attempt_id: u64 },
}

type ChunkPlacement = (DataCommitment, DataRoot, TxChunkOffset, u64);
type ExpectedPlacement = (DataRoot, TxChunkOffset, u64);

/// Outcome of one offset in an offloaded local Submit-replica read batch.
#[derive(Debug, Clone)]
pub struct LocalSubmitReadResult {
    pub offset: PartitionChunkOffset,
    pub attempt_id: u64,
    pub expected_placement: ChunkPlacement,
    pub miss_label: &'static str,
    pub chunk: Option<UnpackedChunk>,
}

type ExcludedPeerAddresses = HashSet<IrysAddress>;
/// Per-offset sync request. Ledger context lives on the parent
/// [`ChunkOrchestrator`] (`self.ledger_id`); one orchestrator is one SM
/// assignment, so it is not duplicated per request.
#[derive(Debug)]
pub struct ChunkRequest {
    pub excluded: ExcludedPeerAddresses,
    pub request_state: ChunkRequestState,
    /// Number of network attempts during this in-memory scheduler lifetime.
    pub attempt_count: u32,
    /// Number of attempt cycles that exhausted every currently eligible peer.
    pub retry_round: u32,
    /// Monotonic time this offset most recently joined the FIFO ready queue.
    pub ready_since: Instant,
    /// A local-cache lookup already missed during this attempt cycle. Later
    /// pops skip the cache until `local_miss_retry_at` elapses, the request is
    /// dropped, indexes migrate, or a delayed retry becomes pending.
    pub local_cache_miss: bool,
    /// Monotonic deadline after which `local_cache_miss` expires so local
    /// sources (cache or a Submit write that just became durable) are retried
    /// even on peerless nodes.
    pub(crate) local_miss_retry_at: Option<tokio::time::Instant>,
    /// The peer delivered this `Requested` body and its slot is already
    /// released. Ingress runs in a spawned task, and the offset stays
    /// `Requested` until `ChunkIngressed` arrives. A peer disconnect or a
    /// slot sweep must not release that slot again. Only meaningful while the
    /// state is `Requested`; a new dispatch clears it.
    pub body_in_ingress: bool,
    /// Placement captured immediately before this request was dispatched.
    /// A response is checked against this snapshot, while the live placement
    /// is read only to decide whether a reorg moved it.
    pub(super) expected_placement: Option<ExpectedPlacement>,
    /// Original peer-retry deadline preserved when local-cache draining wakes
    /// a `Delayed` request ahead of `retry_at`. If the cache probe still misses
    /// while peers remain exhausted, the request restores this exact deadline
    /// instead of extending backoff and starving peer retries.
    pub(crate) deferred_peer_retry_at: Option<Instant>,
}

impl ChunkRequest {
    fn clear_local_miss(&mut self) {
        self.local_cache_miss = false;
        self.local_miss_retry_at = None;
    }

    fn clear_expired_local_miss(&mut self, now_tokio: tokio::time::Instant) {
        if self.local_cache_miss
            && self
                .local_miss_retry_at
                .is_some_and(|retry_at| now_tokio >= retry_at)
        {
            self.clear_local_miss();
        }
    }

    fn set_pending(&mut self, now: Instant) {
        self.request_state = ChunkRequestState::Pending;
        self.ready_since = now;
    }

    fn set_blocked(&mut self, reason: ChunkBlockReason) {
        self.request_state = ChunkRequestState::Blocked(reason);
        self.excluded.clear();
        self.clear_local_miss();
        self.deferred_peer_retry_at = None;
    }
}

/// Result of one local-cache attempt for the offset `dispatch_next` popped.
enum LocalCacheStep {
    /// The start offset was accepted locally (buffered, durable, or blocked).
    Done,
    /// The start offset missed. The caller may ask a peer.
    Miss,
    /// The start offset was requeued after a write failure. Do not ask a peer
    /// on this tick, or the same write is retried immediately.
    Stop,
}

fn write_error_label(error: &WriteDataChunkError) -> &'static str {
    match error {
        WriteDataChunkError::WritesPaused => "writes_paused",
        WriteDataChunkError::Backpressure => "backpressure",
        WriteDataChunkError::DataRootNotFound => "missing_data_root_index",
        WriteDataChunkError::Other(_) => "other",
    }
}

/// Retry deadline for an unresolved local cache / local Submit lookup before
/// probing local sources again (e.g. a Submit chunk that was still flushing to
/// durable on the first Publish lookup). Uses monotonic `tokio::time::Instant`.
pub(crate) const LOCAL_MISS_RETRY_DELAY: Duration = Duration::from_secs(2);

/// Maximum concurrent blocking Submit-replica read tasks per orchestrator so
/// Publish fallbacks cannot saturate the blocking thread pool.
const MAX_IN_FLIGHT_LOCAL_SUBMIT_READS: usize = 2;

/// Minimum gap between entropy-interval scans for an orchestrator without peers.
const ENTROPY_PEER_CHECK_INTERVAL: Duration = Duration::from_secs(10);

/// Max distinct `DataCommitment` roots inspected per tick during direct
/// local-cache draining. Unplaced or already-`Data` roots are skipped in O(1)
/// via `next_no_dup`, keeping per-tick overhead negligible.
const MAX_CACHE_DRAIN_ROOTS_PER_TICK: usize = 64;

/// Max `CachedChunksIndex` subkey entries inspected per tick during direct
/// local-cache draining.
const MAX_CACHE_DRAIN_ENTRIES_PER_TICK: usize = 256;

/// Cursor over `CachedChunksIndex` for direct local-cache draining.
///
/// Walks locally cached commitments independently of the partition's `Entropy`
/// interval scan so cached bodies drain to disk even when the partition has
/// tens of thousands of fragmented un-uploaded `Entropy` gaps or continuous
/// orphaned headers at the write frontier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CacheDrainCursor {
    /// Start from the first key in `CachedChunksIndex`.
    Start,
    /// Resume scanning `TxChunkOffset` subkeys of `commitment` starting at the
    /// first subkey `>= next_tx_offset` (and placement `start_offset >= min`
    /// when `entry.index == next_tx_offset`, immune to earlier spans finishing).
    AtOffset {
        commitment: DataCommitment,
        next_tx_offset: TxChunkOffset,
        next_start_offset: Option<i32>,
    },
    /// Advance strictly past `commitment` to the next distinct key in
    /// `CachedChunksIndex`.
    AfterCommitment(DataCommitment),
}

/// Orchestrates efficient chunk downloading for a StorageModule's assigned data partition.
///
/// Key responsibilities:
/// - Rate-limits chunk requests based on local StorageModules' disk write throughput
/// - Queues and dispatches chunk requests across available peers
/// - Optimizes concurrency using peer health scores from PeerBandwidthManagers
/// - Tracks performance metrics for observability
#[derive(Debug)]
pub struct ChunkOrchestrator {
    pub chunk_requests: HashMap<PartitionChunkOffset, ChunkRequest>,
    /// Explicit FIFO ordering for ready work. Stale entries are skipped when a
    /// request changes state, keeping state ownership in `chunk_requests`.
    ready_offsets: VecDeque<PartitionChunkOffset>,
    /// Next partition-relative offset considered while discovering Entropy.
    /// Publish walks low-to-high from here. Term ledgers walk high-to-low
    /// (`u32::MAX` means "start at the write head") so abandoned low-offset
    /// gaps are visited only after the frontier has been scanned.
    scan_cursor: u32,
    /// Separate bounded cursor for probing locally available bodies inside
    /// `Coverage::Unclaimed` spans so negative peer hints only suppress
    /// network peer fetches, never local cache / local Submit fallback.
    local_scan_cursor: u32,
    /// Bounded cursor over `CachedChunksIndex` for draining locally cached
    /// chunk bodies directly to `Entropy` placements in this storage module
    /// without being starved by un-uploaded frontier gaps or peer-fetch retries.
    cache_drain_cursor: CacheDrainCursor,
    /// Rotating cursor across `Blocked(MissingDataRootIndex)` offsets so an
    /// unhealed prefix cannot starve ready higher offsets across re-arm probes.
    rearm_probe_cursor: u32,
    /// Number of offloaded local Submit-replica read tasks currently in flight.
    in_flight_submit_reads: Arc<AtomicUsize>,
    /// Monotonic per-dispatch token so a timed-out local Submit read cannot
    /// match and cancel a later retry attempt on the same offset and assignment.
    next_local_submit_attempt_id: u64,
    /// Fingerprint of live Entropy intervals from the last peerless check.
    /// `None` until checked while peerless (cleared whenever peers exist).
    /// `Some(0)` means that pass saw no Entropy. The interval list itself is
    /// not stored: a fragmented module can hold hundreds of thousands of spans.
    seen_entropy_fingerprint: Option<u64>,
    last_entropy_peer_check: Option<Instant>,
    pub current_peers: Vec<IrysAddress>,
    block_tree: BlockTreeReadGuard,
    pub storage_module: Arc<StorageModule>,
    /// All local storage modules, used on Publish cache misses to copy durable
    /// bodies directly from local Submit replicas before asking peers.
    storage_modules: Arc<RwLock<Vec<Arc<StorageModule>>>>,
    // Shared reference to peer bandwidth managers maintained by DataSyncService
    active_sync_peers: Arc<RwLock<HashMap<IrysAddress, PeerBandwidthManager>>>,
    service_senders: ServiceSenders,
    ledger_id: u32,
    chunk_fetcher: Arc<dyn ChunkFetcher>,
    config: NodeConfig,
    runtime_handle: tokio::runtime::Handle,
    /// Main node DB. Holds validated chunk bodies that have not reached this
    /// storage module yet.
    db: DatabaseProvider,
    /// Placement reads for this offset fail before touching the storage module.
    #[cfg(test)]
    fail_dispatch_placement_read: Option<PartitionChunkOffset>,
    /// Local-cache lookups since the last [`Self::prepare_tick`].
    cache_lookups_this_tick: u32,
    /// What each assignee reports holding. The scan skips Entropy no assignee
    /// claims, and dispatch does not ask an assignee for an offset it answered
    /// without.
    pub(crate) assignee_intervals: AssigneeIntervals,
    /// Slot the hints were fetched for. A new slot starts from no hints.
    hint_slot: Option<usize>,
    /// The last scan walked the whole partition and found no Entropy. Interval
    /// hints are not fetched while this holds: there is nothing to skip.
    hints_idle: bool,
}
impl ChunkOrchestrator {
    #[cfg(test)]
    pub fn new(
        storage_module: Arc<StorageModule>,
        sync_peers: Arc<RwLock<HashMap<IrysAddress, PeerBandwidthManager>>>,
        block_tree: BlockTreeReadGuard,
        service_senders: &ServiceSenders,
        chunk_fetcher: Arc<dyn ChunkFetcher>,
        config: NodeConfig,
        runtime_handle: tokio::runtime::Handle,
        db: DatabaseProvider,
    ) -> Self {
        let ledger_id = storage_module
            .partition_assignment()
            .expect("storage_module should have a partition assignment")
            .ledger_id
            .expect("storage_module should be assigned to a data ledger");
        let storage_modules = Arc::new(RwLock::new(vec![Arc::clone(&storage_module)]));
        Self::try_new_for_ledger(
            storage_module,
            storage_modules,
            sync_peers,
            block_tree,
            service_senders,
            chunk_fetcher,
            config,
            runtime_handle,
            db,
            ledger_id,
        )
        .expect("storage_module assignment should match ledger_id")
    }

    /// Builds only when the live assignment is still `ledger_id`.
    ///
    /// The fetcher is created for one ledger before this read. A clear or a
    /// ledger change between those two reads must not pair that fetcher with a
    /// different ledger. The caller retries on a later sync.
    #[expect(
        clippy::too_many_arguments,
        reason = "orchestrator constructor passes dependencies directly without a builder"
    )]
    pub(crate) fn try_new_for_ledger(
        storage_module: Arc<StorageModule>,
        storage_modules: Arc<RwLock<Vec<Arc<StorageModule>>>>,
        sync_peers: Arc<RwLock<HashMap<IrysAddress, PeerBandwidthManager>>>,
        block_tree: BlockTreeReadGuard,
        service_senders: &ServiceSenders,
        chunk_fetcher: Arc<dyn ChunkFetcher>,
        config: NodeConfig,
        runtime_handle: tokio::runtime::Handle,
        db: DatabaseProvider,
        ledger_id: u32,
    ) -> Option<Self> {
        let pa = storage_module.partition_assignment()?;
        if pa.ledger_id != Some(ledger_id) {
            return None;
        }
        let cursor = initial_scan_cursor(Self::ledger_prioritizes_write_frontier(ledger_id));
        Some(Self {
            storage_module,
            storage_modules,
            chunk_requests: Default::default(),
            ready_offsets: Default::default(),
            scan_cursor: cursor,
            local_scan_cursor: cursor,
            cache_drain_cursor: CacheDrainCursor::Start,
            rearm_probe_cursor: 0,
            in_flight_submit_reads: Arc::new(AtomicUsize::new(0)),
            next_local_submit_attempt_id: 0,
            seen_entropy_fingerprint: None,
            last_entropy_peer_check: None,
            current_peers: Default::default(),
            block_tree,
            active_sync_peers: sync_peers,
            service_senders: service_senders.clone(),
            ledger_id,
            chunk_fetcher,
            config,
            runtime_handle,
            db,
            #[cfg(test)]
            fail_dispatch_placement_read: None,
            cache_lookups_this_tick: 0,
            assignee_intervals: AssigneeIntervals::new(HINT_FRONTIER_MARGIN),
            hint_slot: pa.slot_index,
            hints_idle: false,
        })
    }

    fn trace_placements(
        &self,
        start: PartitionChunkOffset,
        end: PartitionChunkOffset,
    ) -> eyre::Result<Vec<Option<ChunkPlacement>>> {
        irys_domain::trace_index_read(irys_domain::DATA_SYNC, || {
            self.storage_module.data_root_and_tx_offset_span(start, end)
        })
    }

    fn requeue_ready(&mut self, offset: PartitionChunkOffset, now: Instant) {
        if let Some(request) = self.chunk_requests.get_mut(&offset) {
            request.set_pending(now);
            self.ready_offsets.push_back(offset);
        }
    }

    fn slot_index(&self) -> Option<usize> {
        self.storage_module.partition_assignment()?.slot_index
    }

    fn with_peer_manager_mut(
        &self,
        peer_addr: IrysAddress,
        f: impl FnOnce(&mut PeerBandwidthManager),
    ) {
        if let Ok(mut peers) = self.active_sync_peers.write()
            && let Some(peer_manager) = peers.get_mut(&peer_addr)
        {
            f(peer_manager);
        }
    }

    pub(crate) const fn ledger_id(&self) -> u32 {
        self.ledger_id
    }

    /// Track `offset` as a ready `Pending` request at the queue tail. An
    /// offset already tracked is left alone.
    #[cfg(test)]
    pub(crate) fn queue_pending_for_test(&mut self, offset: PartitionChunkOffset) {
        self.enqueue_pending(offset, Instant::now(), false);
    }

    /// Allocation of the fetcher this orchestrator dispatches with.
    #[cfg(test)]
    pub(crate) fn test_fetcher_addr(&self) -> usize {
        Arc::as_ptr(&self.chunk_fetcher) as *const () as usize
    }

    /// True when this pass saw an Entropy interval that was not present last
    /// pass and the orchestrator still has no peers. The caller syncs partition
    /// assignments for that module. The epoch refresh stays in place.
    pub(crate) fn note_new_entropy_without_peers(&mut self) -> bool {
        // Runs every tick. A fragmented module holds hundreds of thousands of
        // entropy intervals, so scan only when the answer can matter (no
        // peers) and at most once per ENTROPY_PEER_CHECK_INTERVAL. The scan
        // is a fingerprint of the live map, not a rebuilt interval list.
        if !self.current_peers.is_empty() {
            self.seen_entropy_fingerprint = None;
            return false;
        }
        let now = Instant::now();
        if self
            .last_entropy_peer_check
            .is_some_and(|last| now.duration_since(last) < ENTROPY_PEER_CHECK_INTERVAL)
        {
            return false;
        }
        self.last_entropy_peer_check = Some(now);
        let fingerprint = entropy_interval_fingerprint(&self.storage_module);
        let has_new = match self.seen_entropy_fingerprint {
            Some(prev) => fingerprint != prev,
            None => fingerprint != 0,
        };
        self.seen_entropy_fingerprint = Some(fingerprint);
        has_new
    }

    #[cfg(test)]
    pub(crate) fn entropy_peer_checked(&self) -> bool {
        self.last_entropy_peer_check.is_some()
    }

    /// Refresh local scheduler state. Dispatch is driven separately by
    /// `DataSyncServiceInner` so storage modules can share peer concurrency in
    /// round-robin order.
    pub fn prepare_tick(&mut self) {
        // Only need to tick the Orchestrator if the partition is still assigned to a ledger.
        // Capacity partitions don't need to sync data.
        if self
            .storage_module
            .partition_assignment()
            .is_some_and(|pa| pa.ledger_id.is_some())
            && self
                .storage_module
                .get_storage_module_ledger_offsets()
                .is_ok()
        {
            self.cache_lookups_this_tick = 0;
            self.populate_request_queue();
        }
    }

    fn is_entropy(&self, offset: PartitionChunkOffset) -> bool {
        matches!(
            self.storage_module.get_chunk_type(&offset),
            Some(ChunkType::Entropy)
        )
    }

    /// Promotes buffered writes the storage module now reports as fsynced, and
    /// returns a wait that has outlived `timeout` to the fetch queue.
    ///
    /// This polls the storage module's interval state rather than consuming a
    /// notification, so nothing can strand a request and the answer is always
    /// the one restart recovery would reload.
    fn reconcile_awaiting_durability(&mut self, now: Instant, timeout: Duration) {
        let mut ready = Vec::new();
        for (offset, request) in &mut self.chunk_requests {
            match request.request_state {
                ChunkRequestState::AwaitingDurability(started) => {
                    if self.storage_module.is_data_chunk_durable_at(*offset) {
                        request.request_state = ChunkRequestState::Completed;
                        metrics::record_data_sync_chunk_stored();
                        debug!(
                            chunk.offset = %offset,
                            "data_sync chunk durably stored"
                        );
                    } else if now.saturating_duration_since(started) >= timeout {
                        if now.saturating_duration_since(started) < DURABILITY_PENDING_LIMIT
                            && self.storage_module.is_data_write_pending_at(*offset)
                        {
                            continue;
                        }
                        request.set_pending(now);
                        request.excluded.clear();
                        ready.push(*offset);
                        metrics::record_data_sync_durability_stalled();
                        warn!(
                            chunk.offset = %offset,
                            timeout_secs = timeout.as_secs(),
                            "Data-sync write did not become durable in time; returning chunk to pending"
                        );
                    }
                }
                ChunkRequestState::LocalSubmitRead { started, .. }
                    if now.saturating_duration_since(started) >= timeout =>
                {
                    request.set_pending(now);
                    request.clear_local_miss();
                    ready.push(*offset);
                    warn!(
                        chunk.offset = %offset,
                        timeout_secs = timeout.as_secs(),
                        "Local Submit-replica read timed out; returning chunk to pending"
                    );
                }
                _ => {}
            }
        }
        // A stalled batch shares one fdatasync and returns as a run.
        self.sort_in_scan_order(&mut ready);
        self.ready_offsets.extend(ready);
    }

    /// Order offsets the way the entropy scan visits them: high to low on term
    /// ledgers, low to high on Publish. Requeued neighbours then meet at the
    /// queue head and one cache lookup covers the run, instead of one lookup
    /// per offset in map order.
    fn sort_in_scan_order(&self, offsets: &mut [PartitionChunkOffset]) {
        if self.prioritizes_write_frontier() {
            offsets.sort_unstable_by(|a, b| b.cmp(a));
        } else {
            offsets.sort_unstable();
        }
    }

    #[tracing::instrument(level = "trace", skip_all)]
    fn populate_request_queue(&mut self) {
        self.populate_request_queue_at(Instant::now());
    }

    fn populate_request_queue_at(&mut self, now: Instant) {
        self.reconcile_awaiting_durability(now, DURABILITY_WAIT_TIMEOUT);

        // Retain in-flight requests (for telemetry tracking) and pending entropy requests.
        // Remove completed requests and pending requests for chunks that changed type
        // (satisfied via gossip/upload or invalidated by storage fault/expiry).

        self.chunk_requests.retain(|offset, cr| {
            // Retain network requests, in-flight local Submit reads, and locally
            // buffered writes until their respective completion event arrives.
            if matches!(
                cr.request_state,
                ChunkRequestState::Requested(..)
                    | ChunkRequestState::AwaitingDurability(..)
                    | ChunkRequestState::LocalSubmitRead { .. }
            ) {
                return true;
            }

            // Drop once the offset is no longer Entropy (stored as Data, or invalidated).
            if !matches!(
                self.storage_module.get_chunk_type(offset),
                Some(ChunkType::Entropy)
            ) {
                return false;
            }

            // Keep Ready / Delayed / Blocked while still Entropy. Drop Completed.
            !matches!(cr.request_state, ChunkRequestState::Completed)
        });

        let max_chunk_offset = self.get_max_chunk_offset();
        // `prepare_tick` checks the assignment, then drops that lock to read
        // coverage. A reset can store None before this queue fill. Stop the
        // fill; the requests already queued stay until the module is dropped.
        let Some(pa) = self.storage_module.partition_assignment() else {
            return;
        };

        let Some((max_chunk_offset, ledger_head)) = max_chunk_offset else {
            // Still wake any previously-delayed offsets if any exist.
            let due: Vec<_> = self
                .chunk_requests
                .iter()
                .filter_map(|(&offset, request)| match request.request_state {
                    ChunkRequestState::Delayed { retry_at } if retry_at <= now => Some(offset),
                    _ => None,
                })
                .collect();
            let wake_cap = self.free_hot_slots().div_ceil(2);
            self.wake_delayed(due, wake_cap, now);
            tracing::trace!(
                "No chunk requests needed for ledger:{:?} slot_index:{:?}",
                pa.ledger_id,
                pa.slot_index
            );
            return;
        };

        let reverse = self.prioritizes_write_frontier();
        // Answers describe one slot. After a move to another slot of the same
        // ledger they say nothing about the new one. Reset before this tick's
        // scan, even while hints are idle: a move repacks the partition.
        if self.hint_slot != pa.slot_index {
            self.assignee_intervals = AssigneeIntervals::new(HINT_FRONTIER_MARGIN);
            self.hint_slot = pa.slot_index;
            self.hints_idle = false;
            self.local_scan_cursor = initial_scan_cursor(reverse);
            self.cache_drain_cursor = CacheDrainCursor::Start;
        }

        let max_offset = *max_chunk_offset;

        // Drain locally cached chunk bodies that map to migrated `Entropy`
        // placements in this storage module BEFORE waking delayed peer retries
        // or walking the blind `Entropy` scan. This guarantees that cached
        // bodies in `irys_cache_data` flush to disk even when the partition
        // has tens of thousands of fragmented un-uploaded `Entropy` gaps or
        // continuous orphaned headers at the write frontier.
        // When `free_hot_slots() == 0` because the hot queue is filled with
        // peer-blocked `Pending` requests (`local_cache_miss == true`), reserve
        // a bounded displacement budget so locally cached chunks can still be
        // discovered and displace peer-blocked holes without exceeding
        // `max_pending_chunk_requests`.
        // Hot slots are reserved here, while the drained offsets are pushed to
        // the front of `ready_offsets` *after* `max_offset` below so an
        // un-uploaded frontier offset cannot head-of-line block local cache
        // flushes when all peer slots are saturated.
        let max_requests = self.config.data_sync.max_pending_chunk_requests as usize;
        let free_slots = self.free_hot_slots();
        // Term ledgers (`reverse == true`) and any multi-slot Publish config
        // (`max_requests > 1`) use `div_ceil(2)` so local-cache draining cannot
        // be starved at 1 free hot slot; a 1-slot Publish budget keeps `/ 2`
        // to preserve its strict low-to-high scan order.
        let base_budget = if reverse || max_requests > 1 {
            free_slots.div_ceil(2)
        } else {
            free_slots / 2
        };
        let displacement_budget = if free_slots == 0 {
            self.count_evictable_peer_blocked_pending()
                .min(max_requests.div_ceil(4).max(1))
        } else {
            0
        };
        let cache_drain_budget = base_budget.max(displacement_budget);
        let drained_local = if cache_drain_budget > 0 {
            self.drain_local_cache_placements(max_offset, now, cache_drain_budget)
        } else {
            Vec::new()
        };

        // A delayed offset becomes ready only after its monotonic deadline.
        // Peer exclusions and the cache-miss memo are cleared here, at the
        // beginning of a new attempt cycle, never in the same transition that
        // handled a 404. The next pop reads the cache once.
        let due: Vec<_> = self
            .chunk_requests
            .iter()
            .filter_map(|(&offset, request)| match request.request_state {
                ChunkRequestState::Delayed { retry_at } if retry_at <= now => Some(offset),
                _ => None,
            })
            .collect();
        // A wave of offsets that 404 on every peer must not take the whole
        // hot budget, or the entropy scan below never runs and never reaches
        // a range a peer can serve. Retries take at most half of the free
        // slots. The rest stay Delayed, already due, and go first next tick.
        let wake_cap = self.free_hot_slots().div_ceil(2);
        self.wake_delayed(due, wake_cap, now);

        let assignees = self.current_assignees();
        if !self.hints_idle {
            let hint_head = self.hint_head(*max_chunk_offset, ledger_head);
            self.plan_assignee_interval_fetches(&assignees, *max_chunk_offset, hint_head, now);
        }
        // An ingress-proof signer in the peer set can serve offsets no assignee
        // holds. Then the scan skips nothing: those offsets are queued, and
        // dispatch sends them to the signer alone.
        let has_signer = self
            .current_peers
            .iter()
            .any(|peer| !assignees.contains(peer));
        let scan_assignees: &[IrysAddress] = if has_signer { &[] } else { &assignees };

        // Ready and in-flight work share the configured hot-work budget.
        // Delayed and Blocked entries do not consume it, otherwise a sparse
        // prefix could prevent discovery of later Entropy forever.
        let mut requests_to_add = self.free_hot_slots();
        // A full hot budget has nothing new to queue. Do not walk entropy intervals.
        if requests_to_add == 0 {
            if !drained_local.is_empty() {
                self.push_front_offsets(&drained_local);
            }
            return;
        }

        // Term ledgers (especially Submit) are a small write head on a packed
        // entropy tail. A low-to-high Entropy walk spends the hot budget on
        // the prefix, so the newest migrated offset is not even queued — the
        // replica looks one chunk short of the frontier. Enqueue that write
        // head first. The service dispatcher also visits term SMs before
        // Publish so a permanent backlog cannot skip this offset; Publish
        // later copies Submit data and needs Submit replicas on the frontier.
        // `get_chunk_type` sees pending writes; the scan below reads the live
        // interval map only.
        if reverse
            && self.is_entropy(PartitionChunkOffset::from(max_offset))
            && self.enqueue_pending(PartitionChunkOffset::from(max_offset), now, true)
        {
            requests_to_add = requests_to_add.saturating_sub(1);
        }

        // Place locally cached offsets at the absolute front of `ready_offsets`
        // (ahead of `max_offset` and any peer-blocked offset) so `dispatch_next`
        // flushes them to disk even when every peer slot is saturated.
        if !drained_local.is_empty() {
            self.push_front_offsets(&drained_local);
        }
        if requests_to_add == 0 {
            return;
        }

        // Peer `Coverage::Unclaimed` hints only suppress network peer fetching,
        // never locally cached or Submit-held bodies. Reserve a bounded slice
        // of discovery capacity before the peer-claimed scan runs so competing
        // peer-claimed work cannot starve local-source discovery inside
        // unclaimed spans; unused reserved slots flow straight into the
        // ordinary scan below.
        if !scan_assignees.is_empty() {
            let mut local_enqueue_budget = (requests_to_add / 4).max(1);
            let probe_limit = max_requests.min(self.local_cache_run_limit()).max(1);
            self.probe_local_sources_in_unclaimed(
                scan_assignees,
                max_offset,
                now,
                probe_limit,
                &mut local_enqueue_budget,
                &mut requests_to_add,
            );
            if requests_to_add == 0 {
                return;
            }
        }

        // Local Entropy intervals do not distinguish a natural term-ledger gap
        // from a required body that is temporarily unavailable. Keep both
        // unresolved: fair circular discovery plus delayed retries provides
        // eventual reconciliation without falsely marking a 404 synchronized.
        //
        // Term ledgers walk down from the write head (high offsets are live
        // data; low-offset Entropy is often an abandoned upload) and wrap only
        // after that pass. Publish walks low-to-high because older offsets are
        // more likely already replicated on Submit/Publish peers.
        let max_probes = max_requests.saturating_mul(4).max(max_requests);
        let mut probes = 0_usize;
        let mut found_entropy = false;
        let mut scan_stopped = false;
        let cursor = self.scan_cursor.min(max_offset);
        if !reverse {
            self.scan_cursor = cursor;
        }
        for (range_start, range_end) in scan_ranges(cursor, max_offset, reverse) {
            if range_start > range_end {
                continue;
            }
            let budget = max_probes.saturating_sub(probes);
            if budget == 0
                || self.consume_entropy_scan(
                    scan_assignees,
                    range_start,
                    range_end,
                    reverse,
                    budget,
                    max_offset,
                    now,
                    &mut probes,
                    max_probes,
                    &mut requests_to_add,
                    &mut found_entropy,
                )
            {
                scan_stopped = true;
                break;
            }
        }
        self.hints_idle = !scan_stopped && !found_entropy;
    }

    fn wake_delayed(&mut self, mut offsets: Vec<PartitionChunkOffset>, cap: usize, now: Instant) {
        self.sort_in_scan_order(&mut offsets);
        offsets.truncate(cap);
        for offset in offsets {
            if let Some(request) = self.chunk_requests.get_mut(&offset) {
                request.excluded.clear();
                request.clear_local_miss();
                request.deferred_peer_retry_at = None;
                request.set_pending(now);
                self.ready_offsets.push_back(offset);
            }
        }
    }

    /// Returns `(start_offset, tx_start, tx_end)` for every placement of
    /// `commitment` in `self.storage_module` that overlaps `0..=effective_max`
    /// and still has at least one live `ChunkType::Entropy` interval in that
    /// overlap.
    fn entropy_tx_spans_for_commitment(
        &self,
        commitment: DataCommitment,
        effective_max: u32,
    ) -> Vec<(i32, u32, u32)> {
        let Ok(infos) = irys_domain::trace_index_read(irys_domain::DATA_SYNC, || {
            self.storage_module.collect_data_root_infos(commitment)
        }) else {
            return Vec::new();
        };
        if infos.0.is_empty() {
            return Vec::new();
        }
        let chunk_size = self.config.consensus_config().chunk_size.max(1);
        // Deduplicate cross-submodule DataRootInfo entries before interval checks.
        let mut raw_spans: Vec<(i32, u64)> = infos
            .0
            .into_iter()
            .map(|info| (info.start_offset.0, info.data_size))
            .collect();
        raw_spans.sort_unstable();
        raw_spans.dedup();
        let intervals = self.storage_module.label_runs();
        let mut spans = Vec::new();
        for (start_offset, data_size) in raw_spans {
            let chunk_count = data_size.div_ceil(chunk_size);
            if chunk_count == 0 {
                continue;
            }
            let Ok(last_tx_i64) = i64::try_from(chunk_count - 1) else {
                continue;
            };
            let span_start = i64::from(start_offset);
            let Some(span_end) = span_start.checked_add(last_tx_i64) else {
                continue;
            };
            let clamped_start = span_start.max(0);
            let clamped_end = span_end.min(i64::from(effective_max));
            if clamped_start > clamped_end {
                continue;
            }
            let (Ok(p_start), Ok(p_end)) =
                (u32::try_from(clamped_start), u32::try_from(clamped_end))
            else {
                continue;
            };
            let has_entropy = intervals
                .overlapping(ii(
                    PartitionChunkOffset::from(p_start),
                    PartitionChunkOffset::from(p_end),
                ))
                .any(|(_, chunk_type)| *chunk_type == ChunkType::Entropy);
            if !has_entropy {
                continue;
            }
            let (Ok(tx_start), Ok(tx_end)) = (
                u32::try_from(clamped_start - span_start),
                u32::try_from(clamped_end - span_start),
            ) else {
                continue;
            };
            spans.push((start_offset, tx_start, tx_end));
        }
        spans.sort_unstable();
        spans.dedup();
        spans
    }

    /// Count `Pending` requests that already missed local cache and are only
    /// waiting for peer slots. These can be displaced by verified locally cached
    /// offsets when the hot queue is full.
    fn count_evictable_peer_blocked_pending(&self) -> usize {
        self.chunk_requests
            .values()
            .filter(|req| {
                matches!(req.request_state, ChunkRequestState::Pending) && req.local_cache_miss
            })
            .count()
    }

    /// Displace one peer-blocked `Pending` request (`local_cache_miss == true`)
    /// not in `protected` to free a hot slot for a verified locally cached
    /// offset, evicting the lowest-priority offset for the ledger's scan
    /// direction. Returns the evicted offset if a slot was freed.
    fn displace_one_peer_blocked_pending(
        &mut self,
        protected: &HashSet<PartitionChunkOffset>,
    ) -> Option<PartitionChunkOffset> {
        let candidates = self.chunk_requests.iter().filter_map(|(&offset, req)| {
            (matches!(req.request_state, ChunkRequestState::Pending)
                && req.local_cache_miss
                && !protected.contains(&offset))
            .then_some(offset)
        });
        let victim = if self.prioritizes_write_frontier() {
            candidates.min()
        } else {
            candidates.max()
        };
        if let Some(victim) = victim {
            self.chunk_requests.remove(&victim);
        }
        victim
    }

    /// Scans `CachedChunksIndex` subkeys of `commitment` starting at
    /// `(start_tx_offset, start_min_offset)` and collects up to `*budget`
    /// `Entropy` partition offsets ready to be drained from local cache,
    /// bounding total `(tx_offset, placement)` probes to
    /// `MAX_CACHE_DRAIN_ENTRIES_PER_TICK`.
    #[expect(
        clippy::too_many_arguments,
        reason = "internal helper threads bounded cache-drain state across one commitment"
    )]
    fn drain_commitment_cached_offsets(
        &mut self,
        commitment: DataCommitment,
        start_tx_offset: TxChunkOffset,
        start_min_offset: Option<i32>,
        active_spans: &[(i32, u32, u32)],
        now: Instant,
        now_tokio: tokio::time::Instant,
        budget: &mut usize,
        entries_inspected: &mut usize,
        seen_drained: &mut HashSet<PartitionChunkOffset>,
        remove_from_ready: &mut HashSet<PartitionChunkOffset>,
        drained: &mut Vec<PartitionChunkOffset>,
    ) {
        let Some(min_tx_start) = active_spans.iter().map(|&(_, s, _)| s).min() else {
            self.cache_drain_cursor = CacheDrainCursor::AfterCommitment(commitment);
            return;
        };
        let Some(max_tx_end) = active_spans.iter().map(|&(_, _, e)| e).max() else {
            self.cache_drain_cursor = CacheDrainCursor::AfterCommitment(commitment);
            return;
        };
        let seek_tx = u32::from(start_tx_offset).max(min_tx_start);
        if seek_tx > max_tx_end {
            self.cache_drain_cursor = CacheDrainCursor::AfterCommitment(commitment);
            return;
        }
        let entry_budget = MAX_CACHE_DRAIN_ENTRIES_PER_TICK.saturating_sub(*entries_inspected);
        if entry_budget == 0 {
            self.cache_drain_cursor = CacheDrainCursor::AtOffset {
                commitment,
                next_tx_offset: TxChunkOffset::from(seek_tx),
                next_start_offset: if seek_tx == u32::from(start_tx_offset) {
                    start_min_offset
                } else {
                    None
                },
            };
            return;
        }

        let Ok((tx_offsets, exhausted_root)) = self.db.view_cache_eyre(|tx| {
            let mut cursor = tx.cursor_dup_read::<CachedChunksIndex>()?;
            let mut tx_offsets = Vec::new();
            let mut exhausted = false;
            let mut entry_opt = cursor.seek_by_key_subkey(commitment, seek_tx)?;
            while let Some(ref entry) = entry_opt {
                if u32::from(entry.index) > max_tx_end {
                    exhausted = true;
                    break;
                }
                tx_offsets.push(entry.index);
                if tx_offsets.len() >= entry_budget {
                    break;
                }
                entry_opt = cursor.next_dup()?.map(|(_, e)| e);
            }
            if entry_opt.is_none() {
                exhausted = true;
            }
            Ok((tx_offsets, exhausted))
        }) else {
            self.cache_drain_cursor = CacheDrainCursor::AfterCommitment(commitment);
            return;
        };

        for tx_offset in &tx_offsets {
            let raw_tx = u32::from(*tx_offset);
            let min_start = if *tx_offset == start_tx_offset {
                start_min_offset
            } else {
                None
            };
            for &(start_offset, tx_start, tx_end) in active_spans
                .iter()
                .filter(|&&(s, _, _)| min_start.is_none_or(|min| s >= min))
            {
                if *entries_inspected >= MAX_CACHE_DRAIN_ENTRIES_PER_TICK {
                    self.cache_drain_cursor = CacheDrainCursor::AtOffset {
                        commitment,
                        next_tx_offset: *tx_offset,
                        next_start_offset: Some(start_offset),
                    };
                    return;
                }
                *entries_inspected = entries_inspected.saturating_add(1);
                if raw_tx < tx_start || raw_tx > tx_end {
                    continue;
                }
                let Ok(p_raw) = u32::try_from(i64::from(start_offset) + i64::from(raw_tx)) else {
                    continue;
                };
                let p_off = PartitionChunkOffset::from(p_raw);
                if !self.is_entropy(p_off) || seen_drained.contains(&p_off) {
                    continue;
                }
                enum DrainAction {
                    InsertNew,
                    WakeDelayed {
                        deferred_peer_retry_at: Option<Instant>,
                    },
                    PromotePending,
                }
                let action = match self.chunk_requests.get(&p_off) {
                    None => Some(DrainAction::InsertNew),
                    Some(req) => {
                        let cooling = req
                            .local_miss_retry_at
                            .is_some_and(|retry_at| now_tokio < retry_at);
                        if cooling {
                            None
                        } else if let ChunkRequestState::Delayed { retry_at } = req.request_state {
                            // Preserve `excluded` and `retry_at` when waking
                            // ahead of `retry_at` so the wake only probes local
                            // cache and neither hammers peers nor extends peer
                            // backoff if the cached entry fails.
                            Some(DrainAction::WakeDelayed {
                                deferred_peer_retry_at: (retry_at > now).then_some(retry_at),
                            })
                        } else if matches!(req.request_state, ChunkRequestState::Pending) {
                            Some(DrainAction::PromotePending)
                        } else {
                            None
                        }
                    }
                };
                let Some(action) = action else {
                    continue;
                };
                if *budget == 0 {
                    // Resume right at this `(tx_offset, start_offset)` on the next tick.
                    self.cache_drain_cursor = CacheDrainCursor::AtOffset {
                        commitment,
                        next_tx_offset: *tx_offset,
                        next_start_offset: Some(start_offset),
                    };
                    return;
                }
                // Inserting a new entry or waking a Delayed entry consumes a hot slot.
                // If the hot budget is full, displace one peer-blocked Pending request.
                if matches!(
                    action,
                    DrainAction::InsertNew | DrainAction::WakeDelayed { .. }
                ) && self.free_hot_slots() == 0
                {
                    let Some(victim) = self.displace_one_peer_blocked_pending(seen_drained) else {
                        *budget = 0;
                        self.cache_drain_cursor = CacheDrainCursor::AtOffset {
                            commitment,
                            next_tx_offset: *tx_offset,
                            next_start_offset: Some(start_offset),
                        };
                        return;
                    };
                    remove_from_ready.insert(victim);
                }
                match action {
                    DrainAction::InsertNew => {
                        self.chunk_requests.insert(
                            p_off,
                            ChunkRequest {
                                excluded: HashSet::new(),
                                request_state: ChunkRequestState::Pending,
                                attempt_count: 0,
                                retry_round: 0,
                                ready_since: now,
                                local_cache_miss: false,
                                local_miss_retry_at: None,
                                body_in_ingress: false,
                                expected_placement: None,
                                deferred_peer_retry_at: None,
                            },
                        );
                    }
                    DrainAction::WakeDelayed {
                        deferred_peer_retry_at,
                    } => {
                        if let Some(req) = self.chunk_requests.get_mut(&p_off) {
                            if deferred_peer_retry_at.is_none() {
                                req.excluded.clear();
                            }
                            req.deferred_peer_retry_at = deferred_peer_retry_at;
                            req.clear_local_miss();
                            req.set_pending(now);
                        }
                    }
                    DrainAction::PromotePending => {
                        if let Some(req) = self.chunk_requests.get_mut(&p_off) {
                            req.clear_local_miss();
                        }
                        remove_from_ready.insert(p_off);
                    }
                }
                seen_drained.insert(p_off);
                drained.push(p_off);
                *budget -= 1;
            }
        }

        if exhausted_root {
            self.cache_drain_cursor = CacheDrainCursor::AfterCommitment(commitment);
        } else if let Some(next_tx) = tx_offsets
            .last()
            .and_then(|last| u32::from(*last).checked_add(1))
        {
            self.cache_drain_cursor = CacheDrainCursor::AtOffset {
                commitment,
                next_tx_offset: TxChunkOffset::from(next_tx),
                next_start_offset: None,
            };
        } else {
            self.cache_drain_cursor = CacheDrainCursor::AfterCommitment(commitment);
        }
    }

    /// Bounded direct local-cache drain: walks `CachedChunksIndex` starting at
    /// `self.cache_drain_cursor`, reserves hot slots in `chunk_requests` for
    /// cached chunks that map to migrated `Entropy` placements in this storage
    /// module, and returns them sorted in scan order so the caller can push
    /// them to the front of `ready_offsets` ahead of frontier / peer-blocked
    /// work.
    fn drain_local_cache_placements(
        &mut self,
        max_offset: u32,
        now: Instant,
        mut budget: usize,
    ) -> Vec<PartitionChunkOffset> {
        let Some(last_valid) = self
            .storage_module
            .partition_chunks()
            .checked_sub(1)
            .map(|v| u32::try_from(v).unwrap_or(u32::MAX))
        else {
            return Vec::new();
        };
        let effective_max = max_offset.min(last_valid);
        let now_tokio = tokio::time::Instant::now();
        let mut entries_inspected = 0_usize;
        let mut seen_drained = HashSet::new();
        let mut remove_from_ready = HashSet::new();
        let mut drained = Vec::new();

        // If we stopped mid-root on the previous tick, finish that root first.
        if let CacheDrainCursor::AtOffset {
            commitment,
            next_tx_offset,
            next_start_offset,
        } = self.cache_drain_cursor
        {
            let active_spans = self.entropy_tx_spans_for_commitment(commitment, effective_max);
            if active_spans.is_empty() {
                self.cache_drain_cursor = CacheDrainCursor::AfterCommitment(commitment);
            } else {
                self.drain_commitment_cached_offsets(
                    commitment,
                    next_tx_offset,
                    next_start_offset,
                    &active_spans,
                    now,
                    now_tokio,
                    &mut budget,
                    &mut entries_inspected,
                    &mut seen_drained,
                    &mut remove_from_ready,
                    &mut drained,
                );
            }
        }

        if budget > 0
            && entries_inspected < MAX_CACHE_DRAIN_ENTRIES_PER_TICK
            && !matches!(self.cache_drain_cursor, CacheDrainCursor::AtOffset { .. })
        {
            let start_cursor = self.cache_drain_cursor;
            let Ok((commitments, reached_end)) = self.db.view_cache_eyre(|tx| {
                let mut cursor = tx.cursor_dup_read::<CachedChunksIndex>()?;
                let mut current = match start_cursor {
                    CacheDrainCursor::Start => cursor.first()?,
                    CacheDrainCursor::AfterCommitment(prev) => match cursor.seek(prev)? {
                        Some((key, _)) if key == prev => cursor.next_no_dup()?,
                        other => other,
                    },
                    CacheDrainCursor::AtOffset { .. } => unreachable!(),
                };
                let mut keys = Vec::with_capacity(MAX_CACHE_DRAIN_ROOTS_PER_TICK);
                while let Some((key, _)) = current {
                    keys.push(key);
                    if keys.len() >= MAX_CACHE_DRAIN_ROOTS_PER_TICK {
                        break;
                    }
                    current = cursor.next_no_dup()?;
                }
                let reached_end = current.is_none();
                Ok((keys, reached_end))
            }) else {
                if !remove_from_ready.is_empty() {
                    self.ready_offsets
                        .retain(|offset| !remove_from_ready.contains(offset));
                }
                if !drained.is_empty() {
                    self.sort_in_scan_order(&mut drained);
                }
                return drained;
            };

            let mut processed_all = true;
            for commitment in commitments {
                if budget == 0 || entries_inspected >= MAX_CACHE_DRAIN_ENTRIES_PER_TICK {
                    processed_all = false;
                    break;
                }
                let active_spans = self.entropy_tx_spans_for_commitment(commitment, effective_max);
                if active_spans.is_empty() {
                    self.cache_drain_cursor = CacheDrainCursor::AfterCommitment(commitment);
                    continue;
                }
                self.drain_commitment_cached_offsets(
                    commitment,
                    TxChunkOffset::from(0),
                    None,
                    &active_spans,
                    now,
                    now_tokio,
                    &mut budget,
                    &mut entries_inspected,
                    &mut seen_drained,
                    &mut remove_from_ready,
                    &mut drained,
                );
                if matches!(self.cache_drain_cursor, CacheDrainCursor::AtOffset { .. }) {
                    processed_all = false;
                    break;
                }
            }
            if processed_all && reached_end {
                self.cache_drain_cursor = CacheDrainCursor::Start;
            }
        }

        // Remove promoted and displaced offsets from `ready_offsets` so
        // repeated ticks never accumulate duplicates or stale evicted entries.
        if !remove_from_ready.is_empty() {
            self.ready_offsets
                .retain(|offset| !remove_from_ready.contains(offset));
        }

        if !drained.is_empty() {
            debug!(
                ledger_id = self.ledger_id,
                drained.count = drained.len(),
                "data sync drained locally cached offsets ahead of entropy scan"
            );
            self.sort_in_scan_order(&mut drained);
        }
        drained
    }

    fn local_available_offsets(
        &self,
        slice_start: u32,
        slice_end: u32,
        submit_modules: &[Arc<StorageModule>],
    ) -> Vec<PartitionChunkOffset> {
        let Ok(placements) = self.trace_placements(
            PartitionChunkOffset::from(slice_start),
            PartitionChunkOffset::from(slice_end),
        ) else {
            return Vec::new();
        };
        let candidates: Vec<_> = placements
            .into_iter()
            .enumerate()
            .filter_map(|(idx, placement)| {
                let (data_commitment, _, tx_offset, _) = placement?;
                let offset =
                    PartitionChunkOffset::from(slice_start + u32::try_from(idx).unwrap_or(0));
                (!self.chunk_requests.contains_key(&offset)).then_some((
                    offset,
                    data_commitment,
                    tx_offset,
                ))
            })
            .collect();
        if candidates.is_empty() {
            return Vec::new();
        }
        let cache_hits = self
            .db
            .view_cache_eyre(|tx| {
                candidates
                    .iter()
                    .map(|&(_, data_commitment, tx_offset)| {
                        Ok(
                            cached_chunk_by_chunk_offset(tx, data_commitment, tx_offset)?
                                .is_some_and(|(_, chunk)| chunk.chunk.is_some()),
                        )
                    })
                    .collect::<eyre::Result<Vec<bool>>>()
            })
            .unwrap_or_else(|_| vec![false; candidates.len()]);
        let mut local_offsets: Vec<_> = candidates
            .into_iter()
            .zip(cache_hits)
            .filter_map(|((offset, data_commitment, tx_offset), in_cache)| {
                let in_submit = !in_cache
                    && submit_modules.iter().any(|sm| {
                        irys_domain::trace_index_read(irys_domain::DATA_SYNC, || {
                            sm.partition_offsets_for_commitment_chunk(data_commitment, tx_offset)
                        })
                        .ok()
                        .flatten()
                        .is_some_and(|places| {
                            places.iter().any(|&p| sm.is_data_chunk_durable_at(p))
                        })
                    });
                (in_cache || in_submit).then_some(offset)
            })
            .collect();
        self.sort_in_scan_order(&mut local_offsets);
        local_offsets
    }

    /// Bounded local-source discovery inside `Coverage::Unclaimed` segments.
    ///
    /// Inspects at most `probe_limit` unclaimed offsets per tick and enqueues
    /// at most `enqueue_budget` locally available offsets using a separate
    /// cursor so negative peer hints cannot hide chunks already present in the
    /// main-DB chunk cache or durable local Submit replicas.
    fn probe_local_sources_in_unclaimed(
        &mut self,
        assignees: &[IrysAddress],
        max_offset: u32,
        now: Instant,
        probe_limit: usize,
        enqueue_budget: &mut usize,
        requests_to_add: &mut usize,
    ) {
        let reverse = self.prioritizes_write_frontier();
        if probe_limit == 0 || *enqueue_budget == 0 || *requests_to_add == 0 {
            return;
        }
        let cursor = if reverse {
            self.local_scan_cursor.min(max_offset)
        } else if self.local_scan_cursor > max_offset {
            0
        } else {
            self.local_scan_cursor
        };

        let submit_modules = if self.ledger_id == u32::from(DataLedger::Publish) {
            self.local_submit_modules()
        } else {
            Vec::new()
        };

        let mut remaining = probe_limit;
        let scan_budget = (self.config.data_sync.max_pending_chunk_requests as usize)
            .saturating_mul(4)
            .max(remaining);
        'probe: for (range_start, range_end) in scan_ranges(cursor, max_offset, reverse) {
            if range_start > range_end {
                continue;
            }
            let scan = entropy_scan_runs(
                &self.storage_module,
                range_start,
                range_end,
                reverse,
                scan_budget,
            );
            let mut cursor_advanced_to: Option<u32> = None;
            for (start, end) in scan.runs {
                let mut segments = self.assignee_intervals.segments(assignees, start, end);
                if reverse {
                    segments.reverse();
                }
                for (seg_start, seg_end, coverage) in segments {
                    if coverage != Coverage::Unclaimed {
                        let edge = if reverse { seg_start } else { seg_end };
                        cursor_advanced_to = Some(edge);
                        self.local_scan_cursor = resume_scan_cursor(edge, max_offset, reverse);
                        continue;
                    }
                    let take = span_len(seg_start, seg_end).min(remaining);
                    let span = u32::try_from(take - 1).unwrap_or(0);
                    let (slice_start, slice_end) = if reverse {
                        (seg_end - span, seg_end)
                    } else {
                        (seg_start, seg_start + span)
                    };
                    let edge = if reverse { slice_start } else { slice_end };
                    cursor_advanced_to = Some(edge);
                    self.local_scan_cursor = resume_scan_cursor(edge, max_offset, reverse);
                    remaining = remaining.saturating_sub(take);

                    for offset in
                        self.local_available_offsets(slice_start, slice_end, &submit_modules)
                    {
                        if *enqueue_budget == 0 || *requests_to_add == 0 {
                            // Resume right at the first unqueued local hit on the next tick.
                            self.local_scan_cursor = offset.0;
                            break 'probe;
                        }
                        if self.enqueue_pending(offset, now, false) {
                            *enqueue_budget -= 1;
                            *requests_to_add -= 1;
                        }
                    }
                    if remaining == 0 {
                        break 'probe;
                    }
                }
            }
            if scan.interval_budget_spent
                && let Some(edge) = scan.visited_edge
            {
                self.local_scan_cursor = resume_scan_cursor(edge, max_offset, reverse);
                break 'probe;
            }
            if let Some(edge) = cursor_advanced_to {
                let finished_range = if reverse {
                    edge <= range_start
                } else {
                    edge >= range_end
                };
                if !finished_range {
                    break 'probe;
                }
            } else if let Some(edge) = scan.visited_edge {
                // Range had only non-entropy intervals; advance past them.
                self.local_scan_cursor = resume_scan_cursor(edge, max_offset, reverse);
            }
        }
    }

    /// Walk one query window. Returns true when this tick must stop.
    ///
    /// Entropy offsets advance `scan_cursor` directly as they are visited.
    /// A window of non-entropy intervals never enters that path, so when the
    /// interval budget is spent the cursor jumps past the window. The wrap
    /// range then waits for the next tick. A chunk-budget clip does not jump:
    /// the returned run is only a prefix of its interval.
    #[expect(
        clippy::too_many_arguments,
        reason = "internal scan helper passes scan state directly"
    )]
    fn consume_entropy_scan(
        &mut self,
        assignees: &[IrysAddress],
        range_start: u32,
        range_end: u32,
        reverse: bool,
        budget: usize,
        max_offset: u32,
        now: Instant,
        probes: &mut usize,
        max_probes: usize,
        requests_to_add: &mut usize,
        found_entropy: &mut bool,
    ) -> bool {
        let scan = entropy_scan_runs(
            &self.storage_module,
            range_start,
            range_end,
            reverse,
            budget,
        );
        *found_entropy |= !scan.runs.is_empty();
        for (start, end) in scan.runs {
            let mut segments = self.assignee_intervals.segments(assignees, start, end);
            if reverse {
                segments.reverse();
            }
            for (segment_start, segment_end, coverage) in segments {
                if coverage == Coverage::Unclaimed {
                    // Move past an Entropy span every assignee answered without,
                    // counting each skipped offset as a probe.
                    let span = span_len(segment_start, segment_end);
                    *probes = probes.saturating_add(span);
                    self.scan_cursor = resume_scan_cursor(
                        if reverse { segment_start } else { segment_end },
                        max_offset,
                        reverse,
                    );
                    metrics::record_data_sync_hint_skipped(self.ledger_id, span as u64);
                    if *probes >= max_probes {
                        return true;
                    }
                    continue;
                }
                for step in 0..=segment_end - segment_start {
                    let interval_step = if reverse {
                        segment_end - step
                    } else {
                        segment_start + step
                    };
                    *probes += 1;
                    self.scan_cursor = resume_scan_cursor(interval_step, max_offset, reverse);
                    // The scan reads the live interval map. Pending Data is still Entropy
                    // there until the write is synced, so confirm the point before enqueue.
                    if self.is_entropy(PartitionChunkOffset::from(interval_step))
                        && self.enqueue_pending(
                            PartitionChunkOffset::from(interval_step),
                            now,
                            false,
                        )
                    {
                        *requests_to_add = requests_to_add.saturating_sub(1);
                        if *requests_to_add == 0 {
                            return true;
                        }
                    }
                    if *probes >= max_probes {
                        return true;
                    }
                }
            }
        }
        if scan.interval_budget_spent
            && let Some(edge) = scan.visited_edge
        {
            self.scan_cursor = resume_scan_cursor(edge, max_offset, reverse);
            return true;
        }
        false
    }

    /// The write head as interval hints see it. Hints stop
    /// [`HINT_FRONTIER_MARGIN`] below it, because a peer's map lags chunks
    /// that are still migrating. A partition the ledger has filled has no such
    /// chunks, so its hints reach its last offset.
    fn hint_head(&self, max_offset: u32, ledger_head: LedgerChunkOffset) -> u32 {
        let head_inside = self
            .storage_module
            .get_storage_module_ledger_offsets()
            .ok()
            .is_none_or(|range| range.end() > ledger_head);
        if head_inside {
            max_offset
        } else {
            max_offset.saturating_add(HINT_FRONTIER_MARGIN)
        }
    }

    /// Peers in the current set that are assigned this ledger slot. Only their
    /// interval answers decide what the scan may skip.
    fn current_assignees(&self) -> Vec<IrysAddress> {
        let slot_index = self.slot_index();
        let Ok(peers) = self.active_sync_peers.read() else {
            return Vec::new();
        };
        self.current_peers
            .iter()
            .copied()
            .filter(|address| {
                peers
                    .get(address)
                    .is_some_and(|peer| peer.is_assigned_to(self.ledger_id, slot_index))
            })
            .collect()
    }

    /// Start the interval fetches that are due. Each answer comes back as
    /// [`DataSyncServiceMessage::AssigneeIntervalsFetched`].
    fn plan_assignee_interval_fetches(
        &mut self,
        assignees: &[IrysAddress],
        max_offset: u32,
        hint_head: u32,
        now: Instant,
    ) {
        let Some(slot_index) = self.slot_index() else {
            return;
        };
        let reverse = self.prioritizes_write_frontier();
        let planned = self.assignee_intervals.plan_fetches(
            assignees,
            self.scan_cursor,
            max_offset,
            reverse,
            now,
        );
        for fetch in planned {
            let api = self
                .active_sync_peers
                .read()
                .ok()
                .and_then(|peers| peers.get(&fetch.peer).map(|peer| peer.peer_address.api));
            let Some(api) = api else {
                self.assignee_intervals.on_fetched(
                    fetch,
                    hint_head,
                    Err(ChunkFetchError::NetworkError {
                        message: "peer left the peer set".to_string(),
                    }),
                    now,
                );
                continue;
            };
            let fetcher = Arc::clone(&self.chunk_fetcher);
            let tx = self.service_senders.data_sync.clone();
            let storage_module_id = self.storage_module.id;
            self.runtime_handle.spawn(
                async move {
                    let result = assignee_intervals::fetch_window(
                        &*fetcher,
                        slot_index,
                        fetch.start,
                        fetch.end,
                        api,
                        HINT_PAGE_TIMEOUT,
                    )
                    .await;
                    let _ = tx.send_traced(DataSyncServiceMessage::AssigneeIntervalsFetched {
                        storage_module_id,
                        fetch,
                        head: hint_head,
                        result,
                    });
                }
                .instrument(tracing::Span::current()),
            );
        }
    }

    /// An assignee's interval answer arrived.
    pub fn on_assignee_intervals(
        &mut self,
        fetch: WindowFetch,
        head: u32,
        result: Result<DataIntervalsPage, ChunkFetchError>,
    ) {
        match &result {
            Ok(page) => debug!(
                peer.address = %fetch.peer,
                window.start = fetch.start,
                window.end = fetch.end,
                intervals = page.intervals.len(),
                coverage = ?page.coverage,
                "data sync assignee intervals"
            ),
            Err(error) => debug!(
                peer.address = %fetch.peer,
                window.start = fetch.start,
                window.end = fetch.end,
                error = %error,
                "data sync assignee intervals unavailable; probing per offset"
            ),
        }
        self.assignee_intervals
            .on_fetched(fetch, head, result, Instant::now());
    }

    /// Submit / OneYear / ThirtyDay: prefer the migrated write head. Publish
    /// keeps the existing low-to-high walk so a large permanent backlog still
    /// fills from the start of the slot. The service dispatcher also visits
    /// these orchestrators before Publish so Submit replicas stay on the
    /// frontier and Publish has many sources to copy from.
    pub(crate) fn prioritizes_write_frontier(&self) -> bool {
        Self::ledger_prioritizes_write_frontier(self.ledger_id)
    }

    fn ledger_prioritizes_write_frontier(ledger_id: u32) -> bool {
        matches!(
            DataLedger::try_from(ledger_id),
            Ok(DataLedger::Submit | DataLedger::OneYear | DataLedger::ThirtyDay)
        )
    }

    /// Insert `offset` as Pending if it is not already tracked. `at_front`
    /// places it at the dispatch head (term-ledger write head); otherwise it
    /// joins the FIFO tail.
    fn enqueue_pending(
        &mut self,
        chunk_offset: PartitionChunkOffset,
        now: Instant,
        at_front: bool,
    ) -> bool {
        let hash_map::Entry::Vacant(entry) = self.chunk_requests.entry(chunk_offset) else {
            return false;
        };
        entry.insert(ChunkRequest {
            excluded: HashSet::new(),
            request_state: ChunkRequestState::Pending,
            attempt_count: 0,
            retry_round: 0,
            ready_since: now,
            local_cache_miss: false,
            local_miss_retry_at: None,
            body_in_ingress: false,
            expected_placement: None,
            deferred_peer_retry_at: None,
        });
        if at_front {
            self.ready_offsets.push_front(chunk_offset);
        } else {
            self.ready_offsets.push_back(chunk_offset);
        }
        true
    }

    /// Dispatch at most one ready offset. Returning `false` lets the service
    /// stop the current round when this storage module cannot make progress.
    #[tracing::instrument(skip_all)]
    pub fn dispatch_next(&mut self) -> bool {
        // Queued root-addressed requests also wait for canonical slot geometry.
        if self
            .storage_module
            .get_storage_module_ledger_offsets()
            .is_err()
        {
            return false;
        }
        if self.should_throttle_requests() {
            debug!("Throttling chunk requests due to storage throughput");
            return false;
        }

        // Offsets this call may set aside because no peer they may use has a
        // free slot. Bounded by the queue so a call cannot spin.
        let mut set_aside_budget = self.ready_offsets.len();
        while let Some(chunk_offset) = self.ready_offsets.pop_front() {
            let now_tokio = tokio::time::Instant::now();
            let Some((all_peers_exhausted, cache_miss)) =
                self.chunk_requests.get_mut(&chunk_offset).and_then(|req| {
                    if !matches!(req.request_state, ChunkRequestState::Pending) {
                        return None;
                    }
                    req.clear_expired_local_miss(now_tokio);
                    // Peer churn must not let exclusion bookkeeping grow without bound.
                    req.excluded
                        .retain(|peer| self.current_peers.contains(peer));
                    // An assignee that answered without this offset is not asked for it.
                    let exhausted = !self.current_peers.is_empty()
                        && self.current_peers.iter().all(|peer| {
                            req.excluded.contains(peer)
                                || self.assignee_intervals.excludes(peer, chunk_offset.0)
                        });
                    Some((exhausted, req.local_cache_miss))
                })
            else {
                continue;
            };

            // The cache is tried before peer selection. A node that already
            // holds the body must write it even when every peer is exhausted
            // or none is connected. A recorded miss skips this until the
            // request is dropped.
            if !cache_miss {
                // Index read, cache read, and hash run on this actor. Stop the
                // tick at the cap and put the offset back. The next tick starts
                // the count at zero. A cap of zero is one lookup, so the offset
                // cannot sit at the front forever.
                if self.cache_lookups_this_tick >= self.local_cache_lookup_limit() {
                    self.ready_offsets.push_front(chunk_offset);
                    return false;
                }
                self.cache_lookups_this_tick = self.cache_lookups_this_tick.saturating_add(1);
                match self.try_local_cache(chunk_offset) {
                    LocalCacheStep::Done => return true,
                    LocalCacheStep::Stop => return false,
                    LocalCacheStep::Miss => {}
                }
            }

            if all_peers_exhausted {
                let now = Instant::now();
                if let Some(orig_retry_at) = self
                    .chunk_requests
                    .get_mut(&chunk_offset)
                    .and_then(|req| req.deferred_peer_retry_at.take())
                {
                    if orig_retry_at > now {
                        // Early local-cache wake missed while peer backoff was
                        // still active: restore the original deadline without
                        // extending backoff and cool local-cache wakes until
                        // `orig_retry_at` so a broken cached row does not spin.
                        if let Some(req) = self.chunk_requests.get_mut(&chunk_offset) {
                            req.request_state = ChunkRequestState::Delayed {
                                retry_at: orig_retry_at,
                            };
                            let remaining = orig_retry_at.saturating_duration_since(now);
                            req.local_miss_retry_at = Some(tokio::time::Instant::now() + remaining);
                        }
                        self.trim_delayed_requests();
                        continue;
                    }
                    // The original peer-retry deadline has now elapsed: clear
                    // exclusions and proceed to peer selection.
                    if let Some(req) = self.chunk_requests.get_mut(&chunk_offset) {
                        req.excluded.clear();
                    }
                } else {
                    metrics::record_data_sync_peers_exhausted(self.ledger_id);
                    self.delay_request(chunk_offset, now);
                    continue;
                }
            }

            let peer_address = self.chunk_requests.get(&chunk_offset).and_then(|req| {
                self.find_best_peer(|peer| {
                    !req.excluded.contains(peer)
                        && !self.assignee_intervals.excludes(peer, chunk_offset.0)
                })
            });
            let Some(peer_address) = peer_address else {
                if self.current_peers.is_empty() {
                    // Peerless node: move unresolved local misses out of the
                    // hot budget into Delayed while cooling down so they cannot
                    // saturate `max_pending_chunk_requests` and starve
                    // discovery of later locally available chunks.
                    self.delay_peerless_local_miss(chunk_offset, Instant::now());
                    continue;
                }
                if set_aside_budget == 0 || self.find_best_peer(|_| true).is_none() {
                    // No peer has a free slot. Keep this offset's place at the
                    // head; the next released slot or tick takes it.
                    self.ready_offsets.push_front(chunk_offset);
                    return false;
                }
                // A peer has a free slot, but not one this offset may use, for
                // example only a busy signer can serve it. Later offsets may use
                // that slot. This one waits at the tail.
                set_aside_budget -= 1;
                self.ready_offsets.push_back(chunk_offset);
                continue;
            };

            match self.dispatch_chunk_request(chunk_offset, peer_address) {
                DispatchStart::Started => return true,
                DispatchStart::Skip => {}
                // The offset was put back and the same peer is still
                // selectable. Another pop this round would spin.
                DispatchStart::Stop => return false,
            }
        }

        false
    }

    /// Lookups allowed in this tick. At least one, so a zero config still
    /// makes progress instead of requeuing the same offset every pop.
    fn local_cache_lookup_limit(&self) -> u32 {
        u32::try_from(self.config.data_sync.max_local_cache_hits_per_tick)
            .unwrap_or(u32::MAX)
            .max(1)
    }

    /// How many contiguous offsets one local-cache read may cover.
    /// Matches the ingress sweep so one enqueue is one disk span.
    fn local_cache_run_limit(&self) -> usize {
        let chunk = self.config.consensus_config().chunk_size.max(1);
        let sweep = self.config.storage.entropy_sweep_max_bytes.max(chunk);
        usize::try_from(sweep / chunk).unwrap_or(1).max(1)
    }

    /// `start` is already popped and Pending. Append following Pending offsets
    /// that continue the run, are not cache-miss memoized, and sit at the queue
    /// head. Stale non-pending heads are dropped, same as [`Self::dispatch_next`].
    ///
    /// Term ledgers queue offsets high to low, so a run may descend. The first
    /// appended offset fixes the direction for the rest of the run.
    fn take_local_cache_run(&mut self, start: PartitionChunkOffset) -> Vec<PartitionChunkOffset> {
        let mut run = vec![start];
        let mut descending = None;
        let limit = self.local_cache_run_limit();
        let now_tokio = tokio::time::Instant::now();
        while run.len() < limit {
            let Some(last) = run.last().copied() else {
                break;
            };
            let Some(&front) = self.ready_offsets.front() else {
                break;
            };
            let (pending, cache_miss) = {
                let Some(request) = self.chunk_requests.get_mut(&front) else {
                    self.ready_offsets.pop_front();
                    continue;
                };
                request.clear_expired_local_miss(now_tokio);
                (
                    matches!(request.request_state, ChunkRequestState::Pending),
                    request.local_cache_miss,
                )
            };
            if !pending {
                self.ready_offsets.pop_front();
                continue;
            }
            let up = last.0.checked_add(1) == Some(front.0);
            let down = last.0.checked_sub(1) == Some(front.0);
            let continues = match descending {
                None => up || down,
                Some(true) => down,
                Some(false) => up,
            };
            if !continues || cache_miss {
                break;
            }
            descending.get_or_insert(down);
            self.ready_offsets.pop_front();
            run.push(front);
        }
        run
    }

    fn push_front_offsets(&mut self, offsets: &[PartitionChunkOffset]) {
        for offset in offsets.iter().rev() {
            self.ready_offsets.push_front(*offset);
        }
    }

    fn memo_local_cache_miss(&mut self, offset: PartitionChunkOffset, with_cooldown: bool) {
        if let Some(request) = self.chunk_requests.get_mut(&offset) {
            request.local_cache_miss = true;
            request.local_miss_retry_at =
                with_cooldown.then(|| tokio::time::Instant::now() + LOCAL_MISS_RETRY_DELAY);
        }
    }

    /// Offsets in Pending, Requested, LocalSubmitRead, or AwaitingDurability.
    ///
    /// Delayed and Blocked stay out of this count.
    fn hot_request_count(&self) -> usize {
        self.chunk_requests
            .values()
            .filter(|request| {
                matches!(
                    request.request_state,
                    ChunkRequestState::Pending
                        | ChunkRequestState::Requested(..)
                        | ChunkRequestState::LocalSubmitRead { .. }
                        | ChunkRequestState::AwaitingDurability(..)
                )
            })
            .count()
    }

    pub(crate) fn free_hot_slots(&self) -> usize {
        (self.config.data_sync.max_pending_chunk_requests as usize)
            .saturating_sub(self.hot_request_count())
    }

    /// Storage-module indexes for a newly migrated block are now durable.
    ///
    /// Clears stale `local_cache_miss` memos from pre-migration scans (when
    /// placements were not yet written) and re-queues delayed / index-blocked
    /// offsets within fairness caps so locally cached or Submit-held bodies
    /// drain immediately without starving fresh discovery.
    pub(crate) fn on_indexes_migrated(&mut self) {
        let now = Instant::now();
        let now_tokio = tokio::time::Instant::now();
        let mut delayed = Vec::new();
        for (&offset, request) in &mut self.chunk_requests {
            let local_miss_cooling = request
                .local_miss_retry_at
                .is_some_and(|retry_at| now_tokio < retry_at);
            if matches!(
                request.request_state,
                ChunkRequestState::Delayed { retry_at }
                    if !local_miss_cooling || retry_at <= now
            ) {
                delayed.push(offset);
            }
            if !matches!(
                request.request_state,
                ChunkRequestState::Completed
                    | ChunkRequestState::LocalSubmitRead { .. }
                    | ChunkRequestState::Delayed { .. }
            ) {
                request.clear_local_miss();
            }
        }
        // Leave at least one hot slot free whenever `free_hot_slots() >= 1`
        // so repeated migrations cannot starve fresh discovery behind cooling
        // body misses.
        let wake_cap = self.free_hot_slots() / 2;
        self.wake_delayed(delayed, wake_cap, now);
        // `is_data_root_index_ready_at` is a one-way transition (cannot re-block
        // and starve), so `div_ceil(2)` wakes at least one ready offset even
        // when `free_hot_slots() == 1`. Allow a bounded multiple of probes so
        // an unready prefix cannot mask newly indexed offsets behind it.
        let budget = self.free_hot_slots().div_ceil(2);
        if budget > 0 {
            let max_probes = budget.saturating_mul(super::REARM_PROBE_MULTIPLIER);
            let sm = Arc::clone(&self.storage_module);
            let _ = self.unblock_missing_data_root_index_where(budget, max_probes, |offset| {
                sm.is_data_root_index_ready_at(offset)
            });
        }
    }

    /// Read placements, cached chunk rows, and geometry for a contiguous Pending run.
    fn read_local_cache_run(
        &self,
        start: PartitionChunkOffset,
        run: &[PartitionChunkOffset],
    ) -> Result<
        (
            Vec<Option<ChunkPlacement>>,
            Vec<Option<irys_database::db_cache::CachedChunk>>,
            Geometry,
        ),
        String,
    > {
        let last = *run.last().ok_or_else(|| "empty run".to_string())?;
        let mut placements = self
            .trace_placements(start.min(last), start.max(last))
            .map_err(|e| format!("local cache placement read failed: {e}"))?;
        if placements.len() != run.len() {
            return Err("local cache placement span length mismatch".to_string());
        }
        // The span reads low to high; a descending run needs its placements reversed.
        if last < start {
            placements.reverse();
        }
        let looked_up = self
            .db
            .view_cache_eyre(|tx| {
                placements
                    .iter()
                    .map(|placement| match placement {
                        Some((data_commitment, _, tx_offset, _)) => Ok(
                            cached_chunk_by_chunk_offset(tx, *data_commitment, *tx_offset)?
                                .map(|(_, chunk)| chunk),
                        ),
                        None => Ok(None),
                    })
                    .collect::<eyre::Result<Vec<_>>>()
            })
            .map_err(|e| format!("local cache body read failed: {e}"))?;
        if looked_up.len() != run.len() {
            return Err("local cache row count mismatch".to_string());
        }
        let geometry = self
            .config
            .consensus_config()
            .data_tree_geometry()
            .map_err(|_| "configured data tree geometry is invalid".to_string())?;
        Ok((placements, looked_up, geometry))
    }

    /// Read the main-db chunk cache for `start` and a contiguous Pending run.
    ///
    /// Hits skip ingress (the leaf is already committed) and go to the disk
    /// lane. Misses, including an index row with no body, are memoized.
    /// [`LocalCacheStep::Stop`] means the start offset was requeued after a
    /// write failure so this tick does not spin.
    fn try_local_cache(&mut self, start: PartitionChunkOffset) -> LocalCacheStep {
        let run = self.take_local_cache_run(start);
        let (placements, looked_up, geometry) = match self.read_local_cache_run(start, &run) {
            Ok(data) => data,
            Err(reason) => {
                warn!(chunk.offset = %start, "{reason}");
                metrics::record_data_sync_fetch_by_source("local_cache", "error");
                self.push_front_offsets(&run[1..]);
                debug!(
                    chunk.offset = %start,
                    "local cache lookup failed; falling through to peers"
                );
                return LocalCacheStep::Miss;
            }
        };

        let is_publish = self.ledger_id == u32::from(DataLedger::Publish);
        let peerless = self.current_peers.is_empty();
        let mut hits = Vec::new();
        let mut submit_candidates = Vec::new();
        let mut misses: Vec<(usize, PartitionChunkOffset, &'static str, bool)> = Vec::new();
        let mut blocked_start = false;
        let mut any_blocked = false;
        for (index, offset) in run.iter().copied().enumerate() {
            match (&placements[index], &looked_up[index]) {
                (Some((_, data_root, tx_offset, data_size)), Some(cached))
                    if cached.chunk.is_some() =>
                {
                    match validate_chunk_for_migration(
                        cached.clone(),
                        *data_root,
                        *data_size,
                        *tx_offset,
                        &geometry,
                    ) {
                        Ok(unpacked) => hits.push((offset, unpacked)),
                        Err(error) => {
                            debug!(
                                chunk.offset = %offset,
                                error = %error,
                                "local cache chunk failed migration checks"
                            );
                            if is_publish {
                                submit_candidates.push((index, offset, "invalid"));
                            } else {
                                misses.push((index, offset, "invalid", true));
                            }
                        }
                    }
                }
                (Some(_), _) if is_publish => submit_candidates.push((index, offset, "not_found")),
                (Some(_), _) => misses.push((index, offset, "not_found", true)),
                (None, _) if peerless => {
                    // Unindexed offset on a peerless node: park in Blocked instead
                    // of Delayed with a 2s body-miss cooldown so `on_indexes_migrated`
                    // wakes it immediately once storage_module_service writes the index.
                    if let Some(request) = self.chunk_requests.get_mut(&offset) {
                        request.set_blocked(ChunkBlockReason::MissingDataRootIndex);
                        metrics::record_data_sync_chunk_blocked(
                            ChunkBlockReason::MissingDataRootIndex.as_metric_label(),
                        );
                        any_blocked = true;
                        blocked_start |= index == 0;
                    }
                }
                // Unindexed offset with peers: fall through to peer fetch (keeping
                // `DeliveryRoute::Ingress` missing-index handling), without attaching a
                // 2s body-miss cooldown. If ingress rejects for missing placement while
                // still unindexed, `on_chunk_ingressed` parks it in `Blocked`.
                (None, _) => misses.push((index, offset, "not_found", false)),
            }
        }
        if any_blocked {
            self.trim_blocked_requests();
        }

        // On Publish cache misses, offload durable Submit-replica reads to the
        // blocking pool so disk I/O + entropy unpacking never stall the DataSync
        // actor. Results return via `DataSyncServiceMessage::LocalSubmitReadCompleted`.
        let mut offloaded_start = false;
        let mut deferred_submit_start = false;
        let mut deferred_submit_tail = Vec::new();
        if !submit_candidates.is_empty() {
            let submit_modules = self.local_submit_modules();
            if submit_modules.is_empty() {
                misses.extend(
                    submit_candidates
                        .into_iter()
                        .map(|(idx, off, label)| (idx, off, label, true)),
                );
            } else if self.in_flight_submit_reads.load(Ordering::Acquire)
                >= MAX_IN_FLIGHT_LOCAL_SUBMIT_READS
            {
                for (index, offset, _) in submit_candidates {
                    if index == 0 {
                        deferred_submit_start = true;
                    } else {
                        deferred_submit_tail.push(offset);
                    }
                }
            } else if let Some(pa) = self.storage_module.partition_assignment() {
                let now = Instant::now();
                let batch: Vec<_> = submit_candidates
                    .into_iter()
                    .filter_map(|(index, offset, miss_label)| {
                        let placement = placements[index]?;
                        self.next_local_submit_attempt_id =
                            self.next_local_submit_attempt_id.wrapping_add(1);
                        let attempt_id = self.next_local_submit_attempt_id;
                        if let Some(request) = self.chunk_requests.get_mut(&offset) {
                            request.request_state = ChunkRequestState::LocalSubmitRead {
                                started: now,
                                attempt_id,
                            };
                        }
                        offloaded_start |= index == 0;
                        Some((offset, attempt_id, placement, miss_label))
                    })
                    .collect();
                if !batch.is_empty() {
                    let in_flight_guard =
                        super::ActiveCounterGuard::new(&self.in_flight_submit_reads);
                    let storage_module_id = self.storage_module.id;
                    let data_sync_sender = self.service_senders.data_sync.clone();
                    let span = tracing::Span::current();
                    self.runtime_handle.spawn_blocking(move || {
                        let _entered = span.entered();
                        let results = read_local_submit_batch(&submit_modules, batch, &geometry);
                        // Release the in-flight slot before signaling completion so
                        // `dispatch_after_release()` does not race the cap check.
                        drop(in_flight_guard);
                        let _ = data_sync_sender.send_traced(
                            DataSyncServiceMessage::LocalSubmitReadCompleted {
                                storage_module_id,
                                expected_partition_hash: pa.partition_hash,
                                expected_slot_index: pa.slot_index,
                                results,
                            },
                        );
                    });
                }
            } else {
                misses.extend(
                    submit_candidates
                        .into_iter()
                        .map(|(idx, off, label)| (idx, off, label, true)),
                );
            }
        }

        misses.sort_unstable_by_key(|(idx, _, _, _)| *idx);
        let mut tail_misses = Vec::with_capacity(misses.len() + deferred_submit_tail.len());
        for (index, offset, label, with_cooldown) in misses {
            metrics::record_data_sync_fetch_by_source("local_cache", label);
            self.memo_local_cache_miss(offset, with_cooldown);
            if index > 0 {
                tail_misses.push(offset);
            }
        }
        tail_misses.extend(deferred_submit_tail);

        debug!(
            chunk.offset = %start,
            local_cache.run = run.len(),
            local_cache.hits = hits.len(),
            local_cache.offloaded_submit = offloaded_start,
            "data sync local cache lookup"
        );

        let start_was_hit = hits.iter().any(|(offset, _)| *offset == start);
        let start_accepted = self.publish_cached_bodies(&hits, Some(start));
        self.push_front_offsets(&tail_misses);
        if deferred_submit_start {
            self.ready_offsets.push_front(start);
            LocalCacheStep::Stop
        } else if start_accepted || offloaded_start || blocked_start {
            LocalCacheStep::Done
        } else if start_was_hit {
            LocalCacheStep::Stop
        } else {
            LocalCacheStep::Miss
        }
    }

    fn local_submit_modules(&self) -> Vec<Arc<StorageModule>> {
        let Ok(guard) = self.storage_modules.read() else {
            return Vec::new();
        };
        guard
            .iter()
            .filter(|module| {
                module.partition_assignment().and_then(|pa| pa.ledger_id)
                    == Some(u32::from(DataLedger::Submit))
            })
            .cloned()
            .collect()
    }

    /// Apply results from an offloaded local Submit-replica read batch.
    ///
    /// Re-validates the storage module's live partition assignment and each
    /// offset's live placement before writing so assignment transitions or
    /// reorgs that occurred while `spawn_blocking` ran can never write stale
    /// bodies.
    pub(crate) fn on_local_submit_read_completed(
        &mut self,
        expected_partition_hash: irys_types::H256,
        expected_slot_index: Option<usize>,
        results: Vec<LocalSubmitReadResult>,
    ) {
        let assignment_matches = self
            .storage_module
            .partition_assignment()
            .is_some_and(|pa| {
                pa.ledger_id == Some(self.ledger_id)
                    && pa.partition_hash == expected_partition_hash
                    && pa.slot_index == expected_slot_index
            });
        if !assignment_matches {
            return;
        }

        let now = Instant::now();
        let mut hits = Vec::new();
        for item in results {
            let still_waiting = self.chunk_requests.get(&item.offset).is_some_and(|req| {
                matches!(
                    req.request_state,
                    ChunkRequestState::LocalSubmitRead { attempt_id, .. }
                        if attempt_id == item.attempt_id
                )
            });
            if !still_waiting {
                continue;
            }
            if !self.is_entropy(item.offset) {
                self.chunk_requests.remove(&item.offset);
                continue;
            }

            if let Some(unpacked) = item.chunk {
                let live_placement = self
                    .trace_placements(item.offset, item.offset)
                    .ok()
                    .and_then(|mut span| span.pop().flatten());
                if live_placement == Some(item.expected_placement) {
                    hits.push((item.offset, unpacked));
                } else {
                    // Placement moved under a reorg while the blocking read ran.
                    self.requeue_ready(item.offset, now);
                }
            } else {
                metrics::record_data_sync_fetch_by_source("local_cache", item.miss_label);
                // Always apply bounded monotonic local-miss cooldown (even after
                // local Submit read errors) so persistent local faults immediately
                // fall back to healthy peers instead of re-spawning failing local
                // reads every tick.
                self.memo_local_cache_miss(item.offset, true);
                if self.current_peers.is_empty() {
                    self.delay_peerless_local_miss(item.offset, now);
                } else {
                    self.requeue_ready(item.offset, now);
                }
            }
        }
        self.publish_cached_bodies(&hits, None);
    }

    /// Move a peerless unresolved local miss out of the hot budget into
    /// `Delayed` for [`LOCAL_MISS_RETRY_DELAY`] so cooling misses cannot
    /// starve discovery of later locally available chunks.
    fn delay_peerless_local_miss(&mut self, chunk_offset: PartitionChunkOffset, now: Instant) {
        if let Some(request) = self.chunk_requests.get_mut(&chunk_offset) {
            request.request_state = ChunkRequestState::Delayed {
                retry_at: now + LOCAL_MISS_RETRY_DELAY,
            };
            request.excluded.clear();
            request.deferred_peer_retry_at = None;
        }
        self.trim_delayed_requests();
    }

    /// Enqueue validated cache bodies. Returns true when `watch` was accepted
    /// (left `Pending`). Any refused or unwriteable hit is requeued without memo.
    fn publish_cached_bodies(
        &mut self,
        hits: &[(PartitionChunkOffset, UnpackedChunk)],
        watch: Option<PartitionChunkOffset>,
    ) -> bool {
        if hits.is_empty() {
            return false;
        }
        let now = Instant::now();
        let fail = |this: &mut Self, offset: PartitionChunkOffset, reason: &'static str| {
            this.requeue_ready(offset, now);
            metrics::record_data_sync_fetch_by_source("local_cache", "write_failed");
            metrics::record_data_sync_chunk_write_failed(reason);
        };
        let chunks: Vec<UnpackedChunk> = hits.iter().map(|(_, chunk)| chunk.clone()).collect();
        let items = match self.storage_module.enqueue_ingress_batch(&chunks) {
            Ok(items) => items,
            Err(error) => {
                warn!(error = %error, "local cache ingress enqueue failed");
                let reason = write_error_label(&error);
                for &(offset, _) in hits {
                    fail(self, offset, reason);
                }
                return false;
            }
        };

        let mut watch_accepted = false;
        let mut any_blocked = false;
        for ((offset, chunk), item) in hits.iter().zip(items.iter()) {
            let outcome = super::classify_synced_chunk(&self.storage_module, chunk, *offset, item);
            let accepted = match (self.chunk_requests.get_mut(offset), &outcome) {
                (Some(req), super::DataSyncWriteOutcome::AlreadyDurable) => {
                    req.request_state = ChunkRequestState::Completed;
                    metrics::record_data_sync_chunk_stored();
                    metrics::record_data_sync_fetch_by_source("local_cache", "success");
                    true
                }
                (Some(req), super::DataSyncWriteOutcome::AwaitingDurability) => {
                    req.request_state = ChunkRequestState::AwaitingDurability(now);
                    metrics::record_data_sync_fetch_by_source("local_cache", "success");
                    true
                }
                (Some(req), super::DataSyncWriteOutcome::MissingDataRootIndex) => {
                    req.set_blocked(ChunkBlockReason::MissingDataRootIndex);
                    metrics::record_data_sync_chunk_blocked(
                        ChunkBlockReason::MissingDataRootIndex.as_metric_label(),
                    );
                    metrics::record_data_sync_fetch_by_source("local_cache", "write_failed");
                    any_blocked = true;
                    true
                }
                _ => false,
            };
            if accepted {
                watch_accepted |= watch == Some(*offset);
            } else {
                let reason = match outcome {
                    super::DataSyncWriteOutcome::NoWriteableOffset => "no_writeable_offset",
                    _ => "other",
                };
                fail(self, *offset, reason);
            }
        }
        for &(offset, _) in hits.iter().skip(items.len()) {
            fail(self, offset, "other");
        }
        if any_blocked {
            self.trim_blocked_requests();
        }
        watch_accepted
    }

    /// `jitter_bucket` is the local-cache run length. Offsets in one aligned
    /// bucket share a deadline, so a contiguous hole comes due in one tick and
    /// its retries still form one cache run. Different buckets spread out.
    fn retry_delay(
        chunk_offset: PartitionChunkOffset,
        retry_round: u32,
        jitter_bucket: u64,
    ) -> Duration {
        let exponent = retry_round.saturating_sub(1).min(6);
        let base = RETRY_BACKOFF_INITIAL
            .saturating_mul(1_u32 << exponent)
            .min(RETRY_BACKOFF_MAX);
        // Stable per-bucket jitter avoids synchronized retry waves without a
        // random generator or wall-clock dependency. Keep the capped maximum.
        let jitter_window_ms = (base.as_millis() / 4) as u64;
        let bucket = u64::from(*chunk_offset) / jitter_bucket.max(1);
        let jitter_ms = if jitter_window_ms == 0 {
            0
        } else {
            bucket.wrapping_mul(0x9e37_79b9) % (jitter_window_ms + 1)
        };
        // At the cap, open the window below the maximum. Clamping after the
        // add would put every capped retry on the same deadline, so a full
        // delayed set would return as one wave and fill the hot budget.
        let base =
            base.min(RETRY_BACKOFF_MAX.saturating_sub(Duration::from_millis(jitter_window_ms)));
        base.saturating_add(Duration::from_millis(jitter_ms))
            .min(RETRY_BACKOFF_MAX)
    }

    fn delay_request(&mut self, chunk_offset: PartitionChunkOffset, now: Instant) {
        let jitter_bucket = u64::try_from(self.local_cache_run_limit()).unwrap_or(1);
        let Some(request) = self.chunk_requests.get_mut(&chunk_offset) else {
            return;
        };
        request.retry_round = request.retry_round.saturating_add(1);
        let retry_round = request.retry_round;
        let delay = Self::retry_delay(chunk_offset, retry_round, jitter_bucket);
        request.request_state = ChunkRequestState::Delayed {
            retry_at: now + delay,
        };
        request.deferred_peer_retry_at = None;
        if request.local_cache_miss && request.local_miss_retry_at.is_none() {
            request.local_miss_retry_at =
                Some(tokio::time::Instant::now() + LOCAL_MISS_RETRY_DELAY);
        }
        metrics::record_data_sync_retry_delay(self.ledger_id, delay);
        self.trim_delayed_requests();
    }

    fn trim_blocked_requests(&mut self) {
        let limit = (self.config.data_sync.max_pending_chunk_requests as usize)
            .saturating_mul(BLOCKED_REQUEST_LIMIT_MULTIPLIER)
            .max(1);
        let protected = self
            .prioritizes_write_frontier()
            .then(|| self.get_max_chunk_offset().map(|(offset, _)| offset))
            .flatten();
        let mut blocked: Vec<_> = self
            .chunk_requests
            .iter()
            .filter_map(|(&offset, request)| {
                matches!(request.request_state, ChunkRequestState::Blocked(_)).then_some(offset)
            })
            .collect();
        let excess = blocked.len().saturating_sub(limit);
        if excess == 0 {
            return;
        }
        blocked.retain(|offset| Some(*offset) != protected);
        blocked.sort_unstable_by(|a, b| b.cmp(a));
        for offset in blocked.into_iter().take(excess) {
            self.chunk_requests.remove(&offset);
        }
    }

    fn trim_delayed_requests(&mut self) {
        let limit = (self.config.data_sync.max_pending_chunk_requests as usize)
            .saturating_mul(DELAYED_REQUEST_LIMIT_MULTIPLIER)
            .max(1);
        let mut delayed: Vec<_> = self
            .chunk_requests
            .iter()
            .filter_map(|(&offset, request)| match request.request_state {
                ChunkRequestState::Delayed { retry_at } => Some((retry_at, offset)),
                _ => None,
            })
            .collect();
        let excess = delayed.len().saturating_sub(limit);
        if excess == 0 {
            return;
        }
        delayed.sort_unstable_by_key(|(retry_at, _)| *retry_at);
        for (_, offset) in delayed.into_iter().take(excess) {
            self.chunk_requests.remove(&offset);
        }
    }

    #[tracing::instrument(level = "trace", skip_all)]
    fn should_throttle_requests(&self) -> bool {
        let storage_throughput = self.storage_module.write_throughput_bps();
        let target_throughput = self.config.data_sync.max_storage_throughput_bps;
        let storage_capacity_remaining = target_throughput.saturating_sub(storage_throughput);

        let should_throttle = storage_capacity_remaining < (target_throughput / 10);

        debug!(
            "Throttle check: throughput={} target={} remaining={} throttle={}",
            storage_throughput, target_throughput, storage_capacity_remaining, should_throttle
        );

        // If we're within 10% of target_throughput, throttle this orchestrator
        should_throttle
    }

    #[tracing::instrument(skip_all)]
    pub fn get_max_chunk_offset(&self) -> Option<(PartitionChunkOffset, LedgerChunkOffset)> {
        // The assignment can be cleared before SyncPartitions drops this orchestrator.
        let ledger_range = self
            .storage_module
            .get_storage_module_ledger_offsets()
            .ok()?;

        // Only download migrated chunks from other peers.
        let max_chunk_offset = {
            let tree = self.block_tree.read();
            let (canonical, _) = tree.get_canonical_chain();
            let depth = self.config.consensus_config().block_migration_depth as usize;
            let block = canonical
                .len()
                .checked_sub(depth)
                .map(|i| canonical[i].header())?;
            match tree
                .consensus_config()
                .hardforks
                .classify_data_ledger(block, self.ledger_id)
            {
                DataLedgerLookup::Present(dl) if dl.total_chunks > 0 => dl.total_chunks - 1,
                DataLedgerLookup::Present(_) => return None,
                // A migrated block predating this ledger's activation legitimately has no entry.
                DataLedgerLookup::ExpectedAbsent => {
                    debug!(
                        ledger_id = self.ledger_id,
                        block_height = block.height,
                        "migrated block predates this ledger's activation; nothing to sync yet"
                    );
                    return None;
                }
                // Defense-in-depth: degrade to None rather than aborting the task.
                DataLedgerLookup::UnexpectedAbsent => {
                    warn!(
                        ledger_id = self.ledger_id,
                        block_height = block.height,
                        "data ledger missing from migrated block where consensus expects it; nothing to sync"
                    );
                    return None;
                }
            }
        };

        // Partition range starts after max_chunk_offset (can happen at chain head).
        if ledger_range.start() > max_chunk_offset.into() {
            return None;
        }
        let effective_end = max_chunk_offset.min(u64::from(ledger_range.end()));
        let part_relative = effective_end.saturating_sub(u64::from(ledger_range.start())) as u32;
        Some((
            PartitionChunkOffset::from(part_relative),
            LedgerChunkOffset::from(max_chunk_offset),
        ))
    }

    fn find_best_peer(&self, mut allowed: impl FnMut(&IrysAddress) -> bool) -> Option<IrysAddress> {
        let peers = self.active_sync_peers.read().ok()?;
        let slot_index = self.slot_index();
        // Prefer assigned replicas for the common path; promote ingress-proof
        // signers (no matching ledger/slot assignment) only after assignees are
        // exhausted or excluded (e.g. residual empty×empty 404 loop).
        // Then: health score, then available concurrency (first peer wins ties).
        let score = |pm: &PeerBandwidthManager| {
            (
                pm.is_assigned_to(self.ledger_id, slot_index),
                pm.stats.health_score(),
                pm.stats.available_concurrency(),
            )
        };
        self.current_peers
            .iter()
            .filter(|addr| allowed(addr))
            .filter_map(|addr| peers.get(addr))
            .filter(|pm| pm.stats.available_concurrency() > 0)
            .reduce(|best, cand| {
                if score(cand)
                    .partial_cmp(&score(best))
                    .is_some_and(std::cmp::Ordering::is_gt)
                {
                    cand
                } else {
                    best
                }
            })
            .map(|pm| pm.miner_address)
    }

    fn resolve_signer_fetch_mode(
        &self,
        chunk_offset: PartitionChunkOffset,
        peer_addr: IrysAddress,
        expected_placement: Option<ExpectedPlacement>,
    ) -> Option<FetchMode> {
        // The placement captured at dispatch names the request, so the
        // peer serves this commitment and not another size of the root.
        let Ok(geometry) = self.config.consensus_config().data_tree_geometry() else {
            warn!(
                chunk.offset = %chunk_offset,
                "configured data tree geometry is invalid"
            );
            return None;
        };
        let Some((data_root, tx_offset, data_size)) = expected_placement else {
            tracing::trace!(
                "data_sync_probe no_data_root_for_proof_peer offset={} peer={}",
                chunk_offset,
                peer_addr
            );
            return None;
        };
        let data_commitment =
            irys_types::data_tree::data_commitment(&geometry, data_root, data_size);
        let signer_covers_chunk = self
            .db
            .view_cache_eyre(|tx| {
                for tx_id in super::unique_cached_tx_ids(tx, data_commitment)? {
                    if ingress_proofs_by_tx_signer(tx, tx_id, peer_addr)?
                        .iter()
                        .any(|compact| {
                            compact.proof.chunk_start <= tx_offset.0
                                && tx_offset.0 < compact.proof.chunk_end
                        })
                    {
                        return Ok(true);
                    }
                }
                Ok(false)
            })
            .unwrap_or_else(|error| {
                warn!(
                    %data_commitment,
                    %tx_offset,
                    peer.address = %peer_addr,
                    %error,
                    "failed to check ingress-proof range for data-sync peer"
                );
                false
            });
        signer_covers_chunk.then_some(FetchMode::DataCommitment {
            data_commitment,
            tx_offset,
        })
    }

    #[tracing::instrument(skip_all)]
    fn dispatch_chunk_request(
        &mut self,
        chunk_offset: PartitionChunkOffset,
        peer_addr: IrysAddress,
    ) -> DispatchStart {
        if !self.chunk_requests.contains_key(&chunk_offset) {
            return DispatchStart::Skip;
        }
        let slot_index = self.slot_index();
        let peer_info = self.active_sync_peers.read().ok().and_then(|peers| {
            let pm = peers.get(&peer_addr)?;
            Some((
                pm.peer_address.api,
                pm.is_assigned_to(self.ledger_id, slot_index),
            ))
        });
        let Some((api_addr, use_ledger_offset)) = peer_info else {
            // The peer can disappear between selection and dispatch. Keep
            // the still-Pending offset in the FIFO for another peer.
            self.ready_offsets.push_back(chunk_offset);
            return DispatchStart::Skip;
        };

        let expected_placement = match self.read_dispatch_placement(chunk_offset) {
            Ok(placement) => placement,
            Err(error) => {
                warn!(
                    chunk.offset = %chunk_offset,
                    peer.address = %peer_addr,
                    peer.is_assignee = use_ledger_offset,
                    %error,
                    "failed to capture placement for chunk fetch; deferring request"
                );
                self.delay_request(chunk_offset, Instant::now());
                return DispatchStart::Skip;
            }
        };

        // Dual addressing:
        // - Assignees → ledger-offset
        // - Ingress-proof signers (may lack SM) → data_commitment + tx_offset
        // Resolve mode *before* accounting a started request so we do not
        // penalize proof signers when we cannot map the residual hole.
        let fetch_mode = if use_ledger_offset {
            let Ok(range) = self.storage_module.get_storage_module_ledger_offsets() else {
                // The local assignment can clear while the peer map lock was
                // held. The peer is still selectable, so continuing this round
                // would pop the same offset again. Leave it Pending.
                self.ready_offsets.push_back(chunk_offset);
                return DispatchStart::Stop;
            };
            FetchMode::LedgerOffset(LedgerChunkOffset::from(
                u64::from(range.start()) + u64::from(chunk_offset),
            ))
        } else {
            let Some(mode) =
                self.resolve_signer_fetch_mode(chunk_offset, peer_addr, expected_placement)
            else {
                if let Some(req) = self.chunk_requests.get_mut(&chunk_offset) {
                    req.excluded.insert(peer_addr);
                }
                self.ready_offsets.push_back(chunk_offset);
                return DispatchStart::Skip;
            };
            mode
        };

        // Accounting + state transition only once we know we will dispatch.
        self.with_peer_manager_mut(peer_addr, |pm| pm.stats.record_request_started());

        let start_instant = Instant::now();
        let request = self
            .chunk_requests
            .get_mut(&chunk_offset)
            .expect("checked above");
        let attempt_kind = if request.attempt_count == 0 {
            metrics::record_data_sync_unique_offset_attempted(self.ledger_id);
            "fresh"
        } else {
            "retry"
        };
        request.attempt_count = request.attempt_count.saturating_add(1);
        metrics::record_data_sync_attempt(self.ledger_id, attempt_kind);
        request.request_state = ChunkRequestState::Requested(peer_addr, start_instant);
        request.body_in_ingress = false;
        request.expected_placement = expected_placement;
        request.deferred_peer_retry_at = None;

        let chunk_fetcher = self.chunk_fetcher.clone();
        let tx = self.service_senders.data_sync.clone();
        let storage_module_id = self.storage_module.id;
        let ledger_id = self.ledger_id;
        let timeout = self.config.data_sync.chunk_request_timeout;
        let source_label: &'static str = if use_ledger_offset {
            "assigned"
        } else {
            "ingress_proof"
        };

        self.runtime_handle.spawn(
            async move {
                tracing::trace!(
                    "Fetching chunk {chunk_offset} from {api_addr} via {source_label} ({fetch_mode:?})"
                );

                let result = match fetch_mode {
                    FetchMode::LedgerOffset(ledger_chunk_offset) => {
                        chunk_fetcher
                            .fetch_chunk_by_ledger_offset(ledger_chunk_offset, api_addr, timeout)
                            .await
                    }
                    FetchMode::DataCommitment {
                        data_commitment,
                        tx_offset,
                    } => {
                        chunk_fetcher
                            .fetch_chunk_by_commitment(data_commitment, tx_offset, api_addr, timeout)
                            .await
                    }
                };

                let message = match result {
                    Ok(chunk) => {
                        metrics::record_data_sync_fetch_by_source(source_label, "success");
                        DataSyncServiceMessage::ChunkCompleted {
                            storage_module_id,
                            chunk_offset,
                            peer_address: peer_addr,
                            chunk,
                        }
                    }
                    Err(error) => {
                        let failure_kind = error.kind();
                        metrics::record_data_sync_fetch_by_source(
                            source_label,
                            failure_kind.as_metric_label(),
                        );
                        metrics::record_data_sync_fetch_failure(
                            ledger_id,
                            peer_addr,
                            failure_kind.as_metric_label(),
                        );
                        DataSyncServiceMessage::ChunkFailed {
                            storage_module_id,
                            chunk_offset,
                            peer_addr,
                            failure_kind,
                        }
                    }
                };

                // Service handles fetch credit + local write outcome (store / block / requeue).
                let _ = tx.send_traced(message);
            }
            .instrument(tracing::Span::current()),
        );
        DispatchStart::Started
    }

    fn requested_mut(
        &mut self,
        chunk_offset: PartitionChunkOffset,
        op: &'static str,
    ) -> eyre::Result<&mut ChunkRequest> {
        let request = self
            .chunk_requests
            .get_mut(&chunk_offset)
            .ok_or_else(|| eyre::eyre!("{op} for unknown offset: {:?}", chunk_offset))?;
        if !matches!(request.request_state, ChunkRequestState::Requested(..)) {
            return Err(eyre::eyre!(
                "{op} expected Requested state at {:?}, got {:?}",
                chunk_offset,
                request.request_state
            ));
        }
        Ok(request)
    }

    fn requested_for_peer_mut(
        &mut self,
        chunk_offset: PartitionChunkOffset,
        peer_addr: IrysAddress,
        op: &'static str,
    ) -> eyre::Result<(&mut ChunkRequest, Instant)> {
        let request = self.requested_mut(chunk_offset, op)?;
        let ChunkRequestState::Requested(expected_peer, started) = request.request_state else {
            unreachable!("requested_mut verified Requested state");
        };
        if expected_peer != peer_addr {
            return Err(eyre::eyre!(
                "Peer mismatch for {op} at {:?}: expected {}, got {}",
                chunk_offset,
                expected_peer,
                peer_addr
            ));
        }
        Ok((request, started))
    }

    fn read_dispatch_placement(
        &self,
        chunk_offset: PartitionChunkOffset,
    ) -> eyre::Result<Option<(DataRoot, TxChunkOffset, u64)>> {
        #[cfg(test)]
        if self.fail_dispatch_placement_read == Some(chunk_offset) {
            return Err(eyre::eyre!("injected dispatch placement read error"));
        }
        self.trace_placements(chunk_offset, chunk_offset)
            .map(|placements| {
                placements.into_iter().next().flatten().map(
                    |(_commitment, data_root, tx_offset, data_size)| {
                        (data_root, tx_offset, data_size)
                    },
                )
            })
    }

    /// Peer delivered the chunk body. Releases the peer slot and records the
    /// latency, but leaves the request in
    /// [`ChunkRequestState::Requested`] with `body_in_ingress` set until
    /// [`Self::note_body_buffered`] / [`Self::mark_chunk_already_durable`] /
    /// [`Self::mark_chunk_blocked`] / [`Self::requeue_after_local_write_failure`] /
    /// [`Self::on_ingressed_chunk_rejected`] decides the local outcome.
    /// `dispatch_next` sends only `Pending` offsets, so this one is not
    /// fetched again while ingress runs. A second call for the same delivery
    /// is an error and releases nothing. The returned record's `start_time`
    /// identifies this attempt in [`Self::body_awaiting_ingress`]. The success
    /// credit waits for [`Self::credit_accepted_delivery`].
    ///
    /// Peer delivery success must not be conflated with durable local storage.
    pub fn on_chunk_fetched(
        &mut self,
        chunk_offset: PartitionChunkOffset,
        peer_addr: IrysAddress,
    ) -> eyre::Result<ChunkTimeRecord> {
        let (request, start_instant) =
            self.requested_for_peer_mut(chunk_offset, peer_addr, "chunk fetch")?;
        if request.body_in_ingress {
            return Err(eyre::eyre!(
                "Chunk {:?} from {} already released its peer slot",
                chunk_offset,
                peer_addr
            ));
        }
        request.body_in_ingress = true;

        let completion_time = Instant::now();
        let completion_record = ChunkTimeRecord {
            chunk_offset,
            start_time: start_instant,
            completion_time,
            duration: completion_time.duration_since(start_instant),
        };
        // Free the slot now. The body is checked later, so the streak reset
        // and byte credit wait for `credit_accepted_delivery`.
        self.with_peer_manager_mut(peer_addr, |pm| {
            pm.stats.record_request_delivered(completion_record.clone());
        });
        Ok(completion_record)
    }

    /// The body `peer_addr` delivered passed validation and ingress. Clears
    /// that peer's failure streak and counts the bytes. The local write
    /// outcome does not matter here.
    pub fn credit_accepted_delivery(&self, peer_addr: IrysAddress) {
        self.with_peer_manager_mut(peer_addr, |pm| pm.stats.record_delivery_accepted());
    }

    /// True while the body `peer_addr` delivered for the attempt that started
    /// at `requested_at` is still in the spawned ingress. A `ChunkIngressed`
    /// result is applied only then, so a result from a replaced orchestrator
    /// or an earlier attempt cannot settle a newer one.
    pub fn body_awaiting_ingress(
        &self,
        chunk_offset: PartitionChunkOffset,
        peer_addr: IrysAddress,
        requested_at: Instant,
    ) -> bool {
        self.chunk_requests
            .get(&chunk_offset)
            .is_some_and(|request| {
                request.body_in_ingress
                    && matches!(
                        request.request_state,
                        ChunkRequestState::Requested(addr, started)
                            if addr == peer_addr && started == requested_at
                    )
            })
    }

    /// Local write entered the pending buffer. Durability is confirmed
    /// separately by the per-tick `reconcile_awaiting_durability` poll.
    #[cfg(test)]
    pub fn mark_chunk_awaiting_durability(
        &mut self,
        chunk_offset: PartitionChunkOffset,
    ) -> eyre::Result<()> {
        self.requested_mut(chunk_offset, "mark_chunk_awaiting_durability")?
            .request_state = ChunkRequestState::AwaitingDurability(Instant::now());
        Ok(())
    }

    /// The body is in the sync staging buffer or the sweep queue.
    ///
    /// Accepts `Requested` and `Pending`. A peer disconnect can move a staged
    /// offset back to `Pending` before the contiguous run is published.
    pub fn note_body_buffered(&mut self, chunk_offset: PartitionChunkOffset) -> eyre::Result<()> {
        let request = self.chunk_requests.get_mut(&chunk_offset).ok_or_else(|| {
            eyre::eyre!("note_body_buffered for unknown offset: {:?}", chunk_offset)
        })?;
        match request.request_state {
            ChunkRequestState::AwaitingDurability(..) | ChunkRequestState::Completed => Ok(()),
            ChunkRequestState::Requested(..) | ChunkRequestState::Pending => {
                request.request_state = ChunkRequestState::AwaitingDurability(Instant::now());
                Ok(())
            }
            _ => Err(eyre::eyre!(
                "note_body_buffered expected an active fetch at {:?}, got {:?}",
                chunk_offset,
                request.request_state
            )),
        }
    }

    /// A concurrent local writer already completed this offset before the
    /// fetched body reached the pending buffer.
    pub fn mark_chunk_already_durable(
        &mut self,
        chunk_offset: PartitionChunkOffset,
    ) -> eyre::Result<()> {
        self.requested_mut(chunk_offset, "mark_chunk_already_durable")?
            .request_state = ChunkRequestState::Completed;
        Ok(())
    }

    /// Locally blocked; stop hot re-fetching this offset.
    pub fn mark_chunk_blocked(
        &mut self,
        chunk_offset: PartitionChunkOffset,
        reason: ChunkBlockReason,
    ) -> eyre::Result<()> {
        let request = self.requested_mut(chunk_offset, "mark_chunk_blocked")?;
        // Clear peer exclusions — the failure is local, not peer-specific.
        request.set_blocked(reason);
        self.trim_blocked_requests();
        Ok(())
    }

    /// Re-queue offsets blocked solely on [`ChunkBlockReason::MissingDataRootIndex`]
    /// for which `is_ready` returns true, up to `max` successes, starting at
    /// `self.rearm_probe_cursor` and wrapping around the sorted backlog.
    ///
    /// `max_probes` bounds how many times `is_ready` is called so a large still-
    /// unindexed Blocked backlog cannot force a full-map index walk every re-arm
    /// tick, while rotating `rearm_probe_cursor` ensures an unready prefix cannot
    /// starve ready higher offsets across subsequent ticks.
    ///
    /// Returns the number of requests moved to [`ChunkRequestState::Pending`].
    pub fn unblock_missing_data_root_index_where(
        &mut self,
        max: usize,
        max_probes: usize,
        mut is_ready: impl FnMut(PartitionChunkOffset) -> bool,
    ) -> usize {
        if max == 0 || max_probes == 0 {
            return 0;
        }
        let mut offsets: Vec<PartitionChunkOffset> = self
            .chunk_requests
            .iter()
            .filter_map(|(&offset, request)| {
                matches!(
                    request.request_state,
                    ChunkRequestState::Blocked(ChunkBlockReason::MissingDataRootIndex)
                )
                .then_some(offset)
            })
            .collect();
        if offsets.is_empty() {
            return 0;
        }
        offsets.sort_unstable();
        let len = offsets.len();
        let start_idx = {
            let idx =
                offsets.partition_point(|offset| u32::from(*offset) < self.rearm_probe_cursor);
            if idx >= len { 0 } else { idx }
        };
        let probes = max_probes.min(len);
        let mut count = 0_usize;
        let now = Instant::now();
        let mut last_probed = None;
        for step in 0..probes {
            if count >= max {
                break;
            }
            let offset = offsets[(start_idx + step) % len];
            last_probed = Some(offset);
            if is_ready(offset)
                && let Some(request) = self.chunk_requests.get_mut(&offset)
            {
                request.set_pending(now);
                request.excluded.clear();
                request.retry_round = 0;
                self.ready_offsets.push_back(offset);
                count += 1;
            }
        }
        if let Some(last) = last_probed {
            self.rearm_probe_cursor = u32::from(last).checked_add(1).unwrap_or(0);
        }
        count
    }

    #[cfg(test)]
    pub fn unblock_missing_data_root_index(&mut self, max: usize) -> usize {
        self.unblock_missing_data_root_index_where(max, max, |_| true)
    }

    /// Local write failed for a non-blocking reason; re-queue without blaming the peer
    /// that just delivered the bytes.
    pub fn requeue_after_local_write_failure(
        &mut self,
        chunk_offset: PartitionChunkOffset,
    ) -> eyre::Result<()> {
        let request = self.requested_mut(chunk_offset, "requeue_after_local_write_failure")?;
        request.set_pending(Instant::now());
        request.excluded.clear();
        request.retry_round = 0;
        self.ready_offsets.push_back(chunk_offset);
        // Do not add the delivering peer to `excluded` — they succeeded.
        Ok(())
    }

    #[tracing::instrument(level = "trace", skip_all, fields(
        chunk.offset = %chunk_offset,
        peer.address = %peer_addr
    ))]
    pub fn on_chunk_failed(
        &mut self,
        chunk_offset: PartitionChunkOffset,
        peer_addr: IrysAddress,
        failure_kind: crate::chunk_fetcher::ChunkFetchFailureKind,
    ) -> eyre::Result<()> {
        self.fail_requested(chunk_offset, peer_addr, Some(failure_kind), false)
    }

    /// Ingress or local validation rejected a body that `peer_addr` already
    /// delivered. [`Self::on_chunk_fetched`] released that slot, so this
    /// records the failure on the peer without releasing a slot again. The
    /// offset is retried from another peer the same way as a failed fetch.
    #[tracing::instrument(level = "trace", skip_all, fields(
        chunk.offset = %chunk_offset,
        peer.address = %peer_addr
    ))]
    pub fn on_ingressed_chunk_rejected(
        &mut self,
        chunk_offset: PartitionChunkOffset,
        peer_addr: IrysAddress,
    ) -> eyre::Result<()> {
        self.fail_requested(
            chunk_offset,
            peer_addr,
            Some(crate::chunk_fetcher::ChunkFetchFailureKind::InvalidResponse),
            true,
        )
    }

    /// A body that `peer_addr` delivered cannot be judged yet: while the node
    /// syncs, its epoch state can lag the peer's. Retry the offset from
    /// another peer, and back off when every peer is excluded. The peer's
    /// health does not change.
    #[tracing::instrument(level = "trace", skip_all, fields(
        chunk.offset = %chunk_offset,
        peer.address = %peer_addr
    ))]
    pub fn on_ingressed_chunk_unconfirmed(
        &mut self,
        chunk_offset: PartitionChunkOffset,
        peer_addr: IrysAddress,
    ) -> eyre::Result<()> {
        self.fail_requested(chunk_offset, peer_addr, None, true)
    }

    /// `slot_released` is true when the body arrived and its slot was freed.
    /// With no `failure_kind`, the peer's health is not recorded.
    fn fail_requested(
        &mut self,
        chunk_offset: PartitionChunkOffset,
        peer_addr: IrysAddress,
        failure_kind: Option<crate::chunk_fetcher::ChunkFetchFailureKind>,
        slot_released: bool,
    ) -> eyre::Result<()> {
        {
            let (request, _) =
                self.requested_for_peer_mut(chunk_offset, peer_addr, "chunk failure")?;
            if request.body_in_ingress != slot_released {
                return Err(eyre::eyre!(
                    "Chunk failure at {:?} from {}: body_in_ingress is {}",
                    chunk_offset,
                    peer_addr,
                    request.body_in_ingress
                ));
            }
            request.excluded.insert(peer_addr);
        }
        let all_peers_exhausted = !self.current_peers.is_empty()
            && self.chunk_requests.get(&chunk_offset).is_some_and(|req| {
                self.current_peers
                    .iter()
                    .all(|peer| req.excluded.contains(peer))
            });

        if let Some(failure_kind) = failure_kind {
            self.with_peer_manager_mut(peer_addr, |pm| match failure_kind {
                _ if slot_released => pm.stats.record_delivered_chunk_rejected(),
                crate::chunk_fetcher::ChunkFetchFailureKind::NotFound => pm.stats.release_slot(),
                _ => pm.stats.record_request_failed(),
            });
        }

        let now = Instant::now();
        if all_peers_exhausted {
            metrics::record_data_sync_peers_exhausted(self.ledger_id);
            self.delay_request(chunk_offset, now);
        } else {
            // A failed or currently unavailable offset remains unresolved, but
            // goes to the FIFO tail so other ready offsets and peers run first.
            self.requeue_ready(chunk_offset, now);
        }

        Ok(())
    }

    #[cfg(test)]
    pub fn add_peer(&mut self, peer_addr: IrysAddress) {
        if !self.current_peers.contains(&peer_addr) {
            self.current_peers.push(peer_addr);
        }
    }

    /// Release every peer slot this orchestrator still holds. Call once,
    /// immediately before the orchestrator is removed. Rows that already left
    /// `Requested`, and rows whose body is in ingress, are skipped: their
    /// completion released the slot. A missing manager is skipped. The
    /// request map is left unchanged because the orchestrator is dropped next.
    /// A second call while those rows stay `Requested` would release the
    /// same slots again.
    pub(super) fn release_in_flight_peer_slots(&mut self) {
        let Ok(mut managers) = self.active_sync_peers.write() else {
            return;
        };
        for request in self.chunk_requests.values() {
            if let ChunkRequestState::Requested(addr, _) = request.request_state
                && !request.body_in_ingress
                && let Some(manager) = managers.get_mut(&addr)
            {
                manager.stats.release_slot();
            }
        }
    }

    pub fn remove_peer(&mut self, peer_addr: IrysAddress) {
        self.current_peers.retain(|&addr| addr != peer_addr);

        let now = Instant::now();
        let mut ready = Vec::new();
        for (offset, request) in &mut self.chunk_requests {
            // A delivered body is already off the network. Its ingress result
            // still decides the offset; requeuing it here would fetch it twice.
            if let ChunkRequestState::Requested(addr, _) = request.request_state
                && addr == peer_addr
                && !request.body_in_ingress
            {
                request.set_pending(now);
                request.excluded.insert(addr);
                ready.push(*offset);
            }
        }
        // A slot is held while its row is `Requested` and the body is not in
        // ingress. These rows left that state, so their slots go back now. A
        // late result no longer matches a row and releases nothing. The
        // manager can stay if the miner rejoins first, so the release must
        // not wait for the manager to be dropped.
        if !ready.is_empty()
            && let Ok(mut managers) = self.active_sync_peers.write()
            && let Some(manager) = managers.get_mut(&peer_addr)
        {
            for _ in &ready {
                manager.stats.release_slot();
            }
        }
        self.sort_in_scan_order(&mut ready);
        self.ready_offsets.extend(ready);
    }

    pub fn get_metrics(&self) -> OrchestrationMetrics {
        let now = Instant::now();
        let mut metrics = OrchestrationMetrics {
            total_peers: self.current_peers.len(),
            pending_requests: 0,
            active_requests: 0,
            awaiting_durability_requests: 0,
            completed_requests: 0,
            delayed_requests: 0,
            blocked_requests: 0,
            oldest_ready_age: Duration::ZERO,
            scan_cursor: self.scan_cursor,
            total_throughput_bps: self
                .active_sync_peers
                .read()
                .map(|peers| {
                    self.current_peers
                        .iter()
                        .filter_map(|addr| peers.get(addr))
                        .map(|pm| pm.stats.short_term_bandwidth_bps())
                        .sum()
                })
                .unwrap_or(0),
        };
        for request in self.chunk_requests.values() {
            match request.request_state {
                ChunkRequestState::Pending => {
                    metrics.pending_requests += 1;
                    metrics.oldest_ready_age = metrics
                        .oldest_ready_age
                        .max(now.duration_since(request.ready_since));
                }
                ChunkRequestState::Requested(..) | ChunkRequestState::LocalSubmitRead { .. } => {
                    metrics.active_requests += 1;
                }
                ChunkRequestState::AwaitingDurability(..) => {
                    metrics.awaiting_durability_requests += 1;
                }
                ChunkRequestState::Completed => metrics.completed_requests += 1,
                ChunkRequestState::Delayed { .. } => metrics.delayed_requests += 1,
                ChunkRequestState::Blocked(_) => metrics.blocked_requests += 1,
            }
        }
        metrics
    }
}

#[derive(Debug)]
pub struct OrchestrationMetrics {
    pub total_peers: usize,
    pub pending_requests: usize,
    pub active_requests: usize,
    pub awaiting_durability_requests: usize,
    pub completed_requests: usize,
    pub delayed_requests: usize,
    pub blocked_requests: usize,
    pub oldest_ready_age: Duration,
    pub scan_cursor: u32,
    pub total_throughput_bps: u64,
}

/// One pass over the live interval map inside `[range_start, range_end]`.
#[derive(Default)]
struct EntropyScan {
    /// Entropy sub-ranges to enqueue. Width is at most `max_offsets` chunks.
    runs: Vec<(u32, u32)>,
    /// Inclusive edge of the intervals this pass walked.
    /// Forward: highest offset. Reverse: lowest offset.
    visited_edge: Option<u32>,
    /// The interval count hit `max_offsets` before the chunk budget did.
    interval_budget_spent: bool,
}

/// Entropy runs from the live interval map inside `[range_start, range_end]`.
///
/// Each overlapping interval costs one visit, whether or not it is Entropy.
/// Entropy width is still at most `max_offsets` chunks. A packing tail is
/// clipped to that chunk budget, and that clip does not set
/// [`EntropyScan::interval_budget_spent`]: the caller resumes inside the run.
/// Reverse scans keep the high end of each run. Pending writes are not in
/// this map; the caller checks chunk type before it enqueues.
fn entropy_scan_runs(
    storage_module: &StorageModule,
    range_start: u32,
    range_end: u32,
    reverse: bool,
    max_offsets: usize,
) -> EntropyScan {
    let Some(last_valid) = storage_module
        .partition_chunks()
        .checked_sub(1)
        .map(|v| u32::try_from(v).unwrap_or(u32::MAX))
    else {
        return EntropyScan::default();
    };
    let range_end = range_end.min(last_valid);
    if max_offsets == 0 || range_start > range_end {
        return EntropyScan::default();
    }
    let intervals = storage_module.label_runs();
    let query = ii(
        PartitionChunkOffset::from(range_start),
        PartitionChunkOffset::from(range_end),
    );
    let mut left = max_offsets;
    let mut intervals_seen = 0_usize;
    let mut scan = EntropyScan::default();
    let mut push = |start: u32, end: u32, chunk_type: &ChunkType| -> bool {
        let clipped_start = start.max(range_start);
        let clipped_end = end.min(range_end);
        if clipped_start > clipped_end {
            return false;
        }
        intervals_seen += 1;
        scan.visited_edge = Some(if reverse { clipped_start } else { clipped_end });
        if *chunk_type == ChunkType::Entropy && left > 0 {
            let span = u64::from(clipped_end - clipped_start) + 1;
            let take = span.min(u64::from(u32::MAX)).min(left as u64) as u32;
            if take > 0 {
                let delta = take - 1;
                let run = if reverse {
                    (clipped_end - delta, clipped_end)
                } else {
                    (clipped_start, clipped_start + delta)
                };
                left -= take as usize;
                scan.runs.push(run);
            }
        }
        // The chunk budget stopped inside an entropy interval. Leave the
        // interval flag clear so the cursor stays on the returned prefix.
        if left == 0 {
            return true;
        }
        if intervals_seen >= max_offsets {
            scan.interval_budget_spent = true;
            return true;
        }
        false
    };
    if reverse {
        intervals
            .overlapping(query)
            .rev()
            .any(|(i, t)| push(*i.start(), *i.end(), t));
    } else {
        intervals
            .overlapping(query)
            .any(|(i, t)| push(*i.start(), *i.end(), t));
    }
    scan
}

fn span_len(start: u32, end: u32) -> usize {
    usize::try_from(end - start)
        .unwrap_or(usize::MAX)
        .saturating_add(1)
}

fn initial_scan_cursor(reverse: bool) -> u32 {
    if reverse { u32::MAX } else { 0 }
}

/// Next cursor after an interval window. Forward steps past `edge`. Reverse
/// steps below it. Either side wraps to the start of that direction.
fn resume_scan_cursor(edge: u32, max_offset: u32, reverse: bool) -> u32 {
    if reverse {
        if edge == 0 { u32::MAX } else { edge - 1 }
    } else if edge >= max_offset {
        0
    } else {
        edge + 1
    }
}

/// Primary and wrapped scan windows for `cursor` inside `0..=max_offset`.
/// An empty second window has `start > end`.
fn scan_ranges(cursor: u32, max_offset: u32, reverse: bool) -> [(u32, u32); 2] {
    if reverse {
        let wrapped = if cursor >= max_offset {
            (1, 0)
        } else {
            (cursor.saturating_add(1), max_offset)
        };
        [(0, cursor), wrapped]
    } else {
        let wrapped = if cursor == 0 { (1, 0) } else { (0, cursor - 1) };
        [(cursor, max_offset), wrapped]
    }
}

/// Mix of live Entropy spans. Zero only when the map has none. Count is mixed
/// in so a split that preserves a start/end xor still changes the value, and
/// the low bit is forced on so a non-empty map cannot hash to zero.
fn entropy_interval_fingerprint(storage_module: &StorageModule) -> u64 {
    #[cfg(test)]
    ENTROPY_FINGERPRINT_CALLS.with(|calls| calls.set(calls.get().saturating_add(1)));
    let Some(last_valid) = storage_module.partition_chunks().checked_sub(1) else {
        return 0;
    };
    let intervals = storage_module.label_runs();
    let mut mixed = 0_u64;
    let mut count = 0_u64;
    for (interval, chunk_type) in intervals.iter() {
        let start = u64::from(*interval.start());
        if start > last_valid {
            break;
        }
        if *chunk_type != ChunkType::Entropy {
            continue;
        }
        count += 1;
        let end = u64::from(*interval.end()).min(last_valid);
        mixed = mixed
            .wrapping_mul(0x9E37_79B1_85EB_CA87)
            .wrapping_add(start)
            .wrapping_mul(0xC2B2_AE3D_27D4_EB4F)
            .wrapping_add(end);
    }
    if count == 0 {
        return 0;
    }
    mixed
        .wrapping_mul(0x9E37_79B1_85EB_CA87)
        .wrapping_add(count)
        | 1
}

/// Runs on a blocking worker thread: resolves a bounded batch of Publish cache
/// misses against local durable Submit replicas without blocking the DataSync
/// Tokio actor. A read error skips that replica while still checking others.
fn read_local_submit_batch(
    submit_modules: &[Arc<StorageModule>],
    batch: Vec<(PartitionChunkOffset, u64, ChunkPlacement, &'static str)>,
    geometry: &Geometry,
) -> Vec<LocalSubmitReadResult> {
    let mut results: Vec<LocalSubmitReadResult> = batch
        .into_iter()
        .map(
            |(offset, attempt_id, expected_placement, miss_label)| LocalSubmitReadResult {
                offset,
                attempt_id,
                expected_placement,
                miss_label,
                chunk: None,
            },
        )
        .collect();

    'module: for module in submit_modules {
        // Capture assignment & packing identity before reading the Submit index
        // or body so a concurrent reset/reassignment cannot serve bytes from a
        // different slot or packing configuration.
        let snapshot = module.assignment_snapshot();
        let mut any_pending = false;
        for item in results.iter_mut().filter(|r| r.chunk.is_none()) {
            any_pending = true;
            let (data_commitment, data_root, tx_offset, data_size) = item.expected_placement;
            let places = match irys_domain::trace_index_read(irys_domain::DATA_SYNC, || {
                module.partition_offsets_for_commitment_chunk(data_commitment, tx_offset)
            }) {
                Ok(Some(places)) if !places.is_empty() => places,
                Ok(_) => {
                    if !module.assignment_unchanged(&snapshot) {
                        continue 'module;
                    }
                    continue;
                }
                Err(error) => {
                    warn!(
                        data_commitment = %data_commitment,
                        %tx_offset,
                        storage_module.id = module.id,
                        ?error,
                        "Submit module index read failed during Publish sync; skipping module"
                    );
                    continue 'module;
                }
            };
            if !module.assignment_unchanged(&snapshot) {
                continue 'module;
            }
            for place in places {
                let body = match module.read_durable_bodies(place, place) {
                    Ok(read) => read.into_iter().next().flatten(),
                    Err(error) => {
                        warn!(
                            data_commitment = %data_commitment,
                            %tx_offset,
                            storage_module.id = module.id,
                            partition.offset = %place,
                            ?error,
                            "Submit module body read failed during Publish sync; skipping module"
                        );
                        continue 'module;
                    }
                };
                if !module.assignment_unchanged(&snapshot) {
                    continue 'module;
                }
                let Some(body) = body else {
                    continue;
                };
                if body.data_commitment(geometry) != data_commitment || body.tx_offset != tx_offset
                {
                    continue;
                }
                match validate_chunk_parts_for_migration(
                    body.data_path,
                    body.bytes,
                    data_root,
                    data_size,
                    tx_offset,
                    geometry,
                ) {
                    Ok(unpacked) => {
                        item.chunk = Some(unpacked);
                        break;
                    }
                    Err(error) => {
                        debug!(
                            data_commitment = %data_commitment,
                            %tx_offset,
                            storage_module.id = module.id,
                            partition.offset = %place,
                            ?error,
                            "Durable Submit chunk failed validation; checking another replica"
                        );
                    }
                }
            }
        }
        if !any_pending {
            break;
        }
    }

    results
}

#[cfg(test)]
thread_local! {
    static ENTROPY_FINGERPRINT_CALLS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Zero the entropy-walk counter. Tests that share a worker thread start here.
#[cfg(test)]
pub(crate) fn reset_entropy_fingerprint_calls() {
    ENTROPY_FINGERPRINT_CALLS.with(|calls| calls.set(0));
}

/// Walks of the live interval map since the last reset on this thread.
#[cfg(test)]
pub(crate) fn entropy_fingerprint_calls() -> u64 {
    ENTROPY_FINGERPRINT_CALLS.with(std::cell::Cell::get)
}

#[cfg(test)]
mod tests;
