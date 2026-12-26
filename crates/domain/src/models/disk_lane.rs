//! One thread per storage module locks `chunks.dat`. Order is mining recall,
//! then a ready packed write, then an entropy read. A recall does not cancel
//! a `pwrite` already in the kernel, and this thread submits no new write
//! while `recall_waiters` is set. With `storage.recall_io_priority` false a
//! recall does not hold the disk: `recall_holds` stays clear and every IO
//! that otherwise waits for a recall shares the disk with its preads.
//!
//! Presence rows, packed checksums, and completed chunk-type intervals are
//! committed atomically to RocksDB only after this gap's `fdatasync`.
//! `min_durable_interval_ms` can defer that commit; `0`, force, shutdown, drop,
//! and the pending-byte headroom or ceiling do not. Recall does not wait on a
//! deferred commit. RocksDB records `Interrupted` for the written runs before
//! the `pwrite`s so a crash before `fdatasync` reloads them as `Uninitialized`.
//!
//! Reset, a partition-hash change, `pause_data_writes`, and a write at the
//! offset drop cached read-ahead pads. The generation has to match.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fs::File,
    ops::Deref,
    sync::{
        Arc, Condvar, Mutex, MutexGuard, PoisonError, TryLockError,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use irys_packing::packing_xor_vec_u8;
use irys_types::{ChunkDataPath, ChunkPathHash, PartitionChunkOffset, UnpackedChunk};
use nodit::Interval;
use std::os::unix::fs::FileExt as _;

use super::{
    BatchEnqueueItem, ChunkType, IngressEnqueueError, IngressEnqueueOutcome, StorageModule,
    WriteDataChunkError, WriteRun,
};

/// How long a caller waits for its entropy read before it gives up.
const SWEEP_WAIT: Duration = Duration::from_secs(30);
/// How long the lane waits after a packed write fails before it tries the
/// same bytes again. The bytes stay queued. Shutdown and `force_sync` write
/// immediately and do not use this wait.
const WRITE_RETRY_BACKOFF: Duration = Duration::from_secs(1);
/// No-lane packed flush still commits at most this many runs.
const INFLIGHT_DISK_OPS: usize = 3;
/// Commands one storage module may have in the kernel at once. This is the
/// block-queue depth. The service-time budget can stop earlier.
pub(super) const INFLIGHT_WRITES: usize = 64;
/// Pending chunks sorted by offset before one flush. A larger
/// `num_writes_before_sync` widens the scan so later chunks are still joined.
pub(super) const WRITE_REORDER_CHUNKS: usize = 1_000;

/// Chunks looked at before one flush. At least [`WRITE_REORDER_CHUNKS`], and
/// at least the durability count.
pub(super) fn write_reorder_scan(num_writes_before_sync: u64) -> usize {
    WRITE_REORDER_CHUNKS.max(usize::try_from(num_writes_before_sync).unwrap_or(usize::MAX))
}
/// Largest packed `pwrite`. One entropy `pread` uses `entropy_sweep_max_bytes`.
pub(super) const WRITE_RUN_MAX_BYTES: u64 = 10 * 1024 * 1024;

/// Sequential per-SM write quantum on a shared rotational HDD (`128 MiB`).
/// Live Exos X22 benchmarks (`2c-128M`) already saturate the platter at
/// 234.5 MiB/s with 2× less latency than 256 MiB, and `2 * 128 MiB = 256 MiB`
/// fits inside `HDD_SM_ENTROPY_CEILING_BYTES` so producers can buffer a full
/// next quantum without stalling while the current quantum commits.
pub(super) const HDD_QUANTUM_BYTES: u64 = 128 * 1024 * 1024;

/// Sub-extent writeback slice (`32 MiB`) cleaned with
/// `sync_file_range(WRITE | WAIT_AFTER)` inside an HDD quantum.
/// Live Exos X22 Test A2 hit 165.3 MiB/s writes with 52.8 ms median recall
/// admission and 720.9 ms max recall completion (0 missed ticks at 2 s).
pub(super) const HDD_WRITEBACK_EXTENT_BYTES: u64 = 32 * 1024 * 1024;

/// Single sequential `pwrite` extent cap on HDD (`32 MiB`, QD 1), matching
/// `HDD_WRITEBACK_EXTENT_BYTES` so each contiguous 32 MiB sub-extent issues
/// one `pwrite` and one `sync_file_range(WRITE | WAIT_AFTER)`.
pub(super) const HDD_WRITE_RUN_MAX_BYTES: u64 = 32 * 1024 * 1024;

/// Per-SM pending byte ceiling on a shared HDD (`304 MiB`), holding two full
/// `128 MiB` entropy quanta (`256 MiB`) plus `48 MiB` of guaranteed `Data`
/// headroom.
pub(super) const HDD_SM_PENDING_CEILING_BYTES: u64 = 304 * 1024 * 1024;

/// Per-SM pending `Entropy` cap on a shared HDD (`256 MiB`), leaving `48 MiB`
/// reserved for foreground `Data` writes while allowing a full `128 MiB` next
/// quantum to buffer behind a parked `128 MiB` quantum.
pub(super) const HDD_SM_ENTROPY_CEILING_BYTES: u64 = 256 * 1024 * 1024;

/// Foreground `Data` backlog across an HDD that preempts an active capacity
/// packing quantum at the next 32 MiB sub-extent boundary.
pub(super) const HDD_DATA_PREEMPT_BYTES: u64 = 32 * 1024 * 1024;

/// Maximum age a partial parked `Entropy` quantum may wait while sibling SMs
/// continue feeding full sub-extents before taking a durable point.
const HDD_PARTIAL_ENTROPY_MAX_AGE: Duration = Duration::from_secs(5);

/// Minimum queued `Data` batch size (`16 MiB`, 64 chunks) for immediate HDD
/// dispatch. Smaller young `Data` runs wait up to `HDD_DATA_COALESCE_MAX_GRACE`
/// so steady `Entropy -> Data` ingress does not fire `persist_write_ahead` WAL
/// `fdatasync`s every few MiB (live 4-node devnet `iostat` showed `4 MiB`
/// still spending 24–29% of spindle time in `f_await` barriers). Fits comfortably
/// inside the `48 MiB` guaranteed per-SM `Data` headroom.
pub(super) const HDD_DATA_COALESCE_MIN_BYTES: u64 = 16 * 1024 * 1024;

/// Maximum coalesce gather window (`500 ms`) for young sub-16 MiB `Data` runs
/// on a shared HDD lane (clamped to `min_durable_interval_ms`, so `0` in tests).
const HDD_DATA_COALESCE_MAX_GRACE: Duration = Duration::from_millis(500);
/// Head movement charged for one more in-flight command.
const SEEK_US: u64 = 2_600;
/// Quiet-drive media rate used to weigh in-flight bytes.
const MEDIA_BYTES_PER_SEC: u64 = 182 * 1024 * 1024;
/// In-flight packed writes and entropy reads must fit in this service time.
const SERVICE_BUDGET_US: u64 = 500_000;

fn lock_unpoison<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn group_outcome(failed: Option<WriteDataChunkError>) -> Result<(), WriteDataChunkError> {
    match failed {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

fn service_us(count: u64, bytes: u64) -> u64 {
    let transfer = bytes.saturating_mul(1_000_000) / MEDIA_BYTES_PER_SEC;
    count.saturating_mul(SEEK_US).saturating_add(transfer)
}

/// Wait before a short run is eligible while the chunk disk is busy.
///
/// One capped run is too short: a neighbor would miss the flush. This is the
/// service time of one default reorder scan of capped runs.
pub(super) fn reorder_grace(chunk_size: u64) -> Duration {
    let chunk = chunk_size.max(1);
    let per_run = (WRITE_RUN_MAX_BYTES / chunk).max(1);
    let runs = (WRITE_REORDER_CHUNKS as u64 / per_run).max(1);
    let run_bytes = WRITE_RUN_MAX_BYTES.min(per_run.saturating_mul(chunk));
    Duration::from_micros(service_us(runs, runs.saturating_mul(run_bytes)))
}

type SweepNotify = tokio::sync::oneshot::Sender<Result<(), WriteDataChunkError>>;

/// Condvar shared by the lane and recall waiters.
/// `epoch` advances under `mu` on every wake. A waiter that reads it
/// under `mu` before waiting cannot miss a wake that already ran.
#[derive(Clone)]
pub(super) struct DiskWake {
    inner: Arc<DiskWakeInner>,
}

struct DiskWakeInner {
    mu: Mutex<()>,
    cv: Condvar,
    epoch: AtomicU64,
}

impl DiskWake {
    fn new() -> Self {
        Self {
            inner: Arc::new(DiskWakeInner {
                mu: Mutex::new(()),
                cv: Condvar::new(),
                epoch: AtomicU64::new(0),
            }),
        }
    }

    pub(super) fn notify(&self) {
        let _guard = self.lock();
        self.notify_locked();
    }

    fn notify_locked(&self) {
        self.inner.epoch.fetch_add(1, Ordering::SeqCst);
        self.inner.cv.notify_all();
    }

    fn lock(&self) -> MutexGuard<'_, ()> {
        lock_unpoison(&self.inner.mu)
    }

    fn epoch(&self) -> u64 {
        self.inner.epoch.load(Ordering::SeqCst)
    }

    fn wait<'a>(&self, guard: MutexGuard<'a, ()>) -> MutexGuard<'a, ()> {
        self.inner
            .cv
            .wait(guard)
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn wait_timeout<'a>(&self, guard: MutexGuard<'a, ()>, timeout: Duration) -> MutexGuard<'a, ()> {
        self.inner
            .cv
            .wait_timeout(guard, timeout)
            .unwrap_or_else(PoisonError::into_inner)
            .0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum WritePriority {
    Migration,
    Packing,
    Ingress,
}

#[derive(Debug)]
struct SweepGroup {
    remaining: usize,
    failed: Option<WriteDataChunkError>,
    /// When set, the group stays until the waiter takes the result.
    waited: bool,
    /// Set when the caller is waiting asynchronously. Completion sends
    /// the result and removes the group.
    notify: Option<SweepNotify>,
}

#[derive(Debug)]
struct SweepSlot {
    group: u64,
    offset: PartitionChunkOffset,
    unpacked: Arc<Vec<u8>>,
    data_path: Arc<Vec<u8>>,
    path_hash: ChunkPathHash,
    generation: u64,
    priority: WritePriority,
    pending_entropy: Option<Vec<u8>>,
    byte_len: u64,
    /// When this slot joined the sweep queue. A short span waits from the
    /// oldest slot, so a neighbor does not restart the grace.
    enqueued_at: Instant,
    /// Entropy taken from the read-ahead cache. Not pending-map entropy:
    /// the interval is checked again before the XOR.
    cached_entropy: Option<Vec<u8>>,
    /// `entropy_write_epoch` when these entropy bytes were copied. A later
    /// entropy pwrite bumps that epoch. Packing this buffer after the bump
    /// stores the old bytes as data.
    entropy_epoch: u64,
}

/// One reserved offset. The third field is entropy already in `pending`.
/// The fourth is a read-ahead cache pad. Only one of them is set.
/// The fifth is `entropy_write_epoch` when those bytes were copied. `0` when
/// the bytes are still on disk and this slot will pread them.
type SelectedOffset = (
    PartitionChunkOffset,
    u64,
    Option<Vec<u8>>,
    Option<Vec<u8>>,
    u64,
);

/// Read-ahead pads past a demand span. Oldest live pad is evicted first.
///
/// `order` is a FIFO of `(offset, stamp)`. A hit leaves the FIFO row. Eviction
/// skips a stale stamp, so a remove does not scan the FIFO.
#[derive(Debug, Default)]
pub(super) struct EntropyPadCache {
    order: std::collections::VecDeque<(PartitionChunkOffset, u64)>,
    pads: HashMap<PartitionChunkOffset, CachedPad>,
    bytes: u64,
    next_stamp: u64,
}

#[derive(Debug)]
struct CachedPad {
    bytes: Vec<u8>,
    generation: u64,
    stamp: u64,
    /// `entropy_write_epoch` of the pread that stored `bytes`.
    entropy_epoch: u64,
}

impl EntropyPadCache {
    pub(super) fn clear(&mut self) {
        self.order.clear();
        self.pads.clear();
        self.bytes = 0;
    }

    pub(super) fn invalidate(&mut self, offset: PartitionChunkOffset) {
        self.remove(offset);
    }

    pub(super) fn invalidate_range(
        &mut self,
        start: PartitionChunkOffset,
        end: PartitionChunkOffset,
    ) {
        let offsets: Vec<_> = self
            .pads
            .keys()
            .copied()
            .filter(|offset| *offset >= start && *offset <= end)
            .collect();
        for offset in offsets {
            self.invalidate(offset);
        }
    }

    fn remove(&mut self, offset: PartitionChunkOffset) -> Option<CachedPad> {
        let pad = self.pads.remove(&offset)?;
        self.bytes = self.bytes.saturating_sub(pad.bytes.len() as u64);
        // One stale FIFO row per remove. Compact before that list can grow
        // without bound across a long run of hits.
        if self.order.len() > self.pads.len().saturating_mul(2).saturating_add(16) {
            self.compact_order();
        }
        Some(pad)
    }

    fn compact_order(&mut self) {
        let pads = &self.pads;
        self.order
            .retain(|(offset, stamp)| pads.get(offset).is_some_and(|pad| pad.stamp == *stamp));
    }

    /// Drop the oldest pad that is still stored. Stale FIFO rows are skipped.
    fn evict_oldest(&mut self) -> bool {
        while let Some((offset, stamp)) = self.order.pop_front() {
            let Some(pad) = self.pads.get(&offset) else {
                continue;
            };
            if pad.stamp != stamp {
                continue;
            }
            let pad = self.pads.remove(&offset).expect("stamp matched");
            self.bytes = self.bytes.saturating_sub(pad.bytes.len() as u64);
            return true;
        }
        false
    }

    /// Drop the pad. `Some` only when the generation still matches.
    /// The epoch is the one stored with the bytes.
    fn take(&mut self, offset: PartitionChunkOffset, generation: u64) -> Option<(Vec<u8>, u64)> {
        let pad = self.remove(offset)?;
        (pad.generation == generation).then_some((pad.bytes, pad.entropy_epoch))
    }

    /// Keep `bytes` for `offset`. Evict the oldest pads until it fits.
    /// A pad larger than `cap` is not stored. Returns whether it was stored.
    fn insert(
        &mut self,
        offset: PartitionChunkOffset,
        bytes: Vec<u8>,
        generation: u64,
        cap: u64,
        entropy_epoch: u64,
    ) -> bool {
        let len = bytes.len() as u64;
        if cap == 0 || len == 0 || len > cap {
            return false;
        }
        self.remove(offset);
        while self.bytes.saturating_add(len) > cap {
            if !self.evict_oldest() {
                break;
            }
        }
        if self.bytes.saturating_add(len) > cap {
            return false;
        }
        self.bytes = self.bytes.saturating_add(len);
        let stamp = self.next_stamp;
        self.next_stamp = self.next_stamp.wrapping_add(1);
        self.order.push_back((offset, stamp));
        self.pads.insert(
            offset,
            CachedPad {
                bytes,
                generation,
                stamp,
                entropy_epoch,
            },
        );
        true
    }
}

/// One body whose entropy targets are reserved and not yet in the sweep queue.
struct OccupiedChunk {
    unpacked: Arc<Vec<u8>>,
    data_path: Arc<Vec<u8>>,
    path_hash: ChunkPathHash,
    priority: WritePriority,
    waited: bool,
    notify: Option<SweepNotify>,
    selected: Vec<SelectedOffset>,
}

enum OccupyOutcome {
    /// Reserved one or more entropy offsets for packing.
    Occupied(OccupiedChunk),
    /// No eligible live `Entropy` placement existed on this module.
    NotWriteable,
    /// At least one placement had a live `Entropy` interval, yet none could
    /// be reserved (for example, pending packed `Data` is waiting to flush or
    /// funding changed concurrently).
    BlockedEntropy,
}

enum OccupyFailure {
    Write(WriteDataChunkError),
    /// The offset already has an index write reserved.
    InFlight,
}

#[derive(Default)]
struct SweepQueue {
    /// One slot per offset. Offset order is the span order.
    slots: BTreeMap<PartitionChunkOffset, SweepSlot>,
    /// Slots that already hold entropy. Fold scans this set, not `slots`.
    memory_offsets: BTreeSet<PartitionChunkOffset>,
    /// Live slots at each [`WritePriority`] discriminant.
    priority_slots: [usize; 3],
    /// Memory slots at each priority. A disk backlog does not hide these.
    memory_slots: [usize; 3],
    groups: HashMap<u64, SweepGroup>,
    next_group: u64,
}

fn priority_index(priority: WritePriority) -> usize {
    match priority {
        WritePriority::Migration => 0,
        WritePriority::Packing => 1,
        WritePriority::Ingress => 2,
    }
}

impl SweepQueue {
    fn disk_len(&self) -> usize {
        self.slots.len().saturating_sub(self.memory_offsets.len())
    }

    fn best_priority(&self) -> Option<WritePriority> {
        const ORDER: [WritePriority; 3] = [
            WritePriority::Migration,
            WritePriority::Packing,
            WritePriority::Ingress,
        ];
        ORDER
            .into_iter()
            .find(|priority| self.priority_slots[priority_index(*priority)] > 0)
    }

    /// Returns the slot this offset already held.
    ///
    /// The caller finishes that group and releases its unpacked length.
    /// Dropping the slot leaves the oneshot unfinished and the length in
    /// `queued_unpacked_bytes`.
    fn insert_slot(&mut self, slot: SweepSlot) -> Option<SweepSlot> {
        let offset = slot.offset;
        let displaced = if self.slots.contains_key(&offset) {
            self.remove_slot(offset)
        } else {
            None
        };
        let index = priority_index(slot.priority);
        self.priority_slots[index] = self.priority_slots[index].saturating_add(1);
        if memory_entropy(&slot) {
            self.memory_slots[index] = self.memory_slots[index].saturating_add(1);
            self.memory_offsets.insert(offset);
        }
        self.slots.insert(offset, slot);
        displaced
    }

    fn remove_slot(&mut self, offset: PartitionChunkOffset) -> Option<SweepSlot> {
        let slot = self.slots.remove(&offset)?;
        let index = priority_index(slot.priority);
        self.priority_slots[index] = self.priority_slots[index].saturating_sub(1);
        if self.memory_offsets.remove(&offset) {
            self.memory_slots[index] = self.memory_slots[index].saturating_sub(1);
        }
        Some(slot)
    }
}

/// Wakeups for recall vs write vs entropy. `chunks.dat` is locked only after
/// these counters allow the hold.
pub(super) struct DiskGate {
    recall_waiters: AtomicUsize,
    write_holds: AtomicUsize,
    /// `pread` / `pwrite` calls already handed to the kernel.
    disk_ops: AtomicUsize,
    /// Bytes in those calls. The service-time budget weighs this with `disk_ops`.
    inflight_bytes: AtomicU64,
    /// Callers that hold `chunks.dat` for the whole syscall. In-flight ops
    /// pass the file barrier and do not take this.
    io_exclusive: AtomicUsize,
    /// A packed-write window is owed before the next recall may take the disk.
    recall_flush_owed: AtomicBool,
    /// `storage.recall_io_priority`. When false, a recall does not hold the
    /// disk and other IO does not wait for it.
    recall_io_priority: bool,
    /// Shared rotational HDD coordinator when this module shares an HDD lane.
    /// `None` on NVMe or standalone unit-test modules.
    hdd_device: Mutex<Option<Arc<HddDevice>>>,
    wake: DiskWake,
    queue: Mutex<SweepQueue>,
    sweep_busy: Mutex<()>,
    /// The service thread owns sweeps and flushes while this is set.
    lane_started: AtomicBool,
    lane_stop: AtomicBool,
    /// Set for the life of `run_disk_lane`. External flushes use it to avoid
    /// waiting for themselves.
    lane_thread: Mutex<Option<std::thread::ThreadId>>,
    /// External flush and interval writes wait here. The lane thread runs them.
    handoff: LaneHandoff,
    /// Instant when a failed packed write may be tried again. `None` after a
    /// successful commit, and when no commit has failed.
    write_retry_at: Mutex<Option<Instant>>,
    #[cfg(test)]
    last_commit_thread: Mutex<Option<std::thread::ThreadId>>,
    #[cfg(any(test, feature = "bench"))]
    pub(super) entropy_preads: AtomicU64,
    /// Bytes of entropy preads issued. One span is one pread, holes included.
    #[cfg(any(test, feature = "bench"))]
    pub(super) entropy_pread_bytes: AtomicU64,
    /// Queued chunks served by those preads. Hole bytes are not slots.
    #[cfg(any(test, feature = "bench"))]
    pub(super) entropy_pread_slots: AtomicU64,
    /// Read-ahead pads copied into a sweep slot.
    #[cfg(any(test, feature = "bench"))]
    pub(super) entropy_readahead_hits: AtomicU64,
    /// Read-ahead pads stored after a pread.
    #[cfg(any(test, feature = "bench"))]
    pub(super) entropy_readahead_stores: AtomicU64,
    /// Non-recall `pread`s from `read_chunks`. One contiguous disk run is one
    /// call when the run fits the recall range.
    #[cfg(test)]
    pub(super) source_preads: AtomicU64,
    /// Sweep-queue publishes. One contiguous run is one publish.
    #[cfg(test)]
    pub(super) enqueue_notifies: AtomicU64,
    /// Disk slots a span walk has examined. A rebuild of every span counts
    /// the whole backlog on every take.
    #[cfg(test)]
    pub(super) span_walk_slots: AtomicU64,
    /// One armed pause in the entropy-copy windows. Production builds omit it.
    #[cfg(any(test, feature = "test-utils"))]
    entropy_pack_pause: super::PauseGate<EntropyPackPause>,
    /// Instants `finish_span_read` uses as the pread return, one per span.
    #[cfg(test)]
    span_read_done: Mutex<Vec<(u32, Instant)>>,
    /// Instant `read_exact_at` returned, taken before `read_done`.
    /// A stamp from before that return is earlier than this.
    #[cfg(test)]
    span_pread_returned: Mutex<Vec<(u32, Instant)>>,
    /// Ingress stages recorded for this module. The histogram has no test reader.
    #[cfg(test)]
    ingest_stages: Mutex<Vec<(&'static str, Duration)>>,
    /// Holds each inflight pread after `read_exact_at` returns.
    #[cfg(test)]
    inflight_pread_hold: InflightPreadHold,
    /// Replaces `SWEEP_WAIT` inside `drain_entropy_queue` when set.
    #[cfg(test)]
    sweep_wait_override: Mutex<Option<Duration>>,
    /// When set, every sweep wait bumps the wake epoch before it checks it.
    /// A second thread can miss that window. This lands the wake after `seen`
    /// was sampled and before the deadline check.
    #[cfg(test)]
    notify_on_wait: AtomicBool,
    /// Commits that reached the `pwrite` section. An empty batch does not count.
    #[cfg(test)]
    commit_calls: AtomicU64,
    /// Remaining injected `pwrite` failures. Each taken failure is one `EIO`.
    #[cfg(test)]
    pwrite_fail_remaining: AtomicU64,
}

/// Test barrier around a copied entropy pad. The slot is not in the sweep
/// queue at either point, so `fail_sweep_offset` cannot see it.
#[cfg(any(test, feature = "test-utils"))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum EntropyPackPause {
    /// The pad or pending entropy is copied. `push_occupied` has not run.
    AfterEntropyCopied,
    /// The pre-XOR check passed. The XOR has not run.
    BeforePackXor,
}

/// One posted flush or interval write, and the result the waiter collects.
struct LaneHandoff {
    mu: Mutex<LaneHandoffState>,
    cv: Condvar,
}

struct LaneHandoffState {
    next: u64,
    completed_until: u64,
    /// Exclusive end. A force flush is owed while this is past `completed_until`.
    force_through: u64,
    /// Exclusive end. A full interval rewrite is owed while this is past
    /// `completed_until`.
    persist_through: u64,
    /// Exclusive end. An index registration WAL sync is owed while this is past
    /// `completed_until`.
    sync_index_through: u64,
    outcome: HashMap<u64, LaneOutcome>,
}

enum LaneOutcome {
    Done,
    Failed(String),
}

struct LaneRequest {
    /// Tickets in `completed_until..mark` finish with this request.
    mark: u64,
    force: bool,
    persist: bool,
    sync_index: bool,
}

/// The lane did not run the posted work, or the work failed.
pub(super) enum LaneHandoffError {
    /// The lane is stopping or already gone. The caller writes on its own thread.
    Stopped,
    Failed(String),
}

impl LaneHandoff {
    fn new() -> Self {
        Self {
            mu: Mutex::new(LaneHandoffState {
                next: 0,
                completed_until: 0,
                force_through: 0,
                persist_through: 0,
                sync_index_through: 0,
                outcome: HashMap::new(),
            }),
            cv: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, LaneHandoffState> {
        lock_unpoison(&self.mu)
    }

    fn post(&self, force: bool, persist: bool, sync_index: bool) -> u64 {
        let mut state = self.lock();
        let ticket = state.next;
        state.next = state.next.saturating_add(1);
        if force {
            state.force_through = state.next;
        }
        if persist {
            state.persist_through = state.next;
        }
        if sync_index {
            state.sync_index_through = state.next;
        }
        self.cv.notify_all();
        ticket
    }

    fn pending(&self) -> bool {
        let state = self.lock();
        state.completed_until < state.next
            && (state.force_through > state.completed_until
                || state.persist_through > state.completed_until
                || state.sync_index_through > state.completed_until)
    }

    fn take(&self) -> Option<LaneRequest> {
        let mut state = self.lock();
        if state.completed_until >= state.next {
            return None;
        }
        let force = state.force_through > state.completed_until;
        let persist = state.persist_through > state.completed_until;
        let sync_index = state.sync_index_through > state.completed_until;
        if !force && !persist && !sync_index {
            return None;
        }
        let mark = state.next;
        // Drop the watermark we are about to run. A post during the work
        // raises it again and the next take sees that request.
        if force {
            state.force_through = state.completed_until;
        }
        if persist {
            state.persist_through = state.completed_until;
        }
        if sync_index {
            state.sync_index_through = state.completed_until;
        }
        Some(LaneRequest {
            mark,
            force,
            persist,
            sync_index,
        })
    }

    fn finish(&self, mark: u64, error: Option<String>) {
        let mut state = self.lock();
        let start = state.completed_until;
        if mark > start {
            for ticket in start..mark {
                let stored = match &error {
                    Some(error) => LaneOutcome::Failed(error.clone()),
                    None => LaneOutcome::Done,
                };
                state.outcome.insert(ticket, stored);
            }
            state.completed_until = mark;
        }
        self.cv.notify_all();
    }

    fn wait(&self, ticket: u64, lane_started: &AtomicBool) -> Result<(), LaneHandoffError> {
        let mut state = self.lock();
        loop {
            if let Some(outcome) = state.outcome.remove(&ticket) {
                return match outcome {
                    LaneOutcome::Done => Ok(()),
                    LaneOutcome::Failed(error) => Err(LaneHandoffError::Failed(error)),
                };
            }
            if !lane_started.load(Ordering::Acquire) {
                return Err(LaneHandoffError::Stopped);
            }
            state = self.cv.wait(state).unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn wake(&self) {
        let _state = self.lock();
        self.cv.notify_all();
    }
}

/// Decrements `disk_ops` and `inflight_bytes` when the kernel call returns.
struct OpGuard<'a> {
    disk: &'a DiskGate,
    bytes: u64,
}

/// Stable chunk file with a barrier for exclusive operations.
#[derive(Debug)]
pub(crate) struct SharedChunkFile {
    file: File,
    exclusive: Mutex<()>,
}

impl SharedChunkFile {
    pub(crate) fn new(file: File) -> Self {
        Self {
            file,
            exclusive: Mutex::new(()),
        }
    }

    pub(crate) fn file(&self) -> &File {
        &self.file
    }

    pub(crate) fn lock(&self) -> std::sync::LockResult<MutexGuard<'_, ()>> {
        self.exclusive.lock()
    }

    #[cfg(test)]
    pub(crate) fn try_lock(&self) -> std::sync::TryLockResult<MutexGuard<'_, ()>> {
        self.exclusive.try_lock()
    }
}

/// The file lock drops before the exclusive count. A new operation must not
/// start while this guard holds the mutex.
pub(super) struct ChunkFile<'a> {
    file: &'a File,
    _lock: MutexGuard<'a, ()>,
    _exclusive: ClearExclusive<'a>,
}

struct ClearExclusive<'a> {
    disk: &'a DiskGate,
}

struct SpanLoad {
    start: PartitionChunkOffset,
    buf: Vec<u8>,
    /// `entropy_write_epoch` captured before this pread.
    entropy_epoch: u64,
    /// When `read_exact_at` returned. Later spans must not inherit this.
    read_done: Instant,
}

/// Test hold after an inflight entropy pread returns. Production builds omit it.
#[cfg(test)]
struct InflightPreadHold {
    state: Mutex<(bool, usize, bool)>,
    cv: Condvar,
}

#[cfg(test)]
impl InflightPreadHold {
    fn new() -> Self {
        Self {
            state: Mutex::new((false, 0, false)),
            cv: Condvar::new(),
        }
    }

    fn arm(&self) {
        *lock_unpoison(&self.state) = (true, 0, false);
    }

    fn wait_after_pread(&self) {
        let mut s = lock_unpoison(&self.state);
        if !s.0 {
            return;
        }
        s.1 = s.1.saturating_add(1);
        self.cv.notify_all();
        while !s.2 {
            s = self.cv.wait(s).unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn wait_arrived(&self, count: usize, timeout: Duration) -> bool {
        let (s, _) = self
            .cv
            .wait_timeout_while(lock_unpoison(&self.state), timeout, |s| s.1 < count)
            .unwrap_or_else(PoisonError::into_inner);
        s.1 >= count
    }

    fn release(&self) {
        lock_unpoison(&self.state).2 = true;
        self.cv.notify_all();
    }
}

pub(super) struct WriteHold<'a> {
    gate: &'a DiskGate,
}

/// Drops the recall count even when the read returns with an error.
pub(super) struct RecallHold<'a> {
    gate: &'a DiskGate,
    _hdd_guard: Option<HddRecallGuard>,
}

impl std::fmt::Debug for DiskGate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DiskGate")
            .field("recall_waiters", &self.recall_waiters)
            .field("write_holds", &self.write_holds)
            .field("disk_ops", &self.disk_ops.load(Ordering::SeqCst))
            .field("io_exclusive", &self.io_exclusive.load(Ordering::SeqCst))
            .finish_non_exhaustive()
    }
}

impl Deref for ChunkFile<'_> {
    type Target = File;

    fn deref(&self) -> &Self::Target {
        self.file
    }
}

impl Drop for OpGuard<'_> {
    fn drop(&mut self) {
        self.disk.finish_op(self.bytes);
    }
}

impl Drop for ClearExclusive<'_> {
    fn drop(&mut self) {
        self.disk.end_exclusive_io();
    }
}

impl DiskGate {
    pub(super) fn new(recall_io_priority: bool) -> Self {
        Self {
            recall_waiters: AtomicUsize::new(0),
            write_holds: AtomicUsize::new(0),
            disk_ops: AtomicUsize::new(0),
            inflight_bytes: AtomicU64::new(0),
            io_exclusive: AtomicUsize::new(0),
            recall_flush_owed: AtomicBool::new(false),
            recall_io_priority,
            hdd_device: Mutex::new(None),
            wake: DiskWake::new(),
            queue: Mutex::new(SweepQueue::default()),
            sweep_busy: Mutex::new(()),
            lane_started: AtomicBool::new(false),
            lane_stop: AtomicBool::new(false),
            lane_thread: Mutex::new(None),
            handoff: LaneHandoff::new(),
            write_retry_at: Mutex::new(None),
            #[cfg(test)]
            last_commit_thread: Mutex::new(None),
            #[cfg(any(test, feature = "bench"))]
            entropy_preads: AtomicU64::new(0),
            #[cfg(any(test, feature = "bench"))]
            entropy_pread_bytes: AtomicU64::new(0),
            #[cfg(any(test, feature = "bench"))]
            entropy_pread_slots: AtomicU64::new(0),
            #[cfg(any(test, feature = "bench"))]
            entropy_readahead_hits: AtomicU64::new(0),
            #[cfg(any(test, feature = "bench"))]
            entropy_readahead_stores: AtomicU64::new(0),
            #[cfg(test)]
            source_preads: AtomicU64::new(0),
            #[cfg(test)]
            enqueue_notifies: AtomicU64::new(0),
            #[cfg(test)]
            span_walk_slots: AtomicU64::new(0),
            #[cfg(any(test, feature = "test-utils"))]
            entropy_pack_pause: super::PauseGate::new(),
            #[cfg(test)]
            span_read_done: Mutex::new(Vec::new()),
            #[cfg(test)]
            span_pread_returned: Mutex::new(Vec::new()),
            #[cfg(test)]
            ingest_stages: Mutex::new(Vec::new()),
            #[cfg(test)]
            inflight_pread_hold: InflightPreadHold::new(),
            #[cfg(test)]
            sweep_wait_override: Mutex::new(None),
            #[cfg(test)]
            notify_on_wait: AtomicBool::new(false),
            #[cfg(test)]
            commit_calls: AtomicU64::new(0),
            #[cfg(test)]
            pwrite_fail_remaining: AtomicU64::new(0),
        }
    }

    /// Park the next occupy after the offset is reserved. The sweep has not
    /// taken the slot, so `has_in_flight_index_for` stays true.
    #[cfg(any(test, feature = "test-utils"))]
    pub(super) fn hold_after_entropy_copied(&self) {
        self.entropy_pack_pause
            .arm(EntropyPackPause::AfterEntropyCopied);
    }

    /// `true` once [`Self::hold_after_entropy_copied`] has stopped a writer.
    #[cfg(any(test, feature = "test-utils"))]
    pub(super) fn after_entropy_copied_arrived(&self, timeout: Duration) -> bool {
        self.entropy_pack_pause.wait_arrived(timeout)
    }

    /// Release whichever entropy-copy pause is armed.
    #[cfg(any(test, feature = "test-utils"))]
    pub(super) fn release_entropy_pack_pause(&self) {
        self.entropy_pack_pause.release();
    }

    /// Test drain bound. Production uses `SWEEP_WAIT`.
    #[cfg(test)]
    pub(super) fn set_sweep_wait_for_test(&self, wait: Duration) {
        *lock_unpoison(&self.sweep_wait_override) = Some(wait);
    }

    #[cfg(test)]
    fn sweep_wait_for_test(&self) -> Option<Duration> {
        *lock_unpoison(&self.sweep_wait_override)
    }

    /// The next sweep waits see a wake that arrived after `seen` was sampled.
    #[cfg(test)]
    pub(super) fn set_notify_on_wait_for_test(&self, enabled: bool) {
        self.notify_on_wait.store(enabled, Ordering::SeqCst);
    }

    pub(super) fn bind_lane_thread(&self) {
        *lock_unpoison(&self.lane_thread) = Some(std::thread::current().id());
    }

    pub(super) fn unbind_lane_thread(&self) {
        *lock_unpoison(&self.lane_thread) = None;
    }

    /// True on the thread that is inside `run_disk_lane`.
    pub(super) fn on_lane_thread(&self) -> bool {
        lock_unpoison(&self.lane_thread).as_ref() == Some(&std::thread::current().id())
    }

    #[cfg(test)]
    pub(super) fn lane_thread_id(&self) -> Option<std::thread::ThreadId> {
        *lock_unpoison(&self.lane_thread)
    }

    #[cfg(test)]
    pub(super) fn record_commit_thread(&self) {
        self.commit_calls.fetch_add(1, Ordering::SeqCst);
        *lock_unpoison(&self.last_commit_thread) = Some(std::thread::current().id());
    }

    /// Commits that reached the `pwrite` section.
    #[cfg(test)]
    pub(super) fn commit_calls(&self) -> u64 {
        self.commit_calls.load(Ordering::SeqCst)
    }

    /// The next `count` lane `pwrite`s fail before the kernel write.
    #[cfg(test)]
    pub(super) fn fail_next_pwrites(&self, count: u64) {
        self.pwrite_fail_remaining.store(count, Ordering::SeqCst);
    }

    #[cfg(test)]
    fn take_pwrite_failure(&self) -> bool {
        loop {
            let left = self.pwrite_fail_remaining.load(Ordering::SeqCst);
            if left == 0 {
                return false;
            }
            if self
                .pwrite_fail_remaining
                .compare_exchange(left, left - 1, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                return true;
            }
        }
    }

    #[cfg(test)]
    pub(super) fn last_commit_thread_id(&self) -> Option<std::thread::ThreadId> {
        *lock_unpoison(&self.last_commit_thread)
    }

    /// Ask the lane to drain every pending run. `Stopped` means this caller
    /// must drain them itself. The wait does not take the sync lock.
    pub(super) fn request_lane_force(&self) -> Result<(), LaneHandoffError> {
        self.request_lane(true, false, false)
    }

    /// Ask the lane to write the live interval map. `Stopped` means this
    /// caller must write the files itself.
    pub(super) fn request_lane_persist(&self) -> Result<(), LaneHandoffError> {
        self.request_lane(false, true, false)
    }

    /// Ask the lane to sync pending RocksDB index registrations at the next
    /// quantum/sub-extent boundary. `Stopped` means this caller syncs directly.
    pub(super) fn request_lane_sync_index(&self) -> Result<(), LaneHandoffError> {
        self.request_lane(false, false, true)
    }

    fn request_lane(
        &self,
        force: bool,
        persist: bool,
        sync_index: bool,
    ) -> Result<(), LaneHandoffError> {
        if self.on_lane_thread() || !self.lane_running() {
            return Err(LaneHandoffError::Stopped);
        }
        let ticket = self.handoff.post(force, persist, sync_index);
        self.notify();
        self.handoff.wait(ticket, &self.lane_started)
    }

    /// The next pass owes an external flush or a full interval rewrite.
    pub(super) fn lane_request_pending(&self) -> bool {
        self.handoff.pending()
    }

    fn take_lane_request(&self) -> Option<LaneRequest> {
        self.handoff.take()
    }

    fn finish_lane_request(&self, mark: u64, error: Option<String>) {
        self.handoff.finish(mark, error);
    }

    fn wake_lane_handoff(&self) {
        self.handoff.wake();
    }

    /// Returns false when a lane thread is already marked running.
    pub(super) fn prepare_lane(&self) -> bool {
        self.lane_stop.store(false, Ordering::Release);
        self.lane_started
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    pub(super) fn clear_lane(&self) {
        self.lane_started.store(false, Ordering::Release);
    }

    pub(super) fn lane_running(&self) -> bool {
        self.lane_started.load(Ordering::Acquire)
    }

    pub(super) fn request_stop(&self) {
        self.lane_stop.store(true, Ordering::Release);
        self.notify();
    }

    pub(super) fn stop_requested(&self) -> bool {
        self.lane_stop.load(Ordering::Acquire)
    }

    pub(super) fn notify(&self) {
        self.wake.notify();
        self.notify_hdd_wake();
    }

    fn hdd_device_cloned(&self) -> Option<Arc<HddDevice>> {
        lock_unpoison(&self.hdd_device).clone()
    }

    pub(super) fn notify_hdd_wake(&self) {
        if let Some(dev) = self.hdd_device_cloned() {
            dev.wake.notify();
        }
    }

    pub(super) fn attach_hdd_device(&self, device: Arc<HddDevice>) {
        *lock_unpoison(&self.hdd_device) = Some(device);
    }

    pub(super) fn detach_hdd_device(&self) {
        *lock_unpoison(&self.hdd_device) = None;
    }

    pub(super) fn hdd_lane_attached(&self) -> bool {
        lock_unpoison(&self.hdd_device).is_some()
    }

    pub(super) fn hdd_recall_step_allowed(&self, global_step: u64, min_interval_ms: u64) -> bool {
        if min_interval_ms == 0 {
            return true;
        }
        match self.hdd_device_cloned() {
            Some(dev) => dev.recall_step_allowed(global_step, min_interval_ms),
            None => true,
        }
    }

    fn sweep_lock_free(&self) -> bool {
        match self.sweep_busy.try_lock() {
            Ok(guard) => {
                drop(guard);
                true
            }
            Err(TryLockError::WouldBlock) => false,
            Err(TryLockError::Poisoned(poisoned)) => {
                drop(poisoned.into_inner());
                true
            }
        }
    }

    fn lock_wake(&self) -> MutexGuard<'_, ()> {
        self.wake.lock()
    }

    /// A mining recall holds the disk for other IO. With
    /// `recall_io_priority` false the recall shares the disk and this stays
    /// clear while its preads run.
    pub(super) fn recall_holds(&self) -> bool {
        self.recall_io_priority && self.recall_waiters.load(Ordering::SeqCst) > 0
    }

    /// Recall, a file holder, and a full service budget all block a new submit.
    fn disk_available(&self) -> bool {
        !self.recall_holds()
            && self.write_holds.load(Ordering::SeqCst) == 0
            && self.io_exclusive.load(Ordering::SeqCst) == 0
            && self.disk_ops.load(Ordering::SeqCst) < INFLIGHT_WRITES
            && self.budget_allows(self.disk_ops.load(Ordering::SeqCst), 0)
    }

    /// No lane `pread` or `pwrite` is in the kernel, and no syscall holds the file.
    /// Room left in the service budget is still busy.
    pub(super) fn no_chunk_command(&self) -> bool {
        self.disk_ops.load(Ordering::SeqCst) == 0 && self.io_exclusive.load(Ordering::SeqCst) == 0
    }

    /// No recall hold, write hold, exclusive IO, or in-kernel chunk command.
    /// A short packed write waits for a neighbor only while this is false.
    /// A short entropy span may wait while this is true.
    pub(super) fn chunk_disk_idle(&self) -> bool {
        self.disk_ops.load(Ordering::SeqCst) == 0
            && !self.recall_holds()
            && self.write_holds.load(Ordering::SeqCst) == 0
            && self.io_exclusive.load(Ordering::SeqCst) == 0
    }

    /// Time left before a failed packed write may be tried again.
    /// `None` when no retry is waiting, or the deadline has already passed.
    /// Zero is not pending: the lane wait drops a zero timeout and then
    /// waits with no timeout, so an expired deadline must look unset.
    pub(super) fn write_retry_remaining(&self) -> Option<Duration> {
        let at = (*lock_unpoison(&self.write_retry_at))?;
        let remain = at.saturating_duration_since(Instant::now());
        if remain.is_zero() { None } else { Some(remain) }
    }

    /// True while [`Self::write_retry_remaining`] is still in the future.
    pub(super) fn write_retry_pending(&self) -> bool {
        self.write_retry_remaining().is_some()
    }

    fn arm_write_retry(&self) {
        *lock_unpoison(&self.write_retry_at) = Some(Instant::now() + WRITE_RETRY_BACKOFF);
    }

    fn clear_write_retry(&self) {
        *lock_unpoison(&self.write_retry_at) = None;
    }

    /// One tiny in-flight write. Tests use it so a short command stays queued.
    #[cfg(test)]
    pub(super) fn occupy_for_test(&self) {
        assert!(
            self.try_submit_write(INFLIGHT_WRITES, 1),
            "occupy the chunk disk for a test"
        );
    }

    /// Drops the command from [`Self::occupy_for_test`] and wakes the lane.
    #[cfg(test)]
    pub(super) fn release_for_test(&self) {
        self.finish_op(1);
    }

    pub(super) fn begin_recall(&self) -> RecallHold<'_> {
        let hdd_guard = self.hdd_device_cloned().map(|dev| dev.begin_recall());
        let mut guard = self.lock_wake();
        // Do not count this recall yet. The owed window has to submit, and a
        // recall waiter would make that submit wait for this recall.
        while self.recall_flush_owed.load(Ordering::SeqCst) {
            guard = self.wake.wait(guard);
        }
        self.recall_waiters.fetch_add(1, Ordering::SeqCst);
        self.wake.notify_locked();
        drop(guard);
        RecallHold {
            gate: self,
            _hdd_guard: hdd_guard,
        }
    }

    /// Block the next recall until one packed-write window commits.
    pub(super) fn arm_recall_flush(&self) {
        let _guard = self.lock_wake();
        self.recall_flush_owed.store(true, Ordering::SeqCst);
        self.wake.notify_locked();
    }

    pub(super) fn clear_recall_flush(&self) {
        let _guard = self.lock_wake();
        self.recall_flush_owed.store(false, Ordering::SeqCst);
        self.wake.notify_locked();
    }

    pub(super) fn recall_flush_is_owed(&self) -> bool {
        self.recall_flush_owed.load(Ordering::SeqCst)
    }

    /// Reserve one kernel call of `next_bytes`. Fails when a recall is waiting,
    /// someone holds the file, the count cap is full, or the service budget
    /// cannot take another command. An idle disk takes one command anyway.
    /// A write hold also blocks a read: the flush already owns the disk.
    fn try_submit_read(&self, limit: usize, next_bytes: u64) -> bool {
        self.try_submit(limit, true, next_bytes)
    }

    /// Wait until exclusive I/O and in-flight ops finish, then reserve one read
    /// slot of `next_bytes`. Returns `false` immediately if a mining recall or
    /// packed-write hold takes priority before or during the wait.
    fn submit_read_blocking(&self, next_bytes: u64) -> bool {
        let mut guard = self.lock_wake();
        loop {
            if self.recall_holds() || self.writes_active() {
                return false;
            }
            if !self.submit_blocked(1, true, next_bytes) {
                self.disk_ops.fetch_add(1, Ordering::SeqCst);
                self.inflight_bytes.fetch_add(next_bytes, Ordering::SeqCst);
                return true;
            }
            guard = self.wake.wait(guard);
        }
    }

    fn try_submit_write(&self, limit: usize, next_bytes: u64) -> bool {
        self.try_submit(limit, false, next_bytes)
    }

    fn try_submit(&self, limit: usize, is_read: bool, next_bytes: u64) -> bool {
        let _guard = self.lock_wake();
        if self.submit_blocked(limit, is_read, next_bytes) {
            return false;
        }
        self.disk_ops.fetch_add(1, Ordering::SeqCst);
        self.inflight_bytes.fetch_add(next_bytes, Ordering::SeqCst);
        true
    }

    fn submit_blocked(&self, limit: usize, is_read: bool, next_bytes: u64) -> bool {
        let count = self.disk_ops.load(Ordering::SeqCst);
        self.recall_holds()
            || self.io_exclusive.load(Ordering::SeqCst) > 0
            || count >= limit
            || (is_read && self.write_holds.load(Ordering::SeqCst) > 0)
            || !self.budget_allows(count, next_bytes)
    }

    /// `count == 0` admits the command. Otherwise count and bytes together
    /// must stay inside `SERVICE_BUDGET_US`.
    fn budget_allows(&self, count: usize, next_bytes: u64) -> bool {
        if count == 0 {
            return true;
        }
        if count >= INFLIGHT_WRITES {
            return false;
        }
        let bytes = self
            .inflight_bytes
            .load(Ordering::SeqCst)
            .saturating_add(next_bytes);
        service_us(count as u64 + 1, bytes) <= SERVICE_BUDGET_US
    }

    fn finish_op(&self, bytes: u64) {
        let guard = self.lock_wake();
        let prev = self.disk_ops.fetch_sub(1, Ordering::SeqCst);
        debug_assert!(prev > 0);
        let prev_bytes = self.inflight_bytes.fetch_sub(bytes, Ordering::SeqCst);
        debug_assert!(prev_bytes >= bytes);
        self.wake.notify_locked();
        drop(guard);
        self.notify_hdd_wake();
    }

    fn begin_exclusive_io(&self) {
        let guard = self.lock_wake();
        self.io_exclusive.fetch_add(1, Ordering::SeqCst);
        self.wake.notify_locked();
        self.wait_for_disk_ops(guard);
    }

    fn end_exclusive_io(&self) {
        let guard = self.lock_wake();
        let prev = self.io_exclusive.fetch_sub(1, Ordering::SeqCst);
        debug_assert!(prev > 0);
        self.wake.notify_locked();
        drop(guard);
        self.notify_hdd_wake();
    }

    /// The mutex is taken only after in-flight calls have returned.
    pub(super) fn lock_chunks<'a>(&'a self, file: &'a Arc<SharedChunkFile>) -> ChunkFile<'a> {
        self.begin_exclusive_io();
        ChunkFile {
            file: file.file(),
            _lock: file.lock().unwrap_or_else(PoisonError::into_inner),
            _exclusive: ClearExclusive { disk: self },
        }
    }

    /// Block until kernel calls already submitted have returned.
    fn wait_until_idle(&self) {
        let guard = self.lock_wake();
        self.wait_for_disk_ops(guard);
    }

    fn wait_for_disk_ops(&self, mut guard: MutexGuard<'_, ()>) {
        while self.disk_ops.load(Ordering::SeqCst) > 0 {
            guard = self.wake.wait(guard);
        }
    }

    /// Block until `next_bytes` can be submitted within `limit`, or a recall
    /// holds the disk. The check and the wait share the wake lock.
    fn wait_for_write_slot(&self, limit: usize, next_bytes: u64) {
        let mut guard = self.lock_wake();
        while !self.recall_holds() && self.submit_blocked(limit, false, next_bytes) {
            guard = self.wake.wait(guard);
        }
    }

    pub(super) fn hold_writes(&self) -> WriteHold<'_> {
        let _guard = self.lock_wake();
        self.write_holds.fetch_add(1, Ordering::SeqCst);
        self.wake.notify_locked();
        WriteHold { gate: self }
    }

    /// Wait until no mining recall is queued or in progress.
    /// A recall that does not hold the disk is not waited on.
    pub(super) fn yield_to_recall(&self) {
        if !self.recall_io_priority {
            return;
        }
        let mut guard = self.lock_wake();
        while self.recall_waiters.load(Ordering::SeqCst) > 0 {
            guard = self.wake.wait(guard);
        }
    }

    /// Wait until mining recall is clear, or until `deadline`.
    /// Returns false when the deadline passes while a recall still holds the disk.
    /// A recall that does not hold the disk is not waited on.
    pub(super) fn yield_to_recall_until(&self, deadline: Instant) -> bool {
        if !self.recall_io_priority {
            return true;
        }
        let mut guard = self.lock_wake();
        while self.recall_waiters.load(Ordering::SeqCst) > 0 {
            let Some(remain) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            if remain.is_zero() {
                return false;
            }
            guard = self.wake.wait_timeout(guard, remain);
        }
        true
    }

    /// Wait until a packed-chunk flush releases the disk.
    pub(super) fn yield_to_writes(&self) {
        let mut guard = self.lock_wake();
        while self.write_holds.load(Ordering::SeqCst) > 0 {
            guard = self.wake.wait(guard);
        }
    }

    fn writes_active(&self) -> bool {
        self.write_holds.load(Ordering::SeqCst) > 0
    }

    fn queue(&self) -> std::sync::MutexGuard<'_, SweepQueue> {
        lock_unpoison(&self.queue)
    }

    #[cfg(feature = "bench")]
    pub(super) fn bench_sweep_slots(&self) -> usize {
        self.queue().slots.len()
    }

    fn try_sweep_busy(&self) -> Option<SweepBusy<'_>> {
        let guard = match self.sweep_busy.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::WouldBlock) => return None,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
        };
        Some(SweepBusy {
            gate: self,
            guard: Some(guard),
        })
    }
}

/// Holds the sweep lock. Releasing it wakes waiters, so a caller that found
/// the lock taken can sleep on the condvar until this sweep returns.
struct SweepBusy<'a> {
    gate: &'a DiskGate,
    guard: Option<MutexGuard<'a, ()>>,
}

impl Drop for SweepBusy<'_> {
    fn drop(&mut self) {
        self.guard.take();
        self.gate.wake.notify();
        self.gate.notify_hdd_wake();
    }
}

impl Drop for WriteHold<'_> {
    fn drop(&mut self) {
        let guard = self.gate.lock_wake();
        self.gate.write_holds.fetch_sub(1, Ordering::SeqCst);
        self.gate.wake.notify_locked();
        drop(guard);
        self.gate.notify_hdd_wake();
    }
}

impl Drop for RecallHold<'_> {
    fn drop(&mut self) {
        let guard = self.gate.lock_wake();
        self.gate.recall_waiters.fetch_sub(1, Ordering::SeqCst);
        self.gate.wake.notify_locked();
        drop(guard);
        self.gate.notify_hdd_wake();
    }
}

/// Clears the owed recall flush on every exit, including a write error.
struct ClearRecallFlush<'a> {
    disk: &'a DiskGate,
}

impl Drop for ClearRecallFlush<'_> {
    fn drop(&mut self) {
        self.disk.clear_recall_flush();
    }
}

impl StorageModule {
    /// Mining recall. Announced before `chunks.dat` is locked, so a sweep or
    /// write that has not taken the file yet yields. The `pread`s stay on this
    /// caller and overlap `pwrite`s already in the kernel. The lane submits no
    /// new write while the hold is set.
    pub fn read_recall_chunks(
        &self,
        chunk_range: Interval<PartitionChunkOffset>,
    ) -> eyre::Result<super::RecallChunks> {
        let (chunks, rows) = {
            let _recall = self.disk.begin_recall();
            self.read_recall_inner(chunk_range, true)?
        };
        if let Err(error) = self.flush_after_recall() {
            tracing::error!(
                "Couldn't flush packed chunks after recall for storage_module {}: {error}",
                self.id
            );
        }
        // Entropy stays behind the packed window. The lane sweeps itself.
        // Do not confirm checksum suspects on this thread: a durable point
        // holds `sync_in_progress` inside `yield_to_recall`, so taking that
        // lock under the recall deadlocks. With no lane there is no service
        // tick, so confirm once the hold has dropped.
        if !self.disk.lane_running() {
            self.pump_entropy_reads();
            self.confirm_crc_suspects();
        }
        Ok(super::RecallChunks { chunks, rows })
    }

    /// Without a lane thread, commit one window before the caller returns.
    /// The lane thread does this itself: it keeps a window in flight and
    /// stops submitting while a recall holds the disk.
    fn flush_after_recall(&self) -> eyre::Result<()> {
        if self.disk.lane_running() {
            return Ok(());
        }
        if !self.has_pending_writes() {
            return Ok(());
        }
        self.disk.arm_recall_flush();
        match self.sync_in_progress.try_lock() {
            Ok(guard) => drop(guard),
            Err(TryLockError::WouldBlock) => {
                self.disk.clear_recall_flush();
                return Ok(());
            }
            Err(TryLockError::Poisoned(poisoned)) => drop(poisoned.into_inner()),
        }
        self.flush_packed_window()
    }

    fn flush_packed_window(&self) -> eyre::Result<()> {
        let _clear = ClearRecallFlush { disk: &self.disk };
        // No-lane callers flush one small window. The lane passes INFLIGHT_WRITES.
        self.commit_pending_runs(false, Some(INFLIGHT_DISK_OPS), false)
    }

    /// One entropy sweep when the disk is free, plus entropy already in memory.
    /// The service tick calls this after the packed-write flush.
    pub fn pump_entropy_reads(&self) {
        if self.disk.recall_holds() || self.disk.writes_active() {
            return;
        }
        self.fold_memory_entropy();
        if self.disk.lane_running() {
            let _ = self.sweep_spans(INFLIGHT_WRITES, false);
        } else {
            let _ = self.sweep_one();
        }
    }

    /// Occupy entropy targets and return. The sweep packs them later.
    /// Unpacked bytes count toward `pending_write_bytes`.
    pub fn deposit_data_chunk(&self, chunk: &UnpackedChunk) -> Result<(), WriteDataChunkError> {
        self.enqueue_unpacked(chunk, WritePriority::Migration, false)
            .map(|_| ())
    }

    /// Publish every body in `chunks` before waking the lane once.
    /// Migration uses this so a contiguous run is one entropy span.
    pub fn deposit_data_chunks(
        &self,
        chunks: &[UnpackedChunk],
    ) -> Result<Vec<BatchEnqueueItem>, WriteDataChunkError> {
        self.enqueue_unpacked_batch(chunks, WritePriority::Migration)
    }

    /// Same publish as [`Self::deposit_data_chunks`], at ingress priority.
    /// Data sync uses this for one fetched contiguous run.
    pub fn enqueue_ingress_batch(
        &self,
        chunks: &[UnpackedChunk],
    ) -> Result<Vec<BatchEnqueueItem>, WriteDataChunkError> {
        self.enqueue_unpacked_batch(chunks, WritePriority::Ingress)
    }

    /// Single-lookup ingress enqueue for [`ModuleWritePolicy::Enqueue`].
    ///
    /// Resolves `partition_offsets_for_commitment_chunk` once and reuses those
    /// offsets for occupancy / ceiling / pause / enqueue checks, eliminating
    /// the duplicate RocksDB reads previously incurred by calling
    /// `get_writeable_offsets`, `has_in_flight_index_for`, and
    /// `enqueue_ingress_batch` separately.
    pub fn enqueue_ingress_chunk(
        &self,
        chunk: &UnpackedChunk,
    ) -> Result<IngressEnqueueOutcome, IngressEnqueueError> {
        let Some(partition_offsets) = super::index_read_metrics::trace_index_read(
            super::index_read_metrics::PLACEMENT,
            || {
                self.partition_offsets_for_commitment_chunk(
                    chunk.data_commitment(&self.config.data_tree_geometry()),
                    chunk.tx_offset,
                )
            },
        )
        .map_err(IngressEnqueueError::Lookup)?
        else {
            return Ok(IngressEnqueueOutcome::NotWriteable { in_flight: false });
        };

        if partition_offsets.is_empty() {
            return Ok(IngressEnqueueOutcome::NotWriteable { in_flight: false });
        }

        // Preserve exact ceiling / pause semantics: modules with no writeable
        // entropy offsets for this chunk return `NotWriteable` rather than
        // reporting `AtMemoryCeiling` or `WritesPaused`.
        let at_ceiling = self.pending_write_bytes() >= self.pending_memory_ceiling_bytes();
        let writes_paused = self.data_writes_paused();
        if at_ceiling || writes_paused {
            let (has_writeable, in_flight) = self.inspect_offset_writeability(&partition_offsets);
            if !has_writeable {
                return Ok(IngressEnqueueOutcome::NotWriteable { in_flight });
            }
            return Ok(if at_ceiling {
                IngressEnqueueOutcome::AtMemoryCeiling
            } else {
                IngressEnqueueOutcome::WritesPaused
            });
        }

        match self.occupy_unpacked_with_offsets(
            chunk,
            partition_offsets,
            WritePriority::Ingress,
            false,
            None,
        ) {
            Ok(OccupyOutcome::Occupied(occupied)) => match self.push_occupied(vec![occupied]) {
                Ok(_) => Ok(IngressEnqueueOutcome::Queued),
                Err(WriteDataChunkError::WritesPaused) => Ok(IngressEnqueueOutcome::WritesPaused),
                Err(error) => Err(IngressEnqueueError::Write(error)),
            },
            Ok(OccupyOutcome::NotWriteable) => {
                Ok(IngressEnqueueOutcome::NotWriteable { in_flight: false })
            }
            Ok(OccupyOutcome::BlockedEntropy) | Err(OccupyFailure::InFlight) => {
                Ok(IngressEnqueueOutcome::NotWriteable { in_flight: true })
            }
            Err(OccupyFailure::Write(WriteDataChunkError::WritesPaused)) => {
                Ok(IngressEnqueueOutcome::WritesPaused)
            }
            Err(OccupyFailure::Write(error)) => Err(IngressEnqueueError::Write(error)),
        }
    }

    fn inspect_offset_writeability(
        &self,
        partition_offsets: &[PartitionChunkOffset],
    ) -> (bool, bool) {
        let intervals = self.intervals.read().unwrap();
        let entropy_offsets: Vec<_> = partition_offsets
            .iter()
            .copied()
            .filter(|offset| {
                intervals
                    .get_at_point(*offset)
                    .is_some_and(|ty| *ty == ChunkType::Entropy)
            })
            .collect();
        drop(intervals);
        let pending = self.pending_writes.read().unwrap();
        let has_writeable = entropy_offsets
            .iter()
            .any(|offset| !pending.occupancy.contains_key(offset));
        let in_flight = !has_writeable
            && partition_offsets
                .iter()
                .any(|offset| pending.occupancy.contains_key(offset));
        (has_writeable, in_flight)
    }

    pub(super) fn enqueue_unpacked(
        &self,
        chunk: &UnpackedChunk,
        priority: WritePriority,
        waited: bool,
    ) -> Result<Option<u64>, WriteDataChunkError> {
        self.enqueue_unpacked_with(chunk, priority, waited, None)
    }

    pub(super) fn enqueue_unpacked_with(
        &self,
        chunk: &UnpackedChunk,
        priority: WritePriority,
        waited: bool,
        notify: Option<SweepNotify>,
    ) -> Result<Option<u64>, WriteDataChunkError> {
        match self.occupy_unpacked(chunk, priority, waited, notify) {
            Ok(OccupyOutcome::Occupied(occupied)) => {
                let groups = self.push_occupied(vec![occupied])?;
                Ok(groups.into_iter().next())
            }
            Ok(OccupyOutcome::NotWriteable | OccupyOutcome::BlockedEntropy) => Ok(None),
            Err(OccupyFailure::InFlight) => Err(WriteDataChunkError::Backpressure),
            Err(OccupyFailure::Write(error)) => Err(error),
        }
    }

    /// Occupy every body, then publish the occupied slots under one queue lock.
    fn enqueue_unpacked_batch(
        &self,
        chunks: &[UnpackedChunk],
        priority: WritePriority,
    ) -> Result<Vec<BatchEnqueueItem>, WriteDataChunkError> {
        let mut held: Vec<OccupiedChunk> = Vec::new();
        let mut items = Vec::with_capacity(chunks.len());
        for chunk in chunks {
            match self.occupy_unpacked(chunk, priority, false, None) {
                Ok(OccupyOutcome::Occupied(occupied)) => {
                    let offsets = occupied
                        .selected
                        .iter()
                        .map(|(offset, ..)| *offset)
                        .collect();
                    held.push(occupied);
                    items.push(BatchEnqueueItem::Queued(offsets));
                }
                Ok(OccupyOutcome::NotWriteable | OccupyOutcome::BlockedEntropy) => {
                    items.push(BatchEnqueueItem::NotQueued);
                }
                // Nothing was reserved. The caller retries this body.
                Err(OccupyFailure::InFlight) => items.push(BatchEnqueueItem::NotQueued),
                Err(OccupyFailure::Write(WriteDataChunkError::DataRootNotFound)) => {
                    items.push(BatchEnqueueItem::DataRootNotFound);
                }
                Err(OccupyFailure::Write(WriteDataChunkError::WritesPaused)) => {
                    self.release_occupied(held);
                    return Err(WriteDataChunkError::WritesPaused);
                }
                Err(OccupyFailure::Write(error)) => {
                    self.release_occupied(held);
                    return Err(error);
                }
            }
        }
        if !held.is_empty() {
            self.push_occupied(held)?;
        }
        Ok(items)
    }

    /// Reserve entropy targets for one body. The sweep slot is not visible yet.
    fn occupy_unpacked(
        &self,
        chunk: &UnpackedChunk,
        priority: WritePriority,
        waited: bool,
        notify: Option<SweepNotify>,
    ) -> Result<OccupyOutcome, OccupyFailure> {
        if self.data_writes_paused() {
            return Err(OccupyFailure::Write(WriteDataChunkError::WritesPaused));
        }
        let partition_offsets = match super::index_read_metrics::trace_index_read(
            super::index_read_metrics::PLACEMENT,
            || {
                self.partition_offsets_for_commitment_chunk(
                    chunk.data_commitment(&self.config.data_tree_geometry()),
                    chunk.tx_offset,
                )
            },
        ) {
            Ok(Some(offsets)) => offsets,
            Ok(None) => {
                return Err(OccupyFailure::Write(WriteDataChunkError::DataRootNotFound));
            }
            Err(error) => return Err(OccupyFailure::Write(error.into())),
        };
        self.occupy_unpacked_with_offsets(chunk, partition_offsets, priority, waited, notify)
    }

    fn occupy_unpacked_with_offsets(
        &self,
        chunk: &UnpackedChunk,
        partition_offsets: Vec<PartitionChunkOffset>,
        priority: WritePriority,
        waited: bool,
        notify: Option<SweepNotify>,
    ) -> Result<OccupyOutcome, OccupyFailure> {
        #[cfg(any(test, feature = "test-utils"))]
        self.wait_if_sync_paused(super::SyncPausePoint::AfterOccupyResolved);

        let chunk_size = self.config.consensus.chunk_size;
        let num_chunks_in_partition = self.partition_chunks();

        let mut selected: Vec<SelectedOffset> = Vec::new();
        {
            // A sync labels the interval `Entropy`, then drops the pending
            // entry. Hold the interval map until `pending` is locked, so an
            // entry cannot leave `pending` after its old label was read here.
            // With a gap, both reads miss the entropy, and the write returns
            // `Ok` with nothing queued. Lock order is the interval map, then
            // `pending_writes`.
            let intervals = self.intervals.read().unwrap();
            let disk_entropy: HashSet<PartitionChunkOffset> = partition_offsets
                .iter()
                .copied()
                .filter(|offset| {
                    intervals
                        .get_at_point(*offset)
                        .is_some_and(|ty| *ty == ChunkType::Entropy)
                })
                .collect();
            #[cfg(test)]
            self.wait_if_sync_paused(super::SyncPausePoint::AfterOccupyIntervalRead);
            let mut pending = self.pending_writes.write().unwrap();
            drop(intervals);
            if self.data_writes_paused() {
                return Err(OccupyFailure::Write(WriteDataChunkError::WritesPaused));
            }
            let generation = self.index_write_generation.load(Ordering::SeqCst);
            // Same funding math as `partition_offsets_for_commitment_chunk`,
            // read again under this lock. It uses data-commitment rows only, so a
            // short test path is not parsed. Reset clears those rows before
            // a later entropy write can take `pending`.
            let data_commitment = chunk.data_commitment(&self.config.data_tree_geometry());
            let still_funded = (|| -> eyre::Result<HashSet<PartitionChunkOffset>> {
                let raw_tx_offset = u32::from(chunk.tx_offset);
                let chunk_byte_offset = u64::from(raw_tx_offset)
                    .checked_mul(chunk_size)
                    .ok_or_else(|| eyre::eyre!("chunk byte offset overflow"))?;
                let mut funded = HashSet::new();
                for (_, submodule) in self.submodules.iter() {
                    let Some(infos) = submodule
                        .db
                        .view(|tx| tx.get_data_root_infos_for_commitment(data_commitment))?
                    else {
                        continue;
                    };
                    for info in infos.0 {
                        if chunk_byte_offset >= info.data_size {
                            continue;
                        }
                        let relative_offset =
                            i64::from(info.start_offset.0) + i64::from(raw_tx_offset);
                        if relative_offset < 0 || relative_offset as u64 >= num_chunks_in_partition
                        {
                            continue;
                        }
                        let relative_offset = u32::try_from(relative_offset).map_err(|_| {
                            eyre::eyre!("partition-relative chunk offset exceeds u32")
                        })?;
                        funded.insert(PartitionChunkOffset::from(relative_offset));
                    }
                }
                Ok(funded)
            })();
            let still_funded = match still_funded {
                Ok(funded) => funded,
                Err(error) => {
                    return Err(OccupyFailure::Write(WriteDataChunkError::Other(error)));
                }
            };
            // A busy placement blocks the whole occupy. Writing the free
            // placements and returning Ok lets ingress accept the chunk while
            // the busy one can still fail and stay empty. Decide here, before
            // any reserve, so the holder cannot release the offset in a gap.
            let mut saw_occupancy = false;
            let mut planned: Vec<(PartitionChunkOffset, Option<Vec<u8>>)> = Vec::new();
            for partition_offset in &partition_offsets {
                let partition_offset = *partition_offset;
                if pending.occupancy.contains_key(&partition_offset) {
                    saw_occupancy = true;
                    continue;
                }
                if pending
                    .get(&partition_offset)
                    .is_some_and(|(_, chunk_type)| *chunk_type == ChunkType::Data)
                {
                    continue;
                }
                let pending_entropy = pending
                    .get(&partition_offset)
                    .and_then(|(bytes, ty)| (*ty == ChunkType::Entropy).then(|| bytes.clone()));
                if pending_entropy.is_none() && !disk_entropy.contains(&partition_offset) {
                    continue;
                }
                if !still_funded.contains(&partition_offset) {
                    continue;
                }
                planned.push((partition_offset, pending_entropy));
            }
            if saw_occupancy {
                return Err(OccupyFailure::InFlight);
            }
            for (partition_offset, pending_entropy) in planned {
                pending.occupancy.insert(partition_offset, generation);
                // A cache pad is disk entropy, not a pending write. Take it
                // under this lock so a write cannot invalidate between the
                // check and the take. Keep the epoch stored with the pad.
                // The bump is published before `stamp_pwrite` invalidates the
                // cache, so a sample under this lock can see the new epoch
                // and the old bytes.
                let taken = if pending_entropy.is_none() {
                    self.entropy_cache
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .take(partition_offset, generation)
                } else {
                    None
                };
                let entropy_epoch = taken.as_ref().map(|(_, epoch)| *epoch).unwrap_or(0);
                let cached_entropy = taken.map(|(bytes, _)| bytes);
                // The hit is counted when this pad is packed. A rejected pad
                // reads `chunks.dat` on the retry, so the take is not a hit.
                selected.push((
                    partition_offset,
                    generation,
                    pending_entropy,
                    cached_entropy,
                    entropy_epoch,
                ));
            }
            if selected.is_empty() {
                return Ok(if !disk_entropy.is_empty() {
                    OccupyOutcome::BlockedEntropy
                } else {
                    OccupyOutcome::NotWriteable
                });
            }
            let queued = chunk.bytes.0.len() as u64 * selected.len() as u64;
            pending.queued_unpacked_bytes = pending.queued_unpacked_bytes.saturating_add(queued);
        }

        // Only clone the 256 KiB body and hash the proof once at least one
        // offset was actually reserved (and outside `pending_writes`).
        let data_path = Arc::new(chunk.data_path.0.clone());
        let path_hash = UnpackedChunk::hash_data_path(&data_path);
        let unpacked = Arc::new(chunk.bytes.0.clone());

        // Not queued yet. A newer entropy write can durable-point in this gap.
        #[cfg(any(test, feature = "test-utils"))]
        self.disk
            .entropy_pack_pause
            .wait_if(EntropyPackPause::AfterEntropyCopied);

        Ok(OccupyOutcome::Occupied(OccupiedChunk {
            unpacked,
            data_path,
            path_hash,
            priority,
            waited,
            notify,
            selected,
        }))
    }

    /// Make every occupied body visible, then wake the lane once.
    fn push_occupied(&self, occupied: Vec<OccupiedChunk>) -> Result<Vec<u64>, WriteDataChunkError> {
        if occupied.is_empty() {
            return Ok(Vec::new());
        }
        let mut queue = self.disk.queue();
        // A pause can land after occupancy is taken and before the slot is visible.
        let generation_now = self.index_write_generation.load(Ordering::SeqCst);
        let stale = self.data_writes_paused()
            || occupied.iter().any(|chunk| {
                chunk
                    .selected
                    .iter()
                    .any(|(_, generation, _, _, _)| *generation != generation_now)
            });
        if stale {
            drop(queue);
            self.release_occupied(occupied);
            return Err(WriteDataChunkError::WritesPaused);
        }
        let mut groups = Vec::with_capacity(occupied.len());
        let mut displaced = Vec::new();
        for chunk in occupied {
            let group_id = queue.next_group;
            queue.next_group = queue.next_group.wrapping_add(1);
            let byte_len = chunk.unpacked.len() as u64;
            queue.groups.insert(
                group_id,
                SweepGroup {
                    remaining: chunk.selected.len(),
                    failed: None,
                    waited: chunk.waited,
                    notify: chunk.notify,
                },
            );
            let enqueued_at = Instant::now();
            for (offset, generation, pending_entropy, cached_entropy, entropy_epoch) in
                chunk.selected
            {
                if let Some(previous) = queue.insert_slot(SweepSlot {
                    group: group_id,
                    offset,
                    unpacked: Arc::clone(&chunk.unpacked),
                    data_path: Arc::clone(&chunk.data_path),
                    path_hash: chunk.path_hash,
                    generation,
                    priority: chunk.priority,
                    pending_entropy,
                    cached_entropy,
                    entropy_epoch,
                    byte_len,
                    enqueued_at,
                }) {
                    displaced.push(previous);
                }
            }
            groups.push(group_id);
        }
        drop(queue);
        self.retire_displaced_slots(displaced);
        #[cfg(test)]
        {
            self.disk.enqueue_notifies.fetch_add(1, Ordering::SeqCst);
        }
        self.disk.notify();
        Ok(groups)
    }

    fn release_occupied(&self, occupied: impl IntoIterator<Item = OccupiedChunk>) {
        for chunk in occupied {
            let byte_len = chunk.unpacked.len() as u64;
            for (offset, generation, ..) in chunk.selected {
                self.release_queued_offset(offset, generation, byte_len);
            }
        }
    }

    pub(super) fn drive_group(&self, group: u64) -> Result<(), WriteDataChunkError> {
        let mut deadline = Instant::now() + SWEEP_WAIT;
        loop {
            if let Some(result) = self.take_group_result(group) {
                return result;
            }
            // Recall can stay queued for the whole step. Stop this waiter when
            // the monotonic deadline passes, so the wait does not run until
            // recall goes idle. A group that finished keeps that result.
            if Instant::now() >= deadline || !self.disk.yield_to_recall_until(deadline) {
                if let Some(result) = self.take_group_result(group) {
                    return result;
                }
                if let Some(result) = self.abandon_wait(group) {
                    return result;
                }
                return Err(entropy_read_unfinished());
            }
            if self.disk.writes_active() {
                self.disk.yield_to_writes();
                deadline = Instant::now() + SWEEP_WAIT;
                continue;
            }
            let folded = self.fold_memory_entropy();
            let swept = self.sweep_one();
            if folded || swept {
                deadline = Instant::now() + SWEEP_WAIT;
                continue;
            }
            // The attempt above already woke the condvar when it released the
            // sweep lock. Read the epoch after that, then collect an ack that
            // landed during the attempt, then sleep until a later wake.
            // A short span waits out `entropy_read_grace_ms`, including while
            // the disk is idle. Wake then, so this caller retries when the
            // span becomes eligible. The sweep give-up still bounds the wait.
            let seen = self.disk.wake.epoch();
            if let Some(result) = self.take_group_result(group) {
                return result;
            }
            if self.can_sweep_now() {
                continue;
            }
            self.wait_for_sweep_wake(seen, deadline);
        }
    }

    /// Wait until the lane thread finishes `group`. Does not lock `chunks.dat`.
    /// The result check holds the wake lock, so a completion notify cannot
    /// land in the gap before the wait. The bound is the sweep give-up.
    pub(super) fn wait_group(&self, group: u64) -> Result<(), WriteDataChunkError> {
        let deadline = Instant::now() + SWEEP_WAIT;
        while let Some(remain) = deadline.checked_duration_since(Instant::now()) {
            if remain.is_zero() {
                break;
            }
            let guard = self.disk.lock_wake();
            if let Some(result) = self.take_group_result(group) {
                return result;
            }
            let _guard = self.disk.wake.wait_timeout(guard, remain);
        }
        if let Some(result) = self.abandon_wait(group) {
            return result;
        }
        Err(entropy_read_unfinished())
    }

    pub(super) async fn await_swept_group(
        &self,
        group: u64,
        mut rx: tokio::sync::oneshot::Receiver<Result<(), WriteDataChunkError>>,
    ) -> Result<(), WriteDataChunkError> {
        // `Receiver` is `Unpin`. A timeout on `&mut rx` drops the borrow, not
        // the receiver, so a result sent as the deadline passes is still
        // available to `try_recv`.
        match tokio::time::timeout(SWEEP_WAIT, &mut rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_closed)) => Err(entropy_read_unfinished()),
            Err(_elapsed) => {
                if let Some(result) = self.abandon_wait(group) {
                    return result;
                }
                match rx.try_recv() {
                    Ok(result) => result,
                    Err(_empty_or_closed) => Err(entropy_read_unfinished()),
                }
            }
        }
    }

    /// Pack every queued entropy read. Force-flush and shutdown use this so a
    /// deposit reaches the write queue. A stretch with no completion still
    /// ends at `SWEEP_WAIT`.
    pub(super) fn drain_entropy_queue(&self) {
        let mut idle_deadline: Option<Instant> = None;
        loop {
            if self.entropy_idle() {
                return;
            }
            let overall =
                *idle_deadline.get_or_insert_with(|| Instant::now() + self.sweep_give_up());
            // A recall that stays up never reaches the wait below. The same
            // give-up ends this hold. A wake after the give-up still ends it:
            // the epoch check alone would keep looping while notifies arrive.
            let yielded = self.disk.yield_to_recall_until(overall);
            if !yielded || Instant::now() >= overall {
                tracing::warn!("entropy queue did not drain");
                return;
            }
            let folded = self.fold_memory_entropy();
            let swept = self.sweep_one();
            if folded || swept {
                idle_deadline = None;
                continue;
            }
            // Every disk span is waiting on a write, including one that
            // joins a parked offset to a readable neighbor. `None` is that
            // wait. `Some(0)` is eligible and `sweep_one` issues it.
            // A memory slot at the best priority can still fold. The caller
            // commits the parked write after this return.
            let spans_wait_on_writes = self.read_grace_remaining().is_none() && {
                let queue = self.disk.queue();
                queue.disk_len() > 0
            };
            if spans_wait_on_writes && !self.memory_entropy_can_fold() {
                return;
            }
            let seen = self.disk.wake.epoch();
            if self.entropy_idle() {
                return;
            }
            if self.can_sweep_now() {
                continue;
            }
            // A young short span is not eligible yet. Sleep only until the
            // grace ends, then issue it. The sweep give-up is still the bound
            // when the span never becomes eligible.
            self.wait_for_sweep_wake(seen, overall);
            if Instant::now() >= overall {
                tracing::warn!("entropy queue did not drain");
                return;
            }
        }
    }

    /// True if the disk and sweep lock are free and queued entropy work is
    /// already eligible. Checked after sampling the wake epoch so a blocker
    /// clearing between `sweep_one` returning `false` and sampling `seen`
    /// cannot cause a lost wake.
    fn can_sweep_now(&self) -> bool {
        self.disk.chunk_disk_idle()
            && self.disk.sweep_lock_free()
            && (self.memory_entropy_can_fold() || self.has_ready_disk_span())
    }

    fn wait_for_sweep_wake(&self, seen: u64, deadline: Instant) {
        let wake_by = self
            .read_grace_remaining()
            .filter(|delay| !delay.is_zero())
            .and_then(|delay| Instant::now().checked_add(delay))
            .map(|at| at.min(deadline))
            .unwrap_or(deadline);
        self.wait_until_epoch_advances(seen, wake_by);
    }

    /// Pack a reread that was blocked on rows a force flush just committed,
    /// then make that body durable. One pass. A write that lands during the
    /// pass can block the slot again. An empty queue does not sync again.
    pub(super) fn sync_queued_after_force(&self) -> eyre::Result<()> {
        if self.entropy_idle() {
            return Ok(());
        }
        self.drain_entropy_queue();
        if !self.has_pending_writes() {
            return Ok(());
        }
        self.sync_pending_chunks_inner(true)
    }

    /// Bound used by `drain_entropy_queue`. Tests shorten it. Production
    /// stays at `SWEEP_WAIT`.
    fn sweep_give_up(&self) -> Duration {
        #[cfg(test)]
        if let Some(wait) = self.disk.sweep_wait_for_test() {
            return wait;
        }
        SWEEP_WAIT
    }

    /// Sleep until `epoch` moves past `seen`, or until `deadline`.
    /// Returns true when the deadline passes first. The check and the wait
    /// share the wake lock, so a completion cannot land between them.
    fn wait_until_epoch_advances(&self, seen: u64, deadline: Instant) -> bool {
        let mut guard = self.disk.lock_wake();
        loop {
            #[cfg(test)]
            if self.disk.notify_on_wait.load(Ordering::SeqCst) {
                self.disk.wake.notify_locked();
            }
            if self.disk.wake.epoch() != seen {
                return false;
            }
            let Some(remain) = deadline.checked_duration_since(Instant::now()) else {
                return true;
            };
            if remain.is_zero() {
                return true;
            }
            guard = self.disk.wake.wait_timeout(guard, remain);
        }
    }

    pub(super) fn fail_queued_sweeps(&self) {
        self.fail_slots(|_| true, &WriteDataChunkError::WritesPaused);
    }

    /// Fail a queued sweep slot at `offset`. The copied pad is stale.
    /// One map lookup. A scan of the backlog on every chunk write tracked
    /// the queue length.
    pub(super) fn fail_sweep_offset(&self, offset: PartitionChunkOffset) {
        let removed = {
            let mut queue = self.disk.queue();
            queue.remove_slot(offset)
        };
        let Some(slot) = removed else {
            return;
        };
        // The pad was copied before this write. A waiter retries. A batch
        // caller already returned, so the slot is read from disk after the
        // write lands instead of dropping the chunk.
        let _ = self.reject_backpressure(slot, true);
    }

    pub(super) fn cancel_sweep_range(
        &self,
        start: PartitionChunkOffset,
        end: PartitionChunkOffset,
    ) {
        let groups: HashSet<u64> = {
            let queue = self.disk.queue();
            queue
                .slots
                .values()
                .filter(|slot| slot.offset >= start && slot.offset <= end)
                .map(|slot| slot.group)
                .collect()
        };
        if groups.is_empty() {
            return;
        }
        self.fail_slots(
            |slot| groups.contains(&slot.group),
            &WriteDataChunkError::WritesPaused,
        );
    }

    fn entropy_idle(&self) -> bool {
        self.disk.queue().slots.is_empty()
    }

    /// Drop the waiter. Slots already queued still pack. A group that already
    /// finished is returned so the caller does not lose that result.
    fn abandon_wait(&self, group: u64) -> Option<Result<(), WriteDataChunkError>> {
        let mut queue = self.disk.queue();
        let entry = queue.groups.get_mut(&group)?;
        entry.waited = false;
        if entry.remaining != 0 || entry.notify.is_some() {
            return None;
        }
        let entry = queue.groups.remove(&group)?;
        Some(group_outcome(entry.failed))
    }

    fn take_group_result(&self, group: u64) -> Option<Result<(), WriteDataChunkError>> {
        let mut queue = self.disk.queue();
        let done = queue
            .groups
            .get(&group)
            .is_some_and(|entry| entry.remaining == 0);
        if !done {
            return None;
        }
        let entry = queue.groups.remove(&group)?;
        Some(group_outcome(entry.failed))
    }

    /// XOR entropy that is already buffered. No `chunks.dat` read.
    /// Only the best priority still queued is packed, and only when that
    /// priority already has buffered entropy. A disk slot of a better priority
    /// keeps the file read ahead of a lower-priority memory fold.
    fn fold_memory_entropy(&self) -> bool {
        let Some(_busy) = self.disk.try_sweep_busy() else {
            return false;
        };
        let ready = {
            let mut queue = self.disk.queue();
            let Some(best) = queue.best_priority() else {
                return false;
            };
            if queue.memory_slots[priority_index(best)] == 0 {
                return false;
            }
            let offsets: Vec<_> = queue
                .memory_offsets
                .iter()
                .copied()
                .filter(|offset| {
                    queue
                        .slots
                        .get(offset)
                        .is_some_and(|slot| slot.priority == best)
                })
                .collect();
            let mut ready = Vec::with_capacity(offsets.len());
            for offset in offsets {
                if let Some(slot) = queue.remove_slot(offset) {
                    ready.push(slot);
                }
            }
            ready
        };
        if ready.is_empty() {
            return false;
        }
        let mut deferred = Vec::new();
        let mut packed_any = false;
        for slot in ready {
            if self.disk.recall_holds() {
                deferred.push(slot);
                continue;
            }
            self.pack_one(slot);
            packed_any = true;
        }
        if !deferred.is_empty() {
            self.restore_span(deferred);
        }
        packed_any
    }

    /// One pread, bounded by the sweep cap. Bytes that cover a hole are discarded.
    /// Index submits happen only after every kept offset in the span has been
    /// rechecked, so one bad offset does not leave a sibling committed.
    /// A short span waits out the read grace. Recall and a packed-write hold
    /// still gate it.
    fn sweep_one(&self) -> bool {
        self.sweep_spans(1, true)
    }

    /// Entropy preads up to `max_inflight` (bounded by the service budget), in
    /// offset order. A short span is included once it is past the read grace or
    /// it already meets the batch target. Recall, a packed-write hold, and the
    /// in-flight budget still stop the pass. Synchronous callers (`synchronous
    /// = true`) wait for exclusive file I/O instead of returning early so they
    /// cannot miss its release wake. XOR and index submits run only after the
    /// preads return.
    fn sweep_spans(&self, max_inflight: usize, synchronous: bool) -> bool {
        let Some(_busy) = self.disk.try_sweep_busy() else {
            return false;
        };
        if self.disk.recall_holds() || self.disk.writes_active() {
            return false;
        }
        let chunk_size = self.config.consensus.chunk_size.max(1);
        let mut spans = Vec::new();
        let mut read_ends = Vec::new();
        let mut guards = Vec::with_capacity(max_inflight);
        while spans.len() < max_inflight {
            if self.disk.recall_holds() || self.disk.writes_active() {
                break;
            }
            let Some(span) = self.take_ready_span() else {
                break;
            };
            if self.span_blocked_on_pending(&span) {
                self.restore_span(span);
                break;
            }
            // Only the first span of a pass may read ahead. A later span
            // means other chunk work was already queued.
            let read_end = if spans.is_empty() {
                self.issued_read_end(&span)
            } else {
                span[span.len() - 1].offset
            };
            let bytes = span_command_bytes(span[0].offset.0, read_end.0, chunk_size);
            let submitted = if synchronous {
                self.disk.submit_read_blocking(bytes)
            } else {
                self.disk.try_submit_read(max_inflight, bytes)
            };
            if !submitted {
                self.restore_span(span);
                break;
            }
            spans.push(span);
            read_ends.push(read_end);
            guards.push(OpGuard {
                disk: &self.disk,
                bytes,
            });
        }
        if spans.is_empty() {
            return false;
        }
        let results = if spans.len() == 1 {
            let read_end = read_ends.pop().expect("single read_end");
            let guard = guards.pop().expect("single guard");
            let result = {
                let _guard = guard;
                self.read_span_inflight(&spans[0], read_end)
            };
            #[cfg(test)]
            if synchronous && result.is_ok() {
                self.wait_if_sync_paused(super::SyncPausePoint::AfterEntropyPread);
            }
            vec![result]
        } else {
            std::thread::scope(|scope| {
                let mut handles = Vec::with_capacity(spans.len());
                for ((span, read_end), guard) in spans.iter().zip(read_ends).zip(guards) {
                    handles.push(scope.spawn(move || {
                        let _guard = guard;
                        self.read_span_inflight(span, read_end)
                    }));
                }
                handles
                    .into_iter()
                    .map(|handle| handle.join().expect("entropy pread"))
                    .collect::<Vec<_>>()
            })
        };
        for (span, result) in spans.into_iter().zip(results) {
            match result {
                Ok(load) => self.finish_span_read(
                    span,
                    load.start,
                    &load.buf,
                    load.entropy_epoch,
                    load.read_done,
                ),
                Err(error) => self.fail_span(span, &error),
            }
        }
        true
    }

    #[cfg(test)]
    fn sweep_inflight(&self) {
        let _ = self.sweep_spans(INFLIGHT_WRITES, false);
    }

    fn read_span_inflight(
        &self,
        span: &[SweepSlot],
        read_end: PartitionChunkOffset,
    ) -> Result<SpanLoad, WriteDataChunkError> {
        let start = span[0].offset;
        let chunk_size = self.config.consensus.chunk_size.max(1);
        let chunk_len = chunk_size as usize;
        let span_chunks = (read_end.0 - start.0 + 1) as usize;
        let (file, file_offset) = self
            .locate_io(start, true)
            .map_err(WriteDataChunkError::Other)
            .map(|(file, offset, _)| (file, offset))?;
        let mut buf = vec![0_u8; span_chunks.saturating_mul(chunk_len)];
        drop(file.lock().unwrap_or_else(PoisonError::into_inner));
        self.note_issued_entropy_pread(span.len(), buf.len() as u64);
        // The positional read does not hold the chunk-file lock. Capture the
        // epoch first so a pwrite that lands during the read is visible.
        let entropy_epoch = self.entropy_write_epoch.load(Ordering::SeqCst);
        file.file()
            .read_exact_at(&mut buf, file_offset)
            .map_err(|error| {
                WriteDataChunkError::Other(eyre::eyre!(
                    "entropy sweep at offset {start} count {span_chunks}: {error}"
                ))
            })?;
        // The test note is this pread's return. `read_done` is after that
        // note and before the test hold. The hold is after the pread, and
        // the join waits for every span, so a stamp here is this span's return.
        #[cfg(test)]
        lock_unpoison(&self.disk.span_pread_returned).push((start.0, Instant::now()));
        let read_done = Instant::now();
        #[cfg(test)]
        self.disk.inflight_pread_hold.wait_after_pread();
        Ok(SpanLoad {
            start,
            buf,
            entropy_epoch,
            read_done,
        })
    }

    fn finish_span_read(
        &self,
        span: Vec<SweepSlot>,
        start: PartitionChunkOffset,
        buf: &[u8],
        entropy_epoch: u64,
        read_done: Instant,
    ) {
        #[cfg(test)]
        lock_unpoison(&self.disk.span_read_done).push((start.0, read_done));
        let chunk_len = self.config.consensus.chunk_size.max(1) as usize;
        let mut failed_groups = std::collections::HashSet::new();
        let mut accepted = Vec::new();
        for mut slot in span {
            slot.entropy_epoch = entropy_epoch;
            let group = slot.group;
            if failed_groups.contains(&group) {
                self.fail_slot(slot, WriteDataChunkError::WritesPaused);
                continue;
            }
            if let Some(error) = self.injected_entropy_read_error() {
                failed_groups.insert(group);
                self.fail_slot_and_group(slot, error);
                continue;
            }
            let start_index = (slot.offset.0 - start.0) as usize * chunk_len;
            let entropy = buf[start_index..start_index + chunk_len].to_vec();
            if let Err(error) = self.slot_still_valid(&slot, Some(&entropy)) {
                if matches!(error, WriteDataChunkError::Backpressure) {
                    if !self.reject_backpressure(slot, true) {
                        failed_groups.insert(group);
                    }
                } else {
                    failed_groups.insert(group);
                    self.fail_slot_and_group(slot, error);
                }
                continue;
            }
            accepted.push((slot, entropy));
        }
        let mut pending_submit = Vec::with_capacity(accepted.len());
        for (slot, entropy) in accepted {
            if failed_groups.contains(&slot.group) {
                self.fail_slot_and_group(slot, WriteDataChunkError::WritesPaused);
                continue;
            }
            pending_submit.push((slot, entropy));
        }
        // The sweep reads packed entropy and then XORs it. A bad source must
        // not be packed into a data chunk. The checksum is the offset row
        // committed with those bytes.
        let verdicts = match self.crc_span_verdicts(start, buf) {
            Ok(verdicts) => verdicts,
            Err(error) => {
                let error = WriteDataChunkError::Other(error);
                for (slot, _) in pending_submit {
                    self.fail_slot_and_group(slot, clone_error(&error));
                }
                return;
            }
        };
        self.remember_readahead(
            start,
            buf,
            pending_submit.iter().map(|(slot, _)| slot.offset),
            &verdicts,
            entropy_epoch,
        );
        for (slot, entropy) in pending_submit {
            let at = slot.offset.0.saturating_sub(start.0) as usize;
            if matches!(
                verdicts.get(at),
                Some(super::chunk_crc::CrcVerdict::Mismatch)
            ) {
                // The span bytes were read before the verdict. Confirm under
                // `sync_in_progress`. Fresh bytes that match the stable row
                // are safe to pack. An unsettled offset is not.
                match self.note_if_crc_mismatch(slot.offset, ChunkType::Entropy, "entropy_sweep") {
                    Ok(super::CrcConfirm::NotConfirmed(fresh)) => {
                        self.submit_packed(slot, fresh, Some(read_done));
                    }
                    Ok(super::CrcConfirm::Confirmed) => {
                        self.fail_slot(
                            slot,
                            WriteDataChunkError::Other(eyre::eyre!("chunk crc mismatch")),
                        );
                    }
                    // Do not pack entropy that is still in `pending`. Ingress
                    // retries `Backpressure`. A mismatch error would fail the
                    // chunk for good.
                    Ok(super::CrcConfirm::Unsettled) => {
                        self.fail_slot(slot, WriteDataChunkError::Backpressure);
                    }
                    Err(error) => {
                        self.fail_slot(slot, WriteDataChunkError::Other(error));
                    }
                }
                continue;
            }
            if matches!(
                verdicts.get(at),
                Some(super::chunk_crc::CrcVerdict::Unknown)
            ) {
                super::chunk_crc::note_unknown("entropy_sweep");
            }
            self.submit_packed(slot, entropy, Some(read_done));
        }
    }

    /// One issued entropy pread. `slots` is the queued chunks it serves.
    /// `bytes` is the pread, including a hole the span reads through.
    fn note_issued_entropy_pread(&self, slots: usize, bytes: u64) {
        super::super::index_read_metrics::note_entropy_pread(slots as u64, bytes);
        #[cfg(any(test, feature = "bench"))]
        {
            self.disk.entropy_preads.fetch_add(1, Ordering::SeqCst);
            self.disk
                .entropy_pread_bytes
                .fetch_add(bytes, Ordering::SeqCst);
            self.disk
                .entropy_pread_slots
                .fetch_add(slots as u64, Ordering::SeqCst);
        }
    }

    /// Last chunk offset this pread covers. A short ingress span grows
    /// forward when no other chunk command is waiting.
    fn issued_read_end(&self, span: &[SweepSlot]) -> PartitionChunkOffset {
        let end = span[span.len() - 1].offset;
        let ahead = self.config.node_config.storage.entropy_readahead_bytes;
        if ahead == 0
            || span
                .iter()
                .any(|slot| slot.priority != WritePriority::Ingress)
        {
            return end;
        }
        // Other sweep slots are chunk work. Packed bytes still in the
        // pending map are a write the lane has not issued yet. Bytes
        // already pwritten (`written_ahead`) wait on the durable point
        // and do not take the disk.
        if !self.disk.queue().slots.is_empty() {
            return end;
        }
        {
            let pending = self.pending_writes.read().unwrap();
            if !pending.is_empty() {
                return end;
            }
        }
        let Some(tx_end) = self.tx_range_end(end) else {
            return end;
        };
        if tx_end <= end.0 {
            return end;
        }
        let chunk = self.config.consensus.chunk_size.max(1);
        let span_bytes = span_command_bytes(span[0].offset.0, end.0, chunk);
        let room = self.hold_cap_bytes().saturating_sub(span_bytes);
        let extra_chunks = ahead.min(room) / chunk;
        if extra_chunks == 0 {
            return end;
        }
        let extra = u32::try_from(extra_chunks).unwrap_or(u32::MAX);
        let mut last = end.0.saturating_add(extra).min(tx_end);
        if let Ok((interval, _)) = self.get_submodule_for_offset(end) {
            last = last.min(interval.end().0);
        }
        PartitionChunkOffset(last)
    }

    /// Last partition offset of the transaction that covers `offset`,
    /// clipped to this partition. `None` when the offset is not indexed.
    fn tx_range_end(&self, offset: PartitionChunkOffset) -> Option<u32> {
        let placement = self.data_root_and_tx_offset_span(offset, offset).ok()?;
        let (_commitment, _root, tx_offset, data_size) = placement.into_iter().next().flatten()?;
        let chunk = self.config.consensus.chunk_size.max(1);
        let chunks = data_size.div_ceil(chunk);
        if chunks == 0 {
            return None;
        }
        let last_tx = u32::try_from(chunks - 1).ok()?;
        let start = offset.0.checked_sub(u32::from(tx_offset))?;
        let tx_last = start.checked_add(last_tx)?;
        let partition_last =
            u32::try_from(self.partition_chunks().saturating_sub(1)).unwrap_or(u32::MAX);
        Some(tx_last.min(partition_last))
    }

    /// Keep entropy the pread covered and this span did not pack.
    ///
    /// Lock order is the interval map, then `pending_writes`, then the
    /// cache. A write takes `pending_writes` and then the cache, so it
    /// cannot land between the check and the insert.
    fn remember_readahead(
        &self,
        start: PartitionChunkOffset,
        buf: &[u8],
        packed: impl Iterator<Item = PartitionChunkOffset>,
        verdicts: &[super::chunk_crc::CrcVerdict],
        entropy_epoch: u64,
    ) {
        let cap = self
            .config
            .node_config
            .storage
            .entropy_readahead_cache_bytes;
        if cap == 0 {
            return;
        }
        let chunk_len = self.config.consensus.chunk_size.max(1) as usize;
        if chunk_len == 0 || !buf.len().is_multiple_of(chunk_len) {
            return;
        }
        let packed: std::collections::HashSet<u32> = packed.map(|offset| offset.0).collect();
        let generation = self.index_write_generation.load(Ordering::SeqCst);
        let intervals = self.intervals.read().unwrap();
        // The bump is taken under this same lock. A mismatch means the buffer
        // was read before a newer entropy pwrite.
        if self.entropy_write_epoch.load(Ordering::SeqCst) != entropy_epoch {
            return;
        }
        let pending = self.pending_writes.read().unwrap();
        if self.index_write_generation.load(Ordering::SeqCst) != generation {
            return;
        }
        let mut cache = self
            .entropy_cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let count = buf.len() / chunk_len;
        for step in 0..count {
            let off = start.0.saturating_add(step as u32);
            if packed.contains(&off) {
                continue;
            }
            let offset = PartitionChunkOffset(off);
            if pending.contains_key(&offset)
                || pending.written_ahead.contains_key(&offset)
                || pending.occupancy.contains_key(&offset)
            {
                continue;
            }
            if !intervals
                .get_at_point(offset)
                .is_some_and(|kind| *kind == ChunkType::Entropy)
            {
                continue;
            }
            if matches!(
                verdicts.get(step),
                Some(super::chunk_crc::CrcVerdict::Mismatch)
            ) {
                continue;
            }
            let at = step * chunk_len;
            if cache.insert(
                offset,
                buf[at..at + chunk_len].to_vec(),
                generation,
                cap,
                entropy_epoch,
            ) {
                super::super::index_read_metrics::note_readahead_store();
                #[cfg(any(test, feature = "bench"))]
                self.disk
                    .entropy_readahead_stores
                    .fetch_add(1, Ordering::SeqCst);
            }
        }
    }

    fn restore_span(&self, span: Vec<SweepSlot>) {
        let displaced = {
            let mut queue = self.disk.queue();
            let mut displaced = Vec::new();
            for slot in span {
                if let Some(previous) = queue.insert_slot(slot) {
                    displaced.push(previous);
                }
            }
            displaced
        };
        self.retire_displaced_slots(displaced);
    }

    /// Finish a slot `insert_slot` removed. The group gets backpressure and
    /// its unpacked length leaves `queued_unpacked_bytes`.
    fn retire_displaced_slots(&self, displaced: Vec<SweepSlot>) {
        for slot in displaced {
            self.release_queued_offset(slot.offset, slot.generation, slot.byte_len);
            self.mark_group_slot_done(slot.group, Some(WriteDataChunkError::Backpressure));
        }
    }

    fn fail_span(&self, span: Vec<SweepSlot>, error: &WriteDataChunkError) {
        for slot in span {
            self.fail_slot_and_group(slot, clone_error(error));
        }
    }

    #[cfg(test)]
    fn take_disk_span(&self) -> Option<Vec<SweepSlot>> {
        self.take_ready_span()
    }

    /// Lowest-offset span that is ready to read.
    ///
    /// The walk stops there. Later spans stay queued and are not rebuilt, so
    /// one take does not rescan the backlog.
    fn take_ready_span(&self) -> Option<Vec<SweepSlot>> {
        let mut queue = self.disk.queue();
        let offsets = self.first_ready_span(&queue)?;
        let mut span = Vec::with_capacity(offsets.len());
        for offset in offsets {
            let Some(slot) = queue.remove_slot(offset) else {
                continue;
            };
            span.push(slot);
        }
        (!span.is_empty()).then_some(span)
    }

    fn has_ready_disk_span(&self) -> bool {
        let queue = self.disk.queue();
        if queue.disk_len() == 0 {
            return false;
        }
        self.first_ready_span(&queue).is_some()
    }

    /// Offsets of the lowest-offset ready disk span. `None` when every disk
    /// span is still inside the read grace, or is waiting on a queued write
    /// at one of its offsets. A reread stays queued until that write lands.
    /// Counting it as ready would spin the lane: the sweep puts it back and
    /// the next pass takes it again.
    fn first_ready_span(&self, queue: &SweepQueue) -> Option<Vec<PartitionChunkOffset>> {
        let chunk = self.config.consensus.chunk_size.max(1);
        // `queue` is already held. `pending_writes` is the later lock.
        let pending = self.pending_writes.read().unwrap();
        let mut found = None;
        self.for_each_disk_span(&queue.slots, |span| {
            if disk_span_waits_on_write(&pending, span) {
                return false;
            }
            if self.span_slots_ready(span, chunk) {
                found = Some(span.iter().map(|slot| slot.offset).collect());
                return true;
            }
            false
        });
        found
    }

    /// Milliseconds configured for a short entropy span. `0` does not wait.
    fn entropy_read_grace(&self) -> Duration {
        Duration::from_millis(self.config.node_config.storage.entropy_read_grace_ms)
    }

    /// Bytes that skip the read grace. `0` means every span is large enough.
    /// The sweep cap still limits the pread, so the target cannot exceed it.
    fn entropy_batch_target(&self) -> u64 {
        let configured = self.config.node_config.storage.entropy_read_batch_bytes;
        if configured == 0 {
            return 0;
        }
        configured.min(self.hold_cap_bytes())
    }

    /// A span may be issued. Grace `0`, a packing slot, a span at the batch
    /// target, or an oldest slot that has already waited.
    fn span_slots_ready(&self, span: &[QueuedOffset], chunk: u64) -> bool {
        let grace = self.entropy_read_grace();
        if grace.is_zero() {
            return true;
        }
        if span
            .iter()
            .any(|slot| slot.priority == WritePriority::Packing)
        {
            return true;
        }
        let target = self.entropy_batch_target();
        if target == 0 || span_queued_bytes(span, chunk) >= target {
            return true;
        }
        let Some(oldest) = span.iter().map(|slot| slot.enqueued_at).min() else {
            return false;
        };
        oldest.elapsed() >= grace
    }

    /// Submodule that owns `offset`, or a key unique to this offset when no
    /// submodule does. Unassigned offsets do not coalesce with each other.
    fn disk_span_group(&self, offset: PartitionChunkOffset) -> SpanGroup {
        match self.submodules.get_key_value_at_point(offset) {
            Ok((interval, _)) => SpanGroup::Submodule(interval.start().0),
            Err(_) => SpanGroup::Lone(offset.0),
        }
    }

    /// Disk spans in offset order. The walk stops when `visit` returns true.
    ///
    /// Memory slots are skipped and do not split a disk span. The gap across
    /// them still counts. Slots are already in offset order, and submodule
    /// intervals do not overlap, so closing a span when the group changes or
    /// the coalesce cap is hit matches grouping then sorting by start.
    fn for_each_disk_span(
        &self,
        slots: &BTreeMap<PartitionChunkOffset, SweepSlot>,
        mut visit: impl FnMut(&[QueuedOffset]) -> bool,
    ) {
        let chunk = self.config.consensus.chunk_size.max(1);
        let hole = self.config.node_config.storage.entropy_coalesce_hole_bytes;
        let cap = self.hold_cap_bytes();
        let mut open: Vec<QueuedOffset> = Vec::new();
        let mut group = None;
        for (offset, slot) in slots {
            if memory_entropy(slot) {
                continue;
            }
            #[cfg(test)]
            self.disk.span_walk_slots.fetch_add(1, Ordering::Relaxed);
            let next_group = self.disk_span_group(*offset);
            let next = QueuedOffset {
                offset: *offset,
                priority: slot.priority,
                enqueued_at: slot.enqueued_at,
            };
            if let Some(current) = group {
                let start = open[0].offset.0;
                let end = open[open.len() - 1].offset.0;
                let grows = current == next_group
                    && span_can_grow(start, end, next.offset.0, chunk, hole, cap);
                if !grows {
                    if visit(&open) {
                        return;
                    }
                    open.clear();
                    group = None;
                }
            }
            if open.is_empty() {
                group = Some(next_group);
            }
            open.push(next);
        }
        if !open.is_empty() {
            let _ = visit(&open);
        }
    }

    fn pack_one(&self, slot: SweepSlot) {
        if let Err(error) = self.slot_still_valid(&slot, None) {
            if matches!(error, WriteDataChunkError::Backpressure) {
                let _ = self.reject_backpressure(slot, true);
            } else {
                self.fail_slot_and_group(slot, error);
            }
            return;
        }
        let Some(entropy) = slot
            .pending_entropy
            .clone()
            .or_else(|| slot.cached_entropy.clone())
        else {
            self.fail_slot_and_group(
                slot,
                WriteDataChunkError::Other(eyre::eyre!("missing buffered entropy")),
            );
            return;
        };
        self.submit_packed(slot, entropy, None);
    }

    fn submit_packed(&self, slot: SweepSlot, entropy: Vec<u8>, read_done: Option<Instant>) {
        let group = slot.group;
        let priority = slot.priority;
        let enqueued_at = slot.enqueued_at;
        let group_failed = self
            .disk
            .queue()
            .groups
            .get(&group)
            .is_some_and(|entry| entry.failed.is_some());
        if group_failed {
            self.fail_slot(slot, WriteDataChunkError::WritesPaused);
            return;
        }
        // Recheck immediately before the chunk is queued. A pause or reset
        // that landed after the read must not publish this offset.
        if let Err(error) = self.slot_still_valid(&slot, Some(&entropy)) {
            if matches!(error, WriteDataChunkError::Backpressure) {
                let _ = self.reject_backpressure(slot, true);
            } else {
                self.fail_slot_and_group(slot, error);
            }
            return;
        }
        // Off the queue. A newer entropy write can land during the XOR.
        #[cfg(any(test, feature = "test-utils"))]
        self.disk
            .entropy_pack_pause
            .wait_if(EntropyPackPause::BeforePackXor);
        // The data-path row is written after `chunks.dat` is fdatasync'd.
        // Failing here leaves no pending bytes and no index row.
        #[cfg(any(test, feature = "test-utils"))]
        if self.take_index_commit_failure() {
            self.fail_slot_and_group(
                slot,
                WriteDataChunkError::Other(eyre::eyre!("injected index commit failure")),
            );
            return;
        }
        let offset = slot.offset;
        let copied_pad = slot.pending_entropy.is_none();
        if self.submodules.get_key_value_at_point(offset).is_err() {
            self.fail_slot_and_group(
                slot,
                WriteDataChunkError::Other(eyre::eyre!(
                    "No submodule found for Partition Offset {offset:?}"
                )),
            );
            return;
        }
        let pack_started = Instant::now();
        let cache_hit = slot.cached_entropy.is_some();
        let packed = match packing_xor_vec_u8(entropy, &slot.unpacked) {
            Ok(packed) => packed,
            Err(error) => {
                self.fail_slot_and_group(slot, WriteDataChunkError::Other(error));
                return;
            }
        };
        let mut disk_compare = Duration::ZERO;
        let inserted = self.commit_packed(
            slot.offset,
            packed,
            slot.generation,
            slot.priority,
            slot.byte_len,
            (slot.path_hash, (*slot.data_path).clone()),
            copied_pad,
            slot.entropy_epoch,
            slot.pending_entropy.as_deref(),
            &slot.unpacked,
            &mut disk_compare,
        );
        if inserted.is_ok() && cache_hit {
            super::super::index_read_metrics::note_readahead_hit();
            #[cfg(any(test, feature = "bench"))]
            self.disk
                .entropy_readahead_hits
                .fetch_add(1, Ordering::SeqCst);
        }
        if inserted.is_ok() && priority == WritePriority::Ingress {
            // The pread already returned. Record that interval only when the
            // body is queued. A rejected read is swept again and would
            // record the same stage twice.
            if let Some(read_done) = read_done {
                self.note_ingress_stage(
                    "queue_to_entropy",
                    read_done.saturating_duration_since(enqueued_at),
                );
            }
            // The copied-pad compare preads under the chunk-file lock. That
            // wait is not the XOR or the packed insert.
            self.note_ingress_stage(
                "entropy_to_packed",
                pack_started.elapsed().saturating_sub(disk_compare),
            );
        }
        if let Err(error) = inserted {
            if matches!(error, WriteDataChunkError::Backpressure) {
                let _ = self.reject_backpressure(slot, false);
                return;
            }
            self.mark_group_slot_done(group, Some(error));
            return;
        }
        self.mark_group_slot_done(group, None);
    }

    fn note_ingress_stage(&self, stage: &'static str, elapsed: Duration) {
        super::super::index_read_metrics::note_ingest_stage(stage, elapsed);
        #[cfg(test)]
        lock_unpoison(&self.disk.ingest_stages).push((stage, elapsed));
    }

    fn slot_still_valid(
        &self,
        slot: &SweepSlot,
        pread: Option<&[u8]>,
    ) -> Result<(), WriteDataChunkError> {
        if self.data_writes_paused()
            || !self.offset_in_partition(slot.offset)
            || self.index_write_generation.load(Ordering::SeqCst) != slot.generation
        {
            return Err(WriteDataChunkError::WritesPaused);
        }
        {
            let pending = self.pending_writes.read().unwrap();
            if pending.occupancy.get(&slot.offset).copied() != Some(slot.generation) {
                return Err(WriteDataChunkError::WritesPaused);
            }
            // The pad in the slot was copied earlier. A write that now owns
            // this offset has newer entropy. XOR would publish the old pad.
            if slot.cached_entropy.is_some()
                && slot.pending_entropy.is_none()
                && (pending.contains_key(&slot.offset)
                    || pending.written_ahead.contains_key(&slot.offset))
            {
                return Err(WriteDataChunkError::Backpressure);
            }
            // The clone is the pack target only while the map still holds
            // those bytes. A newer enqueue does not bump the epoch, and a
            // durable point removes the entry. The interval may still be the
            // type from before this queued write.
            if let Some(cloned) = slot.pending_entropy.as_deref() {
                let same = pending.get(&slot.offset).is_some_and(|(bytes, ty)| {
                    *ty == ChunkType::Entropy && bytes.as_slice() == cloned
                });
                if same {
                    return Ok(());
                }
                return Err(WriteDataChunkError::Backpressure);
            }
        }
        // The bytes were copied earlier: a disk pread or a cache pad. An
        // entropy pwrite bumps the module epoch for every offset, then
        // clears `pending` and `written_ahead` only for the offsets it
        // wrote. A pad at another offset is still the file bytes. Compare
        // this offset when the epoch moved. A mismatch is a rewrite here.
        let copied = pread.or(slot.cached_entropy.as_deref());
        let current = match copied {
            Some(bytes) => self.copied_bytes_current(slot.offset, bytes, slot.entropy_epoch)?,
            None => self.entropy_write_epoch.load(Ordering::SeqCst) == slot.entropy_epoch,
        };
        if !current {
            return Err(WriteDataChunkError::Backpressure);
        }
        let intervals = self.intervals.read().unwrap();
        if intervals
            .get_at_point(slot.offset)
            .is_some_and(|ty| *ty == ChunkType::Entropy)
        {
            Ok(())
        } else {
            Err(WriteDataChunkError::Other(eyre::eyre!(
                "entropy interval changed before pack"
            )))
        }
    }

    fn fail_slot(&self, slot: SweepSlot, error: WriteDataChunkError) {
        self.release_queued_offset(slot.offset, slot.generation, slot.byte_len);
        self.mark_group_slot_done(slot.group, Some(error));
    }

    fn fail_slot_and_group(&self, slot: SweepSlot, error: WriteDataChunkError) {
        let group = slot.group;
        self.fail_slot(slot, error);
        self.fail_queued_group(group);
    }

    fn fail_queued_group(&self, group: u64) {
        self.fail_slots(
            |slot| slot.group == group,
            &WriteDataChunkError::WritesPaused,
        );
    }

    fn fail_slots(&self, mut pred: impl FnMut(&SweepSlot) -> bool, error: &WriteDataChunkError) {
        let removed = {
            let mut queue = self.disk.queue();
            let offsets: Vec<PartitionChunkOffset> = queue
                .slots
                .iter()
                .filter(|(_, slot)| pred(slot))
                .map(|(offset, _)| *offset)
                .collect();
            let mut removed = Vec::with_capacity(offsets.len());
            for offset in offsets {
                if let Some(slot) = queue.remove_slot(offset) {
                    removed.push(slot);
                }
            }
            removed
        };
        for slot in removed {
            self.release_queued_offset(slot.offset, slot.generation, slot.byte_len);
            self.mark_group_slot_done(slot.group, Some(clone_error(error)));
        }
    }

    fn release_queued_offset(&self, offset: PartitionChunkOffset, generation: u64, byte_len: u64) {
        let mut pending = self.pending_writes.write().unwrap();
        pending.queued_unpacked_bytes = pending.queued_unpacked_bytes.saturating_sub(byte_len);
        if pending.occupancy.get(&offset).copied() == Some(generation) {
            pending.occupancy.remove(&offset);
        }
    }

    fn mark_group_slot_done(&self, group: u64, error: Option<WriteDataChunkError>) {
        {
            let mut queue = self.disk.queue();
            let finish = {
                let Some(entry) = queue.groups.get_mut(&group) else {
                    return;
                };
                if entry.failed.is_none() {
                    entry.failed = error;
                }
                entry.remaining = entry.remaining.saturating_sub(1);
                if entry.remaining != 0 {
                    return;
                }
                let notify = entry.notify.take();
                let waited = entry.waited;
                if notify.is_some() || !waited {
                    Some((notify, entry.failed.take()))
                } else {
                    None
                }
            };
            if let Some((notify, failed)) = finish {
                queue.groups.remove(&group);
                if let Some(tx) = notify {
                    // Send before the queue lock drops so a timed-out waiter
                    // that then calls try_recv cannot miss this result.
                    let _ = tx.send(group_outcome(failed));
                }
            }
        }
        self.disk.notify();
    }

    fn commit_packed(
        &self,
        offset: PartitionChunkOffset,
        packed: Vec<u8>,
        generation: u64,
        priority: WritePriority,
        unpacked_len: u64,
        proof: (ChunkPathHash, ChunkDataPath),
        copied_pad: bool,
        entropy_epoch: u64,
        pending_entropy: Option<&[u8]>,
        unpacked: &[u8],
        disk_compare: &mut Duration,
    ) -> Result<(), WriteDataChunkError> {
        // The compare preads. It must not run under `pending_writes`: a
        // pwrite takes the file lock and then that map.
        for _ in 0..8 {
            let live = self.entropy_write_epoch.load(Ordering::SeqCst);
            let confirmed = if copied_pad && live != entropy_epoch {
                let compare_started = Instant::now();
                let entropy = packing_xor_vec_u8(packed.clone(), unpacked)?;
                let matched = self.stable_disk_matches(offset, &entropy);
                *disk_compare = disk_compare.saturating_add(compare_started.elapsed());
                match matched {
                    Ok(true) => self.entropy_write_epoch.load(Ordering::SeqCst),
                    Ok(false) => {
                        return self.abandon_copied_commit(offset, generation, unpacked_len);
                    }
                    Err(error) => {
                        let _ = self.abandon_copied_commit(offset, generation, unpacked_len);
                        return Err(error);
                    }
                }
            } else {
                live
            };
            let mut pending = self.pending_writes.write().unwrap();
            pending.queued_unpacked_bytes =
                pending.queued_unpacked_bytes.saturating_sub(unpacked_len);
            if pending.occupancy.get(&offset).copied() != Some(generation) {
                return Err(WriteDataChunkError::WritesPaused);
            }
            // `written_ahead` is a pwrite this commit did not do. Leave it.
            // A copied pad must not replace entropy that landed after the
            // copy. A module epoch bump from another offset leaves this
            // pad's bytes on disk; `confirmed` is that check. A pending
            // clone is packed only while the map still holds those bytes:
            // the XOR does not hold `pending_writes`, and a newer enqueue
            // does not bump the epoch.
            let pending_clone_stale = match pending_entropy {
                Some(cloned) => !pending.get(&offset).is_some_and(|(bytes, ty)| {
                    *ty == ChunkType::Entropy && bytes.as_slice() == cloned
                }),
                None => false,
            };
            if pending.written_ahead.contains_key(&offset)
                || (copied_pad && pending.contains_key(&offset))
                || pending_clone_stale
            {
                pending.occupancy.remove(&offset);
                return Err(WriteDataChunkError::Backpressure);
            }
            if copied_pad && self.entropy_write_epoch.load(Ordering::SeqCst) != confirmed {
                pending.queued_unpacked_bytes =
                    pending.queued_unpacked_bytes.saturating_add(unpacked_len);
                drop(pending);
                continue;
            }
            pending.occupancy.remove(&offset);
            if self.data_writes_paused()
                || !self.offset_in_partition(offset)
                || self.index_write_generation.load(Ordering::SeqCst) != generation
            {
                return Err(WriteDataChunkError::WritesPaused);
            }
            pending.insert(offset, (packed, ChunkType::Data));
            pending.priorities.insert(offset, priority);
            pending.skipped_uncovered.remove(&offset);
            self.entropy_cache
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .invalidate(offset);
            pending.queued_at.insert(offset, Instant::now());
            pending.proofs.insert(offset, proof);
            *self.last_pending_write.write().unwrap() = Instant::now();
            drop(pending);
            self.disk.notify();
            return Ok(());
        }
        self.abandon_copied_commit(offset, generation, unpacked_len)
    }

    /// Release the reserved offset after a copied pad failed the disk check.
    fn abandon_copied_commit(
        &self,
        offset: PartitionChunkOffset,
        generation: u64,
        unpacked_len: u64,
    ) -> Result<(), WriteDataChunkError> {
        let mut pending = self.pending_writes.write().unwrap();
        pending.queued_unpacked_bytes = pending.queued_unpacked_bytes.saturating_sub(unpacked_len);
        if pending.occupancy.get(&offset).copied() != Some(generation) {
            return Err(WriteDataChunkError::WritesPaused);
        }
        pending.occupancy.remove(&offset);
        Err(WriteDataChunkError::Backpressure)
    }

    /// `bytes` were copied at `stored_epoch`. True when they are still the
    /// entropy at `offset`. An epoch bump from a different offset keeps
    /// these bytes. A rewrite of `offset` changes them.
    fn copied_bytes_current(
        &self,
        offset: PartitionChunkOffset,
        bytes: &[u8],
        stored_epoch: u64,
    ) -> Result<bool, WriteDataChunkError> {
        if self.entropy_write_epoch.load(Ordering::SeqCst) == stored_epoch {
            return Ok(true);
        }
        self.stable_disk_matches(offset, bytes)
    }

    /// True when a pread of `offset` equals `bytes` and the epoch does not
    /// move across that pread. A move can be this offset or another, so the
    /// pread is repeated. A mismatch is a rewrite of this offset.
    fn stable_disk_matches(
        &self,
        offset: PartitionChunkOffset,
        bytes: &[u8],
    ) -> Result<bool, WriteDataChunkError> {
        for _ in 0..8 {
            let before = self.entropy_write_epoch.load(Ordering::SeqCst);
            let disk = self
                .pread_entropy_chunk(offset)
                .map_err(WriteDataChunkError::Other)?;
            let after = self.entropy_write_epoch.load(Ordering::SeqCst);
            if disk.as_slice() != bytes {
                return Ok(false);
            }
            if before == after {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn pread_entropy_chunk(&self, offset: PartitionChunkOffset) -> eyre::Result<Vec<u8>> {
        let chunk_len = self.config.consensus.chunk_size.max(1) as usize;
        let (file_arc, file_offset, _) = self.locate_io(offset, true)?;
        let mut buf = vec![0_u8; chunk_len];
        let file = self.disk.lock_chunks(&file_arc);
        file.read_exact_at(&mut buf, file_offset)
            .map_err(|error| eyre::eyre!("entropy pad check at offset {offset}: {error}"))?;
        Ok(buf)
    }

    /// Queue `slot` for a disk read when nobody is waiting on its group.
    /// `true` when the slot was queued. Otherwise the caller still owns the
    /// failure: a waiter gets backpressure, and the batch path has no waiter
    /// only when the offset was taken by another body.
    fn reject_backpressure(&self, slot: SweepSlot, occupancy_held: bool) -> bool {
        let group = slot.group;
        match self.try_reread(slot, occupancy_held) {
            Ok(()) => true,
            Err(slot) => {
                if occupancy_held {
                    self.fail_slot_and_group(slot, WriteDataChunkError::Backpressure);
                } else {
                    self.mark_group_slot_done(group, Some(WriteDataChunkError::Backpressure));
                }
                false
            }
        }
    }

    fn try_reread(&self, mut slot: SweepSlot, occupancy_held: bool) -> Result<(), SweepSlot> {
        if !self.group_is_unwaited(slot.group) {
            return Err(slot);
        }
        if !occupancy_held && !self.reclaim_occupancy(slot.offset, slot.generation, slot.byte_len) {
            return Err(slot);
        }
        slot.cached_entropy = None;
        slot.pending_entropy = None;
        slot.entropy_epoch = 0;
        self.restore_span(vec![slot]);
        Ok(())
    }

    fn group_is_unwaited(&self, group: u64) -> bool {
        let queue = self.disk.queue();
        queue
            .groups
            .get(&group)
            .is_some_and(|entry| !entry.waited && entry.notify.is_none())
    }

    fn reclaim_occupancy(
        &self,
        offset: PartitionChunkOffset,
        generation: u64,
        byte_len: u64,
    ) -> bool {
        let mut pending = self.pending_writes.write().unwrap();
        if pending.occupancy.contains_key(&offset) {
            return false;
        }
        pending.occupancy.insert(offset, generation);
        pending.queued_unpacked_bytes = pending.queued_unpacked_bytes.saturating_add(byte_len);
        true
    }

    /// A disk slot whose offset still has a queued write. Reading it now
    /// would pack the bytes from before that write.
    fn span_blocked_on_pending(&self, span: &[SweepSlot]) -> bool {
        let pending = self.pending_writes.read().unwrap();
        span.iter().any(|slot| {
            !memory_entropy(slot)
                && (pending.contains_key(&slot.offset)
                    || pending.written_ahead.contains_key(&slot.offset))
        })
    }

    /// True when every disk slot is waiting on `pending` or `written_ahead`
    /// and no memory slot can fold. A lower-priority memory slot stays
    /// queued: this pass cannot pack it ahead of the blocked reread, and
    /// the sweep wait does not commit the write that blocks the pread.
    /// A memory slot at the best priority can still fold. A queue with no
    /// disk slot is not blocked. A neighbor outside those maps can still
    /// join a parked offset into one span. The drain uses the span walk
    /// for that case.
    #[cfg(test)]
    fn only_pending_blocked_disk_slots(&self) -> bool {
        let disk_offsets = {
            let queue = self.disk.queue();
            if queue.slots.is_empty() {
                return false;
            }
            if queue
                .best_priority()
                .is_some_and(|best| queue.memory_slots[priority_index(best)] > 0)
            {
                return false;
            }
            let mut disk_offsets = Vec::new();
            for slot in queue.slots.values() {
                if memory_entropy(slot) {
                    continue;
                }
                disk_offsets.push(slot.offset);
            }
            if disk_offsets.is_empty() {
                return false;
            }
            disk_offsets
        };
        let pending = self.pending_writes.read().unwrap();
        disk_offsets.into_iter().all(|offset| {
            pending.contains_key(&offset) || pending.written_ahead.contains_key(&offset)
        })
    }

    fn hold_cap_bytes(&self) -> u64 {
        let chunk = self.config.consensus.chunk_size.max(1);
        self.config
            .node_config
            .storage
            .entropy_sweep_max_bytes
            .max(chunk)
    }

    #[cfg(test)]
    pub(super) fn drive_entropy_queue_for_test(&self) {
        self.drain_entropy_queue();
    }

    /// Entropy preads issued on this module: count, bytes, queued slots.
    #[cfg(any(test, feature = "bench"))]
    pub fn bench_entropy_reads(&self) -> (u64, u64, u64, u64, u64) {
        (
            self.disk.entropy_preads.load(Ordering::Relaxed),
            self.disk.entropy_pread_bytes.load(Ordering::Relaxed),
            self.disk.entropy_pread_slots.load(Ordering::Relaxed),
            self.disk.entropy_readahead_hits.load(Ordering::Relaxed),
            self.disk.entropy_readahead_stores.load(Ordering::Relaxed),
        )
    }

    #[cfg(test)]
    pub(super) fn entropy_cache_offsets_for_test(&self) -> Vec<u32> {
        let cache = lock_unpoison(&self.entropy_cache);
        let mut offsets: Vec<u32> = cache.pads.keys().map(|offset| offset.0).collect();
        offsets.sort_unstable();
        offsets
    }

    #[cfg(test)]
    pub(super) fn sweep_slot_count_for_test(&self) -> usize {
        self.disk.queue().slots.len()
    }

    /// Up to `max_inflight` (clamped to `1..=INFLIGHT_WRITES`) pwrites share
    /// the module file. No-lane callers pass `1`, preserving sequential failure
    /// propagation and recall preemption between runs; the lane passes
    /// `INFLIGHT_WRITES`. A recall that holds the disk stops new submits; calls
    /// already submitted keep running.
    pub(super) fn write_runs_window(
        &self,
        runs: &[WriteRun],
        max_inflight: usize,
    ) -> eyre::Result<()> {
        let limit = max_inflight.clamp(1, INFLIGHT_WRITES);
        self.disk.wait_until_idle();
        let mut next = 0;
        while next < runs.len() {
            let mut guards = Vec::with_capacity(limit);
            while guards.len() < limit && next + guards.len() < runs.len() {
                let bytes = runs[next + guards.len()].bytes.len() as u64;
                if self.disk.recall_holds() || !self.disk.try_submit_write(limit, bytes) {
                    break;
                }
                guards.push(OpGuard {
                    disk: &self.disk,
                    bytes,
                });
            }
            if guards.is_empty() {
                if self.disk.recall_holds() {
                    self.disk.yield_to_recall();
                } else {
                    let bytes = runs[next].bytes.len() as u64;
                    self.disk.wait_for_write_slot(limit, bytes);
                }
                continue;
            }
            let batch = &runs[next..next + guards.len()];
            let reserved = guards.len();
            // A worker panic must return here. `commit_pending_runs` still
            // holds `sync_in_progress`. Unwinding that guard poisons it, and
            // later flushes and `reset` cannot take the lock.
            let run_one = |run: &WriteRun, guard: OpGuard<'_>| match std::panic::catch_unwind(
                std::panic::AssertUnwindSafe(|| self.pwrite_run_inflight(run, guard)),
            ) {
                Ok(result) => result,
                Err(_) => Err(eyre::eyre!("chunk write panicked")),
            };
            let results = if reserved == 1 {
                let guard = guards.pop().expect("single guard");
                vec![run_one(&batch[0], guard)]
            } else {
                std::thread::scope(|scope| {
                    let mut handles = Vec::with_capacity(reserved);
                    for (run, guard) in batch.iter().zip(guards) {
                        handles.push(scope.spawn(move || run_one(run, guard)));
                    }
                    handles
                        .into_iter()
                        .map(|handle| match handle.join() {
                            Ok(result) => result,
                            Err(_) => Err(eyre::eyre!("chunk write panicked")),
                        })
                        .collect::<Vec<_>>()
                })
            };
            next += reserved;
            for result in results {
                result?;
            }
        }
        Ok(())
    }

    /// Kernel write after the file barrier. This call is already counted in
    /// `disk_ops`, so it must not take the exclusive lock or wait for a
    /// recall. The count drops before the interval update, which does not
    /// touch the chunk file.
    fn pwrite_run_inflight(&self, run: &WriteRun, guard: OpGuard<'_>) -> eyre::Result<()> {
        #[cfg(test)]
        if self.pwrite_panic_once.swap(false, Ordering::SeqCst) {
            panic!("injected chunk write panic");
        }
        // A test failure takes the same path as `EIO`: the guard drops first,
        // then the live label returns to `Uninitialized` and the bytes stay queued.
        #[cfg(test)]
        if self.disk.take_pwrite_failure() {
            drop(guard);
            let error = std::io::Error::other("injected pwrite failure");
            return self.note_write_run(
                run,
                Instant::now(),
                Err(Self::chunk_write_report(run.start, 0_u64, &error)),
            );
        }
        let (file_arc, file_offset, submodule_offset) = self.locate_io(run.start, true)?;
        let start_time = Instant::now();
        let write_result = {
            let _guard = guard;
            drop(file_arc.lock().unwrap_or_else(PoisonError::into_inner));
            file_arc
                .file()
                .write_all_at(run.bytes.as_slice(), file_offset)
                .map_err(|error| Self::chunk_write_report(run.start, submodule_offset, &error))
        };
        self.note_write_run(run, start_time, write_result)
    }

    fn chunk_write_report(
        start: PartitionChunkOffset,
        submodule_offset: impl std::fmt::Display,
        error: &dyn std::fmt::Display,
    ) -> eyre::Report {
        tracing::error!(
            "Failed to write chunk @ chunk_offset {} submodule_offset {}: {}",
            start,
            submodule_offset,
            error
        );
        eyre::eyre!(
            "Failed to write chunk @ chunk_offset {} submodule_offset {}: {}",
            start,
            submodule_offset,
            error
        )
    }

    /// Start the thread that sweeps and flushes this module. `StorageModule::new`
    /// does not call this: unit tests drive the sweep on the caller.
    pub fn spawn_disk_lane(
        self: &Arc<Self>,
    ) -> std::io::Result<Option<std::thread::JoinHandle<()>>> {
        if !self.disk.prepare_lane() {
            return Ok(None);
        }
        let module = Arc::clone(self);
        match std::thread::Builder::new()
            .name(format!("disk-lane-{}", self.id))
            .spawn(move || module.run_disk_lane())
        {
            Ok(handle) => Ok(Some(handle)),
            Err(error) => {
                self.disk.clear_lane();
                Err(error)
            }
        }
    }

    pub fn stop_disk_lane(&self) {
        self.disk.request_stop();
    }

    pub fn wake_disk_lane(&self) {
        self.disk.notify();
    }

    pub fn disk_lane_running(&self) -> bool {
        self.disk.lane_running()
    }

    fn run_disk_lane(&self) {
        self.disk.bind_lane_thread();
        let _exit = LaneExit { gate: &self.disk };
        let mut seen = 0;
        loop {
            if self.disk.stop_requested() {
                break;
            }
            self.disk_lane_pass();
            if self.disk.stop_requested() {
                break;
            }
            seen = self.wait_until_lane_event(seen);
        }
        self.finish_disk_lane();
    }

    /// Sleep until the lane has work. `seen` is the wake epoch at the previous
    /// poll. A wake bumps that epoch under the same lock, so a wake that
    /// already ran is polled before the next sleep.
    fn wait_until_lane_event(&self, mut seen: u64) -> u64 {
        loop {
            if self.disk.stop_requested() || self.lane_work_ready() {
                return self.disk.wake.epoch();
            }
            // A zero delay means a command is already due. If the disk is
            // still busy, `lane_work_ready` is false and the next notify
            // (a finished command) is the wake. A positive delay is the
            // rest of the write grace or the read grace, whichever is sooner.
            // A retry instant can pass between the ready check and this
            // grace. The zero is dropped below, so check readiness again
            // before sleeping with no timeout.
            let timeout = self.lane_grace_remaining().filter(|delay| !delay.is_zero());
            if timeout.is_none() && self.lane_work_ready() {
                return self.disk.wake.epoch();
            }
            // Sample before the wake lock. A lane command already in the
            // kernel, or a syscall holding the file, is service time.
            let idle_reason = self.lane_sleep_reason();
            let started = Instant::now();
            let mut guard = self.disk.lock_wake();
            if self.disk.stop_requested() {
                return self.disk.wake.epoch();
            }
            let epoch = self.disk.wake.epoch();
            if epoch != seen {
                drop(guard);
                seen = epoch;
                continue;
            }
            guard = match timeout {
                Some(delay) => self.disk.wake.wait_timeout(guard, delay),
                None => self.disk.wake.wait(guard),
            };
            drop(guard);
            if let Some(reason) = idle_reason {
                super::super::index_read_metrics::note_disk_idle(reason, started.elapsed());
            }
        }
    }

    /// Why the lane is about to sleep with no chunk command in the kernel.
    /// `None` when that sleep is service time: a lane `pread`/`pwrite` is
    /// out, or a syscall holds `chunks.dat`.
    fn lane_sleep_reason(&self) -> Option<&'static str> {
        if self.disk.disk_ops.load(Ordering::SeqCst) != 0
            || self.disk.io_exclusive.load(Ordering::SeqCst) != 0
        {
            return None;
        }
        Some(self.disk_idle_reason())
    }

    /// Why no entropy read is being issued. A mining recall's own `pread`
    /// is not a lane command, so `recall_hold` includes that service time.
    /// `irys.storage.recall_pread_us_total` is the pread itself.
    fn disk_idle_reason(&self) -> &'static str {
        if self.disk.recall_holds() {
            return "recall_hold";
        }
        if self.disk.writes_active() {
            return "packed_write_hold";
        }
        if self.disk.io_exclusive.load(Ordering::SeqCst) > 0 {
            return "exclusive_io";
        }
        match self.sync_in_progress.try_lock() {
            Ok(guard) => drop(guard),
            Err(TryLockError::WouldBlock) => return "sync_in_progress",
            Err(TryLockError::Poisoned(poisoned)) => {
                drop(poisoned.into_inner());
            }
        }
        if !self.disk.disk_available() {
            return "inflight_budget";
        }
        // A queued disk slot that is waiting on a write is not a read.
        // `None` means no span is inside the read grace. Parked bytes wait
        // on the durable point, and that sleep is not read grace.
        if self.read_grace_remaining().is_some() {
            return "read_grace";
        }
        if self.durable_point_remaining().is_some() {
            return "durable_point";
        }
        "nothing_queued"
    }

    /// Time until the next packed write is allowed.
    /// `None` when nothing is queued. Zero when the disk is idle, a full run
    /// is ready, the durability count is reached, or an aged short run is
    /// ready. A young short run waits out `reorder_grace` while the disk
    /// stays busy. A failed write returns the time left on its retry instant
    /// instead of zero: the lane wait drops a zero timeout and would then
    /// sleep until some other notify.
    fn write_grace_remaining(&self) -> Option<Duration> {
        let pending = self.pending_writes.read().unwrap();
        let oldest = pending.queued_at.values().copied().min()?;
        if let Some(remain) = self.disk.write_retry_remaining() {
            return Some(remain);
        }
        if let Some(remain) = self.deferred_write_window_remaining(&pending) {
            return Some(remain);
        }
        if self.disk.chunk_disk_idle() {
            return Some(Duration::ZERO);
        }
        let chunk = self.config.consensus.chunk_size.max(1);
        let grace = reorder_grace(chunk);
        if self.short_runs_due(pending.len())
            || self.has_full_write_run(&pending, WRITE_RUN_MAX_BYTES.max(chunk))
            || oldest.elapsed() >= grace
        {
            return Some(Duration::ZERO);
        }
        Some(grace.saturating_sub(oldest.elapsed()))
    }

    /// Time until the next entropy read is allowed.
    /// `None` when no disk slot is queued. Zero when the grace is off, a span
    /// is already eligible, or the oldest chunk in some span has waited out
    /// `entropy_read_grace_ms`. Otherwise the time left on the soonest span.
    /// The wait runs while the disk is idle. Recall, a packed-write hold, and
    /// the in-flight budget still gate the read.
    fn read_grace_remaining(&self) -> Option<Duration> {
        let queue = self.disk.queue();
        if queue.disk_len() == 0 {
            return None;
        }
        let grace = self.entropy_read_grace();
        let chunk = self.config.consensus.chunk_size.max(1);
        // Same lock order as `first_ready_span`: the queue, then this map.
        // A span waiting on a queued write is not due. A zero grace would
        // otherwise hide the durable-point timer and busy-loop the lane.
        let pending = self.pending_writes.read().unwrap();
        let mut seen = false;
        let mut ready = false;
        let mut soonest = grace;
        self.for_each_disk_span(&queue.slots, |span| {
            if disk_span_waits_on_write(&pending, span) {
                return false;
            }
            seen = true;
            if self.span_slots_ready(span, chunk) {
                ready = true;
                return true;
            }
            if let Some(oldest) = span.iter().map(|slot| slot.enqueued_at).min() {
                soonest = soonest.min(grace.saturating_sub(oldest.elapsed()));
            }
            false
        });
        if !seen {
            return None;
        }
        if ready {
            Some(Duration::ZERO)
        } else {
            Some(soonest)
        }
    }

    /// Soonest of the write grace, the read grace, and a deferred durable point.
    /// `None` only when nothing is waiting on a timer.
    fn lane_grace_remaining(&self) -> Option<Duration> {
        [
            self.write_grace_remaining(),
            self.read_grace_remaining(),
            self.durable_point_remaining(),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// A pass can run. A recall, a file holder, or a full window is not ready.
    /// A short entropy span waits out its grace even when the disk is idle.
    fn lane_work_ready(&self) -> bool {
        if !self.disk.disk_available() {
            return false;
        }
        if self.disk.lane_request_pending()
            || self.disk.recall_flush_is_owed()
            || self.pending_run_ready()
            || self.has_ready_disk_span()
        {
            return true;
        }
        // A deferred durable point becomes ready when its interval elapses,
        // when pending bytes cross the headroom line, or when they are over
        // the ceiling. Zero remaining must count as ready: a zero grace
        // waits for a notify.
        if self.durable_point_remaining() == Some(Duration::ZERO) {
            return true;
        }
        // Memory entropy needs the sweep lock. A young short disk span stays
        // queued, and it does not wake the lane on its own.
        self.disk.sweep_lock_free() && self.memory_entropy_can_fold()
    }

    /// Buffered entropy at the best queued priority. A disk slot of that
    /// priority keeps the file read ahead of the fold.
    fn memory_entropy_can_fold(&self) -> bool {
        let queue = self.disk.queue();
        let Some(best) = queue.best_priority() else {
            return false;
        };
        queue.memory_slots[priority_index(best)] > 0
    }

    fn disk_lane_pass(&self) {
        // A recall that holds the disk sets `recall_waiters` before it reads.
        // Submit nothing until that hold drops.
        if self.disk.recall_holds() {
            return;
        }
        // An external flush or interval write runs here, before this pass
        // chooses a chunk command. A recall above skips it until the `pread`
        // returns, so the mining read is not cut by the index update.
        self.service_lane_handoff();
        // Capture this before the flush clears it. Entropy stays behind an
        // owed recall flush so the waiting recall gets the disk next.
        // Packed writes go before entropy reads. A sweep in this pass must
        // not start after the write window if a recall arrived during it.
        let owed_flush = self.disk.recall_flush_is_owed();
        if owed_flush {
            if let Err(error) = self.flush_packed_window() {
                tracing::error!(
                    "Couldn't flush packed chunks after recall for storage_module {}: {error}",
                    self.id
                );
            }
        } else if self.pending_run_ready() {
            self.write_ready_runs();
        }
        // After the owed flag drops, so a recall does not wait on a pair
        // this pass deferred. A due pair runs here.
        if self.durable_point_remaining() == Some(Duration::ZERO)
            && let Err(error) = self.finish_deferred_durable_point()
        {
            tracing::error!(
                "Couldn't finish a deferred durable point for storage_module {}: {error}",
                self.id
            );
        }
        if !owed_flush && !self.disk.recall_holds() {
            self.pump_entropy_reads();
        }
    }

    fn write_ready_runs(&self) {
        match self.commit_pending_runs(false, Some(INFLIGHT_WRITES), true) {
            Ok(()) => self.disk.clear_write_retry(),
            Err(error) => {
                tracing::error!(
                    "Couldn't write packed chunks for storage_module {}: {error}",
                    self.id
                );
                // The bytes stay queued. The next pass waits out the retry
                // instant. Shutdown and `force_sync` do not.
                self.disk.arm_write_retry();
            }
        }
    }

    /// Run posted flushes and interval rewrites. Each request's chunk write
    /// still persists intervals before the `pwrite`s and after the `fsync`.
    fn service_lane_handoff(&self) {
        loop {
            let Some(request) = self.disk.take_lane_request() else {
                return;
            };
            let mut error = None;
            if request.force {
                match self.commit_pending_runs(true, None, false) {
                    Ok(()) => {
                        // The bytes are on disk. Drop a retry wait left by
                        // the failed normal pass so the next write is not held.
                        self.disk.clear_write_retry();
                        // The caller is still waiting. A reread blocked on
                        // the rows just committed has to be durable before
                        // this request is marked done. The lane's next pass
                        // is too late: the caller already saw success.
                        if let Err(cause) = self.sync_queued_after_force() {
                            tracing::error!(
                                "Couldn't flush a queued reread for storage_module {}: {cause}",
                                self.id
                            );
                            error = Some(cause.to_string());
                        }
                    }
                    Err(cause) => {
                        tracing::error!(
                            "Couldn't flush packed chunks for storage_module {}: {cause}",
                            self.id
                        );
                        error = Some(cause.to_string());
                    }
                }
            }
            if request.persist
                && let Err(cause) = self.persist_intervals_to_db()
            {
                tracing::error!(
                    "Couldn't write intervals for storage_module {}: {cause}",
                    self.id
                );
                if error.is_none() {
                    error = Some(cause.to_string());
                }
            }
            if request.sync_index
                && let Err(cause) = self.sync_index_registrations_direct()
            {
                tracing::error!(
                    "Couldn't sync index registrations for storage_module {}: {cause}",
                    self.id
                );
                if error.is_none() {
                    error = Some(cause.to_string());
                }
            }
            self.disk.finish_lane_request(request.mark, error);
        }
    }

    fn finish_disk_lane(&self) {
        // Shutdown still persists every pending chunk. Clear the flag first so
        // that flush is not skipped as an owed window. Posted waits are
        // drained on this thread before the lane drops, and a waiter that
        // arrives after the drop writes on its own thread.
        self.disk.clear_recall_flush();
        self.service_lane_handoff();
        match self.force_sync_pending_chunks() {
            Ok(()) => {
                if let Err(error) = self.persist_intervals_to_db() {
                    tracing::error!(
                        "Couldn't persist intervals for storage module {} on disk lane stop: {error}",
                        self.id
                    );
                }
            }
            Err(error) => {
                tracing::error!(
                    "Couldn't flush storage module {} on disk lane stop: {error}",
                    self.id
                );
            }
        }
        self.service_lane_handoff();
    }
}

struct LaneExit<'a> {
    gate: &'a DiskGate,
}

impl Drop for LaneExit<'_> {
    fn drop(&mut self) {
        self.gate.clear_recall_flush();
        self.gate.clear_lane();
        self.gate.unbind_lane_thread();
        self.gate.wake_lane_handoff();
    }
}

/// Shared coordinator for all [`StorageModule`]s backed by the same physical
/// rotational HDD.
///
/// Owns a single wake condvar, a dual-mode FIFO recall serializer
/// (`RecallArbiter`), and a stop flag. `DiskGate` stays per-SM and NVMe
/// modules never attach an `HddDevice`.
pub struct HddDevice {
    device_id: crate::io_device::IoDeviceId,
    wake: DiskWake,
    stop: AtomicBool,
    arbiter_mu: Mutex<RecallArbiterState>,
    arbiter_cv: Condvar,
}

struct RecallArbiterState {
    lane_running: bool,
    lane_yielded: bool,
    stop_requested: bool,
    active_recall: bool,
    next_ticket: u64,
    /// Exclusive ticket watermark for the current yielded recall wave so
    /// newly arriving recalls wait for the next 32 MiB write boundary instead
    /// of starving writes and WAL handoffs indefinitely.
    wave_limit: Option<u64>,
    queue: std::collections::VecDeque<u64>,
    last_wave_step: Option<u64>,
    last_wave_at: Option<Instant>,
    /// Bounded cache of `(global_step, admitted)` decisions so every SM on
    /// this spindle makes the exact same admit/skip decision for a step even
    /// when `min_interval` expires mid-wave.
    step_decisions: std::collections::VecDeque<(u64, bool)>,
    #[cfg(test)]
    concurrent_recalls: usize,
    #[cfg(test)]
    max_concurrent_recalls: usize,
}

struct HddRecallGuard {
    device: Arc<HddDevice>,
}

impl Drop for HddRecallGuard {
    fn drop(&mut self) {
        let mut state = lock_unpoison(&self.device.arbiter_mu);
        state.active_recall = false;
        #[cfg(test)]
        {
            state.concurrent_recalls = state.concurrent_recalls.saturating_sub(1);
        }
        let wave_done = state.queue.is_empty()
            || state
                .wave_limit
                .is_some_and(|lim| state.queue.front().is_none_or(|&t| t >= lim));
        self.device.arbiter_cv.notify_all();
        drop(state);
        if wave_done {
            self.device.wake.notify();
        }
    }
}

impl HddDevice {
    fn new(device_id: crate::io_device::IoDeviceId) -> Arc<Self> {
        Arc::new(Self {
            device_id,
            wake: DiskWake::new(),
            stop: AtomicBool::new(false),
            arbiter_mu: Mutex::new(RecallArbiterState {
                lane_running: false,
                lane_yielded: false,
                stop_requested: false,
                active_recall: false,
                next_ticket: 0,
                wave_limit: None,
                queue: std::collections::VecDeque::new(),
                last_wave_step: None,
                last_wave_at: None,
                step_decisions: std::collections::VecDeque::new(),
                #[cfg(test)]
                concurrent_recalls: 0,
                #[cfg(test)]
                max_concurrent_recalls: 0,
            }),
            arbiter_cv: Condvar::new(),
        })
    }

    pub fn device_id(&self) -> crate::io_device::IoDeviceId {
        self.device_id
    }

    pub fn request_stop(&self) {
        self.stop.store(true, Ordering::Release);
        {
            let mut state = lock_unpoison(&self.arbiter_mu);
            state.stop_requested = true;
            self.arbiter_cv.notify_all();
        }
        self.wake.notify();
    }

    fn stop_requested(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    #[cfg(test)]
    fn max_concurrent_recalls(&self) -> usize {
        lock_unpoison(&self.arbiter_mu).max_concurrent_recalls
    }

    /// Dual-mode FIFO recall admission.
    ///
    /// When the HDD device lane is running, wakes the lane and waits until the
    /// lane yields (with zero SM locks held), this caller is at the head of
    /// the FIFO queue, and its ticket is inside the current wave watermark.
    /// When `!lane_running` (tests or shutdown), self-admits immediately while
    /// still serializing 1 recall at a time.
    fn begin_recall(self: &Arc<Self>) -> HddRecallGuard {
        let mut state = lock_unpoison(&self.arbiter_mu);
        let ticket = state.next_ticket;
        state.next_ticket = state.next_ticket.wrapping_add(1);
        state.queue.push_back(ticket);
        drop(state);

        self.wake.notify();

        let mut state = lock_unpoison(&self.arbiter_mu);
        while state.active_recall
            || state.queue.front() != Some(&ticket)
            || (state.lane_running
                && (!state.lane_yielded || state.wave_limit.is_some_and(|limit| ticket >= limit)))
        {
            state = self
                .arbiter_cv
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
        state.queue.pop_front();
        state.active_recall = true;
        #[cfg(test)]
        {
            state.concurrent_recalls += 1;
            state.max_concurrent_recalls =
                state.max_concurrent_recalls.max(state.concurrent_recalls);
        }
        drop(state);

        HddRecallGuard {
            device: Arc::clone(self),
        }
    }

    /// True when at least one recall is waiting or active on this HDD.
    fn recalls_pending(&self) -> bool {
        let state = lock_unpoison(&self.arbiter_mu);
        state.active_recall || !state.queue.is_empty()
    }

    /// Pause the HDD device lane (with zero SM locks held) until the wave of
    /// recalls already queued at entry drains back-to-back, 1 SM at a time.
    ///
    /// Bounded by a ticket watermark (`wave_limit`) so continuous mining
    /// arrivals cannot starve writes or WAL handoffs, and exits promptly on
    /// `request_stop()` once any in-progress recall finishes.
    fn yield_for_recalls(&self) {
        let mut state = lock_unpoison(&self.arbiter_mu);
        if (!state.active_recall && state.queue.is_empty()) || state.stop_requested {
            return;
        }
        let limit = state.next_ticket;
        state.wave_limit = Some(limit);
        state.lane_yielded = true;
        self.arbiter_cv.notify_all();
        while state.active_recall
            || (!state.stop_requested && state.queue.front().is_some_and(|&t| t < limit))
        {
            state = self
                .arbiter_cv
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
        state.lane_yielded = false;
        state.wave_limit = None;
    }

    fn on_lane_start(&self) {
        let mut state = lock_unpoison(&self.arbiter_mu);
        state.lane_running = true;
        state.lane_yielded = false;
        state.wave_limit = None;
    }

    fn on_lane_exit(&self) {
        let mut state = lock_unpoison(&self.arbiter_mu);
        state.lane_running = false;
        state.lane_yielded = false;
        state.wave_limit = None;
        self.arbiter_cv.notify_all();
    }

    /// Wait until any in-flight or queued recalls on a previous stopped
    /// coordinator drain before rebinding modules to a fresh `HddDevice`.
    fn wait_for_active_recalls_to_drain(&self) {
        let mut state = lock_unpoison(&self.arbiter_mu);
        while state.active_recall || !state.queue.is_empty() {
            state = self
                .arbiter_cv
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Phase-aligned recall wave gating for `hdd_recall_min_interval_ms`.
    /// All SMs sharing this HDD admit or skip the same VDF `global_step`
    /// together (both accepted and rejected decisions are cached), and stale
    /// slightly-older steps cannot hijack the next wave window.
    fn recall_step_allowed(&self, global_step: u64, min_interval_ms: u64) -> bool {
        const DECISION_CACHE_CAP: usize = 16;
        const STALE_STEP_WINDOW: u64 = 32;

        if min_interval_ms == 0 {
            return true;
        }
        let min_interval = Duration::from_millis(min_interval_ms);
        let mut state = lock_unpoison(&self.arbiter_mu);
        if let Some(&(_, admitted)) = state
            .step_decisions
            .iter()
            .find(|&&(step, _)| step == global_step)
        {
            return admitted;
        }
        let record =
            |decisions: &mut std::collections::VecDeque<(u64, bool)>, step: u64, admitted: bool| {
                if decisions.len() >= DECISION_CACHE_CAP {
                    decisions.pop_front();
                }
                decisions.push_back((step, admitted));
            };
        // Reject slightly-older out-of-order steps so a lagging SM cannot
        // consume the next wave window and suppress the current step. Large
        // backward jumps (e.g. VDF reset on deep reorg) are still allowed.
        if let Some(prev) = state.last_wave_step
            && global_step < prev
            && prev - global_step < STALE_STEP_WINDOW
        {
            record(&mut state.step_decisions, global_step, false);
            return false;
        }
        let admitted = state
            .last_wave_at
            .is_none_or(|last| last.elapsed() >= min_interval);
        if admitted {
            state.last_wave_step = Some(global_step);
            state.last_wave_at = Some(Instant::now());
        }
        record(&mut state.step_decisions, global_step, admitted);
        admitted
    }
}

struct HddLaneExit<'a> {
    device: &'a HddDevice,
    modules: &'a [Arc<StorageModule>],
}

impl Drop for HddLaneExit<'_> {
    fn drop(&mut self) {
        self.device.on_lane_exit();
        for module in self.modules {
            module.disk.clear_recall_flush();
            module.disk.clear_lane();
            module.disk.unbind_lane_thread();
            module.disk.wake_lane_handoff();
        }
    }
}

impl StorageModule {
    /// Start one shared HDD device lane for all `modules` backed by `device_id`.
    ///
    /// Returns `Ok(None)` if `modules` is empty or every module already has a
    /// running lane. On spawn error, detaches the device, clears `lane_started`,
    /// and wakes any handoff waiters before returning.
    pub fn spawn_hdd_device_lane(
        device_id: crate::io_device::IoDeviceId,
        modules: Vec<Arc<Self>>,
    ) -> std::io::Result<Option<(Arc<HddDevice>, std::thread::JoinHandle<()>)>> {
        let mut prepared = Vec::with_capacity(modules.len());
        for module in modules {
            if module.disk.prepare_lane() {
                prepared.push(module);
            }
        }
        if prepared.is_empty() {
            return Ok(None);
        }
        // Drain any lingering recalls on a prior stopped `HddDevice` before
        // rebinding so a stop-join-restart sequence cannot overlap recalls
        // across two arbiters on the same spindle.
        let mut prior_devices: Vec<Arc<HddDevice>> = Vec::new();
        for module in &prepared {
            if let Some(old) = module.disk.hdd_device_cloned()
                && !prior_devices.iter().any(|d| Arc::ptr_eq(d, &old))
            {
                prior_devices.push(old);
            }
        }
        for old in prior_devices {
            old.wait_for_active_recalls_to_drain();
        }

        let device = HddDevice::new(device_id);
        for module in &prepared {
            module.disk.attach_hdd_device(Arc::clone(&device));
        }
        let thread_device = Arc::clone(&device);
        let thread_modules = prepared.clone();
        match std::thread::Builder::new()
            .name(format!("hdd-lane-{device_id}"))
            .spawn(move || run_hdd_device_lane(&thread_device, &thread_modules))
        {
            Ok(handle) => Ok(Some((device, handle))),
            Err(error) => {
                for module in &prepared {
                    module.disk.detach_hdd_device();
                    module.disk.clear_lane();
                    module.disk.wake_lane_handoff();
                }
                Err(error)
            }
        }
    }
}

struct HddPrepRequest {
    sm: Arc<StorageModule>,
    chunk_type: ChunkType,
    max_bytes: u64,
    exclude: BTreeSet<PartitionChunkOffset>,
}

/// Off-spindle CPU worker that sorts, coalesces, and CRC32C-hashes sub-extent
/// `N+1` while the dedicated spindle thread streams sub-extent `N` to disk.
struct HddPrepWorker {
    tx: Option<std::sync::mpsc::SyncSender<HddPrepRequest>>,
    rx: std::sync::mpsc::Receiver<Option<super::PreparedHddSubExtent>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl HddPrepWorker {
    fn spawn(device_id: crate::io_device::IoDeviceId) -> Option<Self> {
        let (req_tx, req_rx) = std::sync::mpsc::sync_channel::<HddPrepRequest>(1);
        let (res_tx, res_rx) =
            std::sync::mpsc::sync_channel::<Option<super::PreparedHddSubExtent>>(1);
        let handle = std::thread::Builder::new()
            .name(format!("hdd-prep-{device_id}"))
            .spawn(move || {
                while let Ok(req) = req_rx.recv() {
                    let prepared =
                        req.sm
                            .prepare_hdd_sub_extent(req.chunk_type, req.max_bytes, &req.exclude);
                    if res_tx.send(prepared).is_err() {
                        break;
                    }
                }
            })
            .ok()?;
        Some(Self {
            tx: Some(req_tx),
            rx: res_rx,
            handle: Some(handle),
        })
    }

    fn submit(&self, req: HddPrepRequest) -> bool {
        self.tx.as_ref().is_some_and(|tx| tx.try_send(req).is_ok())
    }

    fn recv(&self) -> Option<super::PreparedHddSubExtent> {
        self.rx.recv().ok().flatten()
    }
}

impl Drop for HddPrepWorker {
    fn drop(&mut self) {
        drop(self.tx.take());
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn run_hdd_device_lane(device: &HddDevice, modules: &[Arc<StorageModule>]) {
    for module in modules {
        module.disk.bind_lane_thread();
    }
    device.on_lane_start();
    let _exit = HddLaneExit { device, modules };
    let prep = HddPrepWorker::spawn(device.device_id());

    let mut seen = 0_u64;
    let mut data_cursor = 0_usize;
    let mut ledger_entropy_cursor = 0_usize;
    let mut capacity_entropy_cursor = 0_usize;

    loop {
        if hdd_lane_stop_requested(device, modules) {
            break;
        }
        let did_work = hdd_device_lane_pass(
            device,
            modules,
            prep.as_ref(),
            &mut data_cursor,
            &mut ledger_entropy_cursor,
            &mut capacity_entropy_cursor,
        );
        if hdd_lane_stop_requested(device, modules) {
            break;
        }
        if !did_work {
            seen = wait_until_hdd_lane_event(device, modules, seen);
        }
    }

    drop(prep);
    finish_hdd_device_lane(device, modules);
}

fn hdd_lane_stop_requested(device: &HddDevice, modules: &[Arc<StorageModule>]) -> bool {
    device.stop_requested() || modules.iter().all(|m| m.disk.stop_requested())
}

fn service_pending_handoffs(device: &HddDevice, modules: &[Arc<StorageModule>]) -> bool {
    let mut did_work = false;
    for module in modules {
        if hdd_lane_stop_requested(device, modules) {
            return did_work;
        }
        if module.disk.lane_request_pending() && !module.is_sync_locked() {
            module.service_lane_handoff();
            did_work = true;
            if device.recalls_pending() {
                device.yield_for_recalls();
            }
        }
    }
    did_work
}

fn commit_due_parked_modules(
    device: &HddDevice,
    modules: &[Arc<StorageModule>],
    max_entropy_age: Duration,
) -> bool {
    let mut did_work = false;
    for module in modules {
        if hdd_lane_stop_requested(device, modules) {
            return did_work;
        }
        if !module.disk.write_retry_pending()
            && !module.is_sync_locked()
            && module.hdd_parked_commit_remaining(max_entropy_age) == Some(Duration::ZERO)
        {
            match module.finish_hdd_durable_point() {
                Ok(true) => {
                    module.disk.clear_write_retry();
                    did_work = true;
                }
                Ok(false) => {}
                Err(error) => {
                    tracing::error!(
                        "Couldn't finish HDD durable point for storage_module {}: {error}",
                        module.id
                    );
                    module.disk.arm_write_retry();
                }
            }
            if device.recalls_pending() {
                device.yield_for_recalls();
            }
        }
    }
    did_work
}

fn hdd_device_lane_pass(
    device: &HddDevice,
    modules: &[Arc<StorageModule>],
    prep: Option<&HddPrepWorker>,
    data_cursor: &mut usize,
    ledger_entropy_cursor: &mut usize,
    capacity_entropy_cursor: &mut usize,
) -> bool {
    let mut did_work = false;

    // 1. Drain any queued mining recall wave with zero SM locks held.
    if device.recalls_pending() {
        device.yield_for_recalls();
        did_work = true;
    }

    // 2. Service external handoffs (force sync / interval persist / index sync).
    if service_pending_handoffs(device, modules) {
        did_work = true;
    }

    // 2b. Commit any parked module whose durable deadline has elapsed (full
    // quantum, aged-out partial Entropy, or paced uncovered retry) before
    // Priority-1 Data so continuous Data ingest cannot starve sibling commits.
    if commit_due_parked_modules(device, modules, HDD_PARTIAL_ENTROPY_MAX_AGE) {
        did_work = true;
    }

    // 3. Priority 1: Foreground Data sweeps, Data writes, and due parked Data.
    if let Some(idx) = pick_sm_with_data_work(modules, *data_cursor) {
        *data_cursor = (idx + 1) % modules.len();
        let sm = &modules[idx];
        // Pump ready entropy sweeps (QD 1 sequential) first so unpacked Data
        // turns into packed Data before the write quantum.
        if sm.pump_entropy_reads_hdd() {
            did_work = true;
        }
        if device.recalls_pending() {
            device.yield_for_recalls();
        }
        if sm.hdd_data_write_remaining(HDD_DATA_COALESCE_MIN_BYTES, HDD_DATA_COALESCE_MAX_GRACE)
            == Some(Duration::ZERO)
        {
            if run_hdd_write_quantum(device, modules, prep, sm, ChunkType::Data, false) {
                did_work = true;
            }
        } else if sm.has_fresh_parked_data()
            && sm.hdd_parked_commit_remaining(HDD_PARTIAL_ENTROPY_MAX_AGE) == Some(Duration::ZERO)
        {
            match sm.finish_hdd_durable_point() {
                Ok(true) => {
                    sm.disk.clear_write_retry();
                    did_work = true;
                }
                Ok(false) => {}
                Err(error) => {
                    tracing::error!(
                        "Couldn't commit parked HDD Data for storage_module {}: {error}",
                        sm.id
                    );
                    sm.disk.arm_write_retry();
                }
            }
        }
        return did_work;
    }

    // 4. Priority 2: Data-ledger Entropy packing (active data ledgers first).
    // Prefer an SM that has at least one 32 MiB sub-extent ready so a trickle
    // producer on a data-ledger SM does not force tiny flushes while sibling
    // SMs have full 128 MiB quanta queued.
    if let Some(idx) = pick_sm_with_entropy_work(
        modules,
        *ledger_entropy_cursor,
        true,
        HDD_WRITEBACK_EXTENT_BYTES,
    ) {
        *ledger_entropy_cursor = (idx + 1) % modules.len();
        let sm = &modules[idx];
        if run_hdd_write_quantum(device, modules, prep, sm, ChunkType::Entropy, true) {
            did_work = true;
        }
        return did_work;
    }

    // 5. Priority 3: Capacity-SM Entropy packing (prefer full sub-extents).
    if let Some(idx) = pick_sm_with_entropy_work(
        modules,
        *capacity_entropy_cursor,
        false,
        HDD_WRITEBACK_EXTENT_BYTES,
    ) {
        *capacity_entropy_cursor = (idx + 1) % modules.len();
        let sm = &modules[idx];
        if run_hdd_write_quantum(device, modules, prep, sm, ChunkType::Entropy, true) {
            did_work = true;
        }
        return did_work;
    }

    // 5b. Drain any smaller (<32 MiB) idle Entropy tail (data-ledger first).
    if let Some(idx) = pick_sm_with_entropy_work(modules, *ledger_entropy_cursor, true, 1) {
        *ledger_entropy_cursor = (idx + 1) % modules.len();
        let sm = &modules[idx];
        if run_hdd_write_quantum(device, modules, prep, sm, ChunkType::Entropy, true) {
            did_work = true;
        }
        return did_work;
    }
    if let Some(idx) = pick_sm_with_entropy_work(modules, *capacity_entropy_cursor, false, 1) {
        *capacity_entropy_cursor = (idx + 1) % modules.len();
        let sm = &modules[idx];
        if run_hdd_write_quantum(device, modules, prep, sm, ChunkType::Entropy, true) {
            did_work = true;
        }
        return did_work;
    }

    // 6. Idle tail: flush any remaining fresh parked bytes (while still pacing
    // uncovered-only entries by `>= 250 ms`).
    if commit_due_parked_modules(device, modules, Duration::ZERO) {
        did_work = true;
    }

    did_work
}

/// Write up to `HDD_QUANTUM_BYTES` (128 MiB) of `chunk_type` for `sm` in
/// `HDD_WRITEBACK_EXTENT_BYTES` (32 MiB) sub-extents, overlapping CPU prep +
/// CRC32C of sub-extent `N+1` on `HddPrepWorker` while the spindle streams `N`,
/// yielding to recalls and sibling handoffs between every 32 MiB step with zero
/// SM locks held, then committing one zero-clone boundary durable point.
fn run_hdd_write_quantum(
    device: &HddDevice,
    modules: &[Arc<StorageModule>],
    prep: Option<&HddPrepWorker>,
    sm: &Arc<StorageModule>,
    chunk_type: ChunkType,
    preempt_for_data: bool,
) -> bool {
    let mut written_total = 0_u64;
    let mut did_work = false;
    let mut inflight_prep = false;

    while written_total < HDD_QUANTUM_BYTES {
        if hdd_lane_stop_requested(device, modules) {
            break;
        }
        if device.recalls_pending() {
            device.yield_for_recalls();
        }
        if service_pending_handoffs(device, modules) {
            did_work = true;
        }
        if preempt_for_data && aggregate_hdd_data_backlog_bytes(modules) >= HDD_DATA_PREEMPT_BYTES {
            break;
        }

        let prepared = if inflight_prep {
            prep.and_then(HddPrepWorker::recv)
        } else {
            None
        };

        let step_budget = HDD_WRITEBACK_EXTENT_BYTES.min(HDD_QUANTUM_BYTES - written_total);
        let next_budget = HDD_WRITEBACK_EXTENT_BYTES
            .min(HDD_QUANTUM_BYTES.saturating_sub(written_total + step_budget));
        let mut submitted_next = false;
        let result = sm.write_hdd_sub_extent(chunk_type, step_budget, prepared, |exclude| {
            if next_budget > 0
                && let Some(worker) = prep
            {
                submitted_next = worker.submit(HddPrepRequest {
                    sm: Arc::clone(sm),
                    chunk_type,
                    max_bytes: next_budget,
                    exclude: exclude.clone(),
                });
            }
        });
        inflight_prep = submitted_next;

        match result {
            Ok(Some(0)) => break,
            Ok(Some(bytes)) => {
                sm.disk.clear_write_retry();
                written_total = written_total.saturating_add(bytes);
                did_work = true;
            }
            Ok(None) => {
                // External caller holds `sync_in_progress`; skip for now.
                break;
            }
            Err(error) => {
                tracing::error!(
                    "Couldn't write HDD sub-extent for storage_module {}: {error}",
                    sm.id
                );
                if inflight_prep {
                    let _ = prep.and_then(HddPrepWorker::recv);
                }
                sm.disk.arm_write_retry();
                return did_work;
            }
        }
    }

    if inflight_prep {
        let _ = prep.and_then(HddPrepWorker::recv);
    }

    if device.recalls_pending() {
        device.yield_for_recalls();
    }

    // Commit at quantum boundary once parked bytes are due (full 128 MiB
    // quantum, elapsed Data durable interval, or idle Entropy tail when no
    // sibling SM has a full 32 MiB sub-extent ready). Uncovered-only entries
    // stay paced so missing placements never spin `fdatasync` + RocksDB.
    let idle_entropy = chunk_type == ChunkType::Entropy && !any_sm_has_entropy_sub_extent(modules);
    let max_entropy_age = if idle_entropy {
        Duration::ZERO
    } else {
        HDD_PARTIAL_ENTROPY_MAX_AGE
    };
    let should_commit = !sm.is_sync_locked()
        && sm.hdd_parked_commit_remaining(max_entropy_age) == Some(Duration::ZERO);
    if should_commit {
        match sm.finish_hdd_durable_point() {
            Ok(true) => {
                sm.disk.clear_write_retry();
                did_work = true;
            }
            Ok(false) => {}
            Err(error) => {
                tracing::error!(
                    "Couldn't commit HDD quantum durable point for storage_module {}: {error}",
                    sm.id
                );
                sm.disk.arm_write_retry();
            }
        }
    }

    did_work
}

/// Actionable queued (not yet parked) `Data` bytes across unlocked, non-retry
/// modules on this HDD. Excluding `written_ahead` prevents parked Data from
/// triggering a preemption livelock against Entropy.
fn aggregate_hdd_data_backlog_bytes(modules: &[Arc<StorageModule>]) -> u64 {
    modules
        .iter()
        .filter(|sm| !sm.disk.write_retry_pending() && !sm.is_sync_locked())
        .map(|sm| sm.pending_queued_data_bytes())
        .fold(0_u64, u64::saturating_add)
}

fn pick_sm_with_data_work(modules: &[Arc<StorageModule>], start: usize) -> Option<usize> {
    let n = modules.len();
    for offset in 0..n {
        let idx = (start + offset) % n;
        let sm = &modules[idx];
        if sm.disk.write_retry_pending() || sm.is_sync_locked() {
            continue;
        }
        let data_write_due = sm
            .hdd_data_write_remaining(HDD_DATA_COALESCE_MIN_BYTES, HDD_DATA_COALESCE_MAX_GRACE)
            == Some(Duration::ZERO);
        let parked_data_due = sm.has_fresh_parked_data()
            && sm.hdd_parked_commit_remaining(HDD_PARTIAL_ENTROPY_MAX_AGE) == Some(Duration::ZERO);
        let sweep_ready =
            sm.disk.sweep_lock_free() && sm.disk.disk_available() && sm.has_ready_disk_span();
        if data_write_due
            || parked_data_due
            || sweep_ready
            || (sm.disk.sweep_lock_free() && sm.memory_entropy_can_fold())
        {
            return Some(idx);
        }
    }
    None
}

fn any_sm_has_entropy_sub_extent(modules: &[Arc<StorageModule>]) -> bool {
    modules.iter().any(|sm| {
        !sm.disk.write_retry_pending()
            && !sm.is_sync_locked()
            && sm.pending_chunk_type_bytes(ChunkType::Entropy) >= HDD_WRITEBACK_EXTENT_BYTES
    })
}

fn pick_sm_with_entropy_work(
    modules: &[Arc<StorageModule>],
    start: usize,
    data_ledger_only: bool,
    min_bytes: u64,
) -> Option<usize> {
    let n = modules.len();
    for offset in 0..n {
        let idx = (start + offset) % n;
        let sm = &modules[idx];
        if sm.disk.write_retry_pending() || sm.is_sync_locked() {
            continue;
        }
        let is_data_ledger = sm
            .partition_assignment()
            .is_some_and(|assignment| assignment.ledger_id.is_some());
        if is_data_ledger != data_ledger_only {
            continue;
        }
        if sm.pending_chunk_type_bytes(ChunkType::Entropy) >= min_bytes {
            return Some(idx);
        }
    }
    None
}

fn hdd_parked_entropy_age_cap(modules: &[Arc<StorageModule>]) -> Duration {
    if any_sm_has_entropy_sub_extent(modules) {
        HDD_PARTIAL_ENTROPY_MAX_AGE
    } else {
        Duration::ZERO
    }
}

fn wait_until_hdd_lane_event(
    device: &HddDevice,
    modules: &[Arc<StorageModule>],
    mut seen: u64,
) -> u64 {
    loop {
        if hdd_lane_stop_requested(device, modules)
            || device.recalls_pending()
            || hdd_lane_has_ready_work(modules)
        {
            return device.wake.epoch();
        }
        let entropy_age_cap = hdd_parked_entropy_age_cap(modules);
        // Filter non-zero durations *before* taking the minimum so a zero
        // `read_grace_remaining` on a retry-delayed module can never mask its
        // positive `write_retry_remaining` deadline.
        let timeout = modules
            .iter()
            .flat_map(|sm| {
                let retry_blocked = sm.disk.write_retry_pending() || sm.is_sync_locked();
                [
                    sm.disk.write_retry_remaining(),
                    (!retry_blocked)
                        .then(|| sm.read_grace_remaining())
                        .flatten(),
                    (!retry_blocked)
                        .then(|| {
                            sm.hdd_data_write_remaining(
                                HDD_DATA_COALESCE_MIN_BYTES,
                                HDD_DATA_COALESCE_MAX_GRACE,
                            )
                        })
                        .flatten(),
                    (!retry_blocked)
                        .then(|| sm.hdd_parked_commit_remaining(entropy_age_cap))
                        .flatten(),
                ]
            })
            .flatten()
            .filter(|delay| !delay.is_zero())
            .min();
        if timeout.is_none() && hdd_lane_has_ready_work(modules) {
            return device.wake.epoch();
        }
        let mut guard = device.wake.lock();
        if hdd_lane_stop_requested(device, modules) || device.recalls_pending() {
            return device.wake.epoch();
        }
        let epoch = device.wake.epoch();
        if epoch != seen {
            drop(guard);
            seen = epoch;
            continue;
        }
        guard = match timeout {
            Some(delay) => device.wake.wait_timeout(guard, delay),
            None => device.wake.wait(guard),
        };
        drop(guard);
    }
}

fn hdd_lane_has_ready_work(modules: &[Arc<StorageModule>]) -> bool {
    let entropy_age_cap = hdd_parked_entropy_age_cap(modules);
    modules.iter().any(|sm| {
        if sm.is_sync_locked() {
            return false;
        }
        if sm.disk.lane_request_pending() {
            return true;
        }
        if sm.disk.write_retry_pending() {
            return false;
        }
        sm.hdd_data_write_remaining(HDD_DATA_COALESCE_MIN_BYTES, HDD_DATA_COALESCE_MAX_GRACE)
            == Some(Duration::ZERO)
            || sm.has_pending_chunk_type(ChunkType::Entropy)
            || sm.hdd_parked_commit_remaining(entropy_age_cap) == Some(Duration::ZERO)
            || (sm.disk.sweep_lock_free() && sm.disk.disk_available() && sm.has_ready_disk_span())
            || (sm.disk.sweep_lock_free() && sm.memory_entropy_can_fold())
    })
}

fn finish_hdd_device_lane(device: &HddDevice, modules: &[Arc<StorageModule>]) {
    for module in modules {
        module.finish_disk_lane();
    }
    let _ = device;
}

impl StorageModule {
    /// QD-1 sequential entropy sweep for the HDD device lane.
    fn pump_entropy_reads_hdd(&self) -> bool {
        if self.disk.recall_holds() || self.disk.writes_active() {
            return false;
        }
        self.fold_memory_entropy();
        self.sweep_spans(1, false)
    }
}

fn entropy_read_unfinished() -> WriteDataChunkError {
    // The waiter gave the disk back. The bytes are not stored. Ingress maps
    // this variant to Overloaded so the sender retries.
    WriteDataChunkError::Backpressure
}

/// One disk slot copied out of the map so the span callback does not borrow it.
#[derive(Clone, Copy)]
struct QueuedOffset {
    offset: PartitionChunkOffset,
    priority: WritePriority,
    enqueued_at: Instant,
}

/// Coalesce key. `Lone` is the offset, so two unassigned slots never join.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SpanGroup {
    Submodule(u32),
    Lone(u32),
}

fn span_command_bytes(start: u32, end: u32, chunk_size: u64) -> u64 {
    u64::from(end.saturating_sub(start).saturating_add(1)).saturating_mul(chunk_size)
}

fn memory_entropy(slot: &SweepSlot) -> bool {
    slot.pending_entropy.is_some() || slot.cached_entropy.is_some()
}

/// True when a queued write still owns an offset in `span`. The pread would
/// pack bytes from before that write.
fn disk_span_waits_on_write(pending: &super::PendingWrites, span: &[QueuedOffset]) -> bool {
    span.iter().any(|slot| {
        pending.contains_key(&slot.offset) || pending.written_ahead.contains_key(&slot.offset)
    })
}

/// Pread bytes of one formed span, holes included. `span` is in offset order.
fn span_queued_bytes(span: &[QueuedOffset], chunk_size: u64) -> u64 {
    let Some(first) = span.first() else {
        return 0;
    };
    let Some(last) = span.last() else {
        return 0;
    };
    span_command_bytes(first.offset.0, last.offset.0, chunk_size)
}

fn span_can_grow(
    start: u32,
    end: u32,
    next: u32,
    chunk_size: u64,
    hole_bytes: u64,
    max_bytes: u64,
) -> bool {
    if next <= end {
        return false;
    }
    let gap_bytes = u64::from(next - end - 1).saturating_mul(chunk_size);
    let bytes = span_command_bytes(start, next, chunk_size);
    gap_bytes <= hole_bytes && bytes <= max_bytes
}

fn clone_error(error: &WriteDataChunkError) -> WriteDataChunkError {
    match error {
        WriteDataChunkError::DataRootNotFound => WriteDataChunkError::DataRootNotFound,
        WriteDataChunkError::WritesPaused => WriteDataChunkError::WritesPaused,
        WriteDataChunkError::Backpressure => WriteDataChunkError::Backpressure,
        WriteDataChunkError::Other(report) => WriteDataChunkError::Other(eyre::eyre!("{report}")),
    }
}

#[cfg(test)]
mod tests {
    use std::{
        os::unix::fs::FileExt as _,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
            mpsc,
        },
        thread,
        time::{Duration, Instant},
    };

    use super::super::{
        BatchEnqueueItem, ChunkType, IngressEnqueueOutcome, StorageModule, SyncPausePoint,
        WriteDataChunkError, WrittenAhead,
    };
    use super::{DiskGate, EntropyPackPause, INFLIGHT_DISK_OPS, INFLIGHT_WRITES, WritePriority};
    use irys_testing_utils::utils::tempfile::TempDir;
    use irys_types::{
        ConsensusConfig, ConsensusOptions, DataRoot, DataTransactionHeader,
        DataTransactionHeaderV1, H256, LedgerChunkOffset, LedgerChunkRange, NodeConfig,
        PartitionChunkOffset, StorageSyncConfig, TxChunkOffset, UnpackedChunk,
        ledger_chunk_offset_ii,
    };
    use nodit::interval::ii;
    use rstest::rstest;

    use EntropyPackPause::{AfterEntropyCopied as CopyPause, BeforePackXor as XorPause};

    fn off(n: u32) -> PartitionChunkOffset {
        PartitionChunkOffset(n)
    }

    fn ago(age: Duration) -> Instant {
        Instant::now().checked_sub(age).expect("test age fits")
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    fn span_fixture(
        prefix: &str,
        chunks: u64,
        max_chunks: u64,
        hole_chunks: u64,
    ) -> eyre::Result<(TempDir, StorageModule)> {
        span_fixture_timed(prefix, chunks, max_chunks, hole_chunks, 0, 0, 0)
    }

    fn span_fixture_grace(
        prefix: &str,
        chunks: u64,
        max: u64,
        hole: u64,
        grace: u64,
        cache: u64,
    ) -> eyre::Result<(TempDir, StorageModule)> {
        span_fixture_timed(prefix, chunks, max, hole, grace, cache, 0)
    }

    fn span_fixture_timed(
        prefix: &str,
        chunks: u64,
        max_chunks: u64,
        hole_chunks: u64,
        grace_ms: u64,
        cache_bytes: u64,
        durable_ms: u64,
    ) -> eyre::Result<(TempDir, StorageModule)> {
        let tmp_dir = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix(prefix)
            .with_tracing()
            .build();
        let cs = 32;
        let last = u32::try_from(chunks.saturating_sub(1)).expect("span fixture");
        let node_config = NodeConfig {
            consensus: ConsensusOptions::Custom(ConsensusConfig {
                chunk_size: cs,
                num_chunks_in_partition: chunks,
                ..ConsensusConfig::testing()
            }),
            storage: StorageSyncConfig {
                num_writes_before_sync: 1000,
                entropy_sweep_interval_millis: 60_000,
                entropy_sweep_max_bytes: cs * max_chunks,
                entropy_coalesce_hole_bytes: cs * hole_chunks,
                entropy_read_grace_ms: grace_ms,
                entropy_read_batch_bytes: cs * max_chunks,
                entropy_readahead_bytes: 0,
                entropy_readahead_cache_bytes: cache_bytes,
                recall_direct_io: false,
                intervals_persist_secs: 0,
                min_durable_interval_ms: durable_ms,
                ..StorageSyncConfig::default()
            },
            base_directory: tmp_dir.path().to_path_buf(),
            ..NodeConfig::testing()
        };
        let config = irys_types::Config::new_with_random_peer_id(node_config);
        let module = StorageModule::new(
            &super::super::StorageModuleInfo {
                id: 0,
                partition_assignment: Some(irys_types::partition::PartitionAssignment::default()),
                submodules: vec![(ii(off(0), off(last)), "chunks".into())],
            },
            &config,
        )?;
        Ok((tmp_dir, module))
    }

    fn sweep_slot_at(offset: u32, enqueued_at: Instant) -> super::SweepSlot {
        super::SweepSlot {
            group: 1,
            offset: off(offset),
            unpacked: Arc::new(vec![0; 32]),
            data_path: Arc::new(Vec::new()),
            path_hash: H256::zero(),
            generation: 0,
            priority: WritePriority::Ingress,
            pending_entropy: None,
            cached_entropy: None,
            entropy_epoch: 0,
            byte_len: 32,
            enqueued_at,
        }
    }

    fn sweep_slot(offset: u32) -> super::SweepSlot {
        sweep_slot_at(offset, Instant::now())
    }

    fn unpacked_slot(offset: u32, byte: u8, group: u64, at: Instant) -> super::SweepSlot {
        let mut s = sweep_slot_at(offset, at);
        s.group = group;
        s.unpacked = Arc::new(vec![byte; 32]);
        s
    }

    fn slot_holding_zero_pad(unpacked: u8) -> super::SweepSlot {
        let mut s = unpacked_slot(0, unpacked, 1, Instant::now());
        s.cached_entropy = Some(vec![0; 32]);
        s
    }

    fn wait_until(timeout: Duration, step: Duration, mut pred: impl FnMut() -> bool, msg: &str) {
        let deadline = Instant::now() + timeout;
        while !pred() {
            assert!(Instant::now() < deadline, "{msg}");
            if step.is_zero() {
                thread::yield_now();
            } else {
                thread::sleep(step);
            }
        }
    }

    fn spawn_drain(m: &Arc<StorageModule>) -> (thread::JoinHandle<()>, mpsc::Receiver<Duration>) {
        let (tx, rx) = mpsc::channel();
        let bg = Arc::clone(m);
        let h = thread::spawn(move || {
            let s = Instant::now();
            bg.drive_entropy_queue_for_test();
            let _ = tx.send(s.elapsed());
        });
        (h, rx)
    }

    type SweepRx = tokio::sync::oneshot::Receiver<Result<(), WriteDataChunkError>>;

    impl StorageModule {
        fn preads(&self) -> u64 {
            self.disk.entropy_preads.load(Ordering::SeqCst)
        }
        fn ra_hits(&self) -> u64 {
            self.disk.entropy_readahead_hits.load(Ordering::SeqCst)
        }
        fn epoch(&self) -> u64 {
            self.entropy_write_epoch.load(Ordering::SeqCst)
        }
        fn slots(&self) -> usize {
            self.sweep_slot_count_for_test()
        }
        fn insert_slots(&self, offsets: &[u32], at: Instant) {
            let mut q = self.disk.queue();
            for &o in offsets {
                q.insert_slot(sweep_slot_at(o, at));
            }
        }
        fn age_queued(&self, at: Instant) {
            for s in self.disk.queue().slots.values_mut() {
                s.enqueued_at = at;
            }
        }
        fn taken(&self) -> Option<Vec<u32>> {
            self.take_disk_span()
                .map(|s| s.iter().map(|slot| slot.offset.0).collect())
        }
        fn write_entropy(&self, o: u32, byte: u8) {
            assert!(self.write_chunk(off(o), vec![byte; 32], ChunkType::Entropy));
        }
        fn sync_entropy(&self, o: u32, byte: u8) -> eyre::Result<()> {
            self.write_entropy(o, byte);
            self.sync_pending_chunks_inner(true)
        }
        fn pending(&self, o: u32) -> Option<(ChunkType, Option<u8>)> {
            self.pending_writes
                .read()
                .unwrap()
                .get(&off(o))
                .map(|(b, k)| (*k, b.first().copied()))
        }
        fn ahead(&self, o: u32) -> bool {
            self.pending_writes
                .read()
                .unwrap()
                .written_ahead
                .contains_key(&off(o))
        }
        fn park_ahead(&self, o: u32, byte: u8, with_pwrite: bool) {
            let now = Instant::now();
            let bytes = vec![byte; 32];
            let crc = super::super::chunk_crc::checksum(&bytes);
            let mut pending = self.pending_writes.write().unwrap();
            pending.next_parked_gen = pending.next_parked_gen.wrapping_add(1);
            let parked_gen = pending.next_parked_gen;
            pending.written_ahead.insert(
                off(o),
                WrittenAhead {
                    bytes,
                    chunk_type: ChunkType::Entropy,
                    crc,
                    parked_gen,
                    priority: WritePriority::Packing,
                    queued_at: now,
                    pwrite_at: with_pwrite.then_some(now),
                    parked_at: now,
                },
            );
        }
        fn cache_entropy(&self, byte: u8) -> eyre::Result<()> {
            self.sync_entropy(0, byte)?;
            let v = [super::super::chunk_crc::CrcVerdict::Match];
            self.remember_readahead(off(0), &[byte; 32], std::iter::empty(), &v, self.epoch());
            assert_eq!(self.entropy_cache_offsets_for_test(), vec![0]);
            Ok(())
        }
        fn enqueue_one(&self, chunk: &UnpackedChunk) -> eyre::Result<()> {
            let q = self.enqueue_ingress_batch(std::slice::from_ref(chunk))?;
            assert!(
                matches!(q.first(), Some(BatchEnqueueItem::Queued(_))),
                "{q:?}"
            );
            Ok(())
        }
        fn register_group(
            &self,
            offset: PartitionChunkOffset,
            generation: u64,
            group: u64,
            waited: bool,
            with_notify: bool,
        ) -> Option<SweepRx> {
            let (tx, rx) = with_notify
                .then(tokio::sync::oneshot::channel)
                .map_or((None, None), |(tx, rx)| (Some(tx), Some(rx)));
            self.disk.queue().groups.insert(
                group,
                super::SweepGroup {
                    remaining: 1,
                    failed: None,
                    waited,
                    notify: tx,
                },
            );
            self.pending_writes
                .write()
                .unwrap()
                .occupancy
                .insert(offset, generation);
            rx
        }
        fn arm_group(&self, slot: super::SweepSlot) -> SweepRx {
            let rx = self.register_group(slot.offset, slot.generation, slot.group, true, true);
            self.disk.queue().insert_slot(slot);
            rx.unwrap()
        }
        fn pack_slot(&self, slot: super::SweepSlot) -> Result<(), WriteDataChunkError> {
            let mut rx = self
                .register_group(slot.offset, slot.generation, slot.group, true, true)
                .unwrap();
            self.pack_one(slot);
            rx.try_recv().expect("the slot must finish")
        }
        fn file_byte(&self, o: u32) -> eyre::Result<u8> {
            let (file, at, _) = self.locate_io(off(o), true)?;
            let mut buf = [0_u8; 1];
            self.disk.lock_chunks(&file).read_exact_at(&mut buf, at)?;
            Ok(buf[0])
        }
        fn assert_data(&self, o: u32, byte: u8) {
            assert_eq!(
                self.pending(o),
                Some((ChunkType::Data, Some(byte))),
                "o={o}"
            );
        }
        fn assert_durable(&self, pairs: &[(u32, u8)]) -> eyre::Result<()> {
            for &(o, byte) in pairs {
                let po = off(o);
                assert!(
                    self.is_data_chunk_durable_at(po)
                        && self.is_data_chunk_persisted_at(po)
                        && self.pending(o).is_none()
                        && !self.ahead(o)
                        && self.file_byte(o)? == byte,
                    "offset {o} want {byte:#x}"
                );
            }
            Ok(())
        }
        fn assert_slot(&self, o: u32, prio: WritePriority, mem: bool) {
            let q = self.disk.queue();
            let s = q.slots.get(&off(o)).expect("offset not queued");
            assert_eq!(s.priority, prio, "offset {o}");
            assert_eq!(
                s.pending_entropy.is_some() || s.cached_entropy.is_some(),
                mem,
                "o={o}"
            );
        }
        fn assert_idle(&self, want: &str) {
            assert_eq!(
                (self.disk_idle_reason(), self.lane_sleep_reason()),
                (want, Some(want))
            );
        }
        fn stages(&self) -> Vec<&'static str> {
            self.disk
                .ingest_stages
                .lock()
                .unwrap()
                .iter()
                .map(|(s, _)| *s)
                .collect()
        }
        fn pause_wait(&self) {
            assert!(self.disk.entropy_pack_pause.wait_arrived(secs(5)));
        }
    }

    fn two_chunks(m: &StorageModule) -> eyre::Result<(UnpackedChunk, UnpackedChunk)> {
        Ok((
            indexed_chunk(m, 0, 0x42, 0x01)?,
            indexed_chunk(m, 1, 0x43, 0x05)?,
        ))
    }

    fn indexed_chunk(
        m: &StorageModule,
        ledger_offset: u64,
        root_byte: u8,
        body: u8,
    ) -> eyre::Result<UnpackedChunk> {
        let data_root = H256::repeat_byte(root_byte);
        let path = vec![root_byte, 3, 2, 1];
        let header = DataTransactionHeader::V1(irys_types::DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1 {
                data_root: DataRoot(data_root),
                data_size: 32,
                ..Default::default()
            },
            metadata: irys_types::DataTransactionMetadata::new(),
        });
        m.index_transaction_data(
            &header,
            &path,
            LedgerChunkRange(ledger_chunk_offset_ii!(ledger_offset, ledger_offset)),
            0,
            irys_types::DataLedger::Publish,
        )?;
        Ok(UnpackedChunk {
            data_root: DataRoot(data_root),
            data_size: 32,
            data_path: path.into(),
            bytes: vec![body; 32].into(),
            tx_offset: TxChunkOffset::from(0),
        })
    }

    fn cache_module(prefix: &str) -> eyre::Result<(TempDir, StorageModule, UnpackedChunk)> {
        let (tmp, m) = span_fixture_grace(prefix, 4, 4, 0, 0, 128)?;
        let chunk = indexed_chunk(&m, 0, 0x42, 0x01)?;
        Ok((tmp, m, chunk))
    }

    fn overwrite_chunk_file(m: &StorageModule, o: u32, byte: u8) -> eyre::Result<()> {
        let len = m.config.consensus.chunk_size.max(1) as usize;
        let (file, at, _) = m.locate_io(off(o), true)?;
        m.disk
            .lock_chunks(&file)
            .write_all_at(&vec![byte; len], at)?;
        Ok(())
    }

    struct StopLane(Arc<StorageModule>, Option<thread::JoinHandle<()>>);
    impl StopLane {
        fn start(m: Arc<StorageModule>) -> eyre::Result<Self> {
            let h = m
                .spawn_disk_lane()?
                .ok_or_else(|| eyre::eyre!("lane did not start"))?;
            Ok(Self(m, Some(h)))
        }
    }
    impl Drop for StopLane {
        fn drop(&mut self) {
            self.0.stop_disk_lane();
            if let Some(h) = self.1.take() {
                let _ = h.join();
            }
        }
    }

    struct ReleasePause<'a>(&'a DiskGate);
    impl Drop for ReleasePause<'_> {
        fn drop(&mut self) {
            self.0.entropy_pack_pause.release();
        }
    }

    struct FailSweepOnDrop<'a>(&'a StorageModule, bool);
    impl Drop for FailSweepOnDrop<'_> {
        fn drop(&mut self) {
            if self.1 {
                self.0.fail_queued_sweeps();
            }
        }
    }

    fn ingress_during_pause(
        m: &Arc<StorageModule>,
        chunk: &UnpackedChunk,
        pause: EntropyPackPause,
        during: impl FnOnce(),
    ) -> Result<(), WriteDataChunkError> {
        m.disk.entropy_pack_pause.arm(pause);
        thread::scope(|scope| {
            let (writing, chunk) = (Arc::clone(m), chunk.clone());
            let h = scope.spawn(move || writing.write_data_chunk(&chunk));
            let rel = ReleasePause(&m.disk);
            m.pause_wait();
            assert_eq!(m.slots(), 0);
            during();
            drop(rel);
            h.join().expect("ingress thread")
        })
    }

    fn assert_old_pad_not_packed(
        res: Result<(), WriteDataChunkError>,
        m: &StorageModule,
        ctx: &str,
    ) {
        let head = m.pending(0);
        assert!(
            matches!(res, Err(WriteDataChunkError::Backpressure)),
            "{ctx}: {res:?} {head:?}"
        );
        assert_ne!(
            head,
            Some((ChunkType::Data, Some(0x10))),
            "{ctx}: packed stale pad"
        );
    }

    fn queue_blocked_reread(prefix: &str) -> eyre::Result<(TempDir, StorageModule, UnpackedChunk)> {
        let (tmp, m, chunk) = cache_module(prefix)?;
        m.cache_entropy(0x11)?;
        m.enqueue_one(&chunk)?;
        m.write_entropy(0, 0x22);
        assert_eq!(m.slots(), 1);
        Ok((tmp, m, chunk))
    }

    fn wait_for_failed_commit(m: &StorageModule) -> Duration {
        wait_until(
            Duration::from_secs(30),
            ms(1),
            || {
                let c = m.disk.commit_calls();
                assert!(c <= 1, "retried failed pwrite without backoff: calls={c}");
                c == 1 && m.disk.write_retry_pending()
            },
            "failed pwrite did not arm retry",
        );
        m.disk.write_retry_remaining().expect("retry remaining")
    }

    #[test]
    fn disk_gate_limits_holds_and_shared_recall() {
        let disk = DiskGate::new(true);
        for _ in 0..INFLIGHT_WRITES {
            assert!(disk.try_submit_write(INFLIGHT_WRITES, 0));
        }
        assert!(!disk.try_submit_write(INFLIGHT_WRITES, 0));
        assert_eq!(disk.disk_ops.load(Ordering::SeqCst), INFLIGHT_WRITES);
        for _ in 0..INFLIGHT_WRITES {
            disk.finish_op(0);
        }
        assert_eq!(disk.disk_ops.load(Ordering::SeqCst), 0);

        // Service-time budget stops before 500ms; idle disk still admits one huge op.
        let ten_mib = 10 * 1024 * 1024;
        for _ in 0..8 {
            assert!(disk.try_submit_write(INFLIGHT_WRITES, ten_mib));
        }
        assert!(!disk.try_submit_write(INFLIGHT_WRITES, ten_mib));
        assert_eq!(disk.disk_ops.load(Ordering::SeqCst), 8);
        for _ in 0..8 {
            disk.finish_op(ten_mib);
        }
        assert_eq!(disk.inflight_bytes.load(Ordering::SeqCst), 0);
        let huge = 200 * 1024 * 1024;
        assert!(disk.try_submit_write(INFLIGHT_WRITES, huge));
        assert!(!disk.try_submit_write(INFLIGHT_WRITES, 1));
        disk.finish_op(huge);
        assert_eq!(
            (
                disk.disk_ops.load(Ordering::SeqCst),
                disk.inflight_bytes.load(Ordering::SeqCst)
            ),
            (0, 0)
        );

        // Write hold blocks entropy reads while allowing writes up to limit.
        {
            let _hold = disk.hold_writes();
            assert!(!disk.try_submit_read(INFLIGHT_DISK_OPS, 0));
            for _ in 0..INFLIGHT_DISK_OPS {
                assert!(disk.try_submit_write(INFLIGHT_DISK_OPS, 0));
            }
            assert!(!disk.try_submit_write(INFLIGHT_DISK_OPS, 0));
            for _ in 0..INFLIGHT_DISK_OPS {
                disk.finish_op(0);
            }
        }

        // Shared-disk recall (recall_io_priority=false) does not hold the disk or block yields.
        let shared = DiskGate::new(false);
        let recall = shared.begin_recall();
        assert_eq!(shared.recall_waiters.load(Ordering::SeqCst), 1);
        assert!(!shared.recall_holds() && shared.chunk_disk_idle() && shared.disk_available());
        assert!(shared.try_submit_write(INFLIGHT_WRITES, 0));
        assert!(shared.try_submit_read(INFLIGHT_DISK_OPS, 0));
        shared.finish_op(0);
        shared.finish_op(0);
        shared.yield_to_recall();
        assert!(shared.yield_to_recall_until(Instant::now()));
        drop(recall);
        assert_eq!(shared.recall_waiters.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn disk_gate_concurrent_recall_exclusive_and_owed_flush() {
        let disk = Arc::new(DiskGate::new(true));
        let two_s = Duration::from_secs(2);

        // 1. Recall starts while a write is inflight, blocking new writes until released.
        assert!(disk.try_submit_write(INFLIGHT_WRITES, 0));
        let ((etx, erx), (rtx, rrx)) = (mpsc::channel(), mpsc::channel());
        let d = Arc::clone(&disk);
        let t = thread::spawn(move || {
            let hold = d.begin_recall();
            etx.send(()).unwrap();
            rrx.recv().unwrap();
            drop(hold);
        });
        erx.recv_timeout(two_s).expect("recall entered");
        assert!(disk.recall_holds() && !disk.try_submit_write(INFLIGHT_WRITES, 0));
        assert_eq!(disk.disk_ops.load(Ordering::SeqCst), 1);
        rtx.send(()).unwrap();
        t.join().unwrap();
        assert!(!disk.recall_holds());
        disk.finish_op(0);

        // 2. Exclusive I/O rejects new submits and drains inflight ops before completing.
        assert!(disk.try_submit_read(INFLIGHT_DISK_OPS, 0));
        let (dtx, drx) = mpsc::channel();
        let d = Arc::clone(&disk);
        let t = thread::spawn(move || {
            d.begin_exclusive_io();
            d.end_exclusive_io();
            dtx.send(()).unwrap();
        });
        wait_until(
            two_s,
            Duration::ZERO,
            || disk.io_exclusive.load(Ordering::SeqCst) > 0,
            "excl",
        );
        assert!(!disk.try_submit_write(INFLIGHT_DISK_OPS, 0) && drx.try_recv().is_err());
        disk.finish_op(0);
        drx.recv_timeout(two_s).expect("exclusive drained");
        t.join().unwrap();
        assert_eq!(disk.io_exclusive.load(Ordering::SeqCst), 0);
        assert!(disk.try_submit_read(INFLIGHT_DISK_OPS, 0));
        disk.finish_op(0);

        // 3. begin_recall waits for owed flush without incrementing recall_waiters.
        disk.arm_recall_flush();
        let ((stx, srx), (dtx, drx)) = (mpsc::channel(), mpsc::channel());
        let d = Arc::clone(&disk);
        let t = thread::spawn(move || {
            stx.send(()).unwrap();
            let _hold = d.begin_recall();
            dtx.send(()).unwrap();
        });
        srx.recv_timeout(two_s).unwrap();
        let wait_start = Instant::now();
        while wait_start.elapsed() < ms(50) {
            assert_eq!(disk.recall_waiters.load(Ordering::SeqCst), 0);
            assert!(drx.try_recv().is_err());
            thread::yield_now();
        }
        disk.clear_recall_flush();
        drx.recv_timeout(two_s).expect("recall entered after clear");
        t.join().unwrap();
        assert!(!disk.recall_holds());
    }

    #[test]
    fn unlimited_sync_errors_while_recall_flush_is_owed() -> eyre::Result<()> {
        let (_tmp, m) = span_fixture_timed("recall_owed_sync", 16, 1, 0, 0, 0, 0)?;
        let window = u32::try_from(INFLIGHT_DISK_OPS)?;
        let total = window + 3;
        for o in 0..total {
            assert!(m.write_chunk(off(o), vec![(o + 1) as u8; 32], ChunkType::Data));
        }
        m.disk.arm_recall_flush();
        let err = m.force_sync_pending_chunks().unwrap_err();
        assert!(err.to_string().contains("recall flush"), "{err}");
        assert!(m.disk.recall_flush_is_owed() && m.has_pending_writes());
        for o in 0..total {
            assert!(!m.is_data_chunk_durable_at(off(o)));
        }
        m.flush_packed_window()?;
        assert!(!m.disk.recall_flush_is_owed());
        for o in 0..total {
            assert_eq!(m.is_data_chunk_durable_at(off(o)), o < window);
            if o < window {
                assert_eq!(m.read_chunk_internal(off(o))?, vec![(o + 1) as u8; 32]);
            }
        }
        m.force_sync_pending_chunks()?;
        assert!(!m.has_pending_writes());
        for o in 0..total {
            assert!(m.is_data_chunk_durable_at(off(o)));
            assert_eq!(m.read_chunk_internal(off(o))?, vec![(o + 1) as u8; 32]);
        }
        Ok(())
    }

    #[test]
    fn disk_span_scheduling_grace_priority_and_recall_preemption() -> eyre::Result<()> {
        let (small, prod) = (super::reorder_grace(32), super::reorder_grace(256 * 1024));
        assert!(small > ms(50) && small < ms(200));
        assert!(prod > Duration::from_secs(1) && prod < Duration::from_secs(2));

        // 1. Grace=80ms: young short waits, batch target & Packing issue immediately,
        // lone grace countdown, adjacent burst coalesces into 1 pread, recall preempts aged span.
        let grace = ms(80);
        let (_t1, m) = span_fixture_grace("span_grace_all", 8, 8, 0, 80, 0)?;
        m.insert_slots(&[0, 1], Instant::now());
        assert!(m.taken().is_none());
        m.age_queued(ago(grace + ms(1)));
        assert_eq!(m.taken(), Some(vec![0, 1]));

        m.insert_slots(&(0..8).collect::<Vec<_>>(), Instant::now());
        assert_eq!(m.taken().map(|v| v.len()), Some(8));

        let mut slot = sweep_slot(0);
        slot.priority = WritePriority::Packing;
        m.disk.queue().insert_slot(slot);
        assert!(m.take_disk_span().is_some());

        m.insert_slots(&[3], Instant::now());
        let remain = m.read_grace_remaining().expect("lone grace");
        assert!(remain > ms(40) && remain <= grace && m.taken().is_none());
        m.age_queued(ago(grace + ms(1)));
        assert_eq!(m.read_grace_remaining(), Some(Duration::ZERO));
        assert_eq!(m.taken(), Some(vec![3]));

        m.insert_slots(&[0], Instant::now());
        assert!(!m.sweep_one() && m.preads() == 0);
        m.insert_slots(&[1], Instant::now());
        assert!(!m.sweep_one() && m.preads() == 0);
        m.age_queued(ago(grace + ms(1)));
        assert!(m.sweep_one());
        assert_eq!(
            (
                m.preads(),
                m.disk.entropy_pread_slots.load(Ordering::SeqCst),
                m.disk.entropy_pread_bytes.load(Ordering::SeqCst),
                m.slots()
            ),
            (1, 2, 64, 0)
        );

        m.insert_slots(&[0], ago(ms(81)));
        let hold = m.disk.begin_recall();
        assert!(!m.sweep_one() && m.preads() == 1 && m.slots() == 1);
        drop(hold);
        assert!(m.sweep_one() && m.preads() == 2);

        // 2. Young lone chunk drains inside read grace.
        let (_td, md) = span_fixture_grace("span_drain", 8, 8, 0, 40, 0)?;
        md.insert_slots(&[0], Instant::now());
        let started = Instant::now();
        md.drive_entropy_queue_for_test();
        assert!(started.elapsed() >= ms(20) && md.preads() == 1 && md.slots() == 0);

        // 3. Grace=0, hole=1: offset order, due_reads lower offset, occupied order, full before short.
        let (_t2, m2) = span_fixture("span_order_rank", 16, 8, 1)?;
        m2.insert_slots(&[2, 0, 1], Instant::now());
        assert_eq!(m2.taken(), Some(vec![0, 1, 2]));

        m2.insert_slots(&[0, 3, 4, 5], Instant::now());
        m2.disk.arm_recall_flush();
        let lower = m2.taken();
        m2.disk.clear_recall_flush();
        assert_eq!(lower, Some(vec![0]));
        let _ = m2.taken();

        m2.insert_slots(&[0, 3, 4, 5], Instant::now());
        m2.disk.occupy_for_test();
        assert_eq!(m2.taken(), Some(vec![0]));
        assert_eq!(m2.taken(), Some(vec![3, 4, 5]));
        m2.disk.release_for_test();

        m2.insert_slots(&(0..8).collect::<Vec<_>>(), Instant::now());
        assert_eq!(m2.taken(), Some((0..8).collect()));

        let now = Instant::now();
        m2.insert_slots(&(0..8).collect::<Vec<_>>(), now);
        m2.insert_slots(&[10], now);
        m2.disk.occupy_for_test();
        assert_eq!(m2.taken(), Some((0..8).collect()));
        assert_eq!(m2.taken(), Some(vec![10]));
        m2.disk.release_for_test();
        Ok(())
    }

    #[test]
    fn replacing_a_queued_sweep_slot_finishes_the_old_group() -> eyre::Result<()> {
        let (_tmp, m) = span_fixture("sweep_replace", 4, 4, 0)?;
        let mut rx = m.arm_group(sweep_slot(0));
        m.index_write_generation.fetch_add(1, Ordering::SeqCst);
        {
            let mut p = m.pending_writes.write().unwrap();
            p.occupancy.clear();
            p.queued_unpacked_bytes = 64;
        }
        m.push_occupied(vec![super::OccupiedChunk {
            unpacked: Arc::new(vec![1; 32]),
            data_path: Arc::new(Vec::new()),
            path_hash: H256::zero(),
            priority: WritePriority::Ingress,
            waited: false,
            notify: None,
            selected: vec![(off(0), 1, None, None, 0)],
        }])
        .expect("replacement queued");
        m.fail_queued_sweeps();
        assert!(matches!(
            rx.try_recv(),
            Ok(Err(WriteDataChunkError::Backpressure))
        ));
        assert!(!m.disk.queue().groups.contains_key(&1));
        assert_eq!(m.pending_writes.read().unwrap().queued_unpacked_bytes, 0);
        Ok(())
    }

    /// Copied pad is rejected over `written_ahead` (both `pack_one` and direct `commit_packed`),
    /// over `pending` entropy, and when rewritten before `fold_memory_entropy`.
    #[test]
    fn stale_copied_pad_rejected_over_written_ahead_pending_and_rewrite() -> eyre::Result<()> {
        let (_t1, m1) = span_fixture("stale_pad_ahead", 4, 4, 0)?;
        m1.sync_entropy(0, 0)?;
        m1.park_ahead(0, 0xAB, false);
        assert!(matches!(
            m1.pack_slot(slot_holding_zero_pad(0x11)),
            Err(WriteDataChunkError::Backpressure)
        ));
        assert!(m1.ahead(0) && m1.pending(0).is_none());

        m1.pending_writes
            .write()
            .unwrap()
            .occupancy
            .insert(off(0), 0);
        let mut cmp = Duration::ZERO;
        let refused = m1.commit_packed(
            off(0),
            vec![0x11; 32],
            0,
            WritePriority::Ingress,
            32,
            (H256::zero(), Vec::new()),
            true,
            m1.epoch(),
            None,
            &[],
            &mut cmp,
        );
        assert!(matches!(refused, Err(WriteDataChunkError::Backpressure)));
        assert!(m1.ahead(0) && m1.pending(0).is_none());

        let (_t2, m2) = span_fixture("stale_pad_pending", 4, 4, 0)?;
        m2.sync_entropy(0, 0)?;
        m2.pending_writes
            .write()
            .unwrap()
            .insert(off(0), (vec![0xAB; 32], ChunkType::Entropy));
        assert!(matches!(
            m2.pack_slot(slot_holding_zero_pad(0x11)),
            Err(WriteDataChunkError::Backpressure)
        ));
        assert_eq!(m2.pending(0), Some((ChunkType::Entropy, Some(0xAB))));

        let (_t3, m3) = span_fixture("stale_pad_rewrite", 4, 4, 0)?;
        m3.sync_entropy(0, 0)?;
        let mut rx = m3.arm_group(slot_holding_zero_pad(0x11));
        m3.sync_entropy(0, 0xAB)?;
        m3.fold_memory_entropy();
        assert_ne!(m3.pending(0), Some((ChunkType::Data, Some(0x11))));
        assert!(matches!(
            rx.try_recv(),
            Ok(Err(WriteDataChunkError::Backpressure))
        ));
        Ok(())
    }

    #[test]
    fn pread_entropy_fresh_vs_same_and_other_offset_replacement() -> eyre::Result<()> {
        let (_t1, m1) = span_fixture("fresh_pread", 4, 4, 0)?;
        m1.sync_entropy(0, 0x11)?;
        let mut rx = m1.arm_group(unpacked_slot(0, 0x01, 1, Instant::now()));
        assert!(m1.sweep_one());
        rx.try_recv().expect("finished").expect("pack");
        m1.assert_data(0, 0x10);

        for same_offset in [true, false] {
            let (_t, m) = span_fixture("pread_race", 4, 4, 0)?;
            m.sync_entropy(0, 0x11)?;
            m.pause_next_sync_at(SyncPausePoint::AfterEntropyPread);
            let mut rx = m.arm_group(unpacked_slot(0, 0x01, 1, Instant::now()));
            thread::scope(|scope| {
                let sweep = scope.spawn(|| m.sweep_one());
                assert!(m.wait_for_sync_pause(Duration::from_secs(5)));
                m.sync_entropy(u32::from(!same_offset), 0x22).expect("sync");
                if same_offset {
                    assert!(m.pending(0).is_none() && !m.ahead(0));
                    assert_eq!(
                        m.intervals.read().unwrap().get_at_point(off(0)).copied(),
                        Some(ChunkType::Entropy)
                    );
                }
                m.release_sync_pause();
                assert!(sweep.join().unwrap());
            });
            let res = rx.try_recv().expect("finished");
            if same_offset {
                assert_old_pad_not_packed(res, &m, "same-offset pread replacement");
            } else {
                res.expect("unrelated rewrite must still pack");
                m.assert_data(0, 0x10);
            }
        }
        Ok(())
    }

    #[test]
    fn entropy_pad_cache_epoch_eviction_and_scaling() -> eyre::Result<()> {
        let (_t, m) = span_fixture_grace("stale_readahead", 4, 4, 0, 0, 128)?;
        m.sync_entropy(0, 0x11)?;
        let epoch = m.epoch();
        let v = [super::super::chunk_crc::CrcVerdict::Match];
        m.remember_readahead(off(0), &[0x11; 32], std::iter::empty(), &v, epoch);
        assert_eq!(m.entropy_cache_offsets_for_test(), vec![0]);
        m.entropy_cache.lock().unwrap().clear();
        m.sync_entropy(0, 0x22)?;
        m.remember_readahead(off(0), &[0x11; 32], std::iter::empty(), &v, epoch);
        assert!(m.entropy_cache_offsets_for_test().is_empty());

        let mut cache = super::EntropyPadCache::default();
        for (o, b) in [(0, 1), (1, 1), (0, 2)] {
            assert!(cache.insert(off(o), vec![b; 32], 1, 64, 0));
        }
        assert!(cache.take(off(0), 1).is_some());
        assert!(cache.insert(off(2), vec![3; 32], 1, 64, 0));
        assert!(cache.insert(off(3), vec![4; 32], 1, 64, 0));
        assert!(cache.take(off(1), 1).is_none());
        assert!(cache.take(off(2), 1).is_some() && cache.take(off(3), 1).is_some());

        let remove_newest = |pads: u32| {
            let mut c = super::EntropyPadCache::default();
            let cap = u64::from(pads) * 32;
            for i in 0..pads {
                assert!(c.insert(off(i), vec![1; 32], 1, cap, 0));
            }
            let started = Instant::now();
            for i in (0..pads).rev() {
                assert!(c.take(off(i), 1).is_some());
            }
            started.elapsed()
        };
        let (small, large) = (remove_newest(2_000), remove_newest(8_000));
        assert!(
            large < small.saturating_mul(8) || large < ms(50),
            "2k={small:?} 8k={large:?}"
        );
        Ok(())
    }

    #[test]
    fn fragmented_span_take_does_not_rescan_the_tail() -> eyre::Result<()> {
        let run = |prefix: &str, slots: u32| -> eyre::Result<(Duration, u64)> {
            let (_d, m) = span_fixture(prefix, u64::from(slots) * 2 + 1, 1, 0)?;
            {
                let mut q = m.disk.queue();
                for i in 0..slots {
                    q.insert_slot(sweep_slot(i * 2));
                }
            }
            m.disk.span_walk_slots.store(0, Ordering::SeqCst);
            let started = Instant::now();
            for _ in 0..32 {
                assert_eq!(m.take_disk_span().expect("span").len(), 1);
            }
            Ok((
                started.elapsed(),
                m.disk.span_walk_slots.load(Ordering::SeqCst),
            ))
        };
        let (small_t, _) = run("span_scale_s", 2_000)?;
        let (large_t, large_v) = run("span_scale_l", 32_000)?;
        assert!((32..1_000).contains(&large_v), "visits={large_v}");
        assert!(large_t < small_t.saturating_mul(8) || large_t < ms(80));
        Ok(())
    }

    #[test]
    fn pwrite_failure_stops_no_lane_run_and_backs_off_until_force_sync() -> eyre::Result<()> {
        // Phase 1: without lane, first failed run stops before second disjoint run mutates disk.
        let (_t0, m0) = span_fixture("nolane_seq_fail", 4, 4, 0)?;
        m0.write_entropy(0, 0xAA);
        m0.write_entropy(2, 0xBB);
        assert!(!m0.disk.lane_running());
        m0.disk.fail_next_pwrites(1);
        let err = m0.sync_pending_chunks_inner(true).unwrap_err();
        assert!(err.to_string().contains("injected pwrite failure"), "{err}");
        let (file, at, _) = m0.locate_io(off(2), true)?;
        let mut on_disk = vec![0xFF; 32];
        file.file().read_exact_at(&mut on_disk, at)?;
        assert_eq!(on_disk, vec![0x00; 32]);
        assert!(m0.pending(0).is_some() && m0.pending(2).is_some());
        assert_ne!(
            m0.intervals.read().unwrap().get_at_point(off(2)).copied(),
            Some(ChunkType::Entropy)
        );

        // Phase 2: lane failed pwrite waits out backoff even after wake, then commits once expired.
        let (_t1, m1) = span_fixture_timed("pwrite_backoff", 4, 4, 0, 0, 0, 0)?;
        let m1 = Arc::new(m1);
        let lane1 = StopLane::start(Arc::clone(&m1))?;
        m1.disk.fail_next_pwrites(1);
        assert!(m1.write_chunk(off(0), vec![0x11; 32], ChunkType::Data));
        let remain = wait_for_failed_commit(&m1);
        m1.wake_disk_lane();
        thread::sleep(remain / 2);
        assert_eq!(m1.disk.commit_calls(), 1);
        assert!(!m1.is_data_chunk_durable_at(off(0)));
        wait_until(
            ms(1500),
            ms(5),
            || m1.disk.commit_calls() >= 2 && m1.is_data_chunk_durable_at(off(0)),
            "did not commit after backoff",
        );
        assert!(m1.disk.write_retry_remaining().is_none());
        drop(lane1);

        // Phase 3: force_sync commits immediately before backoff and clears deadline for next write.
        let (_t2, m2) = span_fixture_timed("pwrite_force", 4, 4, 0, 0, 0, 0)?;
        let m2 = Arc::new(m2);
        let lane2 = StopLane::start(Arc::clone(&m2))?;
        m2.disk.fail_next_pwrites(1);
        assert!(m2.write_chunk(off(0), vec![0x11; 32], ChunkType::Data));
        let remain = wait_for_failed_commit(&m2);
        assert!(remain > ms(200), "remain={remain:?}");
        let retry_at = Instant::now() + remain;
        let started = Instant::now();
        m2.force_sync_pending_chunks()?;
        assert!(
            started.elapsed() < remain && Instant::now() < retry_at && started.elapsed() < ms(800)
        );
        assert!(
            m2.is_data_chunk_durable_at(off(0))
                && m2.disk.commit_calls() == 2
                && m2.disk.write_retry_remaining().is_none()
        );
        assert!(m2.write_chunk(off(1), vec![0x22; 32], ChunkType::Data));
        wait_until(
            ms(500),
            ms(5),
            || {
                assert!(
                    Instant::now() < retry_at,
                    "next write waited on old deadline"
                );
                m2.disk.commit_calls() >= 3 && m2.is_data_chunk_durable_at(off(1))
            },
            "next write did not commit",
        );
        drop(lane2);
        Ok(())
    }

    /// Neither a cached pad nor a pending-entropy copy may pack after a newer
    /// write or durable point lands during `AfterEntropyCopied` or `BeforePackXor`,
    /// with or without the disk lane running.
    #[rstest]
    #[case::cached_after_copy_durable_no_lane(true, CopyPause, true, false)]
    #[case::cached_after_copy_durable_lane(true, CopyPause, true, true)]
    #[case::cached_before_xor_durable_no_lane(true, XorPause, true, false)]
    #[case::pending_after_copy_unsynced_no_lane(false, CopyPause, false, false)]
    #[case::pending_before_xor_unsynced_no_lane(false, XorPause, false, false)]
    #[case::pending_after_copy_durable_no_lane(false, CopyPause, true, false)]
    #[case::pending_before_xor_durable_no_lane(false, XorPause, true, false)]
    #[case::pending_after_copy_durable_lane(false, CopyPause, true, true)]
    #[case::pending_after_copy_unsynced_lane(false, CopyPause, false, true)]
    fn stale_entropy_pad_is_not_packed_on_replacement(
        #[case] cached: bool,
        #[case] pause: EntropyPackPause,
        #[case] sync_replacement: bool,
        #[case] with_lane: bool,
    ) -> eyre::Result<()> {
        let (_tmp, m, chunk) = cache_module("stale_matrix")?;
        if cached {
            m.cache_entropy(0x11)?;
        } else {
            m.write_entropy(0, 0x11);
        }
        let m = Arc::new(m);
        // For cached+lane start lane before occupy; for pending+lane start after occupy copies 0x11.
        let mut lane = (cached && with_lane)
            .then(|| StopLane::start(Arc::clone(&m)))
            .transpose()?;
        let wrote = ingress_during_pause(&m, &chunk, pause, || {
            if !cached && with_lane {
                lane = Some(StopLane::start(Arc::clone(&m)).expect("lane start"));
            }
            m.write_entropy(0, 0x22);
            if sync_replacement {
                m.sync_pending_chunks_inner(true).expect("replacement sync");
                assert!(m.pending(0).is_none());
                if !with_lane {
                    assert!(!m.ahead(0));
                }
            }
        });
        assert_old_pad_not_packed(wrote, &m, "stale replacement matrix");
        if !sync_replacement && !with_lane {
            assert_eq!(m.pending(0), Some((ChunkType::Entropy, Some(0x22))));
        } else if sync_replacement {
            assert!(m.pending(0).is_none());
        }
        drop(lane);
        if !cached && !sync_replacement && with_lane {
            assert!(m.pending(0).is_none() && m.file_byte(0)? == 0x22);
        }
        Ok(())
    }

    #[test]
    fn cached_pad_epoch_gap_and_unrelated_writes() -> eyre::Result<()> {
        // 1. File overwritten + epoch bumped before cache take -> rejected.
        let (_t1, m1, c1) = cache_module("cache_epoch_gap")?;
        m1.cache_entropy(0x11)?;
        overwrite_chunk_file(&m1, 0, 0x22)?;
        let e0 = m1.epoch();
        m1.entropy_write_epoch.fetch_add(1, Ordering::SeqCst);
        assert_eq!(m1.entropy_cache_offsets_for_test(), vec![0]);
        assert_old_pad_not_packed(
            m1.write_data_chunk(&c1),
            &m1,
            "epoch moved with changed file",
        );
        assert!(m1.epoch() > e0);

        // 2. Only epoch bumped (file unchanged) -> still packs and counts cache hit.
        let (_t2, m2, c2) = cache_module("cache_epoch_same")?;
        m2.cache_entropy(0x11)?;
        let h2 = m2.ra_hits();
        m2.entropy_write_epoch.fetch_add(1, Ordering::SeqCst);
        m2.write_data_chunk(&c2)?;
        m2.assert_data(0, 0x10);
        assert!(m2.ra_hits() > h2);

        // 3. Unrelated offset-1 durable write -> cached offset-0 pad still packs & counts hit.
        let (_t3, m3, c3) = cache_module("cache_unrelated")?;
        m3.cache_entropy(0x11)?;
        let (e3, h3) = (m3.epoch(), m3.ra_hits());
        m3.sync_entropy(1, 0x22)?;
        assert!(m3.epoch() > e3 && m3.entropy_cache_offsets_for_test() == vec![0]);
        m3.write_data_chunk(&c3)?;
        m3.assert_data(0, 0x10);
        assert!(m3.ra_hits() > h3);

        // 4. Unrelated offset-1 durable write during BeforePackXor -> still packs.
        let (_t4, m4, c4) = cache_module("cache_xor_unrelated")?;
        m4.cache_entropy(0x11)?;
        let m4 = Arc::new(m4);
        ingress_during_pause(&m4, &c4, XorPause, || {
            m4.sync_entropy(1, 0x22).expect("unrelated sync");
        })?;
        m4.assert_data(0, 0x10);

        // 5. One lane pass pwrites unrelated offset-1 entropy, then folds offset-0 cached pad.
        let (_t5, m5, c5) = cache_module("cache_lane_pass")?;
        m5.cache_entropy(0x11)?;
        let e5 = m5.epoch();
        m5.write_entropy(1, 0x22);
        m5.enqueue_one(&c5)?;
        m5.disk_lane_pass();
        assert!(m5.epoch() > e5 && m5.slots() == 0);
        m5.assert_data(0, 0x10);
        Ok(())
    }

    #[rstest]
    #[case::cached_no_lane(true, false)]
    #[case::cached_lane(true, true)]
    #[case::pending_no_lane(false, false)]
    #[case::pending_lane(false, true)]
    fn fresh_entropy_still_packs_and_records_stage(
        #[case] cached: bool,
        #[case] with_lane: bool,
    ) -> eyre::Result<()> {
        let (_tmp, m, chunk) = cache_module("fresh_pack")?;
        let m = Arc::new(m);
        let _lane = with_lane
            .then(|| StopLane::start(Arc::clone(&m)))
            .transpose()?;
        if cached {
            m.cache_entropy(0x11)?;
        } else {
            m.write_entropy(0, 0x11);
        }
        let hits = m.ra_hits();
        let first = m.write_data_chunk(&chunk);
        if !cached && with_lane && matches!(first, Err(WriteDataChunkError::Backpressure)) {
            m.write_data_chunk(&chunk)?;
        } else {
            first?;
        }
        if cached {
            assert!(m.ra_hits() > hits);
        }
        if with_lane {
            m.force_sync_pending_chunks()?;
            m.assert_durable(&[(0, 0x10)])?;
        } else {
            m.assert_data(0, 0x10);
            let s = m.stages();
            assert!(
                s.contains(&"entropy_to_packed") && !s.contains(&"queue_to_entropy"),
                "{s:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn entropy_synced_between_the_occupy_reads_still_packs() -> eyre::Result<()> {
        let (_tmp, m, chunk) = cache_module("occupy_sync_gap")?;
        m.write_entropy(0, 0x11);
        m.pause_next_sync_at(SyncPausePoint::AfterOccupyIntervalRead);
        let wrote = thread::scope(|scope| {
            let write = scope.spawn(|| m.write_data_chunk(&chunk));
            let paused = m.wait_for_sync_pause(Duration::from_secs(5));
            let held = m.intervals.try_write().is_err();
            let sync = scope.spawn(|| m.force_sync_pending_chunks());
            let synced = if held {
                m.release_sync_pause();
                sync.join()
            } else {
                let s = sync.join();
                m.release_sync_pause();
                s
            };
            assert!(paused);
            synced.unwrap().unwrap();
            write.join().unwrap()
        });
        if matches!(wrote, Err(WriteDataChunkError::Backpressure)) {
            m.write_data_chunk(&chunk)?;
        } else {
            wrote?;
        }
        m.force_sync_pending_chunks()?;
        m.assert_durable(&[(0, 0x10)])
    }

    #[test]
    fn reread_after_rewrite_and_blocked_reread_flush_paths() -> eyre::Result<()> {
        // 1. Batch reread after same-offset durable rewrite packs new entropy without cache hit.
        let (_t1, m1, c1) = cache_module("batch_reread")?;
        m1.cache_entropy(0x11)?;
        let hits = m1.ra_hits();
        m1.enqueue_one(&c1)?;
        m1.sync_entropy(0, 0x22)?;
        assert_eq!(m1.slots(), 1);
        m1.drive_entropy_queue_for_test();
        m1.assert_data(0, 0x23);
        assert_eq!((m1.slots(), m1.ra_hits()), (0, hits));

        // 2. Drain returns promptly while reread waits on pending entropy, then force_sync completes.
        let (_t2, m2, _) = queue_blocked_reread("drain_force_pending")?;
        let started = Instant::now();
        m2.drive_entropy_queue_for_test();
        assert!(started.elapsed() < Duration::from_secs(2) && m2.slots() == 1);
        assert_ne!(m2.pending(0), Some((ChunkType::Data, Some(0x10))));
        m2.force_sync_pending_chunks()?;
        assert_eq!(m2.slots(), 0);
        m2.assert_durable(&[(0, 0x23)])?;

        // 3. Blocked on written_ahead -> force_sync commits & packs.
        let (_t3, m3) = span_fixture_timed("force_blocked_ahead", 4, 4, 0, 0, 128, 60_000)?;
        let c3 = indexed_chunk(&m3, 0, 0x42, 0x01)?;
        m3.cache_entropy(0x11)?;
        m3.enqueue_one(&c3)?;
        m3.write_entropy(0, 0x22);
        m3.commit_pending_runs(false, Some(1), false)?;
        assert!(m3.ahead(0) && m3.pending(0).is_none() && m3.slots() == 1);
        m3.force_sync_pending_chunks()?;
        assert_eq!(m3.slots(), 0);
        m3.assert_durable(&[(0, 0x23)])?;

        // 4. finish_disk_lane and lane force_sync both complete a blocked reread before returning.
        let (_t4, m4, _) = queue_blocked_reread("finish_blocked")?;
        m4.finish_disk_lane();
        assert_eq!(m4.slots(), 0);
        m4.assert_durable(&[(0, 0x23)])?;

        let (_t5, m5, _) = queue_blocked_reread("lane_force_blocked")?;
        let m5 = Arc::new(m5);
        let lane = StopLane::start(Arc::clone(&m5))?;
        m5.force_sync_pending_chunks()?;
        assert_eq!(m5.slots(), 0);
        m5.assert_durable(&[(0, 0x23)])?;
        drop(lane);

        // 5. Unblocked cached pad still durably packs under force_sync.
        let (_t6, m6, c6) = cache_module("force_unblocked")?;
        m6.cache_entropy(0x11)?;
        m6.enqueue_one(&c6)?;
        m6.force_sync_pending_chunks()?;
        assert_eq!(m6.slots(), 0);
        m6.assert_durable(&[(0, 0x10)])
    }

    #[test]
    fn drain_give_up_under_notifies_and_recall_hold() -> eyre::Result<()> {
        let give_up = ms(200);
        // 1. Notifies during read grace do not push out give_up.
        let (_t1, m1) = span_fixture_grace("drain_notify_give_up", 8, 8, 0, 1_500, 0)?;
        m1.disk.set_sweep_wait_for_test(give_up);
        m1.disk.set_notify_on_wait_for_test(true);
        m1.insert_slots(&[0, 1], Instant::now());
        let m1 = Arc::new(m1);
        let (w, rx) = spawn_drain(&m1);
        let elapsed = rx.recv_timeout(ms(1_000)).expect("drain gave up");
        m1.disk.set_notify_on_wait_for_test(false);
        w.join().unwrap();
        assert!(elapsed >= give_up && elapsed < ms(800) && m1.slots() == 2);
        m1.fail_queued_sweeps();

        // 2. Notify before give_up does not end drain early; span sweeps once grace ends.
        let (_t2, m2) = span_fixture_grace("drain_notify_ok", 8, 8, 0, 150, 0)?;
        m2.insert_slots(&[0, 1], Instant::now());
        let (m2, stop) = (Arc::new(m2), Arc::new(AtomicBool::new(false)));
        let (bm, bs) = (Arc::clone(&m2), Arc::clone(&stop));
        let notifier = thread::spawn(move || {
            while !bs.load(Ordering::SeqCst) {
                bm.disk.notify();
                thread::sleep(ms(5));
            }
        });
        let started = Instant::now();
        m2.drive_entropy_queue_for_test();
        let elapsed = started.elapsed();
        stop.store(true, Ordering::SeqCst);
        notifier.join().unwrap();
        assert!(elapsed >= ms(100) && elapsed < Duration::from_secs(2));
        assert!(m2.slots() == 0 && m2.preads() >= 1);

        // 3. Recall held past give_up returns without packing.
        let (_t3, m3) = span_fixture_grace("drain_recall_give_up", 8, 8, 0, 0, 0)?;
        m3.disk.set_sweep_wait_for_test(give_up);
        let mut slot = sweep_slot(0);
        slot.pending_entropy = Some(vec![0x11; 32]);
        m3.disk.queue().insert_slot(slot);
        let m3 = Arc::new(m3);
        let hold = m3.disk.begin_recall();
        let (w, rx) = spawn_drain(&m3);
        let res = rx.recv_timeout(ms(1_000));
        drop(hold);
        let elapsed = res.expect("drain returned under recall hold");
        w.join().unwrap();
        assert!(elapsed >= give_up && elapsed < ms(800) && m3.slots() == 1);
        m3.fail_queued_sweeps();
        Ok(())
    }

    #[test]
    fn mixed_queue_reread_priority_coalescing_and_visibility() -> eyre::Result<()> {
        // 1. Blocked reread at offset 0 does not hide unblocked span at offset 1; unblocks on remove.
        let (_t0, m0) = span_fixture("blocked_ready", 8, 1, 0)?;
        m0.insert_slots(&[0, 1], Instant::now());
        assert_eq!(m0.read_grace_remaining(), Some(Duration::ZERO));
        m0.pending_writes
            .write()
            .unwrap()
            .insert(off(0), (vec![0x22; 32], ChunkType::Entropy));
        assert!(m0.has_ready_disk_span());
        assert_eq!(m0.taken(), Some(vec![1]));
        assert!(
            m0.slots() == 1 && m0.read_grace_remaining().is_none() && !m0.has_ready_disk_span()
        );
        m0.pending_writes.write().unwrap().remove(&off(0));
        assert!(m0.has_ready_disk_span() && m0.read_grace_remaining() == Some(Duration::ZERO));
        assert_eq!(m0.taken(), Some(vec![0]));

        // 2. Mixed Migration blocked reread (written_ahead OR pending) + lower Ingress memory slot.
        for parked in [true, false] {
            let (_t, m) = span_fixture_timed("mixed_reread", 4, 4, 0, 0, 0, 60_000)?;
            let (mig, ing) = two_chunks(&m)?;
            if parked {
                *m.last_durable_at.lock().unwrap() = Some(Instant::now());
                m.write_entropy(0, 0x22);
                m.commit_pending_runs(false, Some(1), false)?;
                assert!(m.ahead(0) && m.pending(0).is_none());
                assert_eq!(m.get_chunk_type(&off(0)), Some(ChunkType::Entropy));
                m.write_entropy(1, 0x11);
                m.deposit_data_chunk(&mig)?;
            } else {
                m.sync_entropy(0, 0x11)?;
                m.deposit_data_chunk(&mig)?;
                m.write_entropy(0, 0x22);
                m.write_entropy(1, 0x11);
            }
            m.enqueue_one(&ing)?;
            assert_eq!(m.slots(), 2);
            m.assert_slot(0, WritePriority::Migration, false);
            m.assert_slot(1, WritePriority::Ingress, true);
            assert!(
                !m.memory_entropy_can_fold()
                    && m.read_grace_remaining().is_none()
                    && !m.fold_memory_entropy()
                    && !m.sweep_one()
                    && m.only_pending_blocked_disk_slots()
            );
            let mut guard = FailSweepOnDrop(&m, true);
            let s = Instant::now();
            m.drive_entropy_queue_for_test();
            assert!(s.elapsed() < secs(2) && m.slots() == 2);
            guard.1 = false;
            m.force_sync_pending_chunks()?;
            assert_eq!(m.slots(), 0);
            m.assert_durable(&[(0, 0x23), (1, 0x14)])?;
        }

        // 3. Young (unblocked) disk span still waits out read grace beside lower memory, then packs.
        let (_t3, m3) = span_fixture_timed("young_beside_mem", 4, 4, 0, 40, 0, 0)?;
        let (mig, ing) = two_chunks(&m3)?;
        m3.sync_entropy(0, 0x22)?;
        m3.write_entropy(1, 0x11);
        m3.deposit_data_chunk(&mig)?;
        m3.enqueue_one(&ing)?;
        m3.assert_slot(0, WritePriority::Migration, false);
        m3.assert_slot(1, WritePriority::Ingress, true);
        assert!(!m3.memory_entropy_can_fold() && !m3.only_pending_blocked_disk_slots());
        let _g3 = FailSweepOnDrop(&m3, true);
        let remain = m3.read_grace_remaining().expect("young read wait");
        assert!(remain >= ms(20));
        let s = Instant::now();
        m3.drive_entropy_queue_for_test();
        assert!(s.elapsed() + ms(5) >= remain && s.elapsed() < secs(2));
        assert_eq!((m3.slots(), m3.preads()), (0, 1));
        m3.assert_data(0, 0x23);
        m3.assert_data(1, 0x14);

        // 4. Ready span drains beside blocked slot & lower memory (hole=0);
        // with hole=1, coalesced blocked neighbor does NOT hold drain; force_sync packs all 3.
        for hole in [0_u64, 1] {
            let (_t, m) = span_fixture_timed("ready_or_coalesced", 4, 4, hole, 0, 0, 60_000)?;
            let (parked, ing) = two_chunks(&m)?;
            let neighbor = indexed_chunk(&m, 2, 0x44, 0x07)?;
            m.sync_entropy(2, 0x33)?;
            m.write_entropy(0, 0x22);
            m.commit_pending_runs(false, Some(1), false)?;
            assert!(m.ahead(0) && !m.ahead(2) && m.pending(2).is_none());
            m.write_entropy(1, 0x11);
            m.deposit_data_chunks(&[parked, neighbor])?;
            m.enqueue_one(&ing)?;
            assert!(m.slots() == 3 && !m.only_pending_blocked_disk_slots());
            if hole == 1 {
                assert!(
                    m.read_grace_remaining().is_none()
                        && !m.memory_entropy_can_fold()
                        && !m.has_ready_disk_span()
                        && !m.sweep_one()
                );
            }
            let mut guard = FailSweepOnDrop(&m, true);
            let s = Instant::now();
            m.drive_entropy_queue_for_test();
            assert!(s.elapsed() < secs(2));
            if hole == 0 {
                assert_eq!((m.preads(), m.slots()), (1, 2));
                m.assert_data(2, 0x34);
            } else {
                assert_eq!((m.preads(), m.slots()), (0, 3));
            }
            guard.1 = false;
            m.force_sync_pending_chunks()?;
            assert_eq!(m.slots(), 0);
            m.assert_durable(&[(0, 0x23), (1, 0x14), (2, 0x34)])?;
        }

        // 5. Higher-priority memory folds while a lower-priority disk slot is blocked.
        let (_t5, m5) = span_fixture_timed("higher_mem_fold", 4, 4, 0, 0, 0, 0)?;
        let (ing, mig) = two_chunks(&m5)?;
        m5.sync_entropy(0, 0x11)?;
        m5.enqueue_one(&ing)?;
        m5.write_entropy(0, 0x22);
        m5.write_entropy(1, 0x11);
        m5.deposit_data_chunk(&mig)?;
        m5.assert_slot(0, WritePriority::Ingress, false);
        m5.assert_slot(1, WritePriority::Migration, true);
        assert!(m5.memory_entropy_can_fold() && !m5.only_pending_blocked_disk_slots());
        let _g5 = FailSweepOnDrop(&m5, true);
        let s = Instant::now();
        m5.drive_entropy_queue_for_test();
        assert!(s.elapsed() < secs(2) && m5.slots() == 1 && m5.preads() == 0);
        m5.assert_data(1, 0x14);
        Ok(())
    }

    #[test]
    fn disk_idle_and_lane_sleep_reasons() -> eyre::Result<()> {
        let (_t1, m1) = span_fixture_timed("idle_blocked", 4, 4, 0, 0, 0, 60_000)?;
        m1.park_ahead(0, 0x22, true);
        m1.insert_slots(&[0], Instant::now());
        *m1.last_durable_at.lock().unwrap() = Some(Instant::now());
        assert!(m1.read_grace_remaining().is_none());
        assert!(m1.durable_point_remaining().is_some_and(|d| !d.is_zero()));
        m1.assert_idle("durable_point");

        let (_t2, m2) = span_fixture_grace("idle_young", 4, 4, 0, 1_000, 0)?;
        m2.insert_slots(&[0], Instant::now());
        assert!(m2.read_grace_remaining().is_some_and(|d| !d.is_zero()));
        m2.assert_idle("read_grace");
        m2.fail_queued_sweeps();

        let (_t3, m3) = span_fixture("idle_due", 4, 4, 0)?;
        m3.insert_slots(&[0], Instant::now());
        assert_eq!(m3.read_grace_remaining(), Some(Duration::ZERO));
        m3.assert_idle("read_grace");
        Ok(())
    }

    #[test]
    fn each_inflight_span_stamps_its_pread_return() -> eyre::Result<()> {
        let (_tmp, m) = span_fixture("span_stamp", 8, 1, 0)?;
        m.write_entropy(0, 0x11);
        m.write_entropy(2, 0x11);
        m.sync_pending_chunks_inner(true)?;
        m.insert_slots(&[0, 2], Instant::now());
        m.disk.inflight_pread_hold.arm();
        thread::scope(|scope| {
            let sweep = scope.spawn(|| m.sweep_inflight());
            assert!(
                m.disk
                    .inflight_pread_hold
                    .wait_arrived(2, Duration::from_secs(5))
            );
            let rel = Instant::now();
            m.disk.inflight_pread_hold.release();
            sweep.join().unwrap();
            let stamps = m.disk.span_read_done.lock().unwrap().clone();
            let returned = m.disk.span_pread_returned.lock().unwrap().clone();
            assert_eq!(stamps.len(), 2);
            for (o, at) in stamps {
                let ret = returned.iter().find(|(k, _)| *k == o).unwrap().1;
                assert!(
                    at >= ret && at < rel,
                    "offset={o} ret={ret:?} at={at:?} rel={rel:?}"
                );
            }
        });
        Ok(())
    }

    #[test]
    fn ingress_stage_accounting_excludes_compare_and_rejected_reads() -> eyre::Result<()> {
        // 1. entropy_to_packed excludes the disk-compare pread wait under the file lock.
        let (_t1, m1, c1) = cache_module("stage_compare")?;
        m1.cache_entropy(0x11)?;
        m1.entropy_write_epoch.fetch_add(1, Ordering::SeqCst);
        let m1 = Arc::new(m1);
        m1.disk.entropy_pack_pause.arm(XorPause);
        let hold = ms(200);
        thread::scope(|scope| -> eyre::Result<()> {
            let worker = scope.spawn(|| m1.write_data_chunk(&c1));
            m1.pause_wait();
            let (file, _, _) = m1.locate_io(off(0), true)?;
            let locked = m1.disk.lock_chunks(&file);
            m1.disk.entropy_pack_pause.release();
            thread::sleep(hold);
            drop(locked);
            worker.join().unwrap()?;
            Ok(())
        })?;
        m1.assert_data(0, 0x10);
        let samples: Vec<Duration> = m1
            .disk
            .ingest_stages
            .lock()
            .unwrap()
            .iter()
            .filter_map(|&(n, d)| (n == "entropy_to_packed").then_some(d))
            .collect();
        assert_eq!(samples.len(), 1);
        assert!(
            samples[0] < hold / 2,
            "sample={:?} hold={hold:?}",
            samples[0]
        );

        // 2. Rejected disk read requeues and records queue_to_entropy once on succeeding read.
        let (_t2, m2) = span_fixture("stage_reject", 4, 4, 0)?;
        m2.sync_entropy(0, 0x11)?;
        let at = Instant::now();
        let slot = unpacked_slot(0, 0x01, 1, at);
        m2.register_group(slot.offset, slot.generation, slot.group, false, false);
        m2.disk.ingest_stages.lock().unwrap().clear();
        m2.submit_packed(slot, vec![0x99; 32], Some(at));
        assert!(m2.slots() == 1 && !m2.stages().contains(&"queue_to_entropy"));
        assert!(m2.sweep_one());
        let st = m2.stages();
        assert_eq!(st.iter().filter(|&&s| s == "queue_to_entropy").count(), 1);
        assert_eq!(st.iter().filter(|&&s| s == "entropy_to_packed").count(), 1);
        Ok(())
    }

    #[test]
    fn synchronous_sweep_does_not_miss_exclusive_io_release() -> eyre::Result<()> {
        let (_tmp, m) = span_fixture("sync_sweep_excl_io", 4, 4, 0)?;
        m.write_entropy(0, 0x11);
        m.write_entropy(1, 0x22);
        m.sync_pending_chunks_inner(true)?;
        let (file, _, _) = m.locate_io(off(0), true)?;

        let run_under_exclusive = |f: Box<dyn FnOnce() + Send + '_>| {
            let excl = m.disk.lock_chunks(&file);
            let started = Instant::now();
            thread::scope(|scope| {
                let worker = scope.spawn(f);
                wait_until(
                    Duration::from_secs(2),
                    ms(2),
                    || !m.disk.sweep_lock_free(),
                    "did not enter sweep_one under exclusive I/O",
                );
                drop(excl);
                worker.join().unwrap();
            });
            assert!(started.elapsed() < Duration::from_secs(2));
        };

        // Part 1: drive_group under exclusive I/O.
        let s0 = unpacked_slot(0, 0x01, 1, Instant::now());
        m.register_group(s0.offset, s0.generation, s0.group, true, false);
        m.disk.queue().insert_slot(s0);
        run_under_exclusive(Box::new(|| m.drive_group(1).unwrap()));
        m.assert_data(0, 0x10);

        // Part 2: drain_entropy_queue under exclusive I/O.
        let rx1 = m.arm_group(unpacked_slot(1, 0x02, 2, Instant::now()));
        run_under_exclusive(Box::new(|| m.drain_entropy_queue()));
        assert!(m.entropy_idle());
        rx1.blocking_recv().expect("slot1 finished")?;
        m.assert_data(1, 0x20);
        Ok(())
    }

    /// Perf #2 regressions: concurrent `pause_data_writes` before `push_occupied`
    /// returns `WritesPaused`, and pending packed `Data` over a live `Entropy`
    /// interval classifies as `NotWriteable { in_flight: true }`.
    #[test]
    fn enqueue_ingress_chunk_writes_paused_and_pending_data_in_flight() -> eyre::Result<()> {
        // 1. Pending packed Data over live Entropy -> NotWriteable { in_flight: true }.
        let (_t1, m1) = span_fixture("ingress_pending_in_flight", 4, 4, 0)?;
        m1.sync_entropy(0, 0xAA)?;
        let c1 = indexed_chunk(&m1, 0, 0x42, 0x01)?;
        m1.pending_writes
            .write()
            .unwrap()
            .chunks
            .insert(off(0), (vec![0x33; 32], ChunkType::Data));
        assert_eq!(
            m1.enqueue_ingress_chunk(&c1)
                .expect("enqueue_ingress_chunk"),
            IngressEnqueueOutcome::NotWriteable { in_flight: true }
        );

        // 2. Concurrent pause between occupy and push_occupied -> WritesPaused (not Write error).
        let (_t2, m2) = span_fixture("ingress_pause_race", 4, 4, 0)?;
        let m2 = Arc::new(m2);
        m2.sync_entropy(0, 0xAA)?;
        let c2 = indexed_chunk(&m2, 0, 0x42, 0x01)?;
        m2.disk.entropy_pack_pause.arm(CopyPause);
        let bg = Arc::clone(&m2);
        let worker = thread::spawn(move || bg.enqueue_ingress_chunk(&c2));
        m2.pause_wait();
        m2.pause_data_writes();
        m2.disk.entropy_pack_pause.release();
        assert_eq!(
            worker
                .join()
                .unwrap()
                .expect("pause must map to WritesPaused"),
            IngressEnqueueOutcome::WritesPaused
        );
        Ok(())
    }

    fn hdd_span_fixture(prefix: &str, chunks: u64) -> eyre::Result<(TempDir, StorageModule)> {
        let tmp_dir = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix(prefix)
            .with_tracing()
            .build();
        let cs = 32;
        let last = u32::try_from(chunks.saturating_sub(1)).expect("hdd span fixture");
        let node_config = NodeConfig {
            consensus: ConsensusOptions::Custom(ConsensusConfig {
                chunk_size: cs,
                num_chunks_in_partition: chunks,
                ..ConsensusConfig::testing()
            }),
            storage: StorageSyncConfig {
                num_writes_before_sync: 1000,
                entropy_sweep_interval_millis: 60_000,
                entropy_sweep_max_bytes: cs * chunks,
                entropy_coalesce_hole_bytes: 0,
                entropy_read_grace_ms: 0,
                entropy_read_batch_bytes: cs * chunks,
                entropy_readahead_bytes: 0,
                entropy_readahead_cache_bytes: 0,
                recall_direct_io: false,
                media_class_override: Some(irys_types::MediaClass::Hdd),
                intervals_persist_secs: 0,
                min_durable_interval_ms: 0,
                ..StorageSyncConfig::default()
            },
            base_directory: tmp_dir.path().to_path_buf(),
            ..NodeConfig::testing()
        };
        let config = irys_types::Config::new_with_random_peer_id(node_config);
        let module = StorageModule::new(
            &super::super::StorageModuleInfo {
                id: 0,
                partition_assignment: Some(irys_types::partition::PartitionAssignment::default()),
                submodules: vec![(
                    irys_types::partition_chunk_offset_ii!(0, last),
                    std::path::PathBuf::from("sub0"),
                )],
            },
            &config,
        )?;
        assert_eq!(module.media_class(), irys_types::MediaClass::Hdd);
        Ok((tmp_dir, module))
    }

    #[test]
    fn hdd_device_lane_shares_one_thread_flushes_and_serializes_recalls() -> eyre::Result<()> {
        let (_t0, m0) = hdd_span_fixture("hdd_shared_0", 8)?;
        let (_t1, m1) = hdd_span_fixture("hdd_shared_1", 8)?;
        let (_t2, m2) = hdd_span_fixture("hdd_shared_2", 8)?;
        let m0 = Arc::new(m0);
        let m1 = Arc::new(m1);
        let m2 = Arc::new(m2);
        let dev_id = crate::io_device::IoDeviceId::BlockDevice {
            major: 8,
            minor: 48,
        };
        let (device, handle) = StorageModule::spawn_hdd_device_lane(
            dev_id,
            vec![Arc::clone(&m0), Arc::clone(&m1), Arc::clone(&m2)],
        )?
        .expect("hdd lane spawned");

        // All 3 SMs share the exact same OS lane thread.
        wait_until(
            Duration::from_secs(2),
            ms(2),
            || {
                m0.disk.lane_thread_id().is_some()
                    && m0.disk.lane_thread_id() == m1.disk.lane_thread_id()
                    && m1.disk.lane_thread_id() == m2.disk.lane_thread_id()
            },
            "all 3 SMs must bind to one shared HDD lane thread",
        );

        // Enqueue entropy across all 3 SMs and verify the shared lane persists them.
        for o in 0..4 {
            m0.write_entropy(o, 0x10 + o as u8);
            m1.write_entropy(o, 0x20 + o as u8);
            m2.write_entropy(o, 0x30 + o as u8);
        }
        m0.wake_disk_lane();
        wait_until(
            Duration::from_secs(5),
            ms(5),
            || !m0.has_pending_writes() && !m1.has_pending_writes() && !m2.has_pending_writes(),
            "shared HDD lane must drain all 3 SMs",
        );

        // Concurrent recalls across all 3 SMs while the lane is running must
        // serialize strictly 1-at-a-time through RecallArbiter without deadlock.
        thread::scope(|scope| {
            let h0 = scope.spawn(|| m0.read_recall_chunks(ii(off(0), off(3))));
            let h1 = scope.spawn(|| m1.read_recall_chunks(ii(off(0), off(3))));
            let h2 = scope.spawn(|| m2.read_recall_chunks(ii(off(0), off(3))));
            assert_eq!(h0.join().unwrap().unwrap().chunks.len(), 4);
            assert_eq!(h1.join().unwrap().unwrap().chunks.len(), 4);
            assert_eq!(h2.join().unwrap().unwrap().chunks.len(), 4);
        });
        assert_eq!(
            device.max_concurrent_recalls(),
            1,
            "RecallArbiter must serialize recalls to at most 1 concurrent reader"
        );

        device.request_stop();
        handle.join().expect("hdd lane thread exited cleanly");
        assert!(!m0.disk_lane_running());
        assert!(!m1.disk_lane_running());
        assert!(!m2.disk_lane_running());

        // After lane exit, dual-mode RecallArbiter still self-admits cleanly.
        assert_eq!(m0.read_recall_chunks(ii(off(0), off(3)))?.chunks.len(), 4);
        Ok(())
    }

    #[test]
    fn hdd_device_lane_skips_locked_sm_and_wakes_on_release() -> eyre::Result<()> {
        let (_t0, m0) = hdd_span_fixture("hdd_trylock_0", 4)?;
        let (_t1, m1) = hdd_span_fixture("hdd_trylock_1", 4)?;
        let m0 = Arc::new(m0);
        let m1 = Arc::new(m1);
        let dev_id = crate::io_device::IoDeviceId::BlockDevice {
            major: 8,
            minor: 64,
        };
        let (device, handle) =
            StorageModule::spawn_hdd_device_lane(dev_id, vec![Arc::clone(&m0), Arc::clone(&m1)])?
                .expect("hdd lane spawned");

        // Hold m0's sync lock externally; m1 must still flush without blocking.
        let sync_guard = m0.lock_sync();
        m0.write_entropy(0, 0xAA);
        m1.write_entropy(0, 0xBB);
        m1.wake_disk_lane();
        wait_until(
            Duration::from_secs(3),
            ms(5),
            || !m1.has_pending_writes(),
            "m1 must flush while m0 holds sync_in_progress",
        );
        assert!(m0.has_pending_writes());

        // Dropping SyncGuard releases the mutex *before* waking the HDD lane.
        drop(sync_guard);
        wait_until(
            Duration::from_secs(3),
            ms(5),
            || !m0.has_pending_writes(),
            "m0 must flush after releasing SyncGuard",
        );

        device.request_stop();
        handle.join().expect("hdd lane joined");
        Ok(())
    }

    #[test]
    fn hdd_device_lane_supports_restart_and_rebind() -> eyre::Result<()> {
        let (_t0, m0) = hdd_span_fixture("hdd_restart_0", 8)?;
        let (_t1, m1) = hdd_span_fixture("hdd_restart_1", 8)?;
        let m0 = Arc::new(m0);
        let m1 = Arc::new(m1);
        let dev_id = crate::io_device::IoDeviceId::BlockDevice {
            major: 8,
            minor: 96,
        };

        let (dev1, h1) =
            StorageModule::spawn_hdd_device_lane(dev_id, vec![Arc::clone(&m0), Arc::clone(&m1)])?
                .expect("first hdd lane spawned");
        wait_until(
            Duration::from_secs(2),
            ms(2),
            || m0.disk_lane_running() && m1.disk_lane_running(),
            "first lane running",
        );
        dev1.request_stop();
        h1.join().expect("first lane exited");

        // Respawn a fresh shared lane on the same Arc<StorageModule>s.
        let (dev2, h2) =
            StorageModule::spawn_hdd_device_lane(dev_id, vec![Arc::clone(&m0), Arc::clone(&m1)])?
                .expect("second hdd lane spawned");
        m0.write_entropy(0, 0x41);
        m1.write_entropy(0, 0x42);
        m0.wake_disk_lane();
        wait_until(
            Duration::from_secs(3),
            ms(5),
            || !m0.has_pending_writes() && !m1.has_pending_writes(),
            "restarted HDD lane must wake and drain both SMs",
        );
        assert_eq!(m0.read_recall_chunks(ii(off(0), off(0)))?.chunks.len(), 1);
        assert_eq!(dev2.max_concurrent_recalls(), 1);

        dev2.request_stop();
        h2.join().expect("second lane exited");
        Ok(())
    }

    #[test]
    fn hdd_recall_step_allowed_is_phase_locked_across_modules() {
        let dev = super::HddDevice::new(crate::io_device::IoDeviceId::FsDevice(1));
        assert!(dev.recall_step_allowed(100, 0));
        assert!(dev.recall_step_allowed(101, 0));

        // First SM admits step 200; sibling SM on the same step also sees true.
        assert!(dev.recall_step_allowed(200, 50));
        assert!(dev.recall_step_allowed(200, 50));
        // Step 201 is rejected inside the 50 ms window and cached as rejected.
        assert!(!dev.recall_step_allowed(201, 50));
        assert!(!dev.recall_step_allowed(201, 50));

        // After the 50 ms window elapses:
        // - cached step 201 stays rejected (phase-aligned across SMs)
        // - stale step 199 (< 200) is rejected and must NOT consume the window
        // - fresh step 202 opens the next wave.
        thread::sleep(Duration::from_millis(60));
        assert!(!dev.recall_step_allowed(201, 50));
        assert!(!dev.recall_step_allowed(199, 50));
        assert!(dev.recall_step_allowed(202, 50));
        assert!(dev.recall_step_allowed(202, 50));
    }

    #[test]
    fn recall_piece_plan_hdd_is_unsplit_qd1() {
        assert_eq!(
            super::super::recall_piece_plan_with_split(80, 80, false),
            vec![(0, 80)]
        );
        assert_eq!(
            super::super::recall_piece_plan_with_split(80, 80, true),
            vec![(0, 40), (40, 40)]
        );
    }

    #[test]
    fn hdd_device_lane_handles_sync_index_registrations_via_handoff() -> eyre::Result<()> {
        let (_t0, m0) = hdd_span_fixture("hdd_sync_idx_0", 4)?;
        let (_t1, m1) = hdd_span_fixture("hdd_sync_idx_1", 4)?;
        let m0 = Arc::new(m0);
        let m1 = Arc::new(m1);
        let dev_id = crate::io_device::IoDeviceId::BlockDevice {
            major: 8,
            minor: 80,
        };
        let (device, handle) =
            StorageModule::spawn_hdd_device_lane(dev_id, vec![Arc::clone(&m0), Arc::clone(&m1)])?
                .expect("hdd lane spawned");

        wait_until(
            Duration::from_secs(2),
            ms(2),
            || m0.disk_lane_running() && m1.disk_lane_running(),
            "both SMs must attach to the shared HDD lane",
        );

        // Both SMs have `MediaClass::Hdd` + attached shared lane, so
        // `sync_index_registrations` routes through `request_lane_sync_index`.
        assert_eq!(m0.media_class(), irys_types::MediaClass::Hdd);
        assert_eq!(m1.media_class(), irys_types::MediaClass::Hdd);
        m0.sync_index_registrations()?;
        m1.sync_index_registrations()?;

        device.request_stop();
        handle.join().expect("hdd lane joined");
        Ok(())
    }

    #[test]
    fn hdd_device_lane_coalesces_young_small_data_until_grace() -> eyre::Result<()> {
        let tmp_dir = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("hdd_data_coalesce")
            .with_tracing()
            .build();
        let cs = 32;
        let node_config = NodeConfig {
            consensus: ConsensusOptions::Custom(ConsensusConfig {
                chunk_size: cs,
                num_chunks_in_partition: 8,
                ..ConsensusConfig::testing()
            }),
            storage: StorageSyncConfig {
                num_writes_before_sync: 1000,
                entropy_sweep_interval_millis: 60_000,
                entropy_sweep_max_bytes: cs * 8,
                entropy_coalesce_hole_bytes: 0,
                entropy_read_grace_ms: 0,
                entropy_read_batch_bytes: cs * 8,
                entropy_readahead_bytes: 0,
                entropy_readahead_cache_bytes: 0,
                recall_direct_io: false,
                media_class_override: Some(irys_types::MediaClass::Hdd),
                intervals_persist_secs: 0,
                min_durable_interval_ms: 120,
                ..StorageSyncConfig::default()
            },
            base_directory: tmp_dir.path().to_path_buf(),
            ..NodeConfig::testing()
        };
        let config = irys_types::Config::new_with_random_peer_id(node_config);
        let m0 = Arc::new(StorageModule::new(
            &super::super::StorageModuleInfo {
                id: 0,
                partition_assignment: Some(irys_types::partition::PartitionAssignment::default()),
                submodules: vec![(
                    irys_types::partition_chunk_offset_ii!(0, 7),
                    std::path::PathBuf::from("sub0"),
                )],
            },
            &config,
        )?);
        let dev_id = crate::io_device::IoDeviceId::BlockDevice {
            major: 8,
            minor: 112,
        };
        let (device, handle) = StorageModule::spawn_hdd_device_lane(dev_id, vec![Arc::clone(&m0)])?
            .expect("hdd lane spawned");

        // Enqueue a single young Data chunk (< 4 MiB). It must wait for the
        // 120 ms coalesce grace instead of firing immediately, then flush once
        // the grace timer expires.
        m0.write_chunk(off(0), vec![0x42; cs as usize], ChunkType::Data);
        m0.wake_disk_lane();
        thread::sleep(ms(30));
        assert!(
            m0.has_pending_chunk_type(ChunkType::Data),
            "young 1-chunk Data run must coalesce during grace instead of immediate WAL flush"
        );

        wait_until(
            Duration::from_secs(3),
            ms(10),
            || !m0.has_pending_writes(),
            "coalesced Data chunk must flush automatically after grace expires",
        );

        device.request_stop();
        handle.join().expect("hdd lane joined");
        Ok(())
    }
}
