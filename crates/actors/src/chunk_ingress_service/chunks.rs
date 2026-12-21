use super::ChunkIngressServiceInner;
use super::ingress_proofs::{
    IngressProofGenerationError, generate_and_store_ingress_proof_from_chunk_roots,
};
use super::metrics::{
    record_cache_commit_duration, record_chunk_duplicate, record_chunk_error,
    record_chunk_ingested, record_enqueue_duration, record_flush_failure,
    record_module_write_skipped, record_validation_duration,
};
use super::{ChunkIngressMessage, ChunkIngressSource};

use irys_data_tree::{SizeError, VerifyError};
use irys_database::db::DatabaseProviderCacheExt as _;
use irys_database::tables::{
    CachedChunksIndex, CachedDataRoots, IngressProofSubKey, IngressProofs,
};
use irys_database::{CacheChunkOutcome, DatabaseProvider};
use irys_domain::{
    BatchEnqueueItem, DataChunkWrite, StorageModule, StorageModulesReadGuard, WriteDataChunkError,
};
use irys_types::gossip::v2::{ChunkBroadcastMode, GossipBroadcastMessageV2};
use irys_types::{
    ChunkKey, DataCommitment, H256, IngressProof, SendTraced as _, chunk::UnpackedChunk,
    data_tree::verify_data_chunk, irys::IrysSigner,
};
use irys_utils::ElapsedMs as _;
use lru::LruCache;
use reth::revm::primitives::alloy_primitives::ChainId;
use reth_db::cursor::DbDupCursorRO as _;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Display;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::{RwLock, mpsc};
use tokio_util::sync::CancellationToken;
use tracing::{Instrument as _, debug, error, info, info_span, instrument, warn};

// At most four holdings scans or proof builds may occupy the blocking pool.
const INGRESS_PROOF_READINESS_WORKERS: usize = 4;
// Bound queued commitments while leaving enough room for an ingress burst.
const INGRESS_PROOF_READINESS_PENDING_CAPACITY: usize = 256;

type IngressProofReadinessCheck = Arc<dyn Fn(DataCommitment) + Send + Sync>;

#[derive(Clone)]
pub(super) struct IngressProofReadinessScheduler {
    sender: mpsc::Sender<DataCommitment>,
    receiver: Arc<tokio::sync::Mutex<mpsc::Receiver<DataCommitment>>>,
    pending: Arc<Mutex<BTreeSet<DataCommitment>>>,
    shutdown: CancellationToken,
}

impl IngressProofReadinessScheduler {
    pub(super) fn new() -> Self {
        let (sender, receiver) = mpsc::channel(INGRESS_PROOF_READINESS_PENDING_CAPACITY);
        Self {
            sender,
            receiver: Arc::new(tokio::sync::Mutex::new(receiver)),
            pending: Arc::new(Mutex::new(BTreeSet::new())),
            shutdown: CancellationToken::new(),
        }
    }

    #[cfg(test)]
    pub(super) fn closed_for_test() -> Self {
        let scheduler = Self::new();
        scheduler.shutdown();
        scheduler
    }

    /// Queue one distinct commitment. Capacity is reserved before insertion,
    /// so the pending set cannot exceed the channel's fixed bound. A full set
    /// backpressures the chunk handler: there is no next-chunk trigger after a
    /// final chunk, and the periodic sweep is a repair path rather than a
    /// substitute for preserving this immediate readiness trigger.
    async fn schedule(
        &self,
        generation_state: &super::ingress_proofs::IngressProofGenerationState,
        data_commitment: DataCommitment,
    ) {
        if generation_state.record_pending_root_check_if_active(data_commitment)
            || self
                .pending
                .lock()
                .expect("readiness pending set lock poisoned")
                .contains(&data_commitment)
        {
            return;
        }

        let permit = tokio::select! {
            _ = self.shutdown.cancelled() => return,
            permit = self.sender.reserve() => match permit {
                Ok(permit) => permit,
                Err(_) => return,
            },
        };

        // State may have changed while capacity applied backpressure.
        if generation_state.record_pending_root_check_if_active(data_commitment) {
            return;
        }
        let mut pending = self
            .pending
            .lock()
            .expect("readiness pending set lock poisoned");
        if !pending.insert(data_commitment) {
            return;
        }
        permit.send(data_commitment);
    }

    async fn next(&self) -> Option<DataCommitment> {
        tokio::select! {
            _ = self.shutdown.cancelled() => None,
            commitment = async {
                self.receiver.lock().await.recv().await
            } => commitment,
        }
    }

    fn remove_pending(&self, data_commitment: DataCommitment) {
        self.pending
            .lock()
            .expect("readiness pending set lock poisoned")
            .remove(&data_commitment);
    }

    pub(super) fn shutdown(&self) {
        self.shutdown.cancel();
    }
}

fn run_ingress_proof_readiness_check_loop(
    scheduler: &IngressProofReadinessScheduler,
    generation_state: &super::ingress_proofs::IngressProofGenerationState,
    data_commitment: DataCommitment,
    check: &IngressProofReadinessCheck,
) {
    if scheduler.shutdown.is_cancelled() {
        scheduler.remove_pending(data_commitment);
        return;
    }
    let Some(mut check_lease) = generation_state.try_acquire_root_check(data_commitment) else {
        scheduler.remove_pending(data_commitment);
        return;
    };
    // Remove only after the lease is visible, so every later arrival either
    // stays de-duplicated in the queue or records exactly one lease recheck.
    scheduler.remove_pending(data_commitment);
    loop {
        check(data_commitment);
        if scheduler.shutdown.is_cancelled() || !check_lease.take_pending_or_release() {
            break;
        }
    }
}

async fn run_ingress_proof_readiness_worker(
    scheduler: IngressProofReadinessScheduler,
    generation_state: super::ingress_proofs::IngressProofGenerationState,
    executor: reth::tasks::TaskExecutor,
    check: IngressProofReadinessCheck,
) {
    while let Some(data_commitment) = scheduler.next().await {
        let task_scheduler = scheduler.clone();
        let task_generation_state = generation_state.clone();
        let task_check = Arc::clone(&check);
        let task = executor
            .spawn_blocking(move || {
                run_ingress_proof_readiness_check_loop(
                    &task_scheduler,
                    &task_generation_state,
                    data_commitment,
                    &task_check,
                );
            })
            .in_current_span();
        tokio::pin!(task);
        tokio::select! {
            _ = scheduler.shutdown.cancelled() => break,
            result = &mut task => {
                if let Err(error) = result {
                    warn!(?error, %data_commitment, "Ingress-proof readiness worker failed");
                }
            }
        }
    }
}

#[derive(Clone)]
struct IngressProofReadinessContext {
    block_tree_read_guard: irys_domain::BlockTreeReadGuard,
    block_index_guard: irys_domain::BlockIndexReadGuard,
    config: irys_types::Config,
    exec: reth::tasks::TaskExecutor,
    irys_db: DatabaseProvider,
    service_senders: crate::services::ServiceSenders,
    storage_modules_guard: StorageModulesReadGuard,
    ingress_proof_generation_state: super::ingress_proofs::IngressProofGenerationState,
    generate_inline: bool,
}

impl From<&ChunkIngressServiceInner> for IngressProofReadinessContext {
    fn from(inner: &ChunkIngressServiceInner) -> Self {
        Self {
            block_tree_read_guard: inner.block_tree_read_guard.clone(),
            block_index_guard: inner.block_index_guard.clone(),
            config: inner.config.clone(),
            exec: inner.exec.clone(),
            irys_db: inner.irys_db.clone(),
            service_senders: inner.service_senders.clone(),
            storage_modules_guard: inner.storage_modules_guard.clone(),
            ingress_proof_generation_state: inner.ingress_proof_generation_state.clone(),
            generate_inline: false,
        }
    }
}

#[cfg(test)]
type ModuleWriteAfterOffsets = Box<dyn FnMut(&Arc<StorageModule>)>;

#[cfg(test)]
thread_local! {
    /// Optional barrier reached before each storage-module write attempt.
    static MODULE_WRITE_BARRIER: std::cell::RefCell<Option<Arc<tokio::sync::Barrier>>> =
        const { std::cell::RefCell::new(None) };
    /// Runs after writable offsets are known and before the queued write.
    /// A test occupies the placement in that gap.
    static MODULE_WRITE_AFTER_OFFSETS: std::cell::RefCell<Option<ModuleWriteAfterOffsets>> =
        const { std::cell::RefCell::new(None) };
}

// Runs after a commitment's offsets are known and before each offset's type
// is read. A test can replace the offset in that gap.
#[cfg(any(test, feature = "test-utils"))]
thread_local! {
    static LOCAL_PLACEMENT_BEFORE_CHUNK_TYPE: std::cell::RefCell<
        Option<Box<dyn FnMut(&StorageModule)>>,
    > = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
thread_local! {
    static AFTER_MODULE_OBSERVATION: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Runs after one module's placement read is recorded and before the next
/// module is read. One-shot: the first module takes it.
#[cfg(test)]
fn after_module_observation() {
    if let Some(mut hook) = AFTER_MODULE_OBSERVATION.with(|hook| hook.borrow_mut().take()) {
        hook();
    }
}

#[cfg(test)]
struct ModuleObservationTick;

#[cfg(test)]
impl Drop for ModuleObservationTick {
    fn drop(&mut self) {
        after_module_observation();
    }
}

/// CDR-only ingress-proof eligibility gate, factored out so the contract is
/// unit-testable without standing up the full service.  Returns `true` iff
/// the caller should short-circuit `try_generate_ingress_proof_for_root`.
///
/// The commitment fixes the size, so one check remains: `block_set.is_empty()`,
/// a cheap "has this commitment been seen in any block yet?" gate. `block_set`
/// is a hint with two writers (mempool `BlockConfirmed` pre-migration
/// forward-fill + `persist_metadata` canonical writer); a stale
/// `BlockConfirmed` processed after a reorg can leave an orphan hash here, so
/// non-empty does NOT prove canonical inclusion.  An over-permissive gate is
/// correctness-safe: cached proofs are keyed by transaction ID and cross-check
/// their commitment through `CachedDataRoots`, so an orphan transaction cannot
/// lend its proof to another transaction with the same commitment.
/// Canonical truth is re-derived by
/// `tx_inclusion::find_canonical_ledger_range` at validation / promotion time.
/// An empty set means no writer has ever attached this commitment
/// to a block, so we short-circuit.  After a reorg that empties block_set, the
/// next canonical confirmation re-populates it via the mempool
/// `BlockConfirmed` path (`lifecycle.rs:96`).
fn should_skip_ingress_proof_generation(cdr: &irys_database::db_cache::CachedDataRoot) -> bool {
    cdr.block_set.is_empty()
}

/// Pure post-park rescue decision for the TX/chunk gossip TOCTOU.
///
/// After a chunk is parked, we re-read `CachedDataRoot`. This function decides
/// whether to schedule another `ProcessPendingChunks` drain:
/// - `cdr_found = Err(_)` → leave parked (do **not** fail the already-accepted park)
/// - `cdr_found = Ok(false)` → leave parked (still waiting for the header)
/// - `cdr_found = Ok(true)` → drain: the header that owns this commitment arrived
///
/// Extracted so deleting the rescue path without updating tests fails CI.
#[must_use]
pub(crate) fn should_schedule_pending_drain_after_park(cdr_found: Result<bool, ()>) -> bool {
    matches!(cdr_found, Ok(true))
}

/// Whether a popped pending chunk must be put back after a drain error.
///
/// `body_committed` is true only after the cache batch commits. Until then the
/// pending map is the only copy of the body. Validation rejects are permanent
/// and stay dropped. An error after the commit stays dropped: the cache row
/// holds the body.
#[must_use]
pub(crate) fn should_restore_pending_chunk_on_drain_error(
    err: &ChunkIngressError,
    body_committed: bool,
) -> bool {
    if body_committed {
        return false;
    }
    !is_permanent_chunk_reject(err)
}

fn is_permanent_chunk_reject(err: &ChunkIngressError) -> bool {
    matches!(
        err,
        ChunkIngressError::Critical(
            CriticalChunkIngressError::InvalidProof
                | CriticalChunkIngressError::InvalidChunkSize
                | CriticalChunkIngressError::InvalidDataSize
                | CriticalChunkIngressError::InvalidOffset(_)
        ) | ChunkIngressError::Advisory(
            AdvisoryChunkIngressError::PreHeaderOversizedBytes
                | AdvisoryChunkIngressError::PreHeaderOversizedDataPath
                | AdvisoryChunkIngressError::PreHeaderMalformedDataPath
                | AdvisoryChunkIngressError::PreHeaderOffsetExceedsCap
                | AdvisoryChunkIngressError::PreHeaderInvalidOffset(_)
        )
    )
}

/// What [`write_chunk_to_assigned_modules`] or
/// [`enqueue_chunk_to_assigned_modules`] did with a chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModuleWriteOutcome {
    /// At least one module accepted this write. No module was skipped, paused,
    /// in flight, or still missing a local replica.
    Written,
    /// At least one placement did not take the chunk: its writes are paused,
    /// or (enqueue only) it is at its pending-memory ceiling.
    Paused,
    /// No module wrote, paused, skipped, or held an in-flight write.
    /// At least one local offset exists, and every one is
    /// [`irys_domain::ChunkType::Data`]. A success reply means that copy
    /// exists. The ingest is not counted again.
    NothingToWrite,
    /// No module wrote. The commitment may be indexed, but this chunk has
    /// no offset in the scanned modules. The placed path uses the
    /// missing-placement park. The cached path still holds the body.
    NoLocalOffset,
    /// No module wrote. A placement exists and it is not
    /// [`irys_domain::ChunkType::Data`]. The chunk is not stored there yet.
    /// The cached path still has the body, so it treats this like
    /// [`Self::NothingToWrite`]. The placed path asks the sender to retry.
    NotStored,
    /// Another write still occupies at least one placement, and that write may
    /// yet fail. The other modules may have any other result.
    InFlight,
    /// At least one module's placement lookup failed and at least one worked.
    /// A module whose lookup worked holds the chunk, accepted this write, is
    /// paused or has no placement for the chunk.
    PartialWrite,
}

/// Where this module's index puts one transaction chunk.
enum LocalPlacement {
    /// No commitment row.
    Absent,
    /// The commitment is indexed. This chunk's offset is outside the partition.
    Outside,
    /// At least one local offset exists, and every one is `Data`.
    Data,
    /// A local offset is not `Data`, or the placement read failed.
    NotData,
}

/// A ledger slot can confirm a placement. A parked module, or a module with
/// no ledger and slot, keeps its index rows but those rows are not evidence.
fn assignment_evidences(snapshot: &irys_domain::AssignmentSnapshot) -> bool {
    snapshot
        .assignment
        .is_some_and(|assignment| assignment.ledger_id.is_some() && assignment.slot_index.is_some())
}

fn local_placement(
    module: &StorageModule,
    chunk: &UnpackedChunk,
) -> (LocalPlacement, irys_domain::AssignmentSnapshot) {
    // The offset list and the type read do not share a lock. Rollback and
    // reset bump the assignment generation between them. A `Data` label read
    // after that bump is not this commitment's copy. Retry while the
    // generation moves. A generation that never settles is not confirmation.
    let mut snapshot = module.assignment_snapshot();
    for _ in 0..3 {
        snapshot = module.assignment_snapshot();
        if !assignment_evidences(&snapshot) {
            if module.assignment_unchanged(&snapshot) {
                return (LocalPlacement::Absent, snapshot);
            }
            continue;
        }
        let commitment = chunk.data_commitment(&module.config.data_tree_geometry());
        let offsets =
            match module.partition_offsets_for_commitment_chunk(commitment, chunk.tx_offset) {
                Ok(Some(offsets)) => offsets,
                Ok(None) => {
                    if module.assignment_unchanged(&snapshot) {
                        return (LocalPlacement::Absent, snapshot);
                    }
                    continue;
                }
                Err(_) => return (LocalPlacement::NotData, snapshot),
            };
        if offsets.is_empty() {
            if module.assignment_unchanged(&snapshot) {
                return (LocalPlacement::Outside, snapshot);
            }
            continue;
        }
        // One shot. A retry must observe the assignment the hook left behind,
        // not run the replacement again.
        #[cfg(any(test, feature = "test-utils"))]
        if let Some(mut hook) =
            LOCAL_PLACEMENT_BEFORE_CHUNK_TYPE.with(|hook| hook.borrow_mut().take())
        {
            hook(module);
        }
        let all_data = offsets
            .iter()
            .all(|offset| module.get_chunk_type(offset) == Some(irys_domain::ChunkType::Data));
        if !module.assignment_unchanged(&snapshot) {
            continue;
        }
        let placement = if all_data {
            LocalPlacement::Data
        } else {
            LocalPlacement::NotData
        };
        return (placement, snapshot);
    }
    (LocalPlacement::NotData, snapshot)
}

/// `true` when every indexed placement of `chunk` is `Data` under one
/// simultaneous set of assignments. A rollback between two modules must not
/// pair the first module's old `Data` with the second module's new absence.
fn current_assignments_confirm_chunk(
    modules: &[Arc<StorageModule>],
    chunk: &UnpackedChunk,
) -> bool {
    for _ in 0..3 {
        let mut snapshots = Vec::with_capacity(modules.len());
        let mut confirmed = false;
        let mut rejected = false;
        for module in modules {
            let (placement, snapshot) = local_placement(module, chunk);
            snapshots.push(snapshot);
            // The next module must not be read until a test has had this gap.
            // A rollback here has to invalidate the read just recorded.
            #[cfg(test)]
            after_module_observation();
            match placement {
                LocalPlacement::Data => confirmed = true,
                LocalPlacement::NotData => rejected = true,
                LocalPlacement::Absent | LocalPlacement::Outside => {}
            }
        }
        if assignments_still_current(modules, &snapshots) {
            return confirmed && !rejected;
        }
    }
    false
}

fn assignments_still_current(
    modules: &[Arc<StorageModule>],
    snapshots: &[irys_domain::AssignmentSnapshot],
) -> bool {
    // Equality includes the placement generation, and `registration_in_progress`
    // rejects scans that started or validated while a registration was active.
    // [`StorageModule::assignment_unchanged`] ignores both so mining is not
    // disrupted by registration churn.
    modules.len() == snapshots.len()
        && modules.iter().zip(snapshots).all(|(module, snapshot)| {
            !snapshot.registration_in_progress() && &module.assignment_snapshot() == snapshot
        })
}

/// A funded offset is still missing when it was not just accepted and it is
/// not `Data`. A generation move during the check is missing: the labels no
/// longer belong to the assignment that selected the write.
fn funded_replica_missing(
    module: &StorageModule,
    snapshot: &irys_domain::AssignmentSnapshot,
    chunk: &UnpackedChunk,
    covered: &[irys_types::PartitionChunkOffset],
) -> bool {
    if !assignment_evidences(snapshot) {
        return false;
    }
    if !module.assignment_unchanged(snapshot) {
        return true;
    }
    let commitment = chunk.data_commitment(&module.config.data_tree_geometry());
    let offsets = match module.partition_offsets_for_commitment_chunk(commitment, chunk.tx_offset) {
        Ok(Some(offsets)) => offsets,
        Ok(None) => return false,
        Err(_) => return true,
    };
    let missing = offsets.iter().any(|offset| {
        !covered.contains(offset)
            && module.get_chunk_type(offset) != Some(irys_domain::ChunkType::Data)
    });
    if !module.assignment_unchanged(snapshot) {
        return true;
    }
    missing
}

/// `None` asks for another read-only pass. A scan that already wrote, paused,
/// skipped a module, or heard back from the disk lane does not run again: the
/// assignments moved, so it cannot confirm a placement.
fn settle_assignment_scan(
    stable: bool,
    wrote_any: bool,
    paused: bool,
    skipped_any: bool,
    not_stored: bool,
    confirmed_data: bool,
    lane_answered: bool,
) -> Option<ModuleWriteOutcome> {
    if stable {
        return Some(classify_module_writes(
            wrote_any,
            paused,
            skipped_any,
            not_stored,
            confirmed_data,
        ));
    }
    if wrote_any || paused || skipped_any || lane_answered {
        return Some(classify_module_writes(
            wrote_any,
            paused,
            skipped_any,
            true,
            false,
        ));
    }
    None
}

fn classify_module_writes(
    wrote_any: bool,
    paused: bool,
    skipped_any: bool,
    not_stored: bool,
    confirmed_data: bool,
) -> ModuleWriteOutcome {
    if skipped_any {
        ModuleWriteOutcome::PartialWrite
    } else if paused {
        ModuleWriteOutcome::Paused
    } else if wrote_any && not_stored {
        // The finished write stays. An indexed placement that still has no
        // data must remain retryable, in either module order.
        ModuleWriteOutcome::PartialWrite
    } else if wrote_any {
        ModuleWriteOutcome::Written
    } else if not_stored {
        ModuleWriteOutcome::NotStored
    } else if confirmed_data {
        ModuleWriteOutcome::NothingToWrite
    } else {
        ModuleWriteOutcome::NoLocalOffset
    }
}

async fn write_chunk_to_assigned_modules(
    modules: &[Arc<StorageModule>],
    chunk: &UnpackedChunk,
) -> Result<ModuleWriteOutcome, ChunkIngressError> {
    // Each pass keeps the snapshot it read. A later module is not combined
    // with an earlier module whose assignment has since moved. A pass that
    // already wrote does not run again.
    for _ in 0..3 {
        let mut wrote_any = false;
        let mut paused = false;
        let mut in_flight = false;
        let mut checked_any = false;
        let mut skipped_any = false;
        let mut not_stored = false;
        let mut confirmed_data = false;
        let mut lane_answered = false;
        let mut snapshots = Vec::with_capacity(modules.len());
        for sm in modules {
            #[cfg(test)]
            let _module_observation = ModuleObservationTick;
            #[cfg(test)]
            tests::MODULE_WRITE_OBSERVER.with(|observer| {
                if let Some(observer) = observer.borrow().as_ref() {
                    observer.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
            });
            #[cfg(test)]
            if let Some(barrier) = MODULE_WRITE_BARRIER.with(|barrier| barrier.borrow().clone()) {
                barrier.wait().await;
            }
            let snapshot = sm.assignment_snapshot();
            snapshots.push(snapshot);
            // A parked module keeps its index and its entropy. Those rows are
            // not a placement, so they are not read or written.
            if !assignment_evidences(&snapshot) {
                continue;
            }
            let writeable_offsets = match sm.get_writeable_offsets(chunk) {
                Ok(offsets) => {
                    checked_any = true;
                    offsets
                }
                Err(error) => {
                    skipped_any = true;
                    error!(
                        ?error,
                        storage_module = sm.id,
                        data_root = ?chunk.data_root,
                        tx_offset = %chunk.tx_offset,
                        "Skipping storage module whose writeable offsets could not be resolved"
                    );
                    continue;
                }
            };
            if writeable_offsets.is_empty() {
                if sm.has_in_flight_index_for(chunk) {
                    in_flight = true;
                } else {
                    match local_placement(sm, chunk).0 {
                        LocalPlacement::NotData => not_stored = true,
                        LocalPlacement::Data => confirmed_data = true,
                        LocalPlacement::Outside | LocalPlacement::Absent => {}
                    }
                }
                continue;
            }
            #[cfg(test)]
            MODULE_WRITE_AFTER_OFFSETS.with(|hook| {
                if let Some(hook) = hook.borrow_mut().as_mut() {
                    hook(sm);
                }
            });
            info!(
                target: "irys::mempool::chunk_ingress",
                "Writing chunk with offset {} for data_root {} to sm {}",
                &chunk.tx_offset,
                &chunk.data_root,
                &sm.id
            );
            match sm.write_data_chunk_queued(chunk).await {
                Ok(DataChunkWrite::Stored) => {
                    wrote_any = true;
                    if funded_replica_missing(sm, &snapshot, chunk, &[]) {
                        not_stored = true;
                    }
                }
                // The offset check found entropy, then the lane reserved nothing.
                // Acknowledge that only when a `Data` copy is still there.
                // The lane already ran, so a moved assignment is not retried.
                Ok(DataChunkWrite::Unreserved) => {
                    lane_answered = true;
                    match local_placement(sm, chunk).0 {
                        LocalPlacement::Data => confirmed_data = true,
                        // The chunk moved outside this partition. It is not a missing
                        // replica, so another module's write can still complete.
                        LocalPlacement::Outside => {}
                        // The offset is still funded and has no data, or the
                        // commitment disappeared after the lane had reserved nothing.
                        LocalPlacement::NotData | LocalPlacement::Absent => not_stored = true,
                    }
                }
                Err(WriteDataChunkError::WritesPaused) => paused = true,
                // Another writer took the placement after the offset check.
                // Continue. This module can still fail, so the caller retries.
                Err(WriteDataChunkError::Backpressure) => in_flight = true,
                Err(error) => {
                    error!(
                        "Failed to write chunk data_root {:?} tx_offset {} to storage_module {}: {:?}",
                        chunk.data_root, chunk.tx_offset, sm.id, error
                    );
                    return Err(ChunkIngressError::Critical(
                        CriticalChunkIngressError::Other(format!(
                            "Failed to write chunk to storage_module {}",
                            sm.id
                        )),
                    ));
                }
            }
        }
        if skipped_any && !checked_any {
            return Err(ChunkIngressError::Critical(
                CriticalChunkIngressError::DatabaseError,
            ));
        }
        if in_flight {
            // Another write already queued this placement. On the cached path
            // the body is in the chunk cache, so the caller finishes the
            // post-write steps; the in-flight owner may be data sync, which does
            // not broadcast.
            debug!(
                data_root = %chunk.data_root,
                tx_offset = %chunk.tx_offset,
                "chunk placement already in flight; retry remains enabled"
            );
            return Ok(ModuleWriteOutcome::InFlight);
        }
        if let Some(outcome) = settle_assignment_scan(
            assignments_still_current(modules, &snapshots),
            wrote_any,
            paused,
            skipped_any,
            not_stored,
            confirmed_data,
            lane_answered,
        ) {
            return Ok(outcome);
        }
    }
    Ok(ModuleWriteOutcome::NotStored)
}

/// Publishes the body to each assigned module's disk lane and returns
/// without waiting for the sweep. A module at its pending-memory ceiling is
/// skipped: the body stays in the chunk cache, and data sync writes it from
/// there. Outcomes otherwise match [`write_chunk_to_assigned_modules`].
fn enqueue_chunk_to_assigned_modules(
    modules: &[Arc<StorageModule>],
    chunk: &UnpackedChunk,
) -> Result<ModuleWriteOutcome, ChunkIngressError> {
    // Same snapshot rule as [`write_chunk_to_assigned_modules`]. Queued offsets
    // count as covered. A funded offset that is neither queued nor `Data` is
    // still missing.
    for _ in 0..3 {
        let mut queued_any = false;
        let mut paused = false;
        let mut in_flight = false;
        let mut checked_any = false;
        let mut skipped_any = false;
        let mut not_stored = false;
        let mut confirmed_data = false;
        let mut snapshots = Vec::with_capacity(modules.len());
        for sm in modules {
            #[cfg(test)]
            let _module_observation = ModuleObservationTick;
            #[cfg(test)]
            tests::MODULE_WRITE_OBSERVER.with(|observer| {
                if let Some(observer) = observer.borrow().as_ref() {
                    observer.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
            });
            let snapshot = sm.assignment_snapshot();
            snapshots.push(snapshot);
            // A parked module keeps its index and its entropy. Those rows are
            // not a placement, so they are not read or written.
            if !assignment_evidences(&snapshot) {
                continue;
            }
            let writeable_offsets = match sm.get_writeable_offsets(chunk) {
                Ok(offsets) => {
                    checked_any = true;
                    offsets
                }
                Err(error) => {
                    skipped_any = true;
                    error!(
                        ?error,
                        storage_module = sm.id,
                        data_root = ?chunk.data_root,
                        tx_offset = %chunk.tx_offset,
                        "Skipping storage module whose writeable offsets could not be resolved"
                    );
                    continue;
                }
            };
            if writeable_offsets.is_empty() {
                if sm.has_in_flight_index_for(chunk) {
                    in_flight = true;
                } else {
                    match local_placement(sm, chunk).0 {
                        LocalPlacement::NotData => not_stored = true,
                        LocalPlacement::Data => confirmed_data = true,
                        LocalPlacement::Outside | LocalPlacement::Absent => {}
                    }
                }
                continue;
            }
            if sm.pending_write_bytes() >= sm.pending_memory_ceiling_bytes() {
                record_module_write_skipped();
                debug!(
                    storage_module = sm.id,
                    data_root = %chunk.data_root,
                    tx_offset = %chunk.tx_offset,
                    "storage module at its pending-memory ceiling; leaving the body to data sync"
                );
                paused = true;
                continue;
            }
            #[cfg(test)]
            MODULE_WRITE_AFTER_OFFSETS.with(|hook| {
                if let Some(hook) = hook.borrow_mut().as_mut() {
                    hook(sm);
                }
            });
            let enqueued = sm
                .enqueue_ingress_batch(std::slice::from_ref(chunk))
                .and_then(|items| match items.into_iter().next() {
                    Some(BatchEnqueueItem::DataRootNotFound) => {
                        Err(WriteDataChunkError::DataRootNotFound)
                    }
                    item => Ok(item),
                });
            match enqueued {
                Ok(Some(BatchEnqueueItem::Queued(offsets))) => {
                    queued_any = true;
                    if funded_replica_missing(sm, &snapshot, chunk, &offsets) {
                        not_stored = true;
                    }
                }
                // `NotQueued`: another writer took the placement after the offset
                // check, or the chunk is already stored there. Neither case is
                // `Backpressure`.
                Ok(_) => in_flight = true,
                Err(WriteDataChunkError::WritesPaused) => paused = true,
                Err(error) => {
                    error!(
                        "Failed to queue chunk data_root {:?} tx_offset {} on storage_module {}: {:?}",
                        chunk.data_root, chunk.tx_offset, sm.id, error
                    );
                    return Err(ChunkIngressError::Critical(
                        CriticalChunkIngressError::Other(format!(
                            "Failed to write chunk to storage_module {}",
                            sm.id
                        )),
                    ));
                }
            }
        }
        if skipped_any && !checked_any {
            return Err(ChunkIngressError::Critical(
                CriticalChunkIngressError::DatabaseError,
            ));
        }
        if in_flight {
            debug!(
                data_root = %chunk.data_root,
                tx_offset = %chunk.tx_offset,
                "chunk placement already in flight; retry remains enabled"
            );
            return Ok(ModuleWriteOutcome::InFlight);
        }
        if let Some(outcome) = settle_assignment_scan(
            assignments_still_current(modules, &snapshots),
            queued_any,
            paused,
            skipped_any,
            not_stored,
            confirmed_data,
            false,
        ) {
            return Ok(outcome);
        }
    }
    Ok(ModuleWriteOutcome::NotStored)
}

/// HTTP API ingest (the only path holding an admission guard) is the
/// chunk's origin and pushes full bodies. Gossip and data-sync ingest
/// re-broadcast as announcements.
pub(super) fn broadcast_mode_for_admission(has_http_admission: bool) -> ChunkBroadcastMode {
    if has_http_admission {
        ChunkBroadcastMode::Push
    } else {
        ChunkBroadcastMode::Announce
    }
}

/// Whether an ingest waits for the storage-module sweep to pack its body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ModuleWritePolicy {
    /// Wait until the disk lane has packed the body.
    Await,
    /// Return once the body is queued on the disk lane.
    Enqueue,
}

/// HTTP API ingest returns once its body is queued, unless the operator
/// set `mempool.http_ingest_waits_for_module_write`. Gossip, data-sync and
/// pending-drain ingest keep waiting.
pub(super) fn module_write_policy_for_admission(
    has_http_admission: bool,
    http_waits_for_module_write: bool,
) -> ModuleWritePolicy {
    if has_http_admission && !http_waits_for_module_write {
        ModuleWritePolicy::Enqueue
    } else {
        ModuleWritePolicy::Await
    }
}

/// The placement replay key may stay only when this result shows the bytes
/// are in the module: an awaited write finished, or every local offset is
/// already `Data`. A queued write can still be cancelled. `NotStored` and
/// `NoLocalOffset` do not confirm it either.
///
/// This does not change `recent_valid_chunks`. The cache keeps its own record
/// of a committed body.
fn placement_outcome_confirms(
    result: &Result<ModuleWriteOutcome, ChunkIngressError>,
    writes: ModuleWritePolicy,
) -> bool {
    matches!(
        (result, writes),
        (Ok(ModuleWriteOutcome::NothingToWrite), _)
            | (Ok(ModuleWriteOutcome::Written), ModuleWritePolicy::Await)
    )
}

/// An in-flight, paused or partial module write is not remembered. A later
/// send must still reach the module that did not take the chunk. A paused or
/// partial write returns success. A broken index on every module returns an
/// error and also drops the replay key. The caller still gossips a fresh
/// cache commit: the body is already durable in the cache.
async fn remember_after_module_writes(
    recent_valid_chunks: &RwLock<LruCache<ChunkKey, ()>>,
    recent_chunk: ChunkKey,
    write_result: Result<ModuleWriteOutcome, ChunkIngressError>,
) -> Result<(), ChunkIngressError> {
    match write_result {
        Err(error) => {
            // A concurrent copy can insert the key after this ingest's
            // duplicate check. Do not let it hide this failed module write
            // from a retry.
            recent_valid_chunks.write().await.pop(&recent_chunk);
            return Err(error);
        }
        // A concurrently inserted key would also stop the occupying sender's
        // retry, so it is removed here too. A partial write leaves one module
        // without the chunk, so its key is removed for the same reason.
        Ok(
            ModuleWriteOutcome::InFlight
            | ModuleWriteOutcome::PartialWrite
            | ModuleWriteOutcome::Paused,
        ) => {
            recent_valid_chunks.write().await.pop(&recent_chunk);
        }
        // `NotStored` matches `NothingToWrite` here. The body is in the
        // cache, and data sync writes the module later.
        Ok(
            ModuleWriteOutcome::Written
            | ModuleWriteOutcome::NothingToWrite
            | ModuleWriteOutcome::NotStored
            | ModuleWriteOutcome::NoLocalOffset,
        ) => {
            recent_valid_chunks.write().await.put(recent_chunk, ());
        }
    }
    Ok(())
}

impl ChunkIngressServiceInner {
    pub(super) fn start_ingress_proof_readiness_workers(
        &self,
        runtime_handle: &tokio::runtime::Handle,
    ) {
        let mut context = IngressProofReadinessContext::from(self);
        context.generate_inline = true;
        let executor = context.exec.clone();
        let check: IngressProofReadinessCheck = Arc::new(move |data_commitment| {
            if let Err(error) = context.try_generate_ingress_proof_for_root(data_commitment) {
                warn!(%data_commitment, ?error, "Failed upload ingress-proof readiness check");
            }
        });
        for _ in 0..INGRESS_PROOF_READINESS_WORKERS {
            runtime_handle.spawn(run_ingress_proof_readiness_worker(
                self.ingress_proof_readiness_scheduler.clone(),
                self.ingress_proof_generation_state.clone(),
                executor.clone(),
                Arc::clone(&check),
            ));
        }
    }

    /// After parking a chunk, re-check `CachedDataRoot` and schedule
    /// `ProcessPendingChunks` if the concurrent TX committed in the park window.
    ///
    /// Never fails the already-accepted park: DB and channel errors warn only.
    /// Direct re-entry into `process_pending_chunks_for_root` would recurse
    /// through this async ingress stack (`E0733`), so we always go via the
    /// control-plane channel.
    fn maybe_rescue_after_park(&self, data_commitment: DataCommitment) {
        let cdr_found = self
            .irys_db
            .view_cache_eyre(|read_tx| {
                irys_database::cached_data_root_by_commitment(read_tx, data_commitment)
            })
            .map(|cdr| cdr.is_some())
            .map_err(|e| {
                warn!(
                    chunk.data_commitment = %data_commitment,
                    error = ?e,
                    "post-park CDR recheck failed; chunk remains parked"
                );
            });

        if !should_schedule_pending_drain_after_park(cdr_found) {
            return;
        }

        debug!(
            chunk.data_commitment = %data_commitment,
            "CachedDataRoot usable after park; scheduling ProcessPendingChunks"
        );
        if let Err(e) = self
            .service_senders
            .chunk_ingress
            .send_traced(ChunkIngressMessage::ProcessPendingChunks(data_commitment))
        {
            warn!(
                chunk.data_commitment = %data_commitment,
                error = ?e,
                "Failed to schedule ProcessPendingChunks after post-park CDR recheck"
            );
        }
    }

    /// Cheap limits on a chunk before its header arrives: `bytes` at most
    /// `chunk_size`, `data_path` at most the configured max, and `tx_offset`
    /// valid for the claimed size.
    fn check_unconfirmed_chunk_bounds(
        &self,
        chunk: &UnpackedChunk,
        chunk_size: u64,
    ) -> Result<(), AdvisoryChunkIngressError> {
        let chunk_len_u64 = u64::try_from(chunk.bytes.len())
            .map_err(|_| AdvisoryChunkIngressError::PreHeaderOversizedBytes)?;
        if chunk_len_u64 > chunk_size {
            warn!(
                "Dropping pre-header chunk for {} at offset {}: bytes.len() {} exceeds chunk_size {}",
                &chunk.data_root,
                &chunk.tx_offset,
                chunk.bytes.len(),
                chunk_size
            );
            return Err(AdvisoryChunkIngressError::PreHeaderOversizedBytes);
        }
        let preheader_data_path_max_bytes = self.config.mempool.max_preheader_data_path_bytes;
        if chunk.data_path.0.len() > preheader_data_path_max_bytes {
            warn!(
                "Dropping pre-header chunk for {} at offset {}: data_path too large ({} > {})",
                &chunk.data_root,
                &chunk.tx_offset,
                chunk.data_path.0.len(),
                preheader_data_path_max_bytes
            );
            return Err(AdvisoryChunkIngressError::PreHeaderOversizedDataPath);
        }
        // The config cap is a DoS limit. A shorter path still has to be a
        // chunk path: 36 bytes plus a multiple of 32, at most the protocol max.
        if !irys_data_tree::is_chunk_path_length(chunk.data_path.0.len()) {
            warn!(
                "Dropping pre-header chunk for {} at offset {}: data_path is {} bytes, not a chunk path",
                &chunk.data_root,
                &chunk.tx_offset,
                chunk.data_path.0.len()
            );
            return Err(AdvisoryChunkIngressError::PreHeaderMalformedDataPath);
        }

        if !chunk.is_valid_offset(chunk_size) {
            let max_offset = chunk.max_valid_offset(chunk_size);
            warn!(
                "Dropping pre-header chunk for {} at offset {}: tx_offset {} exceeds max valid offset {:?} for data_size {}",
                &chunk.data_root, &chunk.tx_offset, *chunk.tx_offset, max_offset, chunk.data_size
            );
            return Err(AdvisoryChunkIngressError::PreHeaderInvalidOffset(format!(
                "tx_offset {} exceeds max valid offset {:?} for data_size {}",
                *chunk.tx_offset, max_offset, chunk.data_size
            )));
        }
        Ok(())
    }

    /// Park `chunk` under one write lock.
    ///
    /// `Ok(true)` means the chunk parked while its root was draining. The caller
    /// must not start another drain: this drain schedules one follow-up when it
    /// ends. `Ok(false)` is a normal park. The cap error is a real full root,
    /// or this drain putting one of its own chunks back through the restore.
    async fn park_pending_chunk(
        &self,
        data_commitment: DataCommitment,
        chunk: Arc<UnpackedChunk>,
        cap: usize,
        role: PendingDrainRole,
        kind: &'static str,
    ) -> Result<bool, IngressFailure> {
        let data_root = chunk.data_root;
        let tx_offset = chunk.tx_offset;
        let mut pending = self.pending_chunks.write().await;
        let current = pending
            .get(&data_commitment)
            .map(lru::LruCache::len)
            .unwrap_or(0);
        match pending.drain_admission(
            &data_commitment,
            current,
            cap,
            role == PendingDrainRole::Own,
        ) {
            super::pending_chunks::DrainAdmission::RejectOwn => {
                warn!(
                    "Rejecting {kind} chunk for {} at offset {}: data root drain in progress",
                    &data_root, &tx_offset
                );
                return Err(AdvisoryChunkIngressError::PreHeaderOffsetExceedsCap.into());
            }
            super::pending_chunks::DrainAdmission::RejectCap { occupied } => {
                warn!(
                    "Dropping {kind} chunk for {} at offset {}: cache full ({}/{})",
                    &data_root, &tx_offset, occupied, cap
                );
                return Err(AdvisoryChunkIngressError::PreHeaderOffsetExceedsCap.into());
            }
            super::pending_chunks::DrainAdmission::Accept => {
                pending.put(data_commitment, Arc::unwrap_or_clone(chunk));
                return Ok(true);
            }
            super::pending_chunks::DrainAdmission::Idle => {}
        }
        if current >= cap {
            warn!(
                "Dropping {kind} chunk for {} at offset {}: cache full ({}/{})",
                &data_root, &tx_offset, current, cap
            );
            return Err(AdvisoryChunkIngressError::PreHeaderOffsetExceedsCap.into());
        }
        pending.put(data_commitment, Arc::unwrap_or_clone(chunk));
        Ok(false)
    }

    /// Re-ingress chunks popped for one data commitment.
    ///
    /// A pre-commit error puts the chunk back and schedules another drain: the
    /// uploader will not resend a body that was already parked. A validation
    /// reject stays dropped. An error after the cache commit stays dropped. A
    /// first ingress that exceeds the cap stays rejected.
    ///
    /// This re-ingest does not park. Those chunks are put back here. An external
    /// chunk that arrives during the drain parks when the popped set plus that
    /// chunk still fit in the cap, and this function schedules one follow-up.
    /// A cap-only restore does not schedule itself: the next pass would
    /// cap-reject the same chunks. Those chunks wait for mempool postprocess
    /// or a post-park rescue. A cap restore does not grow past the popped set.
    /// A transient error may use `configured cap + popped len` slots, then
    /// stops. An offset that is already parked is replaced. Past the ceiling
    /// the chunk is logged and dropped. The drain flag is cleared under the
    /// same write lock as the restore.
    pub(super) async fn finish_pending_drain(
        &self,
        data_commitment: DataCommitment,
        chunks: Vec<UnpackedChunk>,
    ) {
        let popped_len = chunks.len();
        let mut saw_ok = false;
        let mut saw_retryable_restore = false;
        // `true` means the failure is the per-root cap (or a drain-in-progress reject).
        let mut restore: Vec<(Arc<UnpackedChunk>, bool)> = Vec::new();
        for chunk in chunks {
            let chunk = Arc::new(chunk);
            match self
                .ingest_chunk(
                    Arc::clone(&chunk),
                    PendingDrainRole::Own,
                    ChunkIngressSource::Fetched,
                    ChunkBroadcastMode::Push,
                    ModuleWritePolicy::Await,
                )
                .await
            {
                Ok(()) => saw_ok = true,
                Err(failure) => {
                    record_chunk_error(failure.error.error_type(), failure.error.is_advisory());
                    error!(
                        "Failed to handle pending chunk ingress for data_commitment {:?}: {:?}",
                        data_commitment, failure.error
                    );
                    // The cap reject is permanent for a new ingress. This chunk
                    // was already accepted, then popped.
                    let cap_repark = !failure.body_committed
                        && matches!(
                            &failure.error,
                            ChunkIngressError::Advisory(
                                AdvisoryChunkIngressError::PreHeaderOffsetExceedsCap
                            )
                        );
                    let retryable = should_restore_pending_chunk_on_drain_error(
                        &failure.error,
                        failure.body_committed,
                    );
                    if cap_repark || retryable {
                        restore.push((chunk, cap_repark));
                    }
                    if retryable {
                        saw_retryable_restore = true;
                    }
                }
            }
        }

        let configured_cap = std::cmp::min(
            self.config.node_config.mempool().max_chunks_per_item,
            self.config.mempool.max_preheader_chunks_per_item,
        );
        let mut kept_cap_restore = false;
        let arrived_during_drain;
        {
            let mut pending = self.pending_chunks.write().await;
            for (chunk, cap_limited) in restore {
                let chunk = Arc::try_unwrap(chunk).unwrap_or_else(|chunk| (*chunk).clone());
                let tx_offset = chunk.tx_offset;
                // Cap restores stay within the popped set. A transient error may
                // add that set on top of chunks that were already parked.
                let ceiling = if cap_limited {
                    configured_cap.max(popped_len)
                } else {
                    configured_cap.saturating_add(popped_len).max(popped_len)
                };
                if pending.get(&data_commitment).is_none() {
                    pending.put(data_commitment, chunk);
                    if cap_limited {
                        kept_cap_restore = true;
                    }
                    continue;
                }
                let parked = pending
                    .get_mut(&data_commitment)
                    .expect("pending root present for restore");
                let already_parked = parked.peek(&tx_offset).is_some();
                if already_parked {
                    parked.put(tx_offset, chunk);
                    if cap_limited {
                        kept_cap_restore = true;
                    }
                    continue;
                }
                if parked.len() >= ceiling {
                    warn!(
                        chunk.data_commitment = %data_commitment,
                        %tx_offset,
                        parked = parked.len(),
                        ceiling,
                        cap_limited,
                        "Dropped drained chunk restore: per-root pending ceiling is full"
                    );
                    continue;
                }
                // `LruCache::put` of a new key at capacity evicts a sibling.
                // Grow only up to the ceiling so an accepted offset is not evicted.
                if parked.len() >= parked.cap().get() {
                    let new_cap = std::num::NonZeroUsize::new(parked.len().saturating_add(1))
                        .expect("a non-empty cache grows by one slot");
                    parked.resize(new_cap);
                }
                parked.put(tx_offset, chunk);
                if cap_limited {
                    kept_cap_restore = true;
                }
            }
            arrived_during_drain = pending.take_arrived_and_clear_drain(&data_commitment);
        }

        // An Ok chunk that was only re-parked stays in the map. Scheduling on
        // that Ok spins. Schedule when a transient error remains, when some
        // chunk made progress and a cap-rejected sibling was put back, or when
        // an external chunk parked during this drain. A cap-only restore does
        // not schedule itself.
        let schedule =
            saw_retryable_restore || (saw_ok && kept_cap_restore) || arrived_during_drain;
        if !schedule {
            return;
        }
        debug!(
            chunk.data_commitment = %data_commitment,
            "Drained chunk put back; scheduling another ProcessPendingChunks"
        );
        schedule_pending_drain_retry(self.service_senders.clone(), data_commitment);
    }

    #[instrument(level = "info", skip_all, err(Debug), fields(chunk.data_root = ?chunk.data_root, chunk.tx_offset = ?chunk.tx_offset))]
    pub(crate) async fn handle_chunk_ingress_message(
        &self,
        chunk: UnpackedChunk,
        source: ChunkIngressSource,
        mode: ChunkBroadcastMode,
        writes: ModuleWritePolicy,
    ) -> Result<(), ChunkIngressError> {
        self.ingest_chunk(
            Arc::new(chunk),
            PendingDrainRole::External,
            source,
            mode,
            writes,
        )
        .await
        .map_err(|failure| failure.error)
    }

    /// `source`: see [`ChunkIngressSource`].
    async fn ingest_chunk(
        &self,
        chunk: Arc<UnpackedChunk>,
        role: PendingDrainRole,
        source: ChunkIngressSource,
        mode: ChunkBroadcastMode,
        writes: ModuleWritePolicy,
    ) -> Result<(), IngressFailure> {
        // TODO: maintain a shared read transaction so we have read isolation
        let chunk_size = self.config.consensus.chunk_size;

        info!(
            chunk.data_root = ?chunk.data_root,
            chunk.tx_offset = %chunk.tx_offset,
            chunk.data_size = chunk.data_size,
            "Processing chunk"
        );

        // The chunk's key: its root and the size it claims. Only a header with
        // that exact (root, size) owns it, so a chunk never checks against
        // another size of the same root.
        let geometry = self.config.data_tree_geometry();
        let data_commitment = chunk.data_commitment(&geometry);

        let chunk_key = chunk.chunk_key(&geometry);

        // A row prune does not remove the key from `recent_valid_chunks`, so
        // a key can be left over from an earlier upload of the same data.
        // This node's ingress leaf for the chunk is deleted with the row, so
        // a present leaf proves that the chunk was processed under the
        // current row. Read the leaf only on a key hit. The LRU guard is
        // released before the database read.
        let recent_key_hit = self.recent_valid_chunks.read().await.contains(&chunk_key);
        let leaf_address = recent_key_hit.then_some(self.ingress_address);

        // Check whether this chunk has a cache row. The leaf
        // is read in the same transaction, so it belongs to this row.
        let _fetch_size_span = info_span!("chunk.fetch_data_size").entered();
        let (cached_data_root, processed_under_current_row) = self
            .irys_db
            .view_cache_eyre(|read_tx| {
                let cached_data_root =
                    irys_database::cached_data_root_by_commitment(read_tx, data_commitment)?;
                let has_ingress_leaf = match (leaf_address, &cached_data_root) {
                    (Some(address), Some(_)) => irys_database::cached_ingress_chunk_root(
                        read_tx.inner(),
                        data_commitment,
                        address,
                        chunk.tx_offset,
                    )?
                    .is_some(),
                    _ => false,
                };
                Ok((cached_data_root, has_ingress_leaf))
            })
            .map_err(|e| {
                error!(
                    "Database error fetching cached data_root for chunk data_root {:?} tx_offset {}: {:?}",
                    chunk.data_root, chunk.tx_offset, e
                );
                CriticalChunkIngressError::DatabaseError
            })?;

        drop(_fetch_size_span);

        // A stale key must stop being visible before verification and the
        // cache write. Otherwise a concurrent copy can pair the stale key
        // with the leaf written below and return before the module write.
        if recent_key_hit && !processed_under_current_row {
            self.recent_valid_chunks.write().await.pop(&chunk_key);
        }

        // Recheck the key because another task may have sampled it just
        // before the stale-key removal above, then observed the new leaf.
        // The early return is valid only while the key still records a
        // completed full path under this row.
        if processed_under_current_row && self.recent_valid_chunks.read().await.contains(&chunk_key)
        {
            debug!(
                "Chunk {} already processed recently, skipping re-gossip",
                &chunk_key
            );
            record_chunk_duplicate();
            return Ok(());
        }

        let Some(cached_data_root) = cached_data_root else {
            // The cheap limits come before any index read.
            self.check_unconfirmed_chunk_bounds(chunk.as_ref(), chunk_size)?;

            // The key names the chunk, not its bytes. An exact pending copy
            // was already verified, so that match skips the proof check only.
            // The pending guard ends before the placement scan. The scan still
            // has to see current `Data`. A failed scan drops the key and
            // continues with the verified length. Any other body is verified
            // once, before those reads, and that length is reused the same way.
            // A confirmed replay skips the module write and parks when the
            // pending copy is gone.
            let mut verified_len = None;
            if source == ChunkIngressSource::Sent
                && self.recent_placed_chunks.read().await.contains(&chunk_key)
            {
                // Equality is the proof check. Drop the guard before any module read.
                let exact_pending = {
                    let pending = self.pending_chunks.read().await;
                    pending
                        .get(&data_commitment)
                        .and_then(|parked| parked.peek(&chunk.tx_offset))
                        .is_some_and(|parked_chunk| parked_chunk == chunk.as_ref())
                };
                verified_len = Some(if exact_pending {
                    u64::try_from(chunk.bytes.len())
                        .map_err(|_| CriticalChunkIngressError::InvalidChunkSize)?
                } else {
                    verify_anchored_chunk(
                        &geometry,
                        data_commitment,
                        chunk.data_size,
                        chunk.as_ref(),
                    )?
                });
                let modules: Vec<_> = {
                    let guard = self.storage_modules_guard.read();
                    guard.iter().cloned().collect()
                };
                // The key outlives the assignment that stored it. A hit skips
                // the write only while the current assignments still read Data.
                if current_assignments_confirm_chunk(&modules, chunk.as_ref()) {
                    if exact_pending {
                        debug!(
                            "Chunk {} already stored from its placement recently, skipping",
                            &chunk_key
                        );
                        record_chunk_duplicate();
                        return Ok(());
                    }
                    self.park_placed_chunk_best_effort(data_commitment, chunk, role)
                        .await;
                    return Ok(());
                }
                self.recent_placed_chunks.write().await.pop(&chunk_key);
            }

            // Reject forged pre-header chunks before a placement lookup can
            // make untrusted input scan every storage-module index. This
            // commitment comes only from the chunk's own root and size, so
            // the check needs no database state. A replay that already
            // verified this body does not verify it again.
            let chunk_len = match verified_len {
                Some(chunk_len) => chunk_len,
                None => verify_anchored_chunk(
                    &geometry,
                    data_commitment,
                    chunk.data_size,
                    chunk.as_ref(),
                )?,
            };

            // No cache row: the row was pruned, or this node never cached the
            // header. A storage placement exists only for a tx that a block
            // included, so its commitment is anchored and its `data_size` is
            // the header's. Store the chunk in the modules that hold it.
            // A failed placement read parks a sent chunk, as before this lookup.
            // An external fetch belongs to an existing placement and must not
            // wait for a header that will never arrive on this node.
            match self
                .placement_data_size_by_commitment(data_commitment)
                .await
            {
                Ok(Some(_data_size)) => {
                    return self
                        .ingest_placed_chunk(
                            chunk,
                            data_commitment,
                            chunk_len,
                            chunk_key,
                            role,
                            source,
                            writes,
                        )
                        .await;
                }
                Ok(None)
                    if source == ChunkIngressSource::Fetched
                        && role == PendingDrainRole::External =>
                {
                    return Err(AdvisoryChunkIngressError::Other(
                        "fetched chunk has no local storage placement".to_string(),
                    )
                    .into());
                }
                Ok(None) => {}
                Err(error)
                    if source == ChunkIngressSource::Fetched
                        && role == PendingDrainRole::External =>
                {
                    warn!(
                        ?error,
                        chunk.data_commitment = %data_commitment,
                        "Failed to read storage placements for a fetched chunk"
                    );
                    return Err(CriticalChunkIngressError::DatabaseError.into());
                }
                Err(error) => warn!(
                    ?error,
                    chunk.data_commitment = %data_commitment,
                    "Failed to read storage placements; parking the chunk"
                ),
            }

            // The transaction header can arrive after its chunk.
            // Park this sent chunk until that header creates the cache row.
            return self.park_until_header(data_commitment, chunk, role).await;
        };

        // The commitment binds the size, so the cached size is the size this
        // chunk claims.
        let chunk_len = verify_anchored_chunk(
            &geometry,
            data_commitment,
            cached_data_root.data_size,
            chunk.as_ref(),
        )?;

        // The background writer batches concurrent MDBX writes, but returns
        // only after the exact batch containing this chunk commits.
        let storage_start = Instant::now();
        let queued_write = match self
            .chunk_data_writer
            .queue_write(Arc::clone(&chunk))
            .instrument(info_span!("chunk.cache_write"))
            .await
        {
            Ok(queued) => queued,
            Err(e) => {
                error!(
                    "Failed to queue chunk cache write for data_root {:?} tx_offset {}: {:?}",
                    chunk.data_root, chunk.tx_offset, e
                );
                // The body is verified and the cache batch did not start.
                // Park a sent copy so a later drain can retry it. The database
                // error still reaches the caller. A fetch and a drain's own
                // re-ingest keep their restore path.
                self.park_external_sent_after_precommit_error(
                    source,
                    role,
                    data_commitment,
                    &chunk,
                )
                .await;
                return Err(CriticalChunkIngressError::DatabaseError.into());
            }
        };
        if queued_write.is_duplicate() {
            record_chunk_duplicate();
        }
        record_enqueue_duration(storage_start.elapsed_ms());

        // Commit the validated body and assignment-independent leaf before
        // making the chunk eligible for storage-module durability. Otherwise a
        // fast SM fsync could delete the cache row before this batch commits,
        // and a delayed writer could reinsert the body. The acknowledgement is
        // tied to this exact write, so another batch cannot mask its failure.
        let commit_start = Instant::now();
        let commit_result = queued_write.committed().await;
        record_cache_commit_duration(commit_start.elapsed_ms());
        let fresh_cache_write = match commit_result {
            Err(error) => {
                error!(
                    %error,
                    data_root = %chunk.data_root,
                    tx_offset = %chunk.tx_offset,
                    "Chunk cache batch failed"
                );
                record_flush_failure();
                self.park_external_sent_after_precommit_error(
                    source,
                    role,
                    data_commitment,
                    &chunk,
                )
                .await;
                return Err(CriticalChunkIngressError::DatabaseError.into());
            }
            Ok(CacheChunkOutcome::DataRootGone) => {
                // The row was present at the read and gone at the commit.
                // Do not gossip, write a leaf, or schedule a proof.
                match self
                    .placement_data_size_by_commitment(data_commitment)
                    .await
                {
                    Ok(Some(_data_size)) => {
                        return self
                            .ingest_placed_chunk(
                                chunk,
                                data_commitment,
                                chunk_len,
                                chunk_key,
                                role,
                                source,
                                writes,
                            )
                            .await;
                    }
                    Ok(None)
                        if source == ChunkIngressSource::Fetched
                            && role == PendingDrainRole::External =>
                    {
                        return Err(AdvisoryChunkIngressError::Other(
                            "fetched chunk has no local storage placement".to_string(),
                        )
                        .into());
                    }
                    Ok(None) => {
                        self.check_unconfirmed_chunk_bounds(chunk.as_ref(), chunk_size)?;
                        return self.park_until_header(data_commitment, chunk, role).await;
                    }
                    Err(error)
                        if source == ChunkIngressSource::Fetched
                            && role == PendingDrainRole::External =>
                    {
                        warn!(
                            ?error,
                            chunk.data_commitment = %data_commitment,
                            "Failed to read storage placements for a fetched chunk"
                        );
                        return Err(CriticalChunkIngressError::DatabaseError.into());
                    }
                    Err(error) => {
                        warn!(
                            ?error,
                            chunk.data_commitment = %data_commitment,
                            "Failed to read storage placements; parking the chunk"
                        );
                        self.check_unconfirmed_chunk_bounds(chunk.as_ref(), chunk_size)?;
                        return self.park_until_header(data_commitment, chunk, role).await;
                    }
                }
            }
            // A duplicate body was already counted, broadcast and scheduled.
            // The module write below still runs, so a placement that missed
            // the first copy can take this retry.
            Ok(CacheChunkOutcome::Written) => true,
            Ok(CacheChunkOutcome::Duplicate) => false,
        };

        if fresh_cache_write {
            record_chunk_ingested(chunk_len);
        }

        // Write chunk to storage modules that have writeable offsets for this chunk.
        // Note: get_writeable_offsets() only returns offsets within the data_size
        // bounds for the data_root stored at that location in the storage module.
        // Clone Arcs and drop the modules guard before awaiting SM ACK so a
        // drain wait does not hold the std RwLock.
        let modules: Vec<_> = {
            let guard = self.storage_modules_guard.read();
            guard.iter().cloned().collect()
        };
        let write_result = match writes {
            ModuleWritePolicy::Await => {
                write_chunk_to_assigned_modules(&modules, chunk.as_ref())
                    .instrument(info_span!("chunk.write_storage_modules"))
                    .await
            }
            ModuleWritePolicy::Enqueue => info_span!("chunk.enqueue_storage_modules")
                .in_scope(|| enqueue_chunk_to_assigned_modules(&modules, chunk.as_ref())),
        };
        // An earlier placement key must not survive a result that does not
        // show the bytes are in the module. The cache key above is separate.
        if !placement_outcome_confirms(&write_result, writes) {
            self.recent_placed_chunks.write().await.pop(&chunk_key);
        }
        // A failed lookup drops the replay key and returns the error. A fresh
        // cache commit still broadcasts and schedules once: the retry is a
        // duplicate and must stay quiet.
        let module_error =
            remember_after_module_writes(&self.recent_valid_chunks, chunk_key, write_result)
                .await
                .err();

        if fresh_cache_write {
            // Gossip the chunk before moving onto ingress proof checks
            let chunk_data_root = chunk.data_root;
            let chunk_tx_offset = chunk.tx_offset;
            let gossip_broadcast_message =
                GossipBroadcastMessageV2::chunk(chunk, &geometry).with_chunk_mode(mode);

            if let Err(error) = self
                .service_senders
                .gossip_broadcast
                .send_traced(gossip_broadcast_message)
            {
                tracing::error!(
                    "Failed to send gossip data for chunk data_root {:?} tx_offset {}: {:?}",
                    chunk_data_root,
                    chunk_tx_offset,
                    error
                );
            }

            // Leaf persistence is assignment-independent: any staked node that
            // validates every chunk can produce the same proof it could before the
            // compact-leaf refactor. Storage-module durability separately authorizes
            // body reclamation; leaf presence alone is never an eviction fence.
            self.schedule_ingress_proof_readiness_check(data_commitment)
                .await;
        }

        if let Some(error) = module_error {
            return Err(IngressFailure {
                error,
                body_committed: true,
            });
        }

        // Storage-module writes retain their normal batching/striping policy.
        Ok(())
    }

    /// The cache batch failed after the body was verified. Keep a sent copy
    /// for the header drain. A park failure does not replace the database error.
    /// Fetched chunks and a drain's own re-ingest are left to their restore path.
    async fn park_external_sent_after_precommit_error(
        &self,
        source: ChunkIngressSource,
        role: PendingDrainRole,
        data_commitment: DataCommitment,
        chunk: &Arc<UnpackedChunk>,
    ) {
        if source != ChunkIngressSource::Sent || role != PendingDrainRole::External {
            return;
        }
        if self
            .park_until_header(data_commitment, Arc::clone(chunk), role)
            .await
            .is_err()
        {
            warn!(
                chunk.data_commitment = %data_commitment,
                chunk.tx_offset = %chunk.tx_offset,
                "verified chunk stayed unparked after a cache batch error"
            );
        }
    }

    /// Park `chunk` under `data_commitment` until a header for it arrives,
    /// within the pre-header caps.
    async fn park_until_header(
        &self,
        data_commitment: DataCommitment,
        chunk: Arc<UnpackedChunk>,
        role: PendingDrainRole,
    ) -> Result<(), IngressFailure> {
        let preheader_chunks_per_item = std::cmp::min(
            self.config.node_config.mempool().max_chunks_per_item,
            self.config.mempool.max_preheader_chunks_per_item,
        );

        // The count check and the insert share one write lock so concurrent
        // ingress cannot exceed the per-item cap.
        let data_root = chunk.data_root;
        let tx_offset = chunk.tx_offset;
        let during_drain = self
            .park_pending_chunk(
                data_commitment,
                chunk,
                preheader_chunks_per_item,
                role,
                "pre-header",
            )
            .await?;

        // A parked chunk is not cached. Log that, so Ok is not read as
        // a completed ingress.
        info!(
            chunk.data_root = %data_root,
            chunk.tx_offset = %tx_offset,
            "Parked chunk: no CachedDataRoot yet (awaiting tx header / CDR commit)"
        );

        // Close the TX/chunk gossip TOCTOU (see maybe_rescue_after_park).
        // Any CDR is enough: the header that commits it owns this root.
        // Skip this while a drain is active. That drain schedules one
        // follow-up; a second pop now would race its restore.
        if !during_drain {
            self.maybe_rescue_after_park(data_commitment);
        }
        Ok(())
    }

    /// The `data_size` of the first storage placement keyed by
    /// `data_commitment`. `None` when no module holds one. The key binds the
    /// size, so every placement under it has the same `data_size`.
    ///
    /// A module whose read fails is logged and skipped. The error is returned
    /// only when no module answered.
    async fn placement_data_size_by_commitment(
        &self,
        data_commitment: DataCommitment,
    ) -> eyre::Result<Option<u64>> {
        let modules: Vec<_> = {
            let guard = self.storage_modules_guard.read();
            guard
                .iter()
                .filter(|storage_module| {
                    storage_module
                        .partition_assignment()
                        .is_some_and(|assignment| {
                            assignment.ledger_id.is_some() && assignment.slot_index.is_some()
                        })
                })
                .cloned()
                .collect()
        };

        #[cfg(test)]
        let faulty_modules =
            tests::PLACEMENT_READ_FAULT_MODULES.with(|faulty| faulty.borrow().clone());
        #[cfg(test)]
        let read_observer =
            tests::PLACEMENT_READ_OBSERVER.with(|observer| observer.borrow().clone());

        tokio::task::spawn_blocking(move || {
            let mut any_answered = false;
            let mut last_error = None;
            for storage_module in modules {
                #[cfg(test)]
                if let Some(observer) = &read_observer {
                    observer.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                let read = storage_module.collect_data_root_infos(data_commitment);
                #[cfg(test)]
                let read = if faulty_modules.contains(&storage_module.id) {
                    Err(eyre::eyre!("injected placement read error"))
                } else {
                    read
                };
                match read {
                    Ok(placements) => {
                        any_answered = true;
                        if let Some(placement) = placements.0.first() {
                            return Ok(Some(placement.data_size));
                        }
                    }
                    Err(error) => {
                        warn!(
                            ?error,
                            storage_module = storage_module.id,
                            chunk.data_commitment = %data_commitment,
                            "Failed to read storage placements from a module; trying the next module"
                        );
                        last_error = Some(error);
                    }
                }
            }
            match last_error {
                Some(error) if !any_answered => Err(error),
                _ => Ok(None),
            }
        })
        .await
        .map_err(|error| eyre::eyre!("placement lookup task failed: {error}"))?
    }

    /// Ingest a chunk that has a storage placement and no cache row.
    ///
    /// The chunk goes only to the modules that hold the placement. It does
    /// not write a cache row, a cached body or an ingress leaf, and it does
    /// not start ingress-proof generation: those belong to the cache row. It
    /// is not remembered in `recent_valid_chunks`, so the same chunk can still
    /// take the cached path when a header for this commitment arrives. It is
    /// not gossiped: a peer that holds the placement gets it by data sync.
    ///
    /// With [`ChunkIngressSource::Sent`] (a chunk that a client or a peer sent),
    /// the chunk also parks under its commitment after every placement accepts
    /// it. The same data can be uploaded again by a new tx with the same
    /// commitment, whose header arrives after its chunks. That header drains
    /// the parked chunk through the cached path, so the body is cached and the
    /// ingress leaf is written without a resend.
    ///
    /// An awaited `Written` and `NothingToWrite` record the chunk key in
    /// `recent_placed_chunks` before parking. The key means a copy exists:
    /// a module finished this write, or a local offset is already `Data`.
    /// A queued write has not packed yet, so it does not record the key.
    /// A replay skips the proof check when the pending body matches, and skips
    /// the module write only while current assignments still read `Data`.
    /// `NotStored` and `NoLocalOffset` do not record the key. The sender retries.
    /// If the pending copy was drained, replaced or evicted, the replay still
    /// attempts to park its body again for a later upload. Parking is best
    /// effort: the per-item cap or an active drain does not fail a chunk that
    /// the modules already accepted, and another replay may try again.
    async fn ingest_placed_chunk(
        &self,
        chunk: Arc<UnpackedChunk>,
        data_commitment: DataCommitment,
        chunk_len: u64,
        chunk_key: ChunkKey,
        role: PendingDrainRole,
        source: ChunkIngressSource,
        writes: ModuleWritePolicy,
    ) -> Result<(), IngressFailure> {
        // Clone Arcs and drop the modules guard before awaiting SM ACK.
        // `write_chunk_to_assigned_modules` writes only where this
        // commitment has a placement.
        let modules: Vec<_> = {
            let guard = self.storage_modules_guard.read();
            guard.iter().cloned().collect()
        };
        let outcome = match writes {
            ModuleWritePolicy::Await => {
                write_chunk_to_assigned_modules(&modules, chunk.as_ref())
                    .instrument(info_span!("chunk.write_storage_modules"))
                    .await
            }
            ModuleWritePolicy::Enqueue => info_span!("chunk.enqueue_storage_modules")
                .in_scope(|| enqueue_chunk_to_assigned_modules(&modules, chunk.as_ref())),
        };
        // A queued accept, a missing replica, or a storage error does not
        // confirm an earlier key. Pause can still cancel the queue.
        if !placement_outcome_confirms(&outcome, writes) {
            self.recent_placed_chunks.write().await.pop(&chunk_key);
        }
        let outcome = match outcome {
            Ok(outcome) => outcome,
            Err(error) => {
                // The body was verified before this lookup. Park a sent copy
                // so the header can drain it, then return the storage error.
                // A fetch is not parked. A drain keeps the error and restores
                // its own copy.
                if source == ChunkIngressSource::Sent {
                    self.park_placed_chunk_best_effort(data_commitment, Arc::clone(&chunk), role)
                        .await;
                }
                return Err(error.into());
            }
        };
        match outcome {
            ModuleWriteOutcome::Written => {
                record_chunk_ingested(chunk_len);
                // A queued body is not packed yet. Pause can cancel it.
                // Save the key only after the sweep confirms the write.
                if writes == ModuleWritePolicy::Await {
                    self.recent_placed_chunks.write().await.put(chunk_key, ());
                }
                info!(
                    chunk.data_commitment = %data_commitment,
                    chunk.tx_offset = %chunk.tx_offset,
                    "Accepted chunk at every storage placement: no CachedDataRoot"
                );
            }
            // Nothing holds the bytes yet: writes are paused, or another
            // write occupies the placement and may yet fail. No cache row
            // holds the body either. Park a sent body so the header can
            // drain it. The sender should send it again later; this is not
            // a fault of the sender. The replay key stays clear.
            ModuleWriteOutcome::Paused | ModuleWriteOutcome::InFlight => {
                if source == ChunkIngressSource::Sent {
                    self.park_placed_chunk_best_effort(data_commitment, chunk, role)
                        .await;
                }
                return Err(AdvisoryChunkIngressError::Overloaded.into());
            }
            // No cache row holds the body, so data sync cannot fill the skipped
            // module from it. Keep the writes that landed; the caller retries.
            // Park a sent body for the same reason as a paused write.
            ModuleWriteOutcome::PartialWrite => {
                if source == ChunkIngressSource::Sent {
                    self.park_placed_chunk_best_effort(data_commitment, chunk, role)
                        .await;
                }
                return Err(AdvisoryChunkIngressError::PartialWrite.into());
            }
            // The placements already hold the chunk as Data. Do not count it
            // again.
            ModuleWriteOutcome::NothingToWrite => {
                self.recent_placed_chunks.write().await.put(chunk_key, ());
                debug!(
                    chunk.data_commitment = %data_commitment,
                    chunk.tx_offset = %chunk.tx_offset,
                    "Chunk from a storage placement is already stored"
                );
            }
            // The index names the transaction, but this chunk has no offset
            // here. Use the same park as a chunk with no placement at all.
            // A failed park is the caller's error. Do not keep the replay key.
            ModuleWriteOutcome::NoLocalOffset => {
                self.recent_placed_chunks.write().await.pop(&chunk_key);
                if source == ChunkIngressSource::Fetched && role == PendingDrainRole::External {
                    return Err(AdvisoryChunkIngressError::Other(
                        "fetched chunk has no local storage placement".to_string(),
                    )
                    .into());
                }
                return self.park_until_header(data_commitment, chunk, role).await;
            }
            // A placement is not Data yet. No module holds the chunk, and
            // this path has no cache row. The sender retries. Do not keep
            // the replay key. Park a sent body: an HTTP upload gets its reply
            // before ingest and does not retry.
            ModuleWriteOutcome::NotStored => {
                self.recent_placed_chunks.write().await.pop(&chunk_key);
                debug!(
                    chunk.data_commitment = %data_commitment,
                    chunk.tx_offset = %chunk.tx_offset,
                    "Chunk placement is not stored yet"
                );
                if source == ChunkIngressSource::Sent {
                    self.park_placed_chunk_best_effort(data_commitment, chunk, role)
                        .await;
                }
                return Err(AdvisoryChunkIngressError::Overloaded.into());
            }
        }
        if source == ChunkIngressSource::Fetched && role == PendingDrainRole::External {
            return Ok(());
        }
        if source == ChunkIngressSource::Sent {
            self.park_placed_chunk_best_effort(data_commitment, chunk, role)
                .await;
        } else {
            // A drain owns the pending body's only copy. Preserve the park
            // rejection so `finish_pending_drain` restores that body.
            self.park_until_header(data_commitment, chunk, role).await?;
        }
        Ok(())
    }
}

impl ChunkIngressServiceInner {
    /// A placed chunk is already accepted by every local placement, so a full
    /// pending root or an active drain must not turn that module work into an
    /// ingress error. A later send re-attempts the park through the replay key.
    async fn park_placed_chunk_best_effort(
        &self,
        data_commitment: DataCommitment,
        chunk: Arc<UnpackedChunk>,
        role: PendingDrainRole,
    ) {
        if let Err(failure) = self.park_until_header(data_commitment, chunk, role).await {
            debug!(
                chunk.data_commitment = %data_commitment,
                error = ?failure.error,
                "Stored placed chunk could not be parked; a replay may try again"
            );
        }
    }

    /// See [`IngressProofReadinessContext::try_generate_ingress_proof_for_root`].
    pub(crate) fn try_generate_ingress_proof_for_root(
        &self,
        data_commitment: DataCommitment,
    ) -> Result<(), ChunkIngressError> {
        IngressProofReadinessContext::from(self)
            .try_generate_ingress_proof_for_root(data_commitment)
    }

    pub(super) async fn schedule_ingress_proof_readiness_check(
        &self,
        data_commitment: DataCommitment,
    ) {
        self.ingress_proof_readiness_scheduler
            .schedule(&self.ingress_proof_generation_state, data_commitment)
            .await;
    }
}

impl IngressProofReadinessContext {
    /// Checks whether an ingress proof should be generated for the given `data_commitment`
    /// and spawns proof generation if all prerequisites are met:
    /// - the CDR-only prerequisites in [`should_skip_ingress_proof_generation`]
    /// - no fresh covering local proof already exists for a complete unit
    /// - the whole transaction, or an assigned slot range, is held
    fn try_generate_ingress_proof_for_root(
        &self,
        data_commitment: DataCommitment,
    ) -> Result<(), ChunkIngressError> {
        let local_address = self.config.irys_signer().address();
        // Cheap early out before the cache read. The snapshot used below is
        // read again with the tip, so both come from one block-tree view.
        if !self
            .block_tree_read_guard
            .read()
            .canonical_epoch_snapshot()
            .is_staked(local_address)
        {
            return Ok(());
        }

        #[cfg(test)]
        tests::CACHE_ROW_READ_OBSERVER.with(|observer| {
            if let Some(observer) = observer.borrow().as_ref() {
                observer.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        });
        let cached_data_root = self
            .irys_db
            .view_cache_eyre(|read_tx| {
                irys_database::cached_data_root_by_commitment(read_tx, data_commitment)
            })
            .map_err(|_| CriticalChunkIngressError::DatabaseError)?;

        // Early out: no cache row, no header for this commitment
        let Some(cdr) = cached_data_root else {
            return Ok(());
        };

        if should_skip_ingress_proof_generation(&cdr) {
            return Ok(());
        }

        // The commitment fixes the size, so the cached size is final
        let data_size = cdr.data_size;
        let chunk_count = self
            .config
            .data_tree_geometry()
            .chunk_count(data_size)
            .map_err(|error| ChunkIngressError::other_display(error, true))?;

        let (latest_hash, latest_height, latest_timestamp, epoch_snapshot) = {
            let block_tree = self.block_tree_read_guard.read();
            (
                block_tree.get_latest_canonical_entry().block_hash(),
                block_tree.get_latest_canonical_entry().height(),
                block_tree
                    .get_latest_canonical_entry()
                    .header()
                    .timestamp
                    .to_secs(),
                block_tree.canonical_epoch_snapshot(),
            )
        };
        if !epoch_snapshot.is_staked(local_address) {
            return Ok(());
        }
        let mut tx_ids = cdr.txid_set.clone();
        tx_ids.sort_unstable();
        tx_ids.dedup();
        let mut anchor_checked = false;
        for tx_id in tx_ids {
            let canonical_placements =
                match crate::ingress_proof_coverage::resolve_live_canonical_submit_placements(
                    std::slice::from_ref(&tx_id),
                    data_size,
                    latest_hash,
                    latest_height,
                    &self.config,
                    &self.block_tree_read_guard,
                    &self.irys_db,
                    &epoch_snapshot,
                ) {
                    Ok(placements) => placements,
                    Err(error) => {
                        warn!(%tx_id, ?error, "Skipped ingress proof generation for one transaction");
                        continue;
                    }
                };
            if canonical_placements.is_empty() {
                continue;
            }
            let assigned_ranges = crate::ingress_proof_coverage::assigned_slot_ranges_to_prove(
                &self.config,
                latest_timestamp,
                &epoch_snapshot,
                local_address,
                &canonical_placements,
            );

            let stored_proofs = match self
                .irys_db
                .view_cache_eyre(|tx| irys_database::ingress_proofs_by_tx(tx, tx_id))
            {
                Ok(proofs) => proofs,
                Err(error) => {
                    error!(
                        ?data_commitment,
                        %tx_id,
                        ?error,
                        "Database error loading ingress proofs"
                    );
                    continue;
                }
            };
            let anchor_expiry = u64::from(
                self.config
                    .consensus
                    .mempool
                    .ingress_proof_anchor_expiry_depth,
            );
            let minimum_usable_anchor_height = latest_height.saturating_sub(anchor_expiry);
            let mut usable_own_proofs = Vec::new();
            for (_, compact) in stored_proofs {
                if compact.address != local_address {
                    continue;
                }
                let anchor_height = match crate::anchor_validation::get_anchor_height(
                    &self.block_tree_read_guard,
                    &self.irys_db,
                    compact.proof.anchor,
                    true,
                ) {
                    Ok(height) => height,
                    Err(error) => {
                        warn!(%tx_id, ?error, "Skipped unreadable stored ingress proof");
                        continue;
                    }
                };
                if anchor_height.is_some_and(|height| height >= minimum_usable_anchor_height) {
                    usable_own_proofs.push(compact.proof.clone());
                }
            }
            let assigned_units = assigned_ranges
                .iter()
                .map(|range| (range.chunk_start, range.chunk_end))
                .filter(|&(chunk_start, chunk_end)| {
                    !usable_own_proofs.iter().any(|proof| {
                        proof.chunk_start <= chunk_start && proof.chunk_end >= chunk_end
                    })
                })
                .collect::<BTreeSet<_>>();
            let live_submit_modules = crate::ingress_proof_coverage::live_submit_modules(
                &self.storage_modules_guard,
                &epoch_snapshot,
            );

            let mut complete_units = Vec::new();
            for &(chunk_start, chunk_end) in &assigned_units {
                #[cfg(test)]
                self.ingress_proof_generation_state
                    .record_assigned_range_check();
                let held = match held_upload_intervals(
                    &self.irys_db,
                    &live_submit_modules,
                    data_commitment,
                    &canonical_placements,
                    chunk_start,
                    chunk_end,
                ) {
                    Ok(held) => held,
                    Err(error) => {
                        warn!(%tx_id, chunk_start, chunk_end, ?error, "Skipped unreadable held range");
                        continue;
                    }
                };
                if range_is_held(&held, chunk_start, chunk_end) {
                    complete_units.push((chunk_start, chunk_end));
                }
            }

            let whole_unit = (0, chunk_count);
            let own_proof_covers_whole = usable_own_proofs
                .iter()
                .any(|proof| proof.chunk_start == 0 && proof.chunk_end >= chunk_count);
            let assigned_unit_is_whole = assigned_units.contains(&whole_unit);
            if !own_proof_covers_whole && !assigned_unit_is_whole {
                let may_be_complete = match whole_upload_may_be_held(
                    &self.irys_db,
                    &live_submit_modules,
                    data_commitment,
                    &canonical_placements,
                    chunk_count,
                ) {
                    Ok(may_be_complete) => may_be_complete,
                    Err(error) => {
                        warn!(%tx_id, ?error, "Skipped unreadable whole-transaction prefilter");
                        continue;
                    }
                };
                if may_be_complete {
                    #[cfg(test)]
                    self.ingress_proof_generation_state
                        .record_whole_range_check();
                    let held = match held_upload_intervals(
                        &self.irys_db,
                        &live_submit_modules,
                        data_commitment,
                        &canonical_placements,
                        0,
                        chunk_count,
                    ) {
                        Ok(held) => held,
                        Err(error) => {
                            warn!(%tx_id, ?error, "Skipped unreadable whole-transaction range");
                            continue;
                        }
                    };
                    if range_is_held(&held, 0, chunk_count) {
                        complete_units.push((0, chunk_count));
                    }
                }
            }

            if complete_units.is_empty() {
                continue;
            }
            if !anchor_checked {
                anchor_checked = true;
                match super::ingress_proofs::latest_migrated_anchor(
                    &self.block_tree_read_guard,
                    &self.block_index_guard,
                    &self.config,
                ) {
                    Ok(_) => {}
                    Err(error @ IngressProofGenerationError::MigratedAnchorTooOld { .. }) => {
                        debug!(
                            proof.data_commitment = ?data_commitment,
                            %tx_id,
                            "Skipped ingress proof generation: {error}"
                        );
                        return Ok(());
                    }
                    Err(error) => {
                        debug!(
                            proof.data_commitment = ?data_commitment,
                            %tx_id,
                            ?error,
                            "Migrated-anchor precheck failed; deferring to per-unit generation path"
                        );
                    }
                }
            }

            for (chunk_start, chunk_end) in complete_units {
                // Only complete units take a lease. Contention records a recheck
                // so the releasing generator cannot consume the final wake-up.
                let Some(generation_lease) = self
                    .ingress_proof_generation_state
                    .try_acquire_or_record_pending_check(
                        tx_id,
                        data_commitment,
                        chunk_start,
                        chunk_end,
                    )
                else {
                    continue;
                };
                let db = self.irys_db.clone();
                let block_tree_read_guard = self.block_tree_read_guard.clone();
                let block_index_guard = self.block_index_guard.clone();
                let config = self.config.clone();
                let gossip_sender = self.service_senders.gossip_broadcast.clone();
                let retry_sender = self.service_senders.chunk_ingress.clone();
                let generation_state = self.ingress_proof_generation_state.clone();
                let storage_modules = self.storage_modules_guard.clone();
                let expected_root = cdr.data_root;
                let runtime_handle = tokio::runtime::Handle::current();
                let generate = move || match prepare_upload_proof_material(
                    &block_tree_read_guard,
                    &block_index_guard,
                    &db,
                    &config,
                    &storage_modules,
                    tx_id,
                    data_commitment,
                    expected_root,
                    data_size,
                    chunk_start,
                    chunk_end,
                    &generation_state,
                )
                .and_then(|(copied_root, leaves)| {
                    generate_and_store_upload_ingress_proof_from_chunk_roots(
                        &block_tree_read_guard,
                        &block_index_guard,
                        &db,
                        &config,
                        &storage_modules,
                        tx_id,
                        data_commitment,
                        expected_root,
                        data_size,
                        chunk_start,
                        chunk_end,
                        copied_root,
                        leaves,
                        &gossip_sender,
                        generation_lease,
                        || {},
                        || {},
                    )
                }) {
                    Ok(_) => generation_state.clear_retries(tx_id),
                    Err(error) if error.is_benign() => {
                        debug!(proof.data_commitment = ?data_commitment, "Skipped ingress proof generation: {error}");
                    }
                    Err(error) => {
                        warn!(proof.data_commitment = ?data_commitment, "Failed to generate ingress proof: {error}");
                        if let Some(delay) = generation_state.reserve_retry(tx_id) {
                            let retry_state = generation_state.clone();
                            runtime_handle.spawn(async move {
                                tokio::time::sleep(delay).await;
                                retry_state.mark_retry_dispatched(tx_id);
                                if let Err(send_error) = retry_sender.send_traced(
                                    ChunkIngressMessage::TryGenerateProofsForTxs(vec![(
                                        tx_id,
                                        data_commitment,
                                    )]),
                                ) {
                                    retry_state.clear_retries(tx_id);
                                    warn!(
                                        proof.data_commitment = ?data_commitment,
                                        ?send_error,
                                        "Failed to schedule ingress-proof retry"
                                    );
                                }
                            });
                        }
                    }
                };
                if self.generate_inline {
                    generate();
                } else {
                    let _fut = self.exec.clone().spawn_blocking(generate).in_current_span();
                }
            }
        }
        Ok(())
    }
}

fn whole_upload_may_be_held(
    db: &DatabaseProvider,
    modules: &[Arc<StorageModule>],
    data_commitment: DataCommitment,
    placements: &[(u64, u32)],
    chunk_count: u32,
) -> eyre::Result<bool> {
    use irys_database::db::IrysDupCursorExt as _;
    use reth_db::transaction::DbTx as _;
    let cached_count = db.view_cache_eyre(|tx| {
        let mut cursor = tx.inner().cursor_dup_read::<CachedChunksIndex>()?;
        Ok(cursor.dup_count(data_commitment)?.unwrap_or(0))
    })?;
    if cached_count >= chunk_count {
        return Ok(true);
    }
    let module_intervals = crate::ingress_proof_coverage::live_submit_module_intervals(
        modules,
        data_commitment,
        placements,
        0,
        chunk_count,
        None,
    )?;
    let module_count = module_intervals
        .iter()
        .try_fold(0_u32, |count, (start, end)| {
            count.checked_add(end - start).ok_or_else(|| {
                eyre::eyre!("held Submit-module chunk count overflow for {data_commitment}")
            })
        })?;
    Ok(cached_count.saturating_add(module_count) >= chunk_count)
}

/// Ingress failure, and whether the chunk body is already in the cache.
struct IngressFailure {
    error: ChunkIngressError,
    /// True only after `queued_write.committed()` succeeds.
    body_committed: bool,
}

impl From<ChunkIngressError> for IngressFailure {
    fn from(error: ChunkIngressError) -> Self {
        Self {
            error,
            body_committed: false,
        }
    }
}

impl From<CriticalChunkIngressError> for IngressFailure {
    fn from(error: CriticalChunkIngressError) -> Self {
        ChunkIngressError::from(error).into()
    }
}

impl From<AdvisoryChunkIngressError> for IngressFailure {
    fn from(error: AdvisoryChunkIngressError) -> Self {
        ChunkIngressError::from(error).into()
    }
}

/// Reasons why Chunk Ingress might fail
#[derive(Debug, Clone, thiserror::Error)]
pub enum ChunkIngressError {
    #[error("Critical chunk ingress error: {0:?}")]
    Critical(CriticalChunkIngressError),
    #[error("Advisory chunk ingress error: {0:?}")]
    Advisory(AdvisoryChunkIngressError),
}

impl ChunkIngressError {
    pub fn other(err: impl Into<String>, critical: bool) -> Self {
        if critical {
            Self::Critical(CriticalChunkIngressError::Other(err.into()))
        } else {
            Self::Advisory(AdvisoryChunkIngressError::Other(err.into()))
        }
    }

    pub fn other_display(err: impl Display, critical: bool) -> Self {
        if critical {
            Self::Critical(CriticalChunkIngressError::Other(err.to_string()))
        } else {
            Self::Advisory(AdvisoryChunkIngressError::Other(err.to_string()))
        }
    }

    pub fn is_advisory(&self) -> bool {
        matches!(self, Self::Advisory(_))
    }

    pub fn error_type(&self) -> &'static str {
        match self {
            Self::Critical(e) => e.error_type(),
            Self::Advisory(e) => e.error_type(),
        }
    }
}

impl From<CriticalChunkIngressError> for ChunkIngressError {
    fn from(value: CriticalChunkIngressError) -> Self {
        Self::Critical(value)
    }
}

impl From<AdvisoryChunkIngressError> for ChunkIngressError {
    fn from(value: AdvisoryChunkIngressError) -> Self {
        Self::Advisory(value)
    }
}

#[derive(Debug, Clone)]
pub enum CriticalChunkIngressError {
    InvalidProof,
    InvalidChunkSize,
    InvalidDataSize,
    InvalidOffset(String),
    DatabaseError,
    ServiceUninitialized,
    Other(String),
}

impl CriticalChunkIngressError {
    pub fn error_type(&self) -> &'static str {
        match self {
            Self::InvalidProof => "invalid_proof",
            Self::InvalidChunkSize => "invalid_chunk_size",
            Self::InvalidDataSize => "invalid_data_size",
            Self::InvalidOffset(_) => "invalid_offset",
            Self::DatabaseError => "database_error",
            Self::ServiceUninitialized => "service_uninitialized",
            Self::Other(_) => "other",
        }
    }
}

/// Check `chunk` against an anchored `data_commitment` and the `data_size`
/// it binds. Returns the chunk length. Every error is the sender's fault.
pub(crate) fn verify_anchored_chunk(
    geometry: &irys_types::data_tree::Geometry,
    data_commitment: DataCommitment,
    data_size: u64,
    chunk: &UnpackedChunk,
) -> Result<u64, CriticalChunkIngressError> {
    // Validate the data_path/proof for the chunk, linking
    // data_root->chunk_hash
    let _proof_span = info_span!("chunk.validate_proof").entered();

    if data_size == 0 {
        error!(
            "Error: {:?}. Invalid data_size for data_root: {:?}. got 0 bytes",
            CriticalChunkIngressError::InvalidDataSize,
            chunk.data_root,
        );
        return Err(CriticalChunkIngressError::InvalidDataSize);
    }

    let validation_start = Instant::now();
    let chunk_len = u64::try_from(chunk.bytes.len())
        .map_err(|_| CriticalChunkIngressError::InvalidChunkSize)?;
    if let Err(error) = verify_data_chunk(
        geometry,
        data_commitment,
        data_size,
        chunk.tx_offset,
        &chunk.bytes.0,
        &chunk.data_path.0,
    ) {
        warn!(
            %error,
            chunk.tx_offset = %chunk.tx_offset,
            chunk_len,
            "Chunk failed verification"
        );
        return Err(ingest_error_for_verify_failure(error));
    }

    record_validation_duration(validation_start.elapsed_ms());
    Ok(chunk_len)
}

/// Ingest error for a chunk that fails [`verify_data_chunk`]. Each result is
/// a permanent reject of invalid peer data.
fn ingest_error_for_verify_failure(error: VerifyError) -> CriticalChunkIngressError {
    match error {
        VerifyError::Size(SizeError::DataSizeOutOfRange { .. }) => {
            CriticalChunkIngressError::InvalidDataSize
        }
        VerifyError::Size(error) => CriticalChunkIngressError::InvalidOffset(error.to_string()),
        VerifyError::InvalidChunkLength { .. } => CriticalChunkIngressError::InvalidChunkSize,
        _ => CriticalChunkIngressError::InvalidProof,
    }
}

#[derive(Debug, Clone)]
pub enum AdvisoryChunkIngressError {
    PreHeaderOversizedBytes,
    PreHeaderOversizedDataPath,
    /// The path is within the config cap and is not a chunk-path length.
    PreHeaderMalformedDataPath,
    PreHeaderOffsetExceedsCap,
    PreHeaderInvalidOffset(String),
    /// Service is at capacity and cannot accept the chunk right now. Caller
    /// should retry later. Distinct from a network failure: the peer is fine,
    /// the receiver is just saturated.
    Overloaded,
    /// Some modules stored the chunk; a module whose offsets could not be
    /// resolved did not. Retry later.
    PartialWrite,
    Other(String),
}

impl AdvisoryChunkIngressError {
    pub fn error_type(&self) -> &'static str {
        match self {
            Self::PreHeaderOversizedBytes => "pre_header_oversized_bytes",
            Self::PreHeaderOversizedDataPath => "pre_header_oversized_data_path",
            Self::PreHeaderMalformedDataPath => "pre_header_malformed_data_path",
            Self::PreHeaderOffsetExceedsCap => "pre_header_offset_exceeds_cap",
            Self::PreHeaderInvalidOffset(_) => "pre_header_invalid_offset",
            Self::Overloaded => "overloaded",
            Self::PartialWrite => "partial_write",
            Self::Other(_) => "other",
        }
    }
}

pub(super) fn held_upload_intervals(
    db: &DatabaseProvider,
    modules: &[Arc<StorageModule>],
    data_commitment: DataCommitment,
    placements: &[(u64, u32)],
    chunk_start: u32,
    chunk_end: u32,
) -> eyre::Result<Vec<(u32, u32)>> {
    let mut intervals = crate::ingress_proof_coverage::live_submit_module_intervals(
        modules,
        data_commitment,
        placements,
        chunk_start,
        chunk_end,
        None,
    )?;
    let offsets = db.view_cache_eyre(|tx| {
        let mut cursor = tx.cursor_dup_read::<CachedChunksIndex>()?;
        let mut walker = cursor.walk_dup(Some(data_commitment), Some(chunk_start))?;
        let mut offsets = Vec::new();
        while let Some((walked, entry)) = walker.next().transpose()? {
            if walked != data_commitment {
                break;
            }
            let offset = u32::from(entry.index);
            if offset >= chunk_end {
                break;
            }
            offsets.push(offset);
        }
        Ok(offsets)
    })?;
    let mut run_start = None;
    let mut previous = None;
    for offset in offsets {
        if previous.is_some_and(|previous| offset != previous + 1) {
            intervals.push((
                run_start.take().expect("held run has a start"),
                previous.expect("held run has an end") + 1,
            ));
        }
        run_start.get_or_insert(offset);
        previous = Some(offset);
    }
    if let (Some(start), Some(end)) = (run_start, previous) {
        intervals.push((start, end + 1));
    }
    intervals.sort_unstable();
    let mut merged: Vec<(u32, u32)> = Vec::new();
    for (start, end) in intervals {
        if let Some(last) = merged.last_mut()
            && start <= last.1
        {
            last.1 = last.1.max(end);
        } else {
            merged.push((start, end));
        }
    }
    Ok(merged)
}

pub(crate) fn precompute_ingress_proof_anchor_heights(
    db: &DatabaseProvider,
    tx_id: H256,
    address: irys_types::IrysAddress,
    incoming_anchor: H256,
    incoming_anchor_height: Option<u64>,
    anchor_height: impl Fn(H256) -> eyre::Result<Option<u64>>,
) -> eyre::Result<(BTreeSet<H256>, BTreeMap<H256, Option<u64>>)> {
    // The cache view is intentionally separate from the later write transaction.
    let stored_anchors = db.view_cache_eyre(|tx| {
        Ok(
            irys_database::ingress_proofs_by_tx_signer(tx, tx_id, address)?
                .into_iter()
                .map(|compact| compact.proof.anchor)
                .collect::<BTreeSet<_>>(),
        )
    })?;
    let mut heights = BTreeMap::from([(incoming_anchor, incoming_anchor_height)]);
    for &anchor in &stored_anchors {
        if let std::collections::btree_map::Entry::Vacant(entry) = heights.entry(anchor) {
            entry.insert(anchor_height(anchor)?);
        }
    }
    Ok((stored_anchors, heights))
}

const INGRESS_PROOF_STORE_RETRIES: usize = 3;

pub(crate) fn store_ingress_proof_with_retry<T>(
    db: &DatabaseProvider,
    tx_id: H256,
    address: irys_types::IrysAddress,
    incoming_anchor: H256,
    incoming_anchor_height: Option<u64>,
    anchor_height: impl Fn(H256) -> eyre::Result<Option<u64>>,
    store: impl FnMut(
        &irys_database::scoped_tx::ScopedTxMut<irys_database::scoped_tx::Cache>,
        &BTreeMap<H256, Option<u64>>,
    ) -> eyre::Result<T>,
) -> eyre::Result<T> {
    store_ingress_proof_with_pre_write(
        db,
        tx_id,
        address,
        incoming_anchor,
        incoming_anchor_height,
        anchor_height,
        || Ok(()),
        store,
    )
}

/// Same retry as [`store_ingress_proof_with_retry`]. `before_write` runs after
/// the anchor snapshot and before each cache write opens.
///
/// A signing caller samples the canonical tip there. The write then checks the
/// signing floor against that height and does not take the block-tree lock.
#[expect(
    clippy::too_many_arguments,
    reason = "the pre-write step samples state that the open cache write must not lock"
)]
pub(crate) fn store_ingress_proof_with_pre_write<T>(
    db: &DatabaseProvider,
    tx_id: H256,
    address: irys_types::IrysAddress,
    incoming_anchor: H256,
    incoming_anchor_height: Option<u64>,
    anchor_height: impl Fn(H256) -> eyre::Result<Option<u64>>,
    mut before_write: impl FnMut() -> eyre::Result<()>,
    mut store: impl FnMut(
        &irys_database::scoped_tx::ScopedTxMut<irys_database::scoped_tx::Cache>,
        &BTreeMap<H256, Option<u64>>,
    ) -> eyre::Result<T>,
) -> eyre::Result<T> {
    for _ in 0..=INGRESS_PROOF_STORE_RETRIES {
        let (stored_anchors, anchor_heights) = precompute_ingress_proof_anchor_heights(
            db,
            tx_id,
            address,
            incoming_anchor,
            incoming_anchor_height,
            &anchor_height,
        )?;
        before_write()?;
        let outcome = db.update_cache_eyre(|tx| {
            // MDBX serializes writers, so a missing anchor was committed after the snapshot.
            let mut cursor = tx.cursor_dup_read::<IngressProofs>()?;
            let walker = cursor.walk_dup(
                Some(tx_id),
                Some(IngressProofSubKey {
                    address,
                    chunk_start: 0,
                }),
            )?;
            for entry in walker {
                let (_, compact) = entry?;
                if compact.address != address {
                    break;
                }
                if !stored_anchors.contains(&compact.proof.anchor) {
                    return Ok(None);
                }
            }
            store(tx, &anchor_heights).map(Some)
        })?;
        if let Some(outcome) = outcome {
            return Ok(outcome);
        }
    }
    eyre::bail!("ingress proof store raced with concurrent writes after 3 retries")
}

fn is_migrated_anchor_lag(error: &eyre::Report) -> bool {
    error
        .downcast_ref::<IngressProofGenerationError>()
        .is_some_and(|error| {
            matches!(
                error,
                IngressProofGenerationError::MigratedAnchorTooOld { .. }
            )
        })
}

fn range_is_held(intervals: &[(u32, u32)], chunk_start: u32, chunk_end: u32) -> bool {
    intervals
        .iter()
        .any(|&(start, end)| start <= chunk_start && end >= chunk_end)
}

#[expect(clippy::too_many_arguments)]
pub(super) fn revalidate_upload_range(
    block_tree: &irys_domain::BlockTreeReadGuard,
    db: &DatabaseProvider,
    config: &irys_types::Config,
    storage_modules: &StorageModulesReadGuard,
    tx_id: H256,
    data_commitment: DataCommitment,
    expected_root: irys_types::DataRoot,
    data_size: u64,
    chunk_start: u32,
    chunk_end: u32,
) -> Result<(Vec<Arc<StorageModule>>, Vec<(u64, u32)>, H256, u64), IngressProofGenerationError> {
    let cached = db
        .view_cache_eyre(|tx| Ok(tx.get::<CachedDataRoots>(data_commitment)?))
        .map_err(|error| IngressProofGenerationError::GenerationFailed(error.to_string()))?
        .ok_or(IngressProofGenerationError::DataRootUnavailable)?;
    if !cached.txid_set.contains(&tx_id)
        || cached.data_root != expected_root
        || cached.data_size != data_size
    {
        return Err(IngressProofGenerationError::DataRootUnavailable);
    }
    let (latest_hash, latest_height, snapshot) = {
        let tree = block_tree.read();
        let latest = tree.get_latest_canonical_entry();
        (
            latest.block_hash(),
            latest.height(),
            tree.canonical_epoch_snapshot(),
        )
    };
    let placements = crate::ingress_proof_coverage::resolve_live_canonical_submit_placements(
        &[tx_id],
        data_size,
        latest_hash,
        latest_height,
        config,
        block_tree,
        db,
        &snapshot,
    )
    .map_err(|error| IngressProofGenerationError::GenerationFailed(error.to_string()))?;
    if placements.is_empty() {
        return Err(IngressProofGenerationError::DataRootUnavailable);
    }
    if !snapshot.is_staked(config.irys_signer().address()) {
        return Err(IngressProofGenerationError::NodeNotStaked);
    }
    let modules = crate::ingress_proof_coverage::live_submit_modules(storage_modules, &snapshot);
    let intervals = held_upload_intervals(
        db,
        &modules,
        data_commitment,
        &placements,
        chunk_start,
        chunk_end,
    )
    .map_err(|error| IngressProofGenerationError::GenerationFailed(error.to_string()))?;
    if !range_is_held(&intervals, chunk_start, chunk_end) {
        return Err(IngressProofGenerationError::IncompleteLeaves);
    }
    Ok((modules, placements, latest_hash, latest_height))
}

fn reject_fresh_upload_proof(
    block_tree: &irys_domain::BlockTreeReadGuard,
    db: &DatabaseProvider,
    config: &irys_types::Config,
    tx_id: H256,
    chunk_start: u32,
    chunk_end: u32,
    latest_height: u64,
) -> Result<(), IngressProofGenerationError> {
    let expiry = u64::from(config.consensus.mempool.ingress_proof_anchor_expiry_depth);
    let own = db
        .view_cache_eyre(|tx| {
            irys_database::ingress_proofs_by_tx_signer(tx, tx_id, config.irys_signer().address())
        })
        .map_err(|error| IngressProofGenerationError::GenerationFailed(error.to_string()))?;
    for compact in own {
        if compact.proof.chunk_start <= chunk_start && compact.proof.chunk_end >= chunk_end {
            let anchor_height = crate::anchor_validation::get_anchor_height(
                block_tree,
                db,
                compact.proof.anchor,
                true,
            )
            .map_err(|error| IngressProofGenerationError::GenerationFailed(error.to_string()))?;
            if anchor_height.is_some_and(|height| height >= latest_height.saturating_sub(expiry)) {
                return Err(IngressProofGenerationError::AlreadyGenerating);
            }
        }
    }
    Ok(())
}

fn reusable_upload_ingress_root(
    generation_state: &super::ingress_proofs::IngressProofGenerationState,
    db: &DatabaseProvider,
    tx_id: H256,
    data_commitment: DataCommitment,
    signer: irys_types::IrysAddress,
    expected_root: irys_types::DataRoot,
    data_size: u64,
    chunk_start: u32,
    chunk_end: u32,
) -> eyre::Result<Option<irys_types::IngressRoot>> {
    if let Some(root) = generation_state.finished_ingress_root(
        tx_id,
        data_commitment,
        expected_root,
        data_size,
        chunk_start,
        chunk_end,
    ) {
        return Ok(Some(root));
    }
    db.view_cache_eyre(|tx| {
        let Some(cached) = tx.get::<CachedDataRoots>(data_commitment)? else {
            return Ok(None);
        };
        if !cached.txid_set.contains(&tx_id)
            || cached.data_root != expected_root
            || cached.data_size != data_size
        {
            return Ok(None);
        }
        let mut tx_ids = cached.txid_set;
        tx_ids.sort_unstable();
        tx_ids.dedup();
        for source_tx_id in tx_ids {
            if source_tx_id == tx_id {
                continue;
            }
            for compact in irys_database::ingress_proofs_by_tx_signer(tx, source_tx_id, signer)? {
                let source = &compact.proof;
                if source.data_root == expected_root
                    && source.data_size == data_size
                    && source.chunk_start == chunk_start
                    && source.chunk_end == chunk_end
                {
                    return Ok(Some(source.ingress_root));
                }
            }
        }
        Ok(None)
    })
}

fn upload_proof_leaves(
    copied_root: Option<irys_types::IngressRoot>,
    load: impl FnOnce() -> Result<Vec<H256>, IngressProofGenerationError>,
) -> Result<Vec<H256>, IngressProofGenerationError> {
    if copied_root.is_some() {
        Ok(Vec::new())
    } else {
        load()
    }
}

#[expect(clippy::too_many_arguments)]
fn prepare_upload_proof_material(
    block_tree: &irys_domain::BlockTreeReadGuard,
    block_index: &irys_domain::BlockIndexReadGuard,
    db: &DatabaseProvider,
    config: &irys_types::Config,
    storage_modules: &StorageModulesReadGuard,
    tx_id: H256,
    data_commitment: DataCommitment,
    expected_root: irys_types::DataRoot,
    data_size: u64,
    chunk_start: u32,
    chunk_end: u32,
    generation_state: &super::ingress_proofs::IngressProofGenerationState,
) -> Result<(Option<irys_types::IngressRoot>, Vec<H256>), IngressProofGenerationError> {
    let (modules, placements, _, latest_height) = revalidate_upload_range(
        block_tree,
        db,
        config,
        storage_modules,
        tx_id,
        data_commitment,
        expected_root,
        data_size,
        chunk_start,
        chunk_end,
    )?;
    reject_fresh_upload_proof(
        block_tree,
        db,
        config,
        tx_id,
        chunk_start,
        chunk_end,
        latest_height,
    )?;
    let copied_root = reusable_upload_ingress_root(
        generation_state,
        db,
        tx_id,
        data_commitment,
        config.irys_signer().address(),
        expected_root,
        data_size,
        chunk_start,
        chunk_end,
    )
    .map_err(|error| IngressProofGenerationError::GenerationFailed(error.to_string()))?;
    // Index lag makes the anchor unusable. Do not read leaves for that attempt.
    super::ingress_proofs::latest_migrated_anchor(block_tree, block_index, config)?;
    let leaves = upload_proof_leaves(copied_root, || {
        let roots = crate::ingress_proof_coverage::held_ingress_chunk_roots(
            db,
            &modules,
            data_commitment,
            data_size,
            config.irys_signer().address(),
            &placements,
            &config.data_tree_geometry(),
            &[(chunk_start, chunk_end)],
        )
        .map_err(|error| IngressProofGenerationError::GenerationFailed(error.to_string()))?;
        let leaves = (chunk_start..chunk_end)
            .map(|offset| roots.get(&offset).copied())
            .collect::<Option<Vec<_>>>()
            .ok_or(IngressProofGenerationError::IncompleteLeaves)?;
        Ok(leaves)
    })?;
    Ok((copied_root, leaves))
}

fn cache_holds_upload_offsets_not_in_modules(
    tx: &irys_database::scoped_tx::ScopedTxMut<irys_database::scoped_tx::Cache>,
    data_commitment: DataCommitment,
    module_intervals: &[(u32, u32)],
    chunk_start: u32,
    chunk_end: u32,
) -> eyre::Result<bool> {
    let mut cursor = tx.cursor_dup_read::<CachedChunksIndex>()?;
    for offset in chunk_start..chunk_end {
        if range_is_held(module_intervals, offset, offset + 1) {
            continue;
        }
        let present = cursor
            .seek_by_key_subkey(data_commitment, offset)?
            .is_some_and(|entry| u32::from(entry.index) == offset);
        if !present {
            return Ok(false);
        }
    }
    Ok(true)
}

#[expect(clippy::too_many_arguments)]
fn generate_and_store_upload_ingress_proof_from_chunk_roots(
    block_tree: &irys_domain::BlockTreeReadGuard,
    block_index: &irys_domain::BlockIndexReadGuard,
    db: &DatabaseProvider,
    config: &irys_types::Config,
    storage_modules: &StorageModulesReadGuard,
    tx_id: H256,
    data_commitment: DataCommitment,
    expected_root: irys_types::DataRoot,
    data_size: u64,
    chunk_start: u32,
    chunk_end: u32,
    copied_root: Option<irys_types::IngressRoot>,
    chunk_roots: Vec<H256>,
    gossip_sender: &tokio::sync::mpsc::UnboundedSender<
        irys_types::Traced<GossipBroadcastMessageV2>,
    >,
    generation_lease: super::ingress_proofs::IngressProofGenerationLease,
    after_fold: impl FnOnce(),
    after_revalidation: impl FnOnce(),
) -> Result<(IngressProof, irys_database::StoreOutcome), IngressProofGenerationError> {
    generate_and_store_ingress_proof_from_chunk_roots(
        block_tree,
        block_index,
        db,
        config,
        tx_id,
        data_commitment,
        chunk_start,
        chunk_end,
        None,
        copied_root,
        chunk_roots,
        gossip_sender,
        generation_lease,
        after_fold,
        || {
            let (modules, placements, _tip_hash, tip_height) = revalidate_upload_range(
                block_tree,
                db,
                config,
                storage_modules,
                tx_id,
                data_commitment,
                expected_root,
                data_size,
                chunk_start,
                chunk_end,
            )?;
            reject_fresh_upload_proof(
                block_tree,
                db,
                config,
                tx_id,
                chunk_start,
                chunk_end,
                tip_height,
            )?;
            let module_intervals = crate::ingress_proof_coverage::live_submit_module_intervals(
                &modules,
                data_commitment,
                &placements,
                chunk_start,
                chunk_end,
                None,
            )
            .map_err(|error| IngressProofGenerationError::GenerationFailed(error.to_string()))?;
            after_revalidation();
            // This tip tightens the store floor. The sign step reads the index again.
            Ok((tip_height, module_intervals))
        },
        |tx, module_intervals| {
            // Module-held chunks are checked at the final revalidation only.
            if !cache_holds_upload_offsets_not_in_modules(
                tx,
                data_commitment,
                module_intervals,
                chunk_start,
                chunk_end,
            )? {
                return Err(IngressProofGenerationError::IncompleteLeaves.into());
            }
            // A visible own proof means its bytes were held when prune could first see it.
            Ok(())
        },
    )
}

/// Generates an ingress proof for a specific `data_commitment` from its ordered,
/// persisted compact leaves. Cached chunk bodies are not read on this path.
#[must_use = "the generated ingress proof should be used or stored"]
pub fn generate_ingress_proof(
    block_tree: &irys_domain::BlockTreeReadGuard,
    block_index: &irys_domain::BlockIndexReadGuard,
    db: DatabaseProvider,
    config: &irys_types::Config,
    tx_id: H256,
    data_commitment: DataCommitment,
    chunk_roots: Vec<H256>,
    copied_root: Option<irys_types::IngressRoot>,
    chunk_start: u32,
    chunk_end: u32,
    signer: IrysSigner,
    chain_id: ChainId,
    anchor_hint: Option<H256>,
    anchor_expiry_depth: u64,
    anchor_height: impl Fn(H256) -> eyre::Result<Option<u64>>,
    after_fold: impl FnOnce(),
    signing_snapshot: impl FnOnce() -> eyre::Result<u64>,
) -> eyre::Result<(IngressProof, irys_database::StoreOutcome)> {
    let generation_state = super::ingress_proofs::IngressProofGenerationState::default();
    generate_ingress_proof_with_store_check(
        block_tree,
        block_index,
        db,
        config,
        &generation_state,
        tx_id,
        data_commitment,
        chunk_roots,
        copied_root,
        chunk_start,
        chunk_end,
        signer,
        chain_id,
        anchor_hint,
        anchor_expiry_depth,
        anchor_height,
        after_fold,
        || signing_snapshot().map(|tip_height| (tip_height, ())),
        |_, ()| Ok(()),
    )
}

#[expect(clippy::too_many_arguments)]
pub(super) fn generate_ingress_proof_with_store_check<S>(
    block_tree: &irys_domain::BlockTreeReadGuard,
    block_index: &irys_domain::BlockIndexReadGuard,
    db: DatabaseProvider,
    config: &irys_types::Config,
    generation_state: &super::ingress_proofs::IngressProofGenerationState,
    tx_id: H256,
    data_commitment: DataCommitment,
    chunk_roots: Vec<H256>,
    copied_root: Option<irys_types::IngressRoot>,
    chunk_start: u32,
    chunk_end: u32,
    signer: IrysSigner,
    chain_id: ChainId,
    anchor_hint: Option<H256>,
    anchor_expiry_depth: u64,
    anchor_height: impl Fn(H256) -> eyre::Result<Option<u64>>,
    after_fold: impl FnOnce(),
    signing_snapshot: impl FnOnce() -> eyre::Result<(u64, S)>,
    mut store_check: impl FnMut(
        &irys_database::scoped_tx::ScopedTxMut<irys_database::scoped_tx::Cache>,
        &S,
    ) -> eyre::Result<()>,
) -> eyre::Result<(IngressProof, irys_database::StoreOutcome)> {
    let cached_data_root = db
        .view_cache_eyre(|read_tx| {
            irys_database::cached_data_root_by_commitment(read_tx, data_commitment)
        })?
        .ok_or_else(|| eyre::eyre!("Data commitment {data_commitment} is not cached"))?;
    let geometry = signer.data_tree_geometry;
    eyre::ensure!(
        chunk_start < chunk_end && chunk_end <= geometry.chunk_count(cached_data_root.data_size)?,
        "invalid ingress proof range [{chunk_start}, {chunk_end})"
    );
    // Index lag before the fold reads no leaves. The sign step reads the index again.
    match anchor_hint {
        Some(hint) => {
            let height = anchor_height(hint)?
                .ok_or_else(|| eyre::eyre!("unable to resolve ingress proof anchor {hint}"))?;
            let live_tip =
                super::ingress_proofs::live_tip_height(block_tree).map_err(eyre::Report::new)?;
            super::ingress_proofs::select_migrated_anchor(live_tip, height, hint, config)
                .map_err(eyre::Report::new)?;
        }
        None => {
            super::ingress_proofs::latest_migrated_anchor(block_tree, block_index, config)
                .map_err(eyre::Report::new)?;
        }
    }
    let ingress_root = if let Some(root) = copied_root {
        root
    } else {
        eyre::ensure!(
            chunk_roots.len() == usize::try_from(chunk_end - chunk_start)?,
            "ingress proof range has an incomplete chunk-root sequence"
        );
        let mut builder = irys_data_tree::IngressTreeBuilder::new(
            geometry,
            data_commitment.into(),
            cached_data_root.data_size,
            signer.address().0.0,
            chunk_start,
            chunk_end,
        )?;
        for (offset, root) in (chunk_start..chunk_end).zip(chunk_roots) {
            builder.push_signer_chunk_root(
                root.0.into(),
                geometry.chunk_len(cached_data_root.data_size, offset)?,
            )?;
        }
        builder.finish()?.into()
    };
    after_fold();
    let (tip_height, signing_snapshot) = signing_snapshot()?;
    // A later tip sample inside the write can raise this floor again.
    let minimum_tip = block_tree
        .latest_canonical_block_height()
        .unwrap_or(tip_height)
        .max(tip_height);
    let data_root = cached_data_root.data_root;
    let data_size = cached_data_root.data_size;
    let remember_root = |root| {
        generation_state.remember_finished_ingress_root(
            tx_id,
            data_commitment,
            data_root,
            data_size,
            chunk_start,
            chunk_end,
            root,
        );
    };
    // The ingress root does not include the anchor. Sign with the index anchor from this read.
    let (new_anchor_height, anchor) = match anchor_hint {
        Some(hint) => {
            let height = anchor_height(hint)?
                .ok_or_else(|| eyre::eyre!("unable to resolve ingress proof anchor {hint}"))?;
            match super::ingress_proofs::select_migrated_anchor(minimum_tip, height, hint, config) {
                Ok(anchor) => (height, anchor),
                Err(error @ IngressProofGenerationError::MigratedAnchorTooOld { .. }) => {
                    remember_root(ingress_root);
                    return Err(eyre::Report::new(error));
                }
                Err(error) => return Err(eyre::Report::new(error)),
            }
        }
        None => {
            match super::ingress_proofs::latest_migrated_anchor(block_tree, block_index, config) {
                Ok(anchor) => anchor,
                Err(error @ IngressProofGenerationError::MigratedAnchorTooOld { .. }) => {
                    remember_root(ingress_root);
                    return Err(eyre::Report::new(error));
                }
                Err(error) => return Err(eyre::Report::new(error)),
            }
        }
    };
    let proof = irys_types::ingress::generate_ingress_proof_from_root(
        &signer,
        tx_id,
        data_root,
        data_size,
        chunk_start,
        chunk_end,
        ingress_root,
        chain_id,
        anchor,
    )?;

    info!(
        "generated ingress proof {} for data commitment {}",
        &proof.ingress_root, &data_commitment
    );
    let store_tip_height = std::cell::Cell::new(None);
    let store_outcome = match store_ingress_proof_with_pre_write(
        &db,
        tx_id,
        signer.address(),
        anchor,
        Some(new_anchor_height),
        &anchor_height,
        || {
            // Sample the tip before the cache write. The check below is arithmetic.
            #[cfg(test)]
            super::ingress_proofs::invoke_store_tip_sample_hook();
            store_tip_height.set(Some(
                super::ingress_proofs::live_tip_height(block_tree).map_err(eyre::Report::new)?,
            ));
            Ok(())
        },
        |rw_tx, anchor_heights| {
            store_check(rw_tx, &signing_snapshot)?;
            let sampled_tip = store_tip_height
                .get()
                .expect("signing tip is sampled before the cache write");
            super::ingress_proofs::select_migrated_anchor(
                sampled_tip,
                new_anchor_height,
                anchor,
                config,
            )
            .map_err(eyre::Report::new)?;
            let minimum = crate::tx_selector::helpers::min_ingress_proof_anchor_height(
                sampled_tip.max(minimum_tip).saturating_add(1),
                config,
            );
            irys_database::store_ingress_proof_checked(
                rw_tx,
                &proof,
                &signer,
                &geometry,
                Some(new_anchor_height),
                minimum,
                anchor_expiry_depth / 2,
                |stored_anchor| Ok(anchor_heights.get(&stored_anchor).copied().flatten()),
            )
        },
    ) {
        Ok(outcome) => {
            generation_state.forget_finished_ingress_root(tx_id, chunk_start, chunk_end);
            outcome
        }
        Err(error) if is_migrated_anchor_lag(&error) => {
            remember_root(proof.ingress_root);
            return Err(error);
        }
        Err(error) => return Err(error),
    };
    if matches!(
        store_outcome,
        irys_database::StoreOutcome::Stored | irys_database::StoreOutcome::Replaced
    ) {
        super::ingress_proofs::reject_if_stored_anchor_misses_live_signing_floor(
            block_tree,
            config,
            new_anchor_height,
            proof.anchor,
        )
        .map_err(eyre::Report::new)?;
    }

    Ok((proof, store_outcome))
}

/// Wait before redraining a data commitment after a pre-commit error or a chunk
/// that arrived while the root was draining. One delay keeps a persistent
/// miss from spinning the control plane.
const PENDING_DRAIN_RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(1);

/// Schedule one `ProcessPendingChunks` after `PENDING_DRAIN_RETRY_DELAY`.
pub(super) fn schedule_pending_drain_retry(
    senders: crate::services::ServiceSenders,
    data_commitment: DataCommitment,
) {
    tokio::spawn(async move {
        tokio::time::sleep(PENDING_DRAIN_RETRY_DELAY).await;
        if let Err(error) = senders
            .chunk_ingress
            .send_traced(ChunkIngressMessage::ProcessPendingChunks(data_commitment))
        {
            warn!(
                chunk.data_commitment = %data_commitment,
                ?error,
                "Failed to schedule ProcessPendingChunks after putting a drained chunk back"
            );
        }
    });
}

/// External ingress may park during a drain. The drain's own re-ingest must not:
/// the restore puts those chunks back without evicting a sibling.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PendingDrainRole {
    External,
    Own,
}

#[cfg(test)]
mod tests {
    thread_local! {
        /// Storage module ids whose placement read on the no-row path fails.
        pub(super) static PLACEMENT_READ_FAULT_MODULES: std::cell::RefCell<Vec<usize>> =
            const { std::cell::RefCell::new(Vec::new()) };
        /// Optional counter incremented before each storage-module placement read.
        pub(super) static PLACEMENT_READ_OBSERVER: std::cell::RefCell<Option<
            std::sync::Arc<std::sync::atomic::AtomicUsize>
        >> = const { std::cell::RefCell::new(None) };
        /// Optional counter incremented before each storage-module write attempt.
        pub(super) static MODULE_WRITE_OBSERVER: std::cell::RefCell<Option<
            std::sync::Arc<std::sync::atomic::AtomicUsize>
        >> = const { std::cell::RefCell::new(None) };
        /// Optional counter incremented before each cached-data-commitment row read.
        pub(super) static CACHE_ROW_READ_OBSERVER: std::cell::RefCell<Option<
            std::sync::Arc<std::sync::atomic::AtomicUsize>
        >> = const { std::cell::RefCell::new(None) };
    }

    /// Parks a chunk under its own commitment, the way ingress does.
    trait ParkUnderCommitment {
        fn park(&mut self, chunk: UnpackedChunk);
    }

    impl ParkUnderCommitment for super::super::pending_chunks::PriorityPendingChunks {
        fn park(&mut self, chunk: UnpackedChunk) {
            let data_commitment = chunk.data_commitment(&irys_types::data_tree::Geometry::TESTING);
            self.put(data_commitment, chunk);
        }
    }

    use super::*;
    use irys_database::db_cache::{CachedDataRoot, CachedIngressChunkRootKey};
    use irys_database::tables::{
        CachedChunks, CachedChunksIndex, CachedDataRoots, CachedIngressChunkRoots,
    };
    use irys_database::{DatabaseProviderTestExt as _, complete_ingress_chunk_roots};
    use irys_types::TxChunkOffset;
    use irys_types::UnixTimestamp;
    use irys_types::{Base64, DataLedger, DataRoot, SealedBlock};

    fn readiness_test_commitment(index: usize) -> DataCommitment {
        let mut bytes = [0_u8; 32];
        bytes[..8].copy_from_slice(
            &u64::try_from(index + 1)
                .expect("test commitment index fits in u64")
                .to_be_bytes(),
        );
        DataCommitment(H256::from(bytes))
    }

    fn spawn_test_readiness_workers(
        scheduler: &IngressProofReadinessScheduler,
        generation_state: &super::super::IngressProofGenerationState,
        check: &IngressProofReadinessCheck,
    ) {
        for _ in 0..INGRESS_PROOF_READINESS_WORKERS {
            tokio::spawn(run_ingress_proof_readiness_worker(
                scheduler.clone(),
                generation_state.clone(),
                reth::tasks::TaskExecutor::test(),
                Arc::clone(check),
            ));
        }
    }

    struct ReadinessWorkerCleanup<F: Fn()> {
        scheduler: IngressProofReadinessScheduler,
        release_workers: F,
    }

    impl<F: Fn()> ReadinessWorkerCleanup<F> {
        fn new(scheduler: IngressProofReadinessScheduler, release_workers: F) -> Self {
            Self {
                scheduler,
                release_workers,
            }
        }
    }

    impl<F: Fn()> Drop for ReadinessWorkerCleanup<F> {
        fn drop(&mut self) {
            self.scheduler.shutdown();
            (self.release_workers)();
        }
    }

    #[tokio::test]
    async fn confirmed_transactions_schedule_one_readiness_check_per_commitment() -> eyre::Result<()>
    {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("confirmed-readiness-scheduling")
            .build();
        let (mut inner, _receivers, data_commitment) = hot_generation_promotion_fixture(
            &tmp,
            false,
            true,
            1,
            &[],
            DataRoot(H256::random()),
            64,
            &[],
        )?;
        inner.ingress_proof_readiness_scheduler.shutdown();
        inner.ingress_proof_readiness_scheduler = IngressProofReadinessScheduler::new();
        let cache_row_reads = Arc::new(AtomicUsize::new(0));
        CACHE_ROW_READ_OBSERVER.with(|observer| {
            *observer.borrow_mut() = Some(Arc::clone(&cache_row_reads));
        });

        inner
            .handle_message(ChunkIngressMessage::TryGenerateProofsForTxs(vec![
                (H256::random(), data_commitment),
                (H256::random(), data_commitment),
            ]))
            .await;

        CACHE_ROW_READ_OBSERVER.with(|observer| *observer.borrow_mut() = None);
        assert_eq!(
            cache_row_reads.load(Ordering::Relaxed),
            0,
            "the message handler must not run a readiness check inline"
        );
        let pending = inner
            .ingress_proof_readiness_scheduler
            .pending
            .lock()
            .expect("readiness pending set lock poisoned");
        assert_eq!(pending.len(), 1);
        assert!(pending.contains(&data_commitment));
        drop(pending);
        inner.ingress_proof_readiness_scheduler.shutdown();
        Ok(())
    }

    #[test]
    fn unstaked_readiness_check_returns_before_cache_row_read() -> eyre::Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("unstaked-readiness-cache-read")
            .build();
        let (inner, _receivers) = test_ingress_inner(&tmp, 8, 8);
        let cache_row_reads = Arc::new(AtomicUsize::new(0));
        CACHE_ROW_READ_OBSERVER.with(|observer| {
            *observer.borrow_mut() = Some(Arc::clone(&cache_row_reads));
        });

        inner.try_generate_ingress_proof_for_root(readiness_test_commitment(0))?;

        CACHE_ROW_READ_OBSERVER.with(|observer| *observer.borrow_mut() = None);
        assert_eq!(cache_row_reads.load(Ordering::Relaxed), 0);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ingress_proof_readiness_workers_check_every_commitment_with_bounded_concurrency() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        const COMMITMENT_COUNT: usize = INGRESS_PROOF_READINESS_WORKERS + 3;
        let scheduler = IngressProofReadinessScheduler::new();
        let generation_state = super::super::IngressProofGenerationState::default();
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel();
        let (finished_tx, mut finished_rx) = tokio::sync::mpsc::unbounded_channel();
        let check: IngressProofReadinessCheck = Arc::new({
            let active = Arc::clone(&active);
            let max_active = Arc::clone(&max_active);
            let gate = Arc::clone(&gate);
            move |data_commitment| {
                let now_active = active.fetch_add(1, Ordering::SeqCst) + 1;
                max_active.fetch_max(now_active, Ordering::SeqCst);
                started_tx
                    .send(data_commitment)
                    .expect("test receiver open");
                let (open, wake) = &*gate;
                let mut open = open.lock().expect("test gate lock poisoned");
                while !*open {
                    open = wake.wait(open).expect("test gate lock poisoned");
                }
                active.fetch_sub(1, Ordering::SeqCst);
                finished_tx
                    .send(data_commitment)
                    .expect("test receiver open");
            }
        });
        spawn_test_readiness_workers(&scheduler, &generation_state, &check);
        let cleanup_gate = Arc::clone(&gate);
        let _cleanup = ReadinessWorkerCleanup::new(scheduler.clone(), move || {
            let (open, wake) = &*cleanup_gate;
            *open.lock().expect("test gate lock poisoned") = true;
            wake.notify_all();
        });

        for index in 0..COMMITMENT_COUNT {
            scheduler
                .schedule(&generation_state, readiness_test_commitment(index))
                .await;
        }
        for _ in 0..INGRESS_PROOF_READINESS_WORKERS {
            started_rx.recv().await.expect("worker must start");
        }
        tokio::task::yield_now().await;
        assert_eq!(
            active.load(Ordering::SeqCst),
            INGRESS_PROOF_READINESS_WORKERS
        );
        assert!(started_rx.try_recv().is_err(), "a fifth check started");

        {
            let (open, wake) = &*gate;
            *open.lock().expect("test gate lock poisoned") = true;
            wake.notify_all();
        }
        let mut checked = BTreeSet::new();
        for _ in 0..COMMITMENT_COUNT {
            checked.insert(finished_rx.recv().await.expect("check must finish"));
        }
        assert_eq!(checked.len(), COMMITMENT_COUNT);
        assert_eq!(
            max_active.load(Ordering::SeqCst),
            INGRESS_PROOF_READINESS_WORKERS
        );
    }

    #[test]
    fn ingress_proof_readiness_change_during_check_runs_exactly_once_more() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let scheduler = IngressProofReadinessScheduler::new();
        let generation_state = super::super::IngressProofGenerationState::default();
        let data_commitment = readiness_test_commitment(0);
        let invocations = Arc::new(AtomicUsize::new(0));
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let check: IngressProofReadinessCheck = Arc::new({
            let invocations = Arc::clone(&invocations);
            let release_rx = Arc::clone(&release_rx);
            move |_| {
                if invocations.fetch_add(1, Ordering::SeqCst) == 0 {
                    started_tx.send(()).expect("test receiver open");
                    release_rx
                        .lock()
                        .expect("release lock poisoned")
                        .recv()
                        .expect("test sender open");
                }
            }
        });
        let thread_state = generation_state.clone();
        let worker = std::thread::spawn(move || {
            run_ingress_proof_readiness_check_loop(
                &scheduler,
                &thread_state,
                data_commitment,
                &check,
            );
        });

        started_rx.recv().expect("first check must start");
        for _ in 0..8 {
            assert!(
                generation_state.record_pending_root_check_if_active(data_commitment),
                "the active lease must coalesce the change"
            );
        }
        release_tx.send(()).expect("worker receiver open");
        worker.join().expect("readiness worker must not panic");
        assert_eq!(invocations.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ingress_proof_readiness_overflow_waits_until_a_worker_frees_capacity() {
        let scheduler = IngressProofReadinessScheduler::new();
        let generation_state = super::super::IngressProofGenerationState::default();
        let permits = Arc::new((Mutex::new(0_usize), std::sync::Condvar::new()));
        let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel();
        let check: IngressProofReadinessCheck = Arc::new({
            let permits = Arc::clone(&permits);
            move |data_commitment| {
                started_tx
                    .send(data_commitment)
                    .expect("test receiver open");
                let (available, wake) = &*permits;
                let mut available = available.lock().expect("test permits lock poisoned");
                while *available == 0 {
                    available = wake.wait(available).expect("test permits lock poisoned");
                }
                *available -= 1;
            }
        });
        spawn_test_readiness_workers(&scheduler, &generation_state, &check);
        let cleanup_permits = Arc::clone(&permits);
        let _cleanup = ReadinessWorkerCleanup::new(scheduler.clone(), move || {
            let (available, wake) = &*cleanup_permits;
            *available.lock().expect("test permits lock poisoned") +=
                INGRESS_PROOF_READINESS_WORKERS;
            wake.notify_all();
        });

        for index in 0..INGRESS_PROOF_READINESS_WORKERS {
            scheduler
                .schedule(&generation_state, readiness_test_commitment(index))
                .await;
        }
        for _ in 0..INGRESS_PROOF_READINESS_WORKERS {
            started_rx.recv().await.expect("worker must start");
        }
        for index in INGRESS_PROOF_READINESS_WORKERS
            ..INGRESS_PROOF_READINESS_WORKERS + INGRESS_PROOF_READINESS_PENDING_CAPACITY
        {
            scheduler
                .schedule(&generation_state, readiness_test_commitment(index))
                .await;
        }

        let overflow_commitment = readiness_test_commitment(
            INGRESS_PROOF_READINESS_WORKERS + INGRESS_PROOF_READINESS_PENDING_CAPACITY,
        );
        let overflow = scheduler.schedule(&generation_state, overflow_commitment);
        tokio::pin!(overflow);
        assert!(
            futures::poll!(&mut overflow).is_pending(),
            "a full pending set must apply backpressure"
        );

        {
            let (available, wake) = &*permits;
            *available.lock().expect("test permits lock poisoned") += 1;
            wake.notify_one();
        }
        overflow.await;
    }

    async fn wait_for_module_write_attempts(
        observer: &std::sync::atomic::AtomicUsize,
        expected: usize,
    ) {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while observer.load(std::sync::atomic::Ordering::Relaxed) < expected {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("module write attempts did not reach the test barrier");
    }

    /// Build a `CachedDataRoot` with explicit gate-relevant fields.
    fn cdr_gate_fixture(
        block_set: Vec<H256>,
        txid_set: Vec<H256>,
        expiry_height: Option<u64>,
    ) -> CachedDataRoot {
        CachedDataRoot {
            data_size: 64,
            txid_set,
            block_set,
            expiry_height,
            cached_at: UnixTimestamp::from_secs(0),
            data_root: Default::default(),
        }
    }

    /// Happy path: any block in `block_set` → proceed.
    #[test]
    fn ingress_gate_proceeds_when_block_set_populated() {
        let cdr = cdr_gate_fixture(vec![H256::random()], vec![H256::random()], None);
        assert!(!should_skip_ingress_proof_generation(&cdr));
    }

    #[test_log::test(tokio::test)]
    async fn upload_root_copy_uses_held_index_metadata_without_loading_bodies() -> eyre::Result<()>
    {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("upload-root-copy-index")
            .build();
        let data_root = DataRoot(H256::repeat_byte(0x63));
        let data_size = 64;
        let (inner, _receivers, commitment) = hot_generation_promotion_fixture(
            &tmp,
            false,
            false,
            1,
            &[],
            data_root,
            data_size,
            &[0, 1],
        )?;
        let target_tx = inner.irys_db.view_cache_eyre(|tx| {
            Ok(tx
                .get::<CachedDataRoots>(commitment)?
                .expect("cached root")
                .txid_set[0])
        })?;
        let source_tx = H256::repeat_byte(0x62);
        let geometry = inner.config.data_tree_geometry();
        let copied_root = irys_types::IngressRoot(H256::repeat_byte(0x64));
        let mut source_proof = IngressProof::default();
        source_proof.tx_id = source_tx;
        source_proof.data_root = data_root;
        source_proof.data_size = data_size;
        source_proof.chunk_end = 2;
        source_proof.ingress_root = copied_root;
        source_proof.anchor = inner
            .block_tree_read_guard
            .read()
            .get_latest_canonical_entry()
            .block_hash();
        let signer = inner.config.irys_signer().address();
        inner.irys_db.update_cache_eyre(|tx| {
            let mut cached = tx.get::<CachedDataRoots>(commitment)?.expect("cached root");
            cached.txid_set.push(source_tx);
            tx.put::<CachedDataRoots>(commitment, cached)?;
            irys_database::store_external_ingress_proof_checked(
                tx,
                &source_proof,
                signer,
                &geometry,
                Some(0),
                0,
                0,
                |_| Ok(Some(0)),
            )?;
            let entries = tx
                .cursor_dup_read::<CachedChunksIndex>()?
                .walk_dup(Some(commitment), None)?
                .map(|row| row.map(|(_, entry)| entry))
                .collect::<Result<Vec<_>, _>>()?;
            for entry in entries {
                tx.delete::<CachedChunks>(entry.meta.chunk_key, None)?;
            }
            tx.delete::<CachedIngressChunkRoots>(
                CachedIngressChunkRootKey {
                    data_commitment: commitment,
                    address: signer,
                },
                None,
            )?;
            Ok(())
        })?;
        assert_eq!(
            reusable_upload_ingress_root(
                &inner.ingress_proof_generation_state,
                &inner.irys_db,
                target_tx,
                commitment,
                signer,
                data_root,
                data_size,
                0,
                2,
            )?,
            Some(copied_root)
        );
        let (tip_hash, tip_height, snapshot) = {
            let tree = inner.block_tree_read_guard.read();
            let tip = tree.get_latest_canonical_entry();
            (
                tip.block_hash(),
                tip.height(),
                tree.canonical_epoch_snapshot(),
            )
        };
        let placements = crate::ingress_proof_coverage::resolve_live_canonical_submit_placements(
            &[target_tx],
            data_size,
            tip_hash,
            tip_height,
            &inner.config,
            &inner.block_tree_read_guard,
            &inner.irys_db,
            &snapshot,
        )?;
        assert!(!placements.is_empty());

        inner.try_generate_ingress_proof_for_root(commitment)?;
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                let stored = inner
                    .irys_db
                    .view_cache_eyre(|tx| {
                        irys_database::ingress_proofs_by_tx_signer(tx, target_tx, signer)
                    })
                    .expect("read target proofs");
                if !stored.is_empty() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await?;
        let copied = inner.irys_db.view_cache_eyre(|tx| {
            irys_database::ingress_proofs_by_tx_signer(tx, target_tx, signer)
        })?;
        assert_eq!(copied.len(), 1);
        assert_eq!(copied[0].proof.ingress_root, copied_root);
        Ok(())
    }

    /// A database error before the cache commit is the only copy of the body.
    #[test]
    fn precommit_database_error_restores_pending_chunk() {
        let err = ChunkIngressError::Critical(CriticalChunkIngressError::DatabaseError);
        assert!(should_restore_pending_chunk_on_drain_error(&err, false));
        assert!(!should_restore_pending_chunk_on_drain_error(&err, true));
        let overloaded = ChunkIngressError::Advisory(AdvisoryChunkIngressError::Overloaded);
        assert!(should_restore_pending_chunk_on_drain_error(
            &overloaded,
            false
        ));
    }

    /// Validation rejects stay dropped. So does any error after the cache commit.
    #[test]
    fn validation_and_post_commit_errors_do_not_restore_pending_chunk() {
        let validation = [
            ChunkIngressError::Critical(CriticalChunkIngressError::InvalidProof),
            ChunkIngressError::Critical(CriticalChunkIngressError::InvalidChunkSize),
            ChunkIngressError::Critical(CriticalChunkIngressError::InvalidDataSize),
            ChunkIngressError::Critical(CriticalChunkIngressError::InvalidOffset("offset".into())),
            ChunkIngressError::Advisory(AdvisoryChunkIngressError::PreHeaderOversizedBytes),
            ChunkIngressError::Advisory(AdvisoryChunkIngressError::PreHeaderOversizedDataPath),
            ChunkIngressError::Advisory(AdvisoryChunkIngressError::PreHeaderMalformedDataPath),
            ChunkIngressError::Advisory(AdvisoryChunkIngressError::PreHeaderOffsetExceedsCap),
            ChunkIngressError::Advisory(AdvisoryChunkIngressError::PreHeaderInvalidOffset(
                "offset".into(),
            )),
        ];
        for err in &validation {
            assert!(
                !should_restore_pending_chunk_on_drain_error(err, false),
                "{err:?}"
            );
        }
        let overloaded = ChunkIngressError::Advisory(AdvisoryChunkIngressError::Overloaded);
        assert!(!should_restore_pending_chunk_on_drain_error(
            &overloaded,
            true
        ));
        let other = ChunkIngressError::Critical(CriticalChunkIngressError::Other("sm".into()));
        assert!(!should_restore_pending_chunk_on_drain_error(&other, true));
    }

    /// Every chunk-verification failure stays a permanent reject of peer data.
    #[test]
    fn every_verify_failure_is_a_permanent_reject() {
        let failures = [
            VerifyError::Size(SizeError::DataSizeOutOfRange {
                data_size: 0,
                max_data_size: 1,
            }),
            VerifyError::Size(SizeError::ChunkIndexOutOfRange {
                chunk_index: 2,
                chunk_count: 2,
            }),
            VerifyError::InvalidChunkLength {
                expected: 32,
                actual: 31,
            },
            VerifyError::InvalidProofLength {
                expected: 64,
                actual: 63,
            },
            VerifyError::ChunkIndexMismatch {
                expected: 0,
                actual: 1,
            },
            VerifyError::CommitmentMismatch,
        ];
        for failure in failures {
            let error = ChunkIngressError::Critical(ingest_error_for_verify_failure(failure));
            assert!(
                is_permanent_chunk_reject(&error),
                "{failure:?} -> {error:?}"
            );
            assert!(
                crate::data_sync_service::ingress_error_is_invalid_peer_data(&error),
                "{failure:?} -> {error:?}"
            );
        }
    }

    /// Pre-header park (no CDR at first look): any post-park CDR should drain.
    #[test]
    fn post_park_rescue_schedules_when_any_cdr_appears() {
        assert!(should_schedule_pending_drain_after_park(Ok(true)));
        assert!(!should_schedule_pending_drain_after_park(Ok(false)));
    }

    /// DB error after park must leave the chunk parked — not fail the ingest
    /// and not skip rescue via `?` (which would reintroduce the strand).
    #[test]
    fn post_park_rescue_leaves_parked_on_db_error() {
        assert!(!should_schedule_pending_drain_after_park(Err(())));
    }

    /// Not-in-block-set state: pending tx with chunks staged but
    /// no `BlockConfirmed` has populated `block_set` yet.  Today the gate
    /// **short-circuits** — pinning this so a future widening to a
    /// `txid_set` + canonical-metadata fall-through is a deliberate change.
    #[test]
    fn ingress_gate_skips_when_txid_set_populated_but_block_set_empty() {
        let cdr = cdr_gate_fixture(vec![], vec![H256::random()], Some(100));
        assert!(
            should_skip_ingress_proof_generation(&cdr),
            "current contract: empty block_set short-circuits even when txid_set is populated"
        );
    }

    #[tokio::test]
    async fn failed_sm_write_does_not_remember_chunk_for_retry() -> eyre::Result<()> {
        use irys_domain::{StorageModule, StorageModuleInfo};
        use irys_testing_utils::utils::TempDirBuilder;
        use irys_types::{
            Config, ConsensusConfig, DataTransactionHeader, DataTransactionHeaderV1,
            DataTransactionMetadata, LedgerChunkOffset, LedgerChunkRange, NodeConfig,
            PartitionChunkOffset, TxChunkOffset, ledger_chunk_offset_ii,
            partition::PartitionAssignment, partition_chunk_offset_ii,
        };
        use nodit::interval::ii;
        use std::num::NonZeroUsize;

        let tmp = TempDirBuilder::new()
            .prefix("ingress_sm_fail_no_lru")
            .with_tracing()
            .build();
        let node_config = NodeConfig {
            consensus: irys_types::ConsensusOptions::Custom(ConsensusConfig {
                chunk_size: 5,
                // Four segments do not divide five bytes.
                segments_per_chunk: 1,
                num_chunks_in_partition: 5,
                ..ConsensusConfig::testing()
            }),
            base_directory: tmp.path().to_path_buf(),
            ..NodeConfig::testing()
        };
        let config = Config::new_with_random_peer_id(node_config);
        let storage_module = Arc::new(StorageModule::new(
            &StorageModuleInfo {
                id: 0,
                partition_assignment: Some(PartitionAssignment {
                    ledger_id: Some(irys_types::DataLedger::Submit.into()),
                    slot_index: Some(0),
                    miner_address: irys_types::IrysAddress::from([0xAA; 20]),
                    partition_hash: H256::random(),
                    packing: irys_types::partition_packing::PartitionPacking::legacy(
                        &config.consensus,
                    ),
                }),
                submodules: vec![(partition_chunk_offset_ii!(0, 4), "hdd0".into())],
            },
            &config,
        )?);
        storage_module.pack_with_zeros();
        storage_module.force_sync_pending_chunks()?;
        let data_root = H256::random();
        let data_tx = DataTransactionHeader::V1(irys_types::DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1 {
                data_root: DataRoot(data_root),
                data_size: 5,
                ..Default::default()
            },
            metadata: DataTransactionMetadata::new(),
        });
        storage_module.index_transaction_data(
            &data_tx,
            &vec![5, 6, 7, 8],
            LedgerChunkRange(ledger_chunk_offset_ii!(0, 0)),
            0,
            DataLedger::Submit,
        )?;
        let chunk = UnpackedChunk {
            data_root: DataRoot(data_root),
            data_size: 5,
            data_path: vec![4, 3, 2, 1].into(),
            bytes: vec![0, 1, 2, 3, 4].into(),
            tx_offset: TxChunkOffset::from(0),
        };
        let chunk_key = chunk.chunk_key(&irys_types::data_tree::Geometry::TESTING);
        let recent = RwLock::new(LruCache::new(NonZeroUsize::new(8).expect("nonzero")));
        // A key left over from an earlier upload of the same data.
        recent.write().await.put(chunk_key, ());

        storage_module.fail_next_index_commit();
        let first = write_chunk_to_assigned_modules(&[Arc::clone(&storage_module)], &chunk).await;
        remember_after_module_writes(&recent, chunk_key, first)
            .await
            .expect_err("SM Other must not remember the hash");
        assert!(
            !recent.read().await.contains(&chunk_key),
            "retry must not hit recent_valid_chunks after a failed SM write"
        );

        remember_after_module_writes(
            &recent,
            chunk_key,
            write_chunk_to_assigned_modules(&[storage_module], &chunk).await,
        )
        .await?;
        assert!(recent.read().await.contains(&chunk_key));
        Ok(())
    }

    /// A full queue is not a finished write. Gossip and proofs still run, and
    /// a later send must be able to reach the module that paused.
    #[tokio::test]
    async fn paused_module_write_does_not_set_the_replay_key() {
        let chunk = five_byte_chunk(1);
        let chunk_key = chunk.chunk_key(&irys_types::data_tree::Geometry::TESTING);
        let recent = RwLock::new(LruCache::new(
            std::num::NonZeroUsize::new(8).expect("nonzero"),
        ));
        recent.write().await.put(chunk_key, ());

        remember_after_module_writes(&recent, chunk_key, Ok(ModuleWriteOutcome::Paused))
            .await
            .expect("a paused write still lets gossip and proofs run");
        assert!(
            !recent.read().await.contains(&chunk_key),
            "a paused write must not be remembered"
        );
    }

    /// A chunk's key is its own root and size. With only a header of another
    /// size cached, the chunk parks under its own commitment and is checked
    /// against no other size. The header with its size drains it, and it then
    /// verifies and lands in the cache under that commitment only.
    #[tokio::test]
    async fn chunk_parks_under_its_own_commitment_until_that_header_arrives() -> eyre::Result<()> {
        use irys_database::cached_chunk_by_chunk_offset;

        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-own-commitment")
            .build();
        let (mut inner, _receivers) = test_ingress_inner(&tmp, 8, 8);
        inner.chunk_data_writer = super::super::chunk_data_writer::ChunkDataWriter::spawn(
            inner.irys_db.clone(),
            inner.config.irys_signer().address(),
            inner.config.data_tree_geometry(),
            8,
            &tokio::runtime::Handle::current(),
        );

        // Three chunks of 32 bytes under one tree root.
        let data: Vec<u8> = (0..96_u8).collect();
        let (data_root, proofs) = data_tree_with_proofs(&data)?;
        let last_chunk = UnpackedChunk {
            data_root: DataRoot(data_root),
            data_size: 96,
            data_path: proofs[2].clone().into(),
            bytes: data[64..96].to_vec().into(),
            tx_offset: TxChunkOffset::from(2),
        };
        let short_key = size_key(data_root, 64);
        let long_key = size_key(data_root, 96);

        // Header A: same root, 64 bytes.
        insert_cached_data_root(&inner.irys_db, data_root, 64);
        inner
            .handle_chunk_ingress_message(
                last_chunk.clone(),
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await
            .expect("a chunk whose size no header names parks; it is not a fault");
        {
            let pending = inner.pending_chunks.read().await;
            let parked = pending
                .get(&long_key)
                .expect("the chunk parks under its own commitment");
            assert!(parked.peek(&TxChunkOffset::from(2)).is_some());
            assert!(
                pending.get(&short_key).is_none(),
                "the 64-byte header owns no part of this chunk"
            );
        }

        // Header B: same root, 96 bytes. Its arrival drains its own commitment.
        insert_cached_data_root(&inner.irys_db, data_root, 96);
        inner.process_pending_chunks_for_root(long_key).await;

        assert!(
            inner.pending_chunks.read().await.get(&long_key).is_none(),
            "the drain leaves nothing parked"
        );
        inner.irys_db.view_cache_eyre(|tx| {
            let (_, cached) = cached_chunk_by_chunk_offset(tx, long_key, TxChunkOffset::from(2))?
                .expect("the verified chunk is cached under its commitment");
            assert_eq!(cached.chunk, Some(last_chunk.bytes.clone()));
            assert!(
                cached_chunk_by_chunk_offset(tx, short_key, TxChunkOffset::from(2))?.is_none(),
                "the chunk is not cached under the other size"
            );
            Ok(())
        })?;
        Ok(())
    }

    /// The v2 tree of `data` under the testing geometry: the root and one
    /// proof per chunk.
    fn data_tree_with_proofs(data: &[u8]) -> eyre::Result<(H256, Vec<Vec<u8>>)> {
        let tree = irys_data_tree::DataTree::from_bytes(irys_data_tree::Geometry::TESTING, data)?;
        let proofs = (0..tree.chunk_count())
            .map(|chunk_index| {
                tree.chunk_proof(chunk_index)
                    .map(irys_data_tree::DataPath::into_bytes)
            })
            .collect::<Result<_, _>>()?;
        Ok((H256(*tree.data_root().as_bytes()), proofs))
    }

    /// A known header fixes the length of each chunk. A body that is not
    /// `chunk_len(data_size, chunk_index)` bytes is a peer fault, not a silent drop.
    #[tokio::test]
    async fn wrong_length_chunk_is_a_peer_fault() -> eyre::Result<()> {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-wrong-length")
            .build();
        let (inner, _receivers) = test_ingress_inner(&tmp, 8, 8);
        // 40 bytes at `chunk_size` 32: chunk 0 holds 32 bytes, chunk 1 holds 8.
        let data: Vec<u8> = (0..40_u8).collect();
        let (data_root, proofs) = data_tree_with_proofs(&data)?;
        insert_cached_data_root(&inner.irys_db, data_root, 40);
        let mut nine_bytes = data[32..40].to_vec();
        nine_bytes.push(0);
        let chunk = UnpackedChunk {
            data_root: DataRoot(data_root),
            data_size: 40,
            data_path: proofs[1].clone().into(),
            bytes: nine_bytes.into(),
            tx_offset: TxChunkOffset::from(1),
        };
        let chunk_key = chunk.chunk_key(&irys_types::data_tree::Geometry::TESTING);

        let error = inner
            .handle_chunk_ingress_message(
                chunk,
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await
            .expect_err("a chunk of the wrong length must be rejected");
        assert!(
            matches!(
                error,
                ChunkIngressError::Critical(CriticalChunkIngressError::InvalidChunkSize)
            ),
            "{error:?}"
        );
        assert!(
            crate::data_sync_service::ingress_error_is_invalid_peer_data(&error),
            "a wrong chunk length is the sender's fault"
        );
        assert!(!should_restore_pending_chunk_on_drain_error(&error, false));
        assert!(!inner.recent_valid_chunks.read().await.contains(&chunk_key));
        Ok(())
    }

    /// Two headers share one tree root with sizes 64 and 96, but the root is
    /// the 96-byte tree's. The 96-byte upload completes. The 64-byte upload is
    /// a chunk-aligned prefix of that tree: under v2 the root binds the tree
    /// shape, so its chunks fail against the 64-byte commitment and each one
    /// is a peer fault.
    #[tokio::test]
    async fn same_root_two_sizes_only_the_built_size_completes() -> eyre::Result<()> {
        use irys_database::cached_chunk_by_chunk_offset;

        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-same-root-two-sizes")
            .build();
        let (mut inner, _receivers) = test_ingress_inner(&tmp, 8, 8);
        inner.chunk_data_writer = super::super::chunk_data_writer::ChunkDataWriter::spawn(
            inner.irys_db.clone(),
            inner.config.irys_signer().address(),
            inner.config.data_tree_geometry(),
            8,
            &tokio::runtime::Handle::current(),
        );
        // Three chunks of 32 bytes. The 64-byte prefix is the first two.
        let data: Vec<u8> = (0..96_u8).collect();
        let (data_root, proofs) = data_tree_with_proofs(&data)?;
        insert_cached_data_root(&inner.irys_db, data_root, 64);
        insert_cached_data_root(&inner.irys_db, data_root, 96);
        let chunk_of = |data_size: u64, chunk_index: u32| {
            let start = chunk_index as usize * 32;
            UnpackedChunk {
                data_root: DataRoot(data_root),
                data_size,
                data_path: proofs[chunk_index as usize].clone().into(),
                bytes: data[start..start + 32].to_vec().into(),
                tx_offset: TxChunkOffset::from(chunk_index),
            }
        };

        for (data_size, chunk_index) in [(96, 2), (64, 1), (96, 0), (64, 0), (96, 1)] {
            let result = inner
                .handle_chunk_ingress_message(
                    chunk_of(data_size, chunk_index),
                    ChunkIngressSource::Sent,
                    ChunkBroadcastMode::Push,
                    ModuleWritePolicy::Await,
                )
                .await;
            if data_size == 96 {
                result.unwrap_or_else(|error| {
                    panic!("chunk {chunk_index} of the 96-byte upload: {error:?}")
                });
            } else {
                let error = result.expect_err("a prefix-size chunk must not verify");
                assert!(
                    matches!(
                        error,
                        ChunkIngressError::Critical(CriticalChunkIngressError::InvalidProof)
                    ),
                    "chunk {chunk_index} of the 64-byte upload: {error:?}"
                );
                assert!(
                    crate::data_sync_service::ingress_error_is_invalid_peer_data(&error),
                    "a prefix-size chunk is the sender's fault"
                );
            }
        }

        inner.irys_db.view_cache_eyre(|tx| {
            for chunk_index in 0..3_u32 {
                let (_, cached) = cached_chunk_by_chunk_offset(
                    tx,
                    size_key(data_root, 96),
                    TxChunkOffset::from(chunk_index),
                )?
                .unwrap_or_else(|| panic!("chunk {chunk_index} of the 96-byte upload is cached"));
                assert_eq!(cached.chunk, Some(chunk_of(96, chunk_index).bytes));
            }
            for chunk_index in 0..2_u32 {
                assert!(
                    cached_chunk_by_chunk_offset(
                        tx,
                        size_key(data_root, 64),
                        TxChunkOffset::from(chunk_index),
                    )?
                    .is_none(),
                    "chunk {chunk_index} of the 64-byte upload is not cached"
                );
            }
            Ok(())
        })?;
        Ok(())
    }

    /// A header that names a chunk-aligned prefix size of a larger v2 tree
    /// never completes. The commitment binds the size, so the honest proofs
    /// of the 96-byte tree do not open the 64-byte header. A forged proof of
    /// chunk 1 fails too: chunk 2's path has the length of chunk 1 of 64
    /// bytes, and rewriting its leading index to 1 makes the embedded index
    /// match, but the chunk leaf binds the index (data tree spec §3 and §5),
    /// so the sibling does not climb to the prefix commitment. The ingress
    /// leaves stay incomplete and no ingress proof is made.
    #[tokio::test]
    async fn prefix_header_of_a_larger_tree_never_completes() -> eyre::Result<()> {
        const PREFIX_DATA_SIZE: u64 = 64;
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-prefix-header")
            .build();
        let (mut inner, _receivers) = test_ingress_inner(&tmp, 8, 8);
        inner.chunk_data_writer = super::super::chunk_data_writer::ChunkDataWriter::spawn(
            inner.irys_db.clone(),
            inner.config.irys_signer().address(),
            inner.config.data_tree_geometry(),
            8,
            &tokio::runtime::Handle::current(),
        );
        let data: Vec<u8> = (0..96_u8).collect();
        let (data_root, proofs) = data_tree_with_proofs(&data)?;
        insert_cached_data_root(&inner.irys_db, data_root, PREFIX_DATA_SIZE);

        for (chunk_index, proof) in proofs.iter().enumerate() {
            let start = chunk_index * 32;
            let chunk = UnpackedChunk {
                data_root: DataRoot(data_root),
                data_size: PREFIX_DATA_SIZE,
                data_path: proof.clone().into(),
                bytes: data[start..start + 32].to_vec().into(),
                tx_offset: TxChunkOffset::from(u32::try_from(chunk_index)?),
            };
            let error = inner
                .handle_chunk_ingress_message(
                    chunk,
                    ChunkIngressSource::Sent,
                    ChunkBroadcastMode::Push,
                    ModuleWritePolicy::Await,
                )
                .await
                .expect_err("no honest proof of the larger tree verifies under the prefix header");
            assert!(
                crate::data_sync_service::ingress_error_is_invalid_peer_data(&error),
                "chunk {chunk_index}: {error:?}"
            );
        }

        // Chunk 2 of three chunks has depth 1: `be32(2) ‖ R_2 ‖ sibling`.
        // That length is also chunk 1 of the two-chunk prefix. Rewriting the
        // leading index makes the embedded index match. The sibling was
        // computed for chunk leaf 2, so the climb does not open the prefix.
        let mut forged_proof = proofs[2].clone();
        assert_eq!(
            &forged_proof[..4],
            &2_u32.to_be_bytes(),
            "chunk 2's path starts with its index"
        );
        forged_proof[..4].copy_from_slice(&1_u32.to_be_bytes());
        let error = inner
            .handle_chunk_ingress_message(
                UnpackedChunk {
                    data_root: DataRoot(data_root),
                    data_size: PREFIX_DATA_SIZE,
                    data_path: forged_proof.into(),
                    bytes: data[64..96].to_vec().into(),
                    tx_offset: TxChunkOffset::from(1),
                },
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await
            .expect_err("the forged proof does not open chunk 1 of the prefix size");
        assert!(
            crate::data_sync_service::ingress_error_is_invalid_peer_data(&error),
            "forged chunk 1: {error:?}"
        );

        let commitment = size_key(data_root, PREFIX_DATA_SIZE);
        let address = inner.config.irys_signer().address();
        inner.irys_db.view_cache_eyre(|tx| {
            assert!(
                complete_ingress_chunk_roots(
                    tx.inner(),
                    commitment,
                    address,
                    PREFIX_DATA_SIZE,
                    32
                )?
                .is_none(),
                "the prefix header has no complete ingress-leaf set"
            );
            assert!(
                irys_database::ingress_proofs_by_tx_signer(tx, H256::zero(), address)?.is_empty(),
                "the prefix header has no ingress proof"
            );
            Ok(())
        })?;
        Ok(())
    }

    /// A chunk whose `data_size` no header names parks under its own
    /// commitment. It is not checked against the known size of the same root
    /// and is not a fault. The pending-entry cap evicts it like any other
    /// chunk that waits for its header.
    #[tokio::test]
    async fn chunk_with_an_unknown_size_parks_and_is_not_a_fault() -> eyre::Result<()> {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-unknown-size")
            .build();
        let (inner, _receivers) = test_ingress_inner(&tmp, 8, 8);
        let data: Vec<u8> = (0..96_u8).collect();
        let (data_root, proofs) = data_tree_with_proofs(&data)?;
        insert_cached_data_root(&inner.irys_db, data_root, 64);
        let unknown_size_chunk = UnpackedChunk {
            data_root: DataRoot(data_root),
            data_size: 96,
            data_path: proofs[2].clone().into(),
            bytes: data[64..96].to_vec().into(),
            tx_offset: TxChunkOffset::from(2),
        };

        inner
            .handle_chunk_ingress_message(
                unknown_size_chunk,
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await
            .expect("a chunk whose size no header names parks; it is not a fault");
        {
            let pending = inner.pending_chunks.read().await;
            let parked = pending
                .get(&size_key(data_root, 96))
                .expect("the chunk parks under its own commitment");
            assert!(parked.peek(&TxChunkOffset::from(2)).is_some());
            assert!(
                pending.get(&size_key(data_root, 64)).is_none(),
                "the 64-byte header owns no part of this chunk"
            );
        }

        // Other uploads that wait for their headers fill the pending-entry
        // cap. Each holds two chunks, so the one-chunk entry is evicted first.
        for other_upload in 1..=PENDING_ENTRY_CAP as u8 {
            let (_, other_chunks) = valid_chunks(other_upload, 2);
            for chunk in other_chunks {
                inner
                    .handle_chunk_ingress_message(
                        chunk,
                        ChunkIngressSource::Sent,
                        ChunkBroadcastMode::Push,
                        ModuleWritePolicy::Await,
                    )
                    .await
                    .expect("a chunk that waits for its header parks");
            }
        }
        assert!(
            inner
                .pending_chunks
                .read()
                .await
                .get(&size_key(data_root, 96))
                .is_none(),
            "the full pending-entry cap evicts the parked chunk"
        );
        Ok(())
    }

    /// One storage module that holds a placement for a two-chunk upload of
    /// 64 bytes at ledger chunks 0..=1, and no cache row for it. Returns the
    /// module, the data and the chunk proofs.
    fn place_upload_without_cache_row(
        inner: &mut ChunkIngressServiceInner,
    ) -> eyre::Result<(Arc<StorageModule>, Vec<u8>, H256, Vec<Vec<u8>>)> {
        use irys_domain::StorageModulesReadGuard;

        let data: Vec<u8> = (0..64_u8).collect();
        let (data_root, proofs) = data_tree_with_proofs(&data)?;
        let storage_module = placed_module(&inner.config, 0, 0, "hdd0", data_root)?;
        inner.storage_modules_guard = StorageModulesReadGuard::new(Arc::new(
            std::sync::RwLock::new(vec![Arc::clone(&storage_module)]),
        ));
        Ok((storage_module, data, data_root, proofs))
    }

    fn placed_module(
        config: &irys_types::Config,
        module_id: usize,
        slot_index: usize,
        submodule_path: &str,
        data_root: H256,
    ) -> eyre::Result<Arc<StorageModule>> {
        placed_module_indexed(
            config,
            module_id,
            slot_index,
            submodule_path,
            data_root,
            0,
            1,
        )
    }

    /// [`placed_module`] with the transaction indexed at ledger chunks
    /// `ledger_start..=ledger_end`. A range that starts inside the partition
    /// and ends past it is a cross-partition transaction.
    fn placed_module_indexed(
        config: &irys_types::Config,
        module_id: usize,
        slot_index: usize,
        submodule_path: &str,
        data_root: H256,
        ledger_start: u64,
        ledger_end: u64,
    ) -> eyre::Result<Arc<StorageModule>> {
        use irys_domain::StorageModuleInfo;
        use irys_types::{
            DataTransactionHeader, DataTransactionHeaderV1, DataTransactionHeaderV1WithMetadata,
            DataTransactionMetadata, LedgerChunkOffset, LedgerChunkRange, PartitionChunkOffset,
            ledger_chunk_offset_ii, partition::PartitionAssignment, partition_chunk_offset_ii,
        };
        use nodit::interval::ii;

        let storage_module = Arc::new(StorageModule::new(
            &StorageModuleInfo {
                id: module_id,
                partition_assignment: Some(PartitionAssignment {
                    ledger_id: Some(irys_types::DataLedger::Submit.into()),
                    slot_index: Some(slot_index),
                    miner_address: irys_types::IrysAddress::from([0xAA; 20]),
                    partition_hash: H256::random(),
                    packing: irys_types::partition_packing::PartitionPacking::legacy(
                        &config.consensus,
                    ),
                }),
                submodules: vec![(partition_chunk_offset_ii!(0, 4), submodule_path.into())],
            },
            config,
        )?);
        storage_module.pack_with_zeros();
        storage_module.force_sync_pending_chunks()?;
        let data_tx = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1 {
                data_root: DataRoot(data_root),
                data_size: 64,
                ..Default::default()
            },
            metadata: DataTransactionMetadata::new(),
        });
        storage_module.index_transaction_data(
            &data_tx,
            &vec![5, 6, 7, 8],
            LedgerChunkRange(ledger_chunk_offset_ii!(ledger_start, ledger_end)),
            0,
            DataLedger::Submit,
        )?;
        Ok(storage_module)
    }

    /// One module indexes a 64-byte upload at ledger chunks 4..=5. Partition
    /// slot 0 holds chunks 0..=4, so chunk 1 of the upload has no local offset.
    fn place_upload_crossing_partition(
        inner: &mut ChunkIngressServiceInner,
    ) -> eyre::Result<(Arc<StorageModule>, Vec<u8>, H256, Vec<Vec<u8>>)> {
        use irys_domain::StorageModulesReadGuard;

        let data: Vec<u8> = (0..64_u8).collect();
        let (data_root, proofs) = data_tree_with_proofs(&data)?;
        let storage_module = placed_module_indexed(&inner.config, 0, 0, "hdd0", data_root, 4, 5)?;
        inner.storage_modules_guard = StorageModulesReadGuard::new(Arc::new(
            std::sync::RwLock::new(vec![Arc::clone(&storage_module)]),
        ));
        Ok((storage_module, data, data_root, proofs))
    }

    /// Same upload as [`place_upload_crossing_partition`], on slot 0 and slot 1.
    /// Slot 0 holds ledger chunk 4 (upload chunk 0). Slot 1 holds ledger chunk 5
    /// (upload chunk 1) at local offset 0, still entropy. The caller parks slot 1.
    fn place_upload_crossing_two_slots(
        inner: &mut ChunkIngressServiceInner,
    ) -> eyre::Result<(
        Arc<StorageModule>,
        Arc<StorageModule>,
        Vec<u8>,
        H256,
        Vec<Vec<u8>>,
    )> {
        use irys_domain::StorageModulesReadGuard;

        let data: Vec<u8> = (0..64_u8).collect();
        let (data_root, proofs) = data_tree_with_proofs(&data)?;
        let slot0 = placed_module_indexed(&inner.config, 0, 0, "hdd0", data_root, 4, 5)?;
        let slot1 = placed_module_indexed(&inner.config, 1, 1, "hdd1", data_root, 4, 5)?;
        inner.storage_modules_guard =
            StorageModulesReadGuard::new(Arc::new(std::sync::RwLock::new(vec![
                Arc::clone(&slot0),
                Arc::clone(&slot1),
            ])));
        Ok((slot0, slot1, data, data_root, proofs))
    }

    /// Assigned module with no transaction index and no packed bytes.
    fn assigned_module(
        config: &irys_types::Config,
        module_id: usize,
        slot_index: usize,
        submodule_path: &str,
    ) -> eyre::Result<Arc<StorageModule>> {
        use irys_domain::StorageModuleInfo;
        use irys_types::{
            PartitionChunkOffset, partition::PartitionAssignment, partition_chunk_offset_ii,
        };
        use nodit::interval::ii;

        let storage_module = Arc::new(StorageModule::new(
            &StorageModuleInfo {
                id: module_id,
                partition_assignment: Some(PartitionAssignment {
                    ledger_id: Some(irys_types::DataLedger::Submit.into()),
                    slot_index: Some(slot_index),
                    miner_address: irys_types::IrysAddress::from([0xAA; 20]),
                    partition_hash: H256::random(),
                    packing: irys_types::partition_packing::PartitionPacking::legacy(
                        &config.consensus,
                    ),
                }),
                submodules: vec![(partition_chunk_offset_ii!(0, 4), submodule_path.into())],
            },
            config,
        )?);
        Ok(storage_module)
    }

    /// Same placement as [`placed_module`], with the span left `Uninitialized`.
    fn unpacked_placed_module(
        config: &irys_types::Config,
        module_id: usize,
        slot_index: usize,
        submodule_path: &str,
        data_root: H256,
    ) -> eyre::Result<Arc<StorageModule>> {
        use irys_domain::StorageModuleInfo;
        use irys_types::{
            DataTransactionHeader, DataTransactionHeaderV1, DataTransactionHeaderV1WithMetadata,
            DataTransactionMetadata, LedgerChunkOffset, LedgerChunkRange, PartitionChunkOffset,
            ledger_chunk_offset_ii, partition::PartitionAssignment, partition_chunk_offset_ii,
        };
        use nodit::interval::ii;

        let storage_module = Arc::new(StorageModule::new(
            &StorageModuleInfo {
                id: module_id,
                partition_assignment: Some(PartitionAssignment {
                    ledger_id: Some(irys_types::DataLedger::Submit.into()),
                    slot_index: Some(slot_index),
                    miner_address: irys_types::IrysAddress::from([0xAA; 20]),
                    partition_hash: H256::random(),
                    packing: irys_types::partition_packing::PartitionPacking::legacy(
                        &config.consensus,
                    ),
                }),
                submodules: vec![(partition_chunk_offset_ii!(0, 4), submodule_path.into())],
            },
            config,
        )?);
        let data_tx = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1 {
                data_root: DataRoot(data_root),
                data_size: 64,
                ..Default::default()
            },
            metadata: DataTransactionMetadata::new(),
        });
        storage_module.index_transaction_data(
            &data_tx,
            &vec![5, 6, 7, 8],
            LedgerChunkRange(ledger_chunk_offset_ii!(0, 1)),
            0,
            DataLedger::Submit,
        )?;
        Ok(storage_module)
    }

    /// Index a 64-byte upload at ledger chunks 0..=1 on a module that already
    /// has its assignment. Used when a test replaces one commitment with another.
    fn index_sixty_four_byte_upload(module: &StorageModule, data_root: H256) -> eyre::Result<()> {
        use irys_types::{
            DataTransactionHeader, DataTransactionHeaderV1, DataTransactionHeaderV1WithMetadata,
            DataTransactionMetadata, LedgerChunkOffset, LedgerChunkRange, ledger_chunk_offset_ii,
        };
        use nodit::interval::ii;

        let data_tx = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1 {
                data_root: DataRoot(data_root),
                data_size: 64,
                ..Default::default()
            },
            metadata: DataTransactionMetadata::new(),
        });
        module.index_transaction_data(
            &data_tx,
            &vec![5, 6, 7, 8],
            LedgerChunkRange(ledger_chunk_offset_ii!(0, 1)),
            0,
            DataLedger::Submit,
        )?;
        Ok(())
    }

    /// Ingress leaves stored for `data_commitment` and `address`, at any offset.
    fn ingress_leaf_count(
        tx: &impl irys_database::reth_db::transaction::DbTx,
        data_commitment: DataCommitment,
        address: irys_types::IrysAddress,
    ) -> eyre::Result<usize> {
        use irys_database::reth_db::cursor::DbDupCursorRO as _;

        let mut cursor = tx.cursor_dup_read::<irys_database::tables::CachedIngressChunkRoots>()?;
        let key = irys_database::db_cache::CachedIngressChunkRootKey {
            data_commitment,
            address,
        };
        Ok(cursor.walk_dup(Some(key), None)?.count())
    }

    /// Delete what `cache_service` deletes when it prunes the cache row of
    /// `data_commitment`: its ingress proofs, cached chunks, ingress leaves
    /// and the row. `recent_valid_chunks` is not changed.
    fn prune_cache_row(
        inner: &ChunkIngressServiceInner,
        data_commitment: DataCommitment,
    ) -> eyre::Result<()> {
        use irys_database::{
            delete_cached_chunks_by_data_commitment, delete_ingress_chunk_roots_by_commitment,
            tables::{CachedDataRoots, IngressProofs},
        };

        inner.irys_db.update_cache_eyre(|tx| {
            if let Some(cached) = tx.get::<CachedDataRoots>(data_commitment)? {
                for tx_id in cached.txid_set {
                    tx.delete::<IngressProofs>(tx_id, None)?;
                }
            }
            delete_cached_chunks_by_data_commitment(tx, data_commitment)?;
            delete_ingress_chunk_roots_by_commitment(tx, data_commitment)?;
            tx.delete::<CachedDataRoots>(data_commitment, None)?;
            Ok(())
        })
    }

    /// Nothing for `data_commitment` is in the chunk cache: no cache row, no
    /// cached body, no ingress leaf and no ingress proof.
    fn assert_no_cache_state(inner: &ChunkIngressServiceInner, data_commitment: DataCommitment) {
        use irys_database::cached_chunk_by_chunk_offset;

        let address = inner.config.irys_signer().address();
        inner
            .irys_db
            .view_cache_eyre(|tx| {
                assert!(
                    irys_database::cached_data_root_by_commitment(tx, data_commitment)?.is_none(),
                    "no cache row is written"
                );
                for chunk_index in 0..2_u32 {
                    assert!(
                        cached_chunk_by_chunk_offset(
                            tx,
                            data_commitment,
                            TxChunkOffset::from(chunk_index)
                        )?
                        .is_none(),
                        "no body is cached"
                    );
                }
                assert_eq!(
                    ingress_leaf_count(tx.inner(), data_commitment, address)?,
                    0,
                    "no ingress leaf is written"
                );
                assert!(
                    irys_database::ingress_proofs_by_tx_signer(tx, H256::zero(), address)?
                        .is_empty(),
                    "no ingress proof is made"
                );
                Ok(())
            })
            .expect("read the chunk cache");
    }

    /// The cache row is gone (pruned, or never written on this node), but a
    /// storage module holds a placement for the commitment. A chunk that this
    /// node fetched (data sync) is verified against the placement's size and
    /// lands in that module. It does not park. The cache, the ingress leaves
    /// and the ingress proofs stay empty. The chunk is not gossiped and not
    /// remembered as recently processed.
    #[tokio::test]
    async fn fetched_chunk_with_a_placement_and_no_cache_row_lands_in_the_module_only()
    -> eyre::Result<()> {
        use irys_types::{PartitionChunkOffset, partition_chunk_offset_ii};
        use nodit::interval::ii;

        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-placement-no-row")
            .build();
        let (mut inner, mut receivers) = test_ingress_inner(&tmp, 8, 8);
        let (storage_module, data, data_root, proofs) = place_upload_without_cache_row(&mut inner)?;
        let data_commitment = size_key(data_root, 64);
        let chunk = UnpackedChunk {
            data_root: DataRoot(data_root),
            data_size: 64,
            data_path: proofs[1].clone().into(),
            bytes: data[32..64].to_vec().into(),
            tx_offset: TxChunkOffset::from(1),
        };

        inner
            .handle_chunk_ingress_message(
                chunk.clone(),
                ChunkIngressSource::Fetched,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await?;

        assert_eq!(
            storage_module.get_chunk_type(&PartitionChunkOffset::from(1)),
            Some(irys_domain::ChunkType::Data),
            "the chunk is written at its placement"
        );
        storage_module.force_sync_pending_chunks()?;
        let stored = storage_module.read_chunks(partition_chunk_offset_ii!(1, 1))?;
        let (packed_bytes, chunk_type) = stored
            .get(&PartitionChunkOffset::from(1))
            .expect("the chunk is stored at its placement");
        assert_eq!(*chunk_type, irys_domain::ChunkType::Data);
        // The module was packed with zero entropy, so the packed bytes are the
        // chunk bytes.
        assert_eq!(packed_bytes.as_slice(), chunk.bytes.0.as_slice());
        assert_eq!(
            storage_module.get_chunk_type(&PartitionChunkOffset::from(0)),
            Some(irys_domain::ChunkType::Entropy),
            "the other chunk of the placement is not written"
        );
        assert!(
            inner
                .pending_chunks
                .read()
                .await
                .get(&data_commitment)
                .is_none(),
            "a fetched chunk does not park"
        );
        assert_no_cache_state(&inner, data_commitment);
        assert!(
            receivers.gossip_broadcast.try_recv().is_err(),
            "a chunk stored from its placement is not gossiped"
        );
        assert!(
            !inner
                .recent_valid_chunks
                .read()
                .await
                .contains(&chunk.chunk_key(&irys_types::data_tree::Geometry::TESTING)),
            "a chunk stored from its placement is not remembered"
        );
        Ok(())
    }

    #[tokio::test]
    async fn fetched_chunk_with_a_bad_data_path_is_rejected_and_leaves_entropy() -> eyre::Result<()>
    {
        use irys_types::PartitionChunkOffset;

        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-fetched-bad-data-path")
            .build();
        let (mut inner, _receivers) = test_ingress_inner(&tmp, 8, 8);
        let (storage_module, data, data_root, proofs) = place_upload_without_cache_row(&mut inner)?;
        let mut chunk = UnpackedChunk {
            data_root: DataRoot(data_root),
            data_size: 64,
            data_path: proofs[1].clone().into(),
            bytes: data[32..64].to_vec().into(),
            tx_offset: TxChunkOffset::from(1),
        };
        chunk.data_path.0[0] ^= 1;

        let error = inner
            .handle_chunk_ingress_message(
                chunk,
                ChunkIngressSource::Fetched,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await
            .expect_err("a fetched chunk with a bad data path must be rejected");

        assert!(matches!(
            error,
            ChunkIngressError::Critical(CriticalChunkIngressError::InvalidProof)
        ));
        assert_eq!(
            storage_module.get_chunk_type(&PartitionChunkOffset::from(1)),
            Some(irys_domain::ChunkType::Entropy),
            "the rejected fetched chunk must not overwrite entropy"
        );
        Ok(())
    }

    /// A fetched chunk is evidence for an existing local placement, not an
    /// upload waiting for a header. Without either anchor, ingress rejects it
    /// without filling the pending map.
    #[tokio::test]
    async fn fetched_chunk_with_no_cache_row_or_placement_does_not_park() -> eyre::Result<()> {
        use irys_types::PartitionChunkOffset;

        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-fetched-no-placement")
            .build();
        let (mut inner, _receivers) = test_ingress_inner(&tmp, 8, 8);
        let (storage_module, _data, _data_root, _proofs) =
            place_upload_without_cache_row(&mut inner)?;
        let chunk = valid_chunk_with(96, 1, 0xF3);
        let data_commitment = chunk.data_commitment(&irys_types::data_tree::Geometry::TESTING);

        let error = inner
            .handle_chunk_ingress_message(
                chunk,
                ChunkIngressSource::Fetched,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await
            .expect_err("a fetched chunk without a placement is not accepted");

        assert!(
            matches!(
                error,
                ChunkIngressError::Advisory(AdvisoryChunkIngressError::Other(_))
            ),
            "{error:?}"
        );
        assert!(
            inner
                .pending_chunks
                .read()
                .await
                .get(&data_commitment)
                .is_none(),
            "a fetched chunk without a placement does not park"
        );
        assert_eq!(
            storage_module.get_chunk_type(&PartitionChunkOffset::from(1)),
            Some(irys_domain::ChunkType::Entropy),
            "nothing is stored without a matching placement"
        );
        Ok(())
    }

    /// A chunk first lands in its module from the placement, and its key goes
    /// in `recent_placed_chunks`. Later a header for the same commitment is
    /// cached (the data is uploaded again), and the same chunk is sent again.
    /// `recent_placed_chunks` does not stop it: it takes the cached path, its
    /// body is cached and its ingress leaf is written.
    #[tokio::test]
    async fn placed_chunk_is_cached_when_its_header_arrives_later() -> eyre::Result<()> {
        use irys_database::cached_chunk_by_chunk_offset;

        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-placement-then-header")
            .build();
        let (mut inner, _receivers) = test_ingress_inner(&tmp, 8, 8);
        inner.chunk_data_writer = super::super::chunk_data_writer::ChunkDataWriter::spawn(
            inner.irys_db.clone(),
            inner.config.irys_signer().address(),
            inner.config.data_tree_geometry(),
            8,
            &tokio::runtime::Handle::current(),
        );
        let (_storage_module, data, data_root, proofs) =
            place_upload_without_cache_row(&mut inner)?;
        let data_commitment = size_key(data_root, 64);
        let chunk = UnpackedChunk {
            data_root: DataRoot(data_root),
            data_size: 64,
            data_path: proofs[1].clone().into(),
            bytes: data[32..64].to_vec().into(),
            tx_offset: TxChunkOffset::from(1),
        };

        inner
            .handle_chunk_ingress_message(
                chunk.clone(),
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await?;
        assert_no_cache_state(&inner, data_commitment);

        insert_cached_data_root(&inner.irys_db, data_root, 64);
        inner
            .handle_chunk_ingress_message(
                chunk.clone(),
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await?;

        let address = inner.config.irys_signer().address();
        inner.irys_db.view_cache_eyre(|tx| {
            let (_, cached) =
                cached_chunk_by_chunk_offset(tx, data_commitment, TxChunkOffset::from(1))?
                    .expect("the chunk is cached once its header is known");
            assert_eq!(cached.chunk, Some(chunk.bytes.clone()));
            assert_eq!(
                ingress_leaf_count(tx.inner(), data_commitment, address)?,
                1,
                "the chunk's ingress leaf is written"
            );
            Ok(())
        })?;
        Ok(())
    }

    /// The same data is uploaded again by a second tx with the same
    /// commitment. The first tx's cache row is pruned, but its placement
    /// remains. A chunk of the second tx arrives before its header: it is
    /// stored from the placement and also parks. When the header arrives,
    /// the drain caches the body and writes the ingress leaf. The client does
    /// not send the chunk again.
    #[tokio::test]
    async fn sent_placed_chunk_parks_and_its_header_drains_it() -> eyre::Result<()> {
        use irys_database::cached_chunk_by_chunk_offset;
        use irys_types::PartitionChunkOffset;

        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-placement-park-drain")
            .build();
        let (mut inner, _receivers) = test_ingress_inner(&tmp, 8, 8);
        inner.chunk_data_writer = super::super::chunk_data_writer::ChunkDataWriter::spawn(
            inner.irys_db.clone(),
            inner.config.irys_signer().address(),
            inner.config.data_tree_geometry(),
            8,
            &tokio::runtime::Handle::current(),
        );
        let (storage_module, data, data_root, proofs) = place_upload_without_cache_row(&mut inner)?;
        let data_commitment = size_key(data_root, 64);
        let chunk = UnpackedChunk {
            data_root: DataRoot(data_root),
            data_size: 64,
            data_path: proofs[1].clone().into(),
            bytes: data[32..64].to_vec().into(),
            tx_offset: TxChunkOffset::from(1),
        };

        inner
            .handle_chunk_ingress_message(
                chunk.clone(),
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await?;

        assert_eq!(
            storage_module.get_chunk_type(&PartitionChunkOffset::from(1)),
            Some(irys_domain::ChunkType::Data),
            "the chunk is written at its placement"
        );
        assert!(
            inner
                .pending_chunks
                .read()
                .await
                .get(&data_commitment)
                .is_some_and(|parked| parked.peek(&TxChunkOffset::from(1)).is_some()),
            "a sent chunk also parks under its commitment"
        );
        assert_no_cache_state(&inner, data_commitment);

        // The second tx's header arrives.
        insert_cached_data_root(&inner.irys_db, data_root, 64);
        inner.process_pending_chunks_for_root(data_commitment).await;

        assert!(
            inner
                .pending_chunks
                .read()
                .await
                .get(&data_commitment)
                .is_none(),
            "the drain leaves nothing parked"
        );
        let address = inner.config.irys_signer().address();
        inner.irys_db.view_cache_eyre(|tx| {
            let (_, cached) =
                cached_chunk_by_chunk_offset(tx, data_commitment, TxChunkOffset::from(1))?
                    .expect("the drain caches the body");
            assert_eq!(cached.chunk, Some(chunk.bytes.clone()));
            assert_eq!(
                ingress_leaf_count(tx.inner(), data_commitment, address)?,
                1,
                "the drain writes the ingress leaf"
            );
            Ok(())
        })?;
        Ok(())
    }

    /// A pending drain can run after the cache row was pruned or before the
    /// header commit that triggered it became visible. A sent chunk that was
    /// already accepted must remain pending even though its drain re-ingest is
    /// marked as fetched internally.
    #[tokio::test]
    async fn sent_placed_chunk_is_restored_when_drained_without_a_cache_row() -> eyre::Result<()> {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-placement-drain-no-row")
            .build();
        let (mut inner, _receivers) = test_ingress_inner(&tmp, 8, 8);
        let (_storage_module, data, data_root, proofs) =
            place_upload_without_cache_row(&mut inner)?;
        let data_commitment = size_key(data_root, 64);
        let chunk = UnpackedChunk {
            data_root: DataRoot(data_root),
            data_size: 64,
            data_path: proofs[1].clone().into(),
            bytes: data[32..64].to_vec().into(),
            tx_offset: TxChunkOffset::from(1),
        };

        inner
            .handle_chunk_ingress_message(
                chunk.clone(),
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await?;
        inner.process_pending_chunks_for_root(data_commitment).await;

        let pending = inner.pending_chunks.read().await;
        let restored = pending
            .get(&data_commitment)
            .and_then(|parked| parked.peek(&chunk.tx_offset));
        assert_eq!(
            restored,
            Some(&chunk),
            "the drain restores the sent chunk until a cache row can consume it"
        );
        Ok(())
    }

    /// The same data is uploaded twice, each time chunks before the header.
    /// The first sent chunk parks and its header drains it, then the cache
    /// row is pruned. The same chunk is sent again: both replay caches hold
    /// its key, but nothing is parked and no ingress leaf is left, so it parks
    /// again and a new header drains it into the cache with a new leaf.
    #[tokio::test]
    async fn placed_chunk_parks_again_after_its_header_drained_it() -> eyre::Result<()> {
        use irys_database::cached_chunk_by_chunk_offset;

        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-placement-repark")
            .build();
        let (mut inner, _receivers) = test_ingress_inner(&tmp, 8, 8);
        inner.chunk_data_writer = super::super::chunk_data_writer::ChunkDataWriter::spawn(
            inner.irys_db.clone(),
            inner.config.irys_signer().address(),
            inner.config.data_tree_geometry(),
            8,
            &tokio::runtime::Handle::current(),
        );
        let (_storage_module, data, data_root, proofs) =
            place_upload_without_cache_row(&mut inner)?;
        let data_commitment = size_key(data_root, 64);
        let chunk = UnpackedChunk {
            data_root: DataRoot(data_root),
            data_size: 64,
            data_path: proofs[1].clone().into(),
            bytes: data[32..64].to_vec().into(),
            tx_offset: TxChunkOffset::from(1),
        };
        let is_parked = |inner: &ChunkIngressServiceInner| {
            let pending = inner.pending_chunks.clone();
            async move {
                pending
                    .read()
                    .await
                    .get(&data_commitment)
                    .is_some_and(|parked| parked.peek(&TxChunkOffset::from(1)).is_some())
            }
        };

        inner
            .handle_chunk_ingress_message(
                chunk.clone(),
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await?;
        assert!(is_parked(&inner).await, "the first send parks");

        // First header: the drain caches the chunk. Then the row is pruned.
        insert_cached_data_root(&inner.irys_db, data_root, 64);
        inner.process_pending_chunks_for_root(data_commitment).await;
        assert!(!is_parked(&inner).await, "the drain leaves nothing parked");
        prune_cache_row(&inner, data_commitment)?;
        assert_no_cache_state(&inner, data_commitment);

        // The same data again, before its header: the chunk parks again.
        inner
            .handle_chunk_ingress_message(
                chunk.clone(),
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await?;
        assert!(is_parked(&inner).await, "the repeat send parks again");

        insert_cached_data_root(&inner.irys_db, data_root, 64);
        inner.process_pending_chunks_for_root(data_commitment).await;
        assert!(!is_parked(&inner).await, "the new header drains it");
        let address = inner.config.irys_signer().address();
        inner.irys_db.view_cache_eyre(|tx| {
            let (_, cached) =
                cached_chunk_by_chunk_offset(tx, data_commitment, TxChunkOffset::from(1))?
                    .expect("the drain caches the body");
            assert_eq!(cached.chunk, Some(chunk.bytes.clone()));
            assert_eq!(
                ingress_leaf_count(tx.inner(), data_commitment, address)?,
                1,
                "the drain writes the ingress leaf again"
            );
            Ok(())
        })?;
        Ok(())
    }

    /// The cache row is present and the same chunk is sent twice. The second
    /// send is a duplicate: it returns early and is not gossiped again.
    #[tokio::test]
    #[tracing_test::traced_test]
    async fn repeated_chunk_under_its_cache_row_is_a_duplicate() -> eyre::Result<()> {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-row-duplicate")
            .build();
        let (mut inner, mut receivers) = test_ingress_inner(&tmp, 8, 8);
        inner.chunk_data_writer = super::super::chunk_data_writer::ChunkDataWriter::spawn(
            inner.irys_db.clone(),
            inner.config.irys_signer().address(),
            inner.config.data_tree_geometry(),
            8,
            &tokio::runtime::Handle::current(),
        );
        let data: Vec<u8> = (0..64_u8).collect();
        let (data_root, proofs) = data_tree_with_proofs(&data)?;
        let chunk = UnpackedChunk {
            data_root: DataRoot(data_root),
            data_size: 64,
            data_path: proofs[1].clone().into(),
            bytes: data[32..64].to_vec().into(),
            tx_offset: TxChunkOffset::from(1),
        };
        insert_cached_data_root(&inner.irys_db, data_root, 64);

        inner
            .handle_chunk_ingress_message(
                chunk.clone(),
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await?;
        assert!(
            receivers.gossip_broadcast.try_recv().is_ok(),
            "the first send is gossiped"
        );
        assert!(!logs_contain("already processed recently"));

        inner
            .handle_chunk_ingress_message(
                chunk,
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await?;
        assert!(
            receivers.gossip_broadcast.try_recv().is_err(),
            "the duplicate is not gossiped again"
        );
        assert!(
            logs_contain("already processed recently"),
            "the second send takes the duplicate exit"
        );
        Ok(())
    }

    /// The same data is uploaded twice, each time the header before the
    /// chunks. The first upload's cache row is pruned: that deletes its body
    /// and ingress leaf, but leaves the chunk key in `recent_valid_chunks`.
    /// The second upload's chunk is not a duplicate: its body is cached and
    /// its ingress leaf is written.
    #[tokio::test]
    async fn header_first_reupload_after_a_prune_caches_the_chunk_again() -> eyre::Result<()> {
        use irys_database::cached_chunk_by_chunk_offset;

        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-header-first-reupload")
            .build();
        let (mut inner, mut receivers) = test_ingress_inner(&tmp, 8, 8);
        inner.chunk_data_writer = super::super::chunk_data_writer::ChunkDataWriter::spawn(
            inner.irys_db.clone(),
            inner.config.irys_signer().address(),
            inner.config.data_tree_geometry(),
            8,
            &tokio::runtime::Handle::current(),
        );
        let data: Vec<u8> = (0..64_u8).collect();
        let (data_root, proofs) = data_tree_with_proofs(&data)?;
        let data_commitment = size_key(data_root, 64);
        let chunk = UnpackedChunk {
            data_root: DataRoot(data_root),
            data_size: 64,
            data_path: proofs[1].clone().into(),
            bytes: data[32..64].to_vec().into(),
            tx_offset: TxChunkOffset::from(1),
        };
        let address = inner.config.irys_signer().address();

        // Upload 1: header, then the chunk.
        insert_cached_data_root(&inner.irys_db, data_root, 64);
        inner
            .handle_chunk_ingress_message(
                chunk.clone(),
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await?;
        assert!(receivers.gossip_broadcast.try_recv().is_ok());
        inner.irys_db.view_cache_eyre(|tx| {
            assert_eq!(ingress_leaf_count(tx.inner(), data_commitment, address)?, 1);
            Ok(())
        })?;

        prune_cache_row(&inner, data_commitment)?;
        assert_no_cache_state(&inner, data_commitment);
        assert!(
            inner
                .recent_valid_chunks
                .read()
                .await
                .contains(&chunk.chunk_key(&irys_types::data_tree::Geometry::TESTING)),
            "the prune leaves the chunk key"
        );

        // Upload 2: header, then the same chunk.
        insert_cached_data_root(&inner.irys_db, data_root, 64);
        inner
            .handle_chunk_ingress_message(
                chunk.clone(),
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await?;
        assert!(
            receivers.gossip_broadcast.try_recv().is_ok(),
            "the chunk of upload 2 is gossiped"
        );
        inner.irys_db.view_cache_eyre(|tx| {
            let (_, cached) =
                cached_chunk_by_chunk_offset(tx, data_commitment, TxChunkOffset::from(1))?
                    .expect("the chunk of upload 2 is cached");
            assert_eq!(cached.chunk, Some(chunk.bytes.clone()));
            assert_eq!(
                ingress_leaf_count(tx.inner(), data_commitment, address)?,
                1,
                "the chunk of upload 2 writes its ingress leaf"
            );
            Ok(())
        })?;
        Ok(())
    }

    /// A key can outlive the cache row and leaf from an earlier upload. Once
    /// a new row exists, the first copy clears that key before processing, so
    /// a concurrent copy cannot use the first copy's new leaf as a duplicate
    /// shortcut while both module writes are held. The copy whose cache commit
    /// is a duplicate does not broadcast again.
    #[tokio::test]
    async fn stale_recent_key_does_not_ack_a_concurrent_copy_before_module_writes()
    -> eyre::Result<()> {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-stale-key-concurrent")
            .build();
        let (mut inner, mut receivers) = test_ingress_inner(&tmp, 8, 8);
        inner.chunk_data_writer = super::super::chunk_data_writer::ChunkDataWriter::spawn(
            inner.irys_db.clone(),
            inner.config.irys_signer().address(),
            inner.config.data_tree_geometry(),
            8,
            &tokio::runtime::Handle::current(),
        );
        let (_storage_module, data, data_root, proofs) =
            place_upload_without_cache_row(&mut inner)?;
        let chunk = UnpackedChunk {
            data_root: DataRoot(data_root),
            data_size: 64,
            data_path: proofs[1].clone().into(),
            bytes: data[32..64].to_vec().into(),
            tx_offset: TxChunkOffset::from(1),
        };
        let chunk_key = chunk.chunk_key(&inner.config.data_tree_geometry());
        insert_cached_data_root(&inner.irys_db, data_root, 64);
        inner.recent_valid_chunks.write().await.put(chunk_key, ());

        let module_write_attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let module_write_barrier = Arc::new(tokio::sync::Barrier::new(3));
        MODULE_WRITE_OBSERVER.with(|observer| {
            *observer.borrow_mut() = Some(Arc::clone(&module_write_attempts));
        });
        MODULE_WRITE_BARRIER.with(|barrier| {
            *barrier.borrow_mut() = Some(Arc::clone(&module_write_barrier));
        });

        let inner = Arc::new(inner);
        let first_inner = Arc::clone(&inner);
        let first_chunk = chunk.clone();
        let first = tokio::spawn(async move {
            first_inner
                .handle_chunk_ingress_message(
                    first_chunk,
                    ChunkIngressSource::Sent,
                    ChunkBroadcastMode::Push,
                    ModuleWritePolicy::Await,
                )
                .await
        });
        wait_for_module_write_attempts(&module_write_attempts, 1).await;
        assert!(
            !inner.recent_valid_chunks.read().await.contains(&chunk_key),
            "the stale key is removed before the first module write"
        );

        let second_inner = Arc::clone(&inner);
        let second = tokio::spawn(async move {
            second_inner
                .handle_chunk_ingress_message(
                    chunk,
                    ChunkIngressSource::Sent,
                    ChunkBroadcastMode::Push,
                    ModuleWritePolicy::Await,
                )
                .await
        });
        wait_for_module_write_attempts(&module_write_attempts, 2).await;
        assert!(
            !second.is_finished(),
            "the concurrent copy must not return through the recent-key shortcut"
        );

        module_write_barrier.wait().await;
        MODULE_WRITE_BARRIER.with(|barrier| *barrier.borrow_mut() = None);
        MODULE_WRITE_OBSERVER.with(|observer| *observer.borrow_mut() = None);
        first.await.expect("first ingress task")?;
        second.await.expect("second ingress task")?;
        assert!(
            receivers.gossip_broadcast.try_recv().is_ok(),
            "the fresh cache write completes the post-write path"
        );
        assert!(
            receivers.gossip_broadcast.try_recv().is_err(),
            "the cache duplicate does not broadcast again"
        );
        Ok(())
    }

    /// A replay of a sent chunk that was stored from its placement and parked
    /// is a no-op: it does not read the placements again and does not park
    /// again.
    #[tokio::test]
    async fn replayed_placed_chunk_skips_the_placement_read() -> eyre::Result<()> {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-placement-replay")
            .build();
        let (mut inner, _receivers) = test_ingress_inner(&tmp, 8, 8);
        let (storage_module, data, data_root, proofs) = place_upload_without_cache_row(&mut inner)?;
        let data_commitment = size_key(data_root, 64);
        let chunk = UnpackedChunk {
            data_root: DataRoot(data_root),
            data_size: 64,
            data_path: proofs[1].clone().into(),
            bytes: data[32..64].to_vec().into(),
            tx_offset: TxChunkOffset::from(1),
        };

        inner
            .handle_chunk_ingress_message(
                chunk.clone(),
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await?;
        assert!(
            inner
                .pending_chunks
                .read()
                .await
                .get(&data_commitment)
                .is_some_and(|parked| parked.peek(&chunk.tx_offset).is_some()),
            "the first send parks the chunk"
        );
        // A drain that holds the whole per-item cap: a send that reaches the
        // park is now rejected.
        let _drain = inner
            .pending_chunks
            .read()
            .await
            .begin_drain(data_commitment, 8);

        // With a failing placement read, a chunk that reaches the read parks.
        PLACEMENT_READ_FAULT_MODULES.with(|faulty| *faulty.borrow_mut() = vec![storage_module.id]);
        let result = inner
            .handle_chunk_ingress_message(
                chunk.clone(),
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await;
        PLACEMENT_READ_FAULT_MODULES.with(|faulty| faulty.borrow_mut().clear());
        result.expect("the replay does not reach the placement read and does not park");
        Ok(())
    }

    /// The pending root is already at its cap when a placed chunk arrives. The
    /// module write still succeeds and the park rejection is advisory only. A
    /// resend uses the stored-placement key to skip both expensive scans.
    #[tokio::test]
    async fn placed_chunk_past_the_pending_cap_is_stored_and_replays_cheaply() -> eyre::Result<()> {
        use irys_types::PartitionChunkOffset;

        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-placement-cap-replay")
            .build();
        let (mut inner, _receivers) = test_ingress_inner(&tmp, 1, 1);
        let (storage_module, data, data_root, proofs) = place_upload_without_cache_row(&mut inner)?;
        let data_commitment = size_key(data_root, 64);
        inner.pending_chunks.write().await.park(UnpackedChunk {
            data_root: DataRoot(data_root),
            data_size: 64,
            data_path: proofs[0].clone().into(),
            bytes: data[0..32].to_vec().into(),
            tx_offset: TxChunkOffset::from(0),
        });
        let chunk = UnpackedChunk {
            data_root: DataRoot(data_root),
            data_size: 64,
            data_path: proofs[1].clone().into(),
            bytes: data[32..64].to_vec().into(),
            tx_offset: TxChunkOffset::from(1),
        };
        let chunk_key = chunk.chunk_key(&inner.config.data_tree_geometry());
        let placement_reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let module_writes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        PLACEMENT_READ_OBSERVER.with(|observer| {
            *observer.borrow_mut() = Some(Arc::clone(&placement_reads));
        });
        MODULE_WRITE_OBSERVER.with(|observer| {
            *observer.borrow_mut() = Some(Arc::clone(&module_writes));
        });

        let first = inner
            .handle_chunk_ingress_message(
                chunk.clone(),
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await;
        let replay = inner
            .handle_chunk_ingress_message(
                chunk,
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await;
        PLACEMENT_READ_OBSERVER.with(|observer| *observer.borrow_mut() = None);
        MODULE_WRITE_OBSERVER.with(|observer| *observer.borrow_mut() = None);

        first.expect("a full pending root does not reject a stored chunk");
        replay.expect("a replay remains successful while the root is full");
        assert_eq!(
            storage_module.get_chunk_type(&PartitionChunkOffset::from(1)),
            Some(irys_domain::ChunkType::Data),
            "the placed chunk is stored"
        );
        assert!(
            inner.recent_placed_chunks.read().await.contains(&chunk_key),
            "the full module outcome is remembered even though parking failed"
        );
        assert_eq!(
            placement_reads.load(std::sync::atomic::Ordering::Relaxed),
            1,
            "the replay skips the placement scan"
        );
        assert_eq!(
            module_writes.load(std::sync::atomic::Ordering::Relaxed),
            1,
            "the replay skips the module write"
        );
        assert_eq!(
            inner
                .pending_chunks
                .read()
                .await
                .get(&data_commitment)
                .expect("the original offset stays parked")
                .len(),
            1
        );
        Ok(())
    }

    /// The stored-placement key names a chunk, not its bytes. A junk body sent
    /// under that key is verified before it can park, so it cannot replace
    /// the honest parked copy.
    #[tokio::test]
    async fn junk_under_a_stored_placement_key_does_not_replace_the_parked_chunk()
    -> eyre::Result<()> {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-placement-replay-junk")
            .build();
        let (mut inner, _receivers) = test_ingress_inner(&tmp, 8, 8);
        let (_storage_module, data, data_root, proofs) =
            place_upload_without_cache_row(&mut inner)?;
        let data_commitment = size_key(data_root, 64);
        let honest = UnpackedChunk {
            data_root: DataRoot(data_root),
            data_size: 64,
            data_path: proofs[1].clone().into(),
            bytes: data[32..64].to_vec().into(),
            tx_offset: TxChunkOffset::from(1),
        };
        let chunk_key = honest.chunk_key(&inner.config.data_tree_geometry());
        inner
            .handle_chunk_ingress_message(
                honest.clone(),
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await
            .expect("the honest placed chunk is stored and parked");
        assert!(inner.recent_placed_chunks.read().await.contains(&chunk_key));

        let mut junk = honest.clone();
        junk.bytes = vec![0xEE; 32].into();
        let index_reads_before = irys_domain::index_reads_for_test();
        inner
            .handle_chunk_ingress_message(
                junk,
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await
            .expect_err("junk under a known key is verified and rejected");
        assert_eq!(
            irys_domain::index_reads_for_test(),
            index_reads_before,
            "a changed body is rejected before any storage-module index read"
        );

        let pending = inner.pending_chunks.read().await;
        let parked = pending
            .get(&data_commitment)
            .and_then(|parked| parked.peek(&honest.tx_offset))
            .expect("the honest chunk stays parked");
        assert_eq!(parked, &honest);
        Ok(())
    }

    /// A holds the chunk as `Data`. B indexes it and is still `Uninitialized`.
    /// Rollback clears A, then B, after A has been read and before B is read.
    /// A's old `Data` plus B's new absence is not a placement.
    fn arm_rollback_between_modules(
        first: &Arc<StorageModule>,
        second: &Arc<StorageModule>,
        commitment: DataCommitment,
        rolled: &Arc<std::sync::atomic::AtomicBool>,
    ) {
        use irys_types::PartitionChunkOffset;

        let first = Arc::clone(first);
        let second = Arc::clone(second);
        let rolled = Arc::clone(rolled);
        AFTER_MODULE_OBSERVATION.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                for module in [&first, &second] {
                    module
                        .rollback_unassigned_range(
                            PartitionChunkOffset::from(0),
                            PartitionChunkOffset::from(4),
                            std::slice::from_ref(&commitment),
                        )
                        .expect("rollback clears the module");
                }
                rolled.store(true, std::sync::atomic::Ordering::SeqCst);
            }));
        });
    }

    struct ClearAfterModuleHook;

    impl Drop for ClearAfterModuleHook {
        fn drop(&mut self) {
            AFTER_MODULE_OBSERVATION.with(|hook| *hook.borrow_mut() = None);
        }
    }

    /// One module already holds the chunk. The other only indexes it.
    fn data_and_uninitialized_pair(
        inner: &mut ChunkIngressServiceInner,
    ) -> eyre::Result<(Arc<StorageModule>, Arc<StorageModule>, UnpackedChunk)> {
        use irys_domain::{ChunkType, StorageModulesReadGuard};
        use irys_types::PartitionChunkOffset;

        let data: Vec<u8> = (0..64_u8).collect();
        let (data_root, proofs) = data_tree_with_proofs(&data)?;
        let stored = placed_module(&inner.config, 0, 0, "hdd0", data_root)?;
        let unpacked = unpacked_placed_module(&inner.config, 1, 0, "hdd1", data_root)?;
        let chunk = UnpackedChunk {
            data_root: DataRoot(data_root),
            data_size: 64,
            data_path: proofs[1].clone().into(),
            bytes: data[32..64].to_vec().into(),
            tx_offset: TxChunkOffset::from(1),
        };
        let offset = PartitionChunkOffset::from(1);
        assert!(
            stored.write_chunk(offset, chunk.bytes.0.clone(), ChunkType::Data),
            "A must hold the chunk before the scan"
        );
        stored.force_sync_pending_chunks()?;
        assert_eq!(stored.get_chunk_type(&offset), Some(ChunkType::Data));
        assert_eq!(
            unpacked.get_chunk_type(&offset),
            Some(ChunkType::Uninitialized)
        );
        inner.storage_modules_guard =
            StorageModulesReadGuard::new(Arc::new(std::sync::RwLock::new(vec![
                Arc::clone(&stored),
                Arc::clone(&unpacked),
            ])));
        Ok((stored, unpacked, chunk))
    }

    /// A sent replay must not succeed on a key whose modules were rolled back
    /// between the two reads. The key cannot survive that scan.
    #[tokio::test]
    async fn replay_does_not_confirm_a_placement_rolled_back_between_modules() -> eyre::Result<()> {
        use std::sync::atomic::{AtomicBool, Ordering};

        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-torn-replay")
            .build();
        let (mut inner, _receivers) = test_ingress_inner(&tmp, 8, 8);
        let (stored, unpacked, chunk) = data_and_uninitialized_pair(&mut inner)?;
        let geometry = inner.config.data_tree_geometry();
        let chunk_key = chunk.chunk_key(&geometry);
        let commitment = chunk.data_commitment(&geometry);
        inner.recent_placed_chunks.write().await.put(chunk_key, ());
        let rolled = Arc::new(AtomicBool::new(false));
        let _clear_hook = ClearAfterModuleHook;
        arm_rollback_between_modules(&stored, &unpacked, commitment, &rolled);

        let result = inner
            .handle_chunk_ingress_message(
                chunk,
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await;
        assert!(
            rolled.load(Ordering::SeqCst),
            "rollback must run after the first module and before the second"
        );
        assert!(
            !inner.recent_placed_chunks.read().await.contains(&chunk_key),
            "a torn Data+Absent scan confirmed the replay: {result:?}"
        );
        Ok(())
    }

    /// A has no index of X. B indexes X on entropy. After A is read as absent,
    /// X is registered on A at an uninitialized offset. The scan must stay
    /// retryable and must not install a placement key until both copies hold
    /// the chunk. The read-only replay also finishes B in that gap.
    #[tokio::test]
    async fn registration_between_modules_does_not_confirm_one_copy() -> eyre::Result<()> {
        use irys_domain::{ChunkType, StorageModulesReadGuard};
        use irys_types::PartitionChunkOffset;

        let offset = PartitionChunkOffset::from(1);
        for writes in [ModuleWritePolicy::Await, ModuleWritePolicy::Enqueue] {
            let tmp = irys_testing_utils::utils::TempDirBuilder::new()
                .prefix("ingress-register-between")
                .build();
            let (mut inner, _receivers) = test_ingress_inner(&tmp, 8, 8);
            let data: Vec<u8> = (0..64_u8).collect();
            let (data_root, proofs) = data_tree_with_proofs(&data)?;
            let absent = assigned_module(&inner.config, 0, 0, "hdd0")?;
            let entropy = placed_module(&inner.config, 1, 0, "hdd1", data_root)?;
            inner.storage_modules_guard =
                StorageModulesReadGuard::new(Arc::new(std::sync::RwLock::new(vec![
                    Arc::clone(&absent),
                    Arc::clone(&entropy),
                ])));
            let chunk = UnpackedChunk {
                data_root: DataRoot(data_root),
                data_size: 64,
                data_path: proofs[1].clone().into(),
                bytes: data[32..64].to_vec().into(),
                tx_offset: TxChunkOffset::from(1),
            };
            let chunk_key = chunk.chunk_key(&inner.config.data_tree_geometry());
            assert_eq!(
                absent.partition_offsets_for_commitment_chunk(
                    chunk.data_commitment(&inner.config.data_tree_geometry()),
                    chunk.tx_offset
                )?,
                None,
                "{writes:?}: A has no placement before the scan"
            );
            assert_eq!(
                entropy.get_chunk_type(&offset),
                Some(ChunkType::Entropy),
                "{writes:?}: B starts as entropy"
            );

            let absent_hook = Arc::clone(&absent);
            let _clear_hook = ClearAfterModuleHook;
            AFTER_MODULE_OBSERVATION.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move || {
                    index_sixty_four_byte_upload(&absent_hook, data_root)
                        .expect("A indexes X after it was read as absent");
                    assert_eq!(
                        absent_hook.get_chunk_type(&offset),
                        Some(ChunkType::Uninitialized),
                        "the new placement is not packed"
                    );
                }));
            });

            let error = inner
                .handle_chunk_ingress_message(
                    chunk.clone(),
                    ChunkIngressSource::Sent,
                    ChunkBroadcastMode::Push,
                    writes,
                )
                .await
                .expect_err("one covered copy is not a complete placement");
            assert!(
                matches!(
                    error,
                    ChunkIngressError::Advisory(AdvisoryChunkIngressError::PartialWrite)
                ),
                "{writes:?}: {error:?}"
            );
            assert!(
                !inner.recent_placed_chunks.read().await.contains(&chunk_key),
                "{writes:?}: a registration during the scan must not install the replay key"
            );
            assert_eq!(
                absent.get_chunk_type(&offset),
                Some(ChunkType::Uninitialized),
                "{writes:?}: A is still empty"
            );
            if writes == ModuleWritePolicy::Await {
                assert_eq!(
                    entropy.get_chunk_type(&offset),
                    Some(ChunkType::Data),
                    "the writable replica keeps the copy it stored"
                );
            } else {
                assert!(
                    entropy.is_data_write_pending_at(offset),
                    "the queued replica keeps the offset it selected"
                );
                entropy.force_sync_pending_chunks()?;
            }

            absent.pack_with_zeros();
            inner
                .handle_chunk_ingress_message(
                    chunk,
                    ChunkIngressSource::Sent,
                    ChunkBroadcastMode::Push,
                    writes,
                )
                .await
                .expect("the resend fills A once both offsets are writable");
            absent.force_sync_pending_chunks()?;
            entropy.force_sync_pending_chunks()?;
            assert_eq!(absent.get_chunk_type(&offset), Some(ChunkType::Data));
            assert_eq!(entropy.get_chunk_type(&offset), Some(ChunkType::Data));
            if writes == ModuleWritePolicy::Await {
                assert!(
                    inner.recent_placed_chunks.read().await.contains(&chunk_key),
                    "the replay key is installed only after both copies are covered"
                );
            }
        }

        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-register-between-replay")
            .build();
        let (mut inner, _receivers) = test_ingress_inner(&tmp, 8, 8);
        let data: Vec<u8> = (0..64_u8).collect();
        let (data_root, proofs) = data_tree_with_proofs(&data)?;
        let absent = assigned_module(&inner.config, 0, 0, "hdd0")?;
        let entropy = placed_module(&inner.config, 1, 0, "hdd1", data_root)?;
        inner.storage_modules_guard =
            StorageModulesReadGuard::new(Arc::new(std::sync::RwLock::new(vec![
                Arc::clone(&absent),
                Arc::clone(&entropy),
            ])));
        let chunk = UnpackedChunk {
            data_root: DataRoot(data_root),
            data_size: 64,
            data_path: proofs[1].clone().into(),
            bytes: data[32..64].to_vec().into(),
            tx_offset: TxChunkOffset::from(1),
        };
        let geometry = inner.config.data_tree_geometry();
        let chunk_key = chunk.chunk_key(&geometry);
        inner.recent_placed_chunks.write().await.put(chunk_key, ());
        let absent_hook = Arc::clone(&absent);
        let entropy_hook = Arc::clone(&entropy);
        let bytes = chunk.bytes.0.clone();
        let _clear_hook = ClearAfterModuleHook;
        AFTER_MODULE_OBSERVATION.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                index_sixty_four_byte_upload(&absent_hook, data_root)
                    .expect("A indexes X after it was read as absent");
                assert!(
                    entropy_hook.write_chunk(offset, bytes.clone(), ChunkType::Data),
                    "an independent writer finishes B before B is read"
                );
                entropy_hook
                    .force_sync_pending_chunks()
                    .expect("B's data is visible to the rest of the scan");
            }));
        });

        let error = inner
            .handle_chunk_ingress_message(
                chunk.clone(),
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await
            .expect_err("a read-only scan must not confirm a replica registered mid-scan");
        assert!(
            matches!(
                error,
                ChunkIngressError::Advisory(
                    AdvisoryChunkIngressError::PartialWrite | AdvisoryChunkIngressError::Overloaded
                )
            ),
            "{error:?}"
        );
        assert!(
            !inner.recent_placed_chunks.read().await.contains(&chunk_key),
            "the read-only scan must not keep a placement key"
        );
        assert_eq!(
            absent.get_chunk_type(&offset),
            Some(ChunkType::Uninitialized)
        );

        absent.pack_with_zeros();
        inner
            .handle_chunk_ingress_message(
                chunk,
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await
            .expect("the resend fills A once both offsets can hold the chunk");
        absent.force_sync_pending_chunks()?;
        assert_eq!(absent.get_chunk_type(&offset), Some(ChunkType::Data));
        assert_eq!(entropy.get_chunk_type(&offset), Some(ChunkType::Data));
        assert!(
            inner.recent_placed_chunks.read().await.contains(&chunk_key),
            "the replay key is installed only after both copies are covered"
        );
        Ok(())
    }

    /// A registration that starts before the scan, publishes new placement rows
    /// mid-scan, and stays held before its exit guard drops has the same
    /// placement generation at both ends of the scan. Both write policies and
    /// read-only replay must reject it until the registration finishes.
    #[tokio::test]
    async fn in_progress_registration_spanning_scan_does_not_confirm_one_copy() -> eyre::Result<()>
    {
        use irys_domain::{ChunkType, RegistrationPausePoint, StorageModulesReadGuard};
        use irys_types::PartitionChunkOffset;
        use std::time::Duration;

        let offset = PartitionChunkOffset::from(1);
        for writes in [ModuleWritePolicy::Await, ModuleWritePolicy::Enqueue] {
            let tmp = irys_testing_utils::utils::TempDirBuilder::new()
                .prefix("ingress-register-in-progress")
                .build();
            let (mut inner, _receivers) = test_ingress_inner(&tmp, 8, 8);
            let data: Vec<u8> = (0..64_u8).collect();
            let (data_root, proofs) = data_tree_with_proofs(&data)?;
            let absent = assigned_module(&inner.config, 0, 0, "hdd0")?;
            let entropy = placed_module(&inner.config, 1, 0, "hdd1", data_root)?;
            inner.storage_modules_guard =
                StorageModulesReadGuard::new(Arc::new(std::sync::RwLock::new(vec![
                    Arc::clone(&absent),
                    Arc::clone(&entropy),
                ])));
            let chunk = UnpackedChunk {
                data_root: DataRoot(data_root),
                data_size: 64,
                data_path: proofs[1].clone().into(),
                bytes: data[32..64].to_vec().into(),
                tx_offset: TxChunkOffset::from(1),
            };
            let chunk_key = chunk.chunk_key(&inner.config.data_tree_geometry());

            // Start registration on A and pause it before commit (generation is
            // already bumped and active_registrations == 1, row not yet published).
            absent.pause_next_registration_at(RegistrationPausePoint::DuringCommit);
            let reg_module = Arc::clone(&absent);
            let reg_thread =
                std::thread::spawn(move || index_sixty_four_byte_upload(&reg_module, data_root));
            assert!(
                absent.wait_for_registration_pause(Duration::from_secs(5)),
                "{writes:?}: registration must reach DuringCommit before scan"
            );
            let held_snapshot = absent.assignment_snapshot();
            assert!(
                held_snapshot.registration_in_progress(),
                "{writes:?}: registration must be active before scan"
            );

            // After ingress observes A (absent), let A publish the row and pause
            // before its exit guard drops so the generation stays unchanged while
            // ingress finishes B and validates.
            let absent_hook = Arc::clone(&absent);
            let _clear_hook = ClearAfterModuleHook;
            AFTER_MODULE_OBSERVATION.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move || {
                    absent_hook.pause_next_registration_at(
                        RegistrationPausePoint::AfterCommitBeforeFinish,
                    );
                    absent_hook.release_registration_pause();
                    assert!(
                        absent_hook.wait_for_registration_pause(Duration::from_secs(5)),
                        "registration must publish rows and hold before exit guard drops"
                    );
                }));
            });

            let error = inner
                .handle_chunk_ingress_message(
                    chunk.clone(),
                    ChunkIngressSource::Sent,
                    ChunkBroadcastMode::Push,
                    writes,
                )
                .await
                .expect_err("an in-progress registration spanning the scan must stay retryable");
            assert!(
                matches!(
                    error,
                    ChunkIngressError::Advisory(AdvisoryChunkIngressError::PartialWrite)
                ),
                "{writes:?}: {error:?}"
            );
            assert!(
                !inner.recent_placed_chunks.read().await.contains(&chunk_key),
                "{writes:?}: must not install replay key while registration is in progress"
            );
            assert_eq!(
                absent.assignment_snapshot(),
                held_snapshot,
                "{writes:?}: registration must still be held at the same generation after ingress returns"
            );

            // Release the held registration, pack A, and verify resend covers both.
            absent.release_registration_pause();
            reg_thread
                .join()
                .expect("registration thread must not panic")?;
            assert!(
                !absent.assignment_snapshot().registration_in_progress(),
                "{writes:?}: no registration should be in progress once finished"
            );
            if writes == ModuleWritePolicy::Enqueue {
                entropy.force_sync_pending_chunks()?;
            }
            absent.pack_with_zeros();
            inner
                .handle_chunk_ingress_message(
                    chunk,
                    ChunkIngressSource::Sent,
                    ChunkBroadcastMode::Push,
                    writes,
                )
                .await
                .expect("resend fills A once registration finishes and A is packed");
            absent.force_sync_pending_chunks()?;
            entropy.force_sync_pending_chunks()?;
            assert_eq!(absent.get_chunk_type(&offset), Some(ChunkType::Data));
            assert_eq!(entropy.get_chunk_type(&offset), Some(ChunkType::Data));
            if writes == ModuleWritePolicy::Await {
                assert!(inner.recent_placed_chunks.read().await.contains(&chunk_key));
            }
        }

        // Read-only replay with an in-progress registration spanning the scan.
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-register-in-progress-replay")
            .build();
        let (mut inner, _receivers) = test_ingress_inner(&tmp, 8, 8);
        let data: Vec<u8> = (0..64_u8).collect();
        let (data_root, proofs) = data_tree_with_proofs(&data)?;
        let absent = assigned_module(&inner.config, 0, 0, "hdd0")?;
        let entropy = placed_module(&inner.config, 1, 0, "hdd1", data_root)?;
        inner.storage_modules_guard =
            StorageModulesReadGuard::new(Arc::new(std::sync::RwLock::new(vec![
                Arc::clone(&absent),
                Arc::clone(&entropy),
            ])));
        let chunk = UnpackedChunk {
            data_root: DataRoot(data_root),
            data_size: 64,
            data_path: proofs[1].clone().into(),
            bytes: data[32..64].to_vec().into(),
            tx_offset: TxChunkOffset::from(1),
        };
        let chunk_key = chunk.chunk_key(&inner.config.data_tree_geometry());
        inner.recent_placed_chunks.write().await.put(chunk_key, ());

        absent.pause_next_registration_at(RegistrationPausePoint::DuringCommit);
        let reg_module = Arc::clone(&absent);
        let reg_thread =
            std::thread::spawn(move || index_sixty_four_byte_upload(&reg_module, data_root));
        assert!(absent.wait_for_registration_pause(Duration::from_secs(5)));
        let held_snapshot = absent.assignment_snapshot();
        assert!(held_snapshot.registration_in_progress());

        let absent_hook = Arc::clone(&absent);
        let entropy_hook = Arc::clone(&entropy);
        let bytes = chunk.bytes.0.clone();
        let _clear_hook = ClearAfterModuleHook;
        AFTER_MODULE_OBSERVATION.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                absent_hook
                    .pause_next_registration_at(RegistrationPausePoint::AfterCommitBeforeFinish);
                absent_hook.release_registration_pause();
                assert!(absent_hook.wait_for_registration_pause(Duration::from_secs(5)));
                assert!(entropy_hook.write_chunk(offset, bytes.clone(), ChunkType::Data));
                entropy_hook
                    .force_sync_pending_chunks()
                    .expect("B's data is visible to the rest of the scan");
            }));
        });

        let error = inner
            .handle_chunk_ingress_message(
                chunk.clone(),
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await
            .expect_err("replay must not confirm while registration is in progress");
        assert!(
            matches!(
                error,
                ChunkIngressError::Advisory(
                    AdvisoryChunkIngressError::PartialWrite | AdvisoryChunkIngressError::Overloaded
                )
            ),
            "{error:?}"
        );
        assert!(!inner.recent_placed_chunks.read().await.contains(&chunk_key));
        assert_eq!(
            absent.assignment_snapshot(),
            held_snapshot,
            "registration must still be held at the same generation after replay returns"
        );

        absent.release_registration_pause();
        reg_thread
            .join()
            .expect("registration thread must not panic")?;
        assert!(!absent.assignment_snapshot().registration_in_progress());
        absent.pack_with_zeros();
        inner
            .handle_chunk_ingress_message(
                chunk,
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await
            .expect("resend fills A after registration finishes and A is packed");
        absent.force_sync_pending_chunks()?;
        assert_eq!(absent.get_chunk_type(&offset), Some(ChunkType::Data));
        assert_eq!(entropy.get_chunk_type(&offset), Some(ChunkType::Data));
        assert!(inner.recent_placed_chunks.read().await.contains(&chunk_key));
        Ok(())
    }

    /// An external fetch that already passed the placement lookup must not
    /// install a replay key when the two modules are rolled back between reads.
    #[tokio::test]
    async fn fetch_does_not_confirm_a_placement_rolled_back_between_modules() -> eyre::Result<()> {
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-torn-fetch")
            .build();
        let (mut inner, _receivers) = test_ingress_inner(&tmp, 8, 8);
        let (stored, unpacked, chunk) = data_and_uninitialized_pair(&mut inner)?;
        let geometry = inner.config.data_tree_geometry();
        let chunk_key = chunk.chunk_key(&geometry);
        let commitment = chunk.data_commitment(&geometry);
        let rolled = Arc::new(AtomicBool::new(false));
        let _clear_hook = ClearAfterModuleHook;
        arm_rollback_between_modules(&stored, &unpacked, commitment, &rolled);

        let ingested = Arc::new(AtomicU64::new(0));
        let result = super::super::metrics::CHUNK_INGESTED_OBSERVER
            .scope(Arc::clone(&ingested), async {
                inner
                    .handle_chunk_ingress_message(
                        chunk,
                        ChunkIngressSource::Fetched,
                        ChunkBroadcastMode::Announce,
                        ModuleWritePolicy::Await,
                    )
                    .await
            })
            .await;
        assert!(
            rolled.load(Ordering::SeqCst),
            "rollback must run after the first module and before the second"
        );
        assert!(
            result.is_err()
                && ingested.load(Ordering::Relaxed) == 0
                && !inner.recent_placed_chunks.read().await.contains(&chunk_key),
            "a torn Data+Absent scan confirmed the fetch: result={result:?} count={} key={}",
            ingested.load(Ordering::Relaxed),
            inner.recent_placed_chunks.read().await.contains(&chunk_key)
        );
        Ok(())
    }

    /// Parking the only module leaves its old `Data` label in place. That label
    /// is not a placement. The replay key is removed and the full pending root
    /// rejects the resend.
    #[tokio::test]
    async fn parked_module_drops_the_replay_key_and_returns_the_pending_cap() -> eyre::Result<()> {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-parked-replay")
            .build();
        let (mut inner, _receivers) = test_ingress_inner(&tmp, 1, 1);
        let (storage_module, data, data_root, proofs) = place_upload_without_cache_row(&mut inner)?;
        let chunk = UnpackedChunk {
            data_root: DataRoot(data_root),
            data_size: 64,
            data_path: proofs[1].clone().into(),
            bytes: data[32..64].to_vec().into(),
            tx_offset: TxChunkOffset::from(1),
        };
        let geometry = inner.config.data_tree_geometry();
        let chunk_key = chunk.chunk_key(&geometry);
        let commitment = chunk.data_commitment(&geometry);
        inner
            .handle_chunk_ingress_message(
                chunk.clone(),
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await
            .expect("the first send stores the chunk and parks it");
        assert!(inner.recent_placed_chunks.read().await.contains(&chunk_key));

        assert!(storage_module.park_assignment().is_some());
        {
            let mut pending = inner.pending_chunks.write().await;
            pending
                .get_mut(&commitment)
                .expect("the stored chunk is parked")
                .pop(&chunk.tx_offset);
            pending.put(
                commitment,
                UnpackedChunk {
                    data_path: proofs[0].clone().into(),
                    bytes: data[0..32].to_vec().into(),
                    tx_offset: TxChunkOffset::from(0),
                    ..chunk.clone()
                },
            );
        }

        let error = inner
            .handle_chunk_ingress_message(
                chunk,
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await
            .expect_err("a parked module is not a stored placement");
        assert!(
            matches!(
                error,
                ChunkIngressError::Advisory(AdvisoryChunkIngressError::PreHeaderOffsetExceedsCap)
            ),
            "{error:?}"
        );
        assert!(
            !inner.recent_placed_chunks.read().await.contains(&chunk_key),
            "the idle module's old Data label must not keep the replay key"
        );
        Ok(())
    }

    /// The replay key and the matching pending body both survive rollback.
    /// Reindexing and packing the offset back to entropy makes it writable.
    /// An identical resend must store the bytes there. Pending equality only
    /// proves the body was verified. It does not prove the module still holds it.
    #[tokio::test]
    async fn identical_resend_after_rollback_fills_the_repacked_offset() -> eyre::Result<()> {
        use irys_domain::ChunkType;
        use irys_types::PartitionChunkOffset;

        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-exact-pending-repack")
            .build();
        let (mut inner, _receivers) = test_ingress_inner(&tmp, 8, 8);
        let (storage_module, data, data_root, proofs) = place_upload_without_cache_row(&mut inner)?;
        let chunk = UnpackedChunk {
            data_root: DataRoot(data_root),
            data_size: 64,
            data_path: proofs[1].clone().into(),
            bytes: data[32..64].to_vec().into(),
            tx_offset: TxChunkOffset::from(1),
        };
        let geometry = inner.config.data_tree_geometry();
        let chunk_key = chunk.chunk_key(&geometry);
        let commitment = chunk.data_commitment(&geometry);
        let offset = PartitionChunkOffset::from(1);
        inner
            .handle_chunk_ingress_message(
                chunk.clone(),
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await
            .expect("the first send stores the chunk and parks the same body");
        assert!(inner.recent_placed_chunks.read().await.contains(&chunk_key));
        assert_eq!(
            inner
                .pending_chunks
                .read()
                .await
                .get(&commitment)
                .and_then(|parked| parked.peek(&chunk.tx_offset))
                .map(|parked| parked == &chunk),
            Some(true),
            "the pending body matches the stored chunk"
        );

        storage_module.rollback_unassigned_range(
            PartitionChunkOffset::from(0),
            PartitionChunkOffset::from(4),
            std::slice::from_ref(&commitment),
        )?;
        index_sixty_four_byte_upload(&storage_module, data_root)?;
        storage_module.pack_with_zeros();
        assert_eq!(
            storage_module.get_chunk_type(&offset),
            Some(ChunkType::Entropy),
            "the repacked offset is writable and empty"
        );
        assert!(
            inner.recent_placed_chunks.read().await.contains(&chunk_key),
            "rollback leaves the replay key in place"
        );

        inner
            .handle_chunk_ingress_message(
                chunk,
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await
            .expect("the identical resend is accepted once the offset is entropy");
        storage_module.force_sync_pending_chunks()?;
        assert_eq!(
            storage_module.get_chunk_type(&offset),
            Some(ChunkType::Data),
            "the resend must fill the writable offset"
        );
        Ok(())
    }

    /// A replay of a placed chunk keeps the first pending body at its offset.
    #[tokio::test]
    async fn placed_chunk_replay_keeps_first_parked_body() -> eyre::Result<()> {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-placement-replace")
            .build();
        let (mut inner, _receivers) = test_ingress_inner(&tmp, 8, 8);
        let (_storage_module, data, data_root, proofs) =
            place_upload_without_cache_row(&mut inner)?;
        let data_commitment = size_key(data_root, 64);
        let chunk = UnpackedChunk {
            data_root: DataRoot(data_root),
            data_size: 64,
            data_path: proofs[1].clone().into(),
            bytes: data[32..64].to_vec().into(),
            tx_offset: TxChunkOffset::from(1),
        };
        let parked_bytes = |inner: &ChunkIngressServiceInner| {
            let pending = inner.pending_chunks.clone();
            async move {
                pending
                    .read()
                    .await
                    .get(&data_commitment)
                    .and_then(|parked| parked.peek(&TxChunkOffset::from(1)))
                    .map(|parked_chunk| parked_chunk.bytes.0.clone())
            }
        };

        inner
            .handle_chunk_ingress_message(
                chunk.clone(),
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await?;
        inner.pending_chunks.write().await.park(UnpackedChunk {
            bytes: vec![0xEE].into(),
            ..chunk.clone()
        });
        assert_eq!(parked_bytes(&inner).await, Some(chunk.bytes.0.clone()));

        inner
            .handle_chunk_ingress_message(
                chunk.clone(),
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await?;
        assert_eq!(
            parked_bytes(&inner).await,
            Some(chunk.bytes.0.clone()),
            "the placed chunk remains the pending body"
        );
        Ok(())
    }

    /// One module's placement read fails. The lookup logs it and asks the
    /// next module. The error comes back only when no module answers.
    #[tokio::test]
    async fn placement_read_skips_a_failing_module() -> eyre::Result<()> {
        use irys_domain::{StorageModuleInfo, StorageModulesReadGuard};
        use irys_types::{
            PartitionChunkOffset, partition::PartitionAssignment, partition_chunk_offset_ii,
        };
        use nodit::interval::ii;

        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-placement-module-fails")
            .build();
        let (mut inner, _receivers) = test_ingress_inner(&tmp, 8, 8);
        let (placed_module, _data, data_root, _proofs) =
            place_upload_without_cache_row(&mut inner)?;
        let data_commitment = size_key(data_root, 64);
        let failing_module = Arc::new(StorageModule::new(
            &StorageModuleInfo {
                id: 1,
                partition_assignment: Some(PartitionAssignment {
                    ledger_id: Some(irys_types::DataLedger::Submit.into()),
                    slot_index: Some(1),
                    miner_address: irys_types::IrysAddress::from([0xAA; 20]),
                    partition_hash: H256::random(),
                    packing: irys_types::partition_packing::PartitionPacking::legacy(
                        &inner.config.consensus,
                    ),
                }),
                submodules: vec![(partition_chunk_offset_ii!(0, 4), "hdd1".into())],
            },
            &inner.config,
        )?);
        let capacity_module = Arc::new(StorageModule::new(
            &StorageModuleInfo {
                id: 2,
                partition_assignment: Some(PartitionAssignment {
                    ledger_id: None,
                    slot_index: None,
                    miner_address: irys_types::IrysAddress::from([0xAA; 20]),
                    partition_hash: H256::random(),
                    packing: irys_types::partition_packing::PartitionPacking::legacy(
                        &inner.config.consensus,
                    ),
                }),
                submodules: vec![(partition_chunk_offset_ii!(0, 4), "hdd2".into())],
            },
            &inner.config,
        )?);
        // Capacity is skipped. The failing data module comes before the one
        // that holds the placement.
        inner.storage_modules_guard =
            StorageModulesReadGuard::new(Arc::new(std::sync::RwLock::new(vec![
                Arc::clone(&capacity_module),
                Arc::clone(&failing_module),
                Arc::clone(&placed_module),
            ])));

        let placement_reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        PLACEMENT_READ_OBSERVER.with(|observer| {
            *observer.borrow_mut() = Some(Arc::clone(&placement_reads));
        });
        PLACEMENT_READ_FAULT_MODULES.with(|faulty| {
            *faulty.borrow_mut() = vec![capacity_module.id, failing_module.id];
        });
        let one_failing = inner
            .placement_data_size_by_commitment(data_commitment)
            .await;
        PLACEMENT_READ_OBSERVER.with(|observer| *observer.borrow_mut() = None);
        PLACEMENT_READ_FAULT_MODULES.with(|faulty| {
            *faulty.borrow_mut() = vec![failing_module.id, placed_module.id];
        });
        let all_failing = inner
            .placement_data_size_by_commitment(data_commitment)
            .await;
        PLACEMENT_READ_FAULT_MODULES.with(|faulty| faulty.borrow_mut().clear());

        assert_eq!(
            one_failing?,
            Some(64),
            "the next module answers with its placement"
        );
        assert_eq!(
            placement_reads.load(std::sync::atomic::Ordering::Relaxed),
            2,
            "the capacity module must not read its placement index"
        );
        assert!(
            all_failing.is_err(),
            "with no module answering, the error comes back"
        );
        Ok(())
    }

    /// A failed placement read does not reject the chunk: it parks, as it did
    /// before the lookup, and it is not a fault of the sender.
    #[tokio::test]
    async fn chunk_parks_when_the_placement_read_fails() -> eyre::Result<()> {
        use irys_types::PartitionChunkOffset;

        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-placement-read-fails")
            .build();
        let (mut inner, _receivers) = test_ingress_inner(&tmp, 8, 8);
        let (storage_module, data, data_root, proofs) = place_upload_without_cache_row(&mut inner)?;
        let data_commitment = size_key(data_root, 64);
        let chunk = UnpackedChunk {
            data_root: DataRoot(data_root),
            data_size: 64,
            data_path: proofs[1].clone().into(),
            bytes: data[32..64].to_vec().into(),
            tx_offset: TxChunkOffset::from(1),
        };

        PLACEMENT_READ_FAULT_MODULES.with(|faulty| *faulty.borrow_mut() = vec![storage_module.id]);
        let result = inner
            .handle_chunk_ingress_message(
                chunk,
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await;
        PLACEMENT_READ_FAULT_MODULES.with(|faulty| faulty.borrow_mut().clear());
        result.expect("a failed placement read parks the chunk; it is not a fault");

        let pending = inner.pending_chunks.read().await;
        let parked = pending
            .get(&data_commitment)
            .expect("the chunk parks under its commitment");
        assert!(parked.peek(&TxChunkOffset::from(1)).is_some());
        drop(pending);
        assert_eq!(
            storage_module.get_chunk_type(&PartitionChunkOffset::from(1)),
            Some(irys_domain::ChunkType::Entropy),
            "a parked chunk is not written to the module"
        );
        Ok(())
    }

    /// A fetched chunk cannot safely park when the placement index is
    /// unreadable. The local read failure is retryable and does not blame the
    /// peer, but it is distinct from overload so data sync does not retry the
    /// same ingress call forever.
    #[tokio::test]
    async fn fetched_chunk_returns_local_error_when_the_placement_read_fails() -> eyre::Result<()> {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-fetched-placement-read-fails")
            .build();
        let (mut inner, _receivers) = test_ingress_inner(&tmp, 8, 8);
        let (storage_module, data, data_root, proofs) = place_upload_without_cache_row(&mut inner)?;
        let data_commitment = size_key(data_root, 64);
        let chunk = UnpackedChunk {
            data_root: DataRoot(data_root),
            data_size: 64,
            data_path: proofs[1].clone().into(),
            bytes: data[32..64].to_vec().into(),
            tx_offset: TxChunkOffset::from(1),
        };

        PLACEMENT_READ_FAULT_MODULES.with(|faulty| *faulty.borrow_mut() = vec![storage_module.id]);
        let result = inner
            .handle_chunk_ingress_message(
                chunk,
                ChunkIngressSource::Fetched,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await;
        PLACEMENT_READ_FAULT_MODULES.with(|faulty| faulty.borrow_mut().clear());
        let error = result.expect_err("the placement read failure is returned");

        assert!(
            matches!(
                error,
                ChunkIngressError::Critical(CriticalChunkIngressError::DatabaseError)
            ),
            "{error:?}"
        );
        assert!(
            !crate::data_sync_service::ingress_error_is_invalid_peer_data(&error),
            "a local placement read failure is not the peer's fault"
        );
        assert!(
            !matches!(
                error,
                ChunkIngressError::Advisory(AdvisoryChunkIngressError::Overloaded)
            ),
            "data sync must requeue instead of retrying ingress forever"
        );
        assert!(
            inner
                .pending_chunks
                .read()
                .await
                .get(&data_commitment)
                .is_none(),
            "a fetched chunk does not park after a placement read failure"
        );
        Ok(())
    }

    /// The module holds the placement, but its data writes are paused, so
    /// nothing stores the chunk. Ingress answers "overloaded": the sender
    /// sends it again later, and it is not a fault of the sender.
    #[tokio::test]
    async fn placed_chunk_with_paused_writes_is_overloaded() -> eyre::Result<()> {
        use irys_types::PartitionChunkOffset;

        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-placement-paused")
            .build();
        let (mut inner, _receivers) = test_ingress_inner(&tmp, 8, 8);
        let (storage_module, data, data_root, proofs) = place_upload_without_cache_row(&mut inner)?;
        let chunk = UnpackedChunk {
            data_root: DataRoot(data_root),
            data_size: 64,
            data_path: proofs[1].clone().into(),
            bytes: data[32..64].to_vec().into(),
            tx_offset: TxChunkOffset::from(1),
        };

        storage_module.pause_data_writes();
        let error = inner
            .handle_chunk_ingress_message(
                chunk,
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await
            .expect_err("a chunk that nothing stores is not accepted");
        assert!(
            matches!(
                error,
                ChunkIngressError::Advisory(AdvisoryChunkIngressError::Overloaded)
            ),
            "{error:?}"
        );
        assert!(
            !crate::data_sync_service::ingress_error_is_invalid_peer_data(&error),
            "paused writes are not the sender's fault"
        );
        assert_eq!(
            storage_module.get_chunk_type(&PartitionChunkOffset::from(1)),
            Some(irys_domain::ChunkType::Entropy)
        );
        Ok(())
    }

    /// The placement is indexed and still `Uninitialized`. No module can write
    /// the chunk. The reply is overloaded, the replay key is not stored, and
    /// the sent body is parked.
    #[tokio::test]
    async fn placed_chunk_on_an_uninitialized_placement_is_overloaded() -> eyre::Result<()> {
        use irys_domain::StorageModulesReadGuard;
        use irys_types::PartitionChunkOffset;

        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-placement-uninitialized")
            .build();
        let (mut inner, _receivers) = test_ingress_inner(&tmp, 8, 8);
        let data: Vec<u8> = (0..64_u8).collect();
        let (data_root, proofs) = data_tree_with_proofs(&data)?;
        let storage_module = unpacked_placed_module(&inner.config, 0, 0, "hdd0", data_root)?;
        inner.storage_modules_guard = StorageModulesReadGuard::new(Arc::new(
            std::sync::RwLock::new(vec![Arc::clone(&storage_module)]),
        ));
        let chunk = UnpackedChunk {
            data_root: DataRoot(data_root),
            data_size: 64,
            data_path: proofs[1].clone().into(),
            bytes: data[32..64].to_vec().into(),
            tx_offset: TxChunkOffset::from(1),
        };
        let chunk_key = chunk.chunk_key(&inner.config.data_tree_geometry());
        let offset = PartitionChunkOffset::from(1);
        assert_eq!(
            storage_module.get_chunk_type(&offset),
            Some(irys_domain::ChunkType::Uninitialized),
            "the placement is not packed"
        );

        let commitment = chunk.data_commitment(&inner.config.data_tree_geometry());
        let error = inner
            .handle_chunk_ingress_message(
                chunk.clone(),
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await
            .expect_err("an unpacked placement does not store the chunk");
        assert_eq!(
            inner
                .pending_chunks
                .read()
                .await
                .get(&commitment)
                .and_then(|chunks| chunks.peek(&chunk.tx_offset)),
            Some(&chunk),
            "a sent body is parked: an HTTP upload does not retry"
        );

        assert!(
            matches!(
                error,
                ChunkIngressError::Advisory(AdvisoryChunkIngressError::Overloaded)
            ),
            "{error:?}"
        );
        assert!(
            !inner.recent_placed_chunks.read().await.contains(&chunk_key),
            "an unpacked placement must not cache the replay key"
        );
        assert_eq!(
            storage_module.get_chunk_type(&offset),
            Some(irys_domain::ChunkType::Uninitialized),
            "the chunk is not written"
        );
        Ok(())
    }

    /// The placement already holds the chunk as `Data`. The reply is success.
    /// The ingest count does not move, and the replay key is stored.
    #[tokio::test]
    async fn placed_chunk_already_stored_succeeds_without_another_ingest_count() -> eyre::Result<()>
    {
        use irys_types::PartitionChunkOffset;
        use std::sync::atomic::{AtomicU64, Ordering};

        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-placement-already-data")
            .build();
        let (mut inner, _receivers) = test_ingress_inner(&tmp, 8, 8);
        let (storage_module, data, data_root, proofs) = place_upload_without_cache_row(&mut inner)?;
        let chunk = UnpackedChunk {
            data_root: DataRoot(data_root),
            data_size: 64,
            data_path: proofs[1].clone().into(),
            bytes: data[32..64].to_vec().into(),
            tx_offset: TxChunkOffset::from(1),
        };
        let chunk_key = chunk.chunk_key(&inner.config.data_tree_geometry());
        let offset = PartitionChunkOffset::from(1);

        inner
            .handle_chunk_ingress_message(
                chunk.clone(),
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await?;
        storage_module.force_sync_pending_chunks()?;
        assert_eq!(
            storage_module.get_chunk_type(&offset),
            Some(irys_domain::ChunkType::Data),
            "the first send stores the chunk"
        );
        assert!(
            storage_module.is_data_chunk_durable_at(offset),
            "the stored chunk is durable before the replay"
        );
        assert!(
            !storage_module.has_in_flight_index_for(&chunk),
            "no write is in flight before the replay"
        );
        // The first send stored the key. Drop it so this send takes the
        // placed path again, instead of the recent-key shortcut.
        inner.recent_placed_chunks.write().await.pop(&chunk_key);

        let ingested = Arc::new(AtomicU64::new(0));
        super::super::metrics::CHUNK_INGESTED_OBSERVER
            .scope(Arc::clone(&ingested), async {
                inner
                    .handle_chunk_ingress_message(
                        chunk,
                        ChunkIngressSource::Sent,
                        ChunkBroadcastMode::Push,
                        ModuleWritePolicy::Await,
                    )
                    .await
            })
            .await?;
        assert_eq!(
            ingested.load(Ordering::Relaxed),
            0,
            "an already stored chunk does not count another ingest"
        );
        assert!(
            inner.recent_placed_chunks.read().await.contains(&chunk_key),
            "an already stored chunk keeps the replay key"
        );
        Ok(())
    }

    /// The offset list and the type read do not share a generation. A rollback
    /// in that gap can put another commitment's `Data` on the same offset.
    /// An external fetch of the original chunk must not be acknowledged, counted,
    /// or saved as a replay key.
    #[tokio::test(flavor = "current_thread")]
    async fn fetched_chunk_is_not_acked_when_another_commitment_reuses_the_offset()
    -> eyre::Result<()> {
        use irys_domain::ChunkType;
        use irys_domain::StorageModulesReadGuard;
        use irys_types::PartitionChunkOffset;
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-placement-generation")
            .build();
        let (mut inner, _receivers) = test_ingress_inner(&tmp, 8, 8);
        let data: Vec<u8> = (0..64_u8).collect();
        let (data_root, proofs) = data_tree_with_proofs(&data)?;
        let storage_module = unpacked_placed_module(&inner.config, 0, 0, "hdd0", data_root)?;
        inner.storage_modules_guard = StorageModulesReadGuard::new(Arc::new(
            std::sync::RwLock::new(vec![Arc::clone(&storage_module)]),
        ));
        let chunk = UnpackedChunk {
            data_root: DataRoot(data_root),
            data_size: 64,
            data_path: proofs[1].clone().into(),
            bytes: data[32..64].to_vec().into(),
            tx_offset: TxChunkOffset::from(1),
        };
        let geometry = inner.config.data_tree_geometry();
        let chunk_key = chunk.chunk_key(&geometry);
        let x_commitment = chunk.data_commitment(&geometry);
        let offset = PartitionChunkOffset::from(1);
        assert_eq!(
            storage_module.get_chunk_type(&offset),
            Some(ChunkType::Uninitialized),
            "X starts unpacked, so the writeable scan is empty"
        );
        assert_eq!(
            storage_module.partition_offsets_for_commitment_chunk(x_commitment, chunk.tx_offset)?,
            Some(vec![offset]),
            "X resolves to the offset the replacement will reuse"
        );

        let y_data: Vec<u8> = (64..128_u8).collect();
        let (y_root, _) = data_tree_with_proofs(&y_data)?;
        let replaced = Arc::new(AtomicBool::new(false));
        let replaced_hook = Arc::clone(&replaced);
        struct ClearPlacementHook;
        impl Drop for ClearPlacementHook {
            fn drop(&mut self) {
                LOCAL_PLACEMENT_BEFORE_CHUNK_TYPE.with(|hook| *hook.borrow_mut() = None);
            }
        }
        let _clear_placement_hook = ClearPlacementHook;
        LOCAL_PLACEMENT_BEFORE_CHUNK_TYPE.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |module: &StorageModule| {
                module
                    .rollback_unassigned_range(
                        PartitionChunkOffset::from(0),
                        PartitionChunkOffset::from(4),
                        std::slice::from_ref(&x_commitment),
                    )
                    .expect("rollback clears X before the type read");
                index_sixty_four_byte_upload(module, y_root).expect("Y is indexed where X was");
                assert!(
                    module.write_chunk(offset, vec![0x5A; 32], ChunkType::Data),
                    "Y's bytes must occupy the offset X resolved"
                );
                assert_eq!(
                    module.get_chunk_type(&offset),
                    Some(ChunkType::Data),
                    "the type read must be able to see Data"
                );
                replaced_hook.store(true, Ordering::SeqCst);
            }));
        });

        let ingested = Arc::new(AtomicU64::new(0));
        let result = super::super::metrics::CHUNK_INGESTED_OBSERVER
            .scope(Arc::clone(&ingested), async {
                inner
                    .handle_chunk_ingress_message(
                        chunk,
                        ChunkIngressSource::Fetched,
                        ChunkBroadcastMode::Announce,
                        ModuleWritePolicy::Await,
                    )
                    .await
            })
            .await;
        let has_key = inner.recent_placed_chunks.read().await.contains(&chunk_key);
        let count = ingested.load(Ordering::Relaxed);
        assert!(
            replaced.load(Ordering::SeqCst),
            "the check must stop between the offset list and the type read"
        );
        assert!(
            result.is_err() && count == 0 && !has_key,
            "Y's Data label acknowledged X: result={result:?} count={count} key={has_key}"
        );
        Ok(())
    }

    /// One node has two placements for the chunk. Accepting the first write
    /// must not hide the second module's pause or create a replay shortcut.
    /// Once writes resume, the retry fills the missing replica and is remembered.
    #[tokio::test]
    async fn placed_chunk_waits_for_every_local_placement_before_being_remembered()
    -> eyre::Result<()> {
        use irys_domain::StorageModulesReadGuard;
        use irys_types::PartitionChunkOffset;

        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-placement-two-modules")
            .build();
        let (mut inner, _receivers) = test_ingress_inner(&tmp, 8, 8);
        let (first_module, data, data_root, proofs) = place_upload_without_cache_row(&mut inner)?;
        let second_module = placed_module(&inner.config, 1, 0, "hdd1", data_root)?;
        inner.storage_modules_guard =
            StorageModulesReadGuard::new(Arc::new(std::sync::RwLock::new(vec![
                Arc::clone(&first_module),
                Arc::clone(&second_module),
            ])));
        let chunk = UnpackedChunk {
            data_root: DataRoot(data_root),
            data_size: 64,
            data_path: proofs[1].clone().into(),
            bytes: data[32..64].to_vec().into(),
            tx_offset: TxChunkOffset::from(1),
        };
        let chunk_key = chunk.chunk_key(&inner.config.data_tree_geometry());

        second_module.pause_data_writes();
        let error = inner
            .handle_chunk_ingress_message(
                chunk.clone(),
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await
            .expect_err("one paused placement keeps the whole write retryable");
        assert!(matches!(
            error,
            ChunkIngressError::Advisory(AdvisoryChunkIngressError::Overloaded)
        ));
        assert_eq!(
            first_module.get_chunk_type(&PartitionChunkOffset::from(1)),
            Some(irys_domain::ChunkType::Data),
            "the first placement accepted the initial write"
        );
        assert_eq!(
            second_module.get_chunk_type(&PartitionChunkOffset::from(1)),
            Some(irys_domain::ChunkType::Entropy),
            "the paused placement is still missing"
        );
        assert!(
            !inner.recent_placed_chunks.read().await.contains(&chunk_key),
            "a partial module outcome must not create the replay shortcut"
        );

        second_module.resume_data_writes();
        inner
            .handle_chunk_ingress_message(
                chunk,
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await?;
        assert_eq!(
            second_module.get_chunk_type(&PartitionChunkOffset::from(1)),
            Some(irys_domain::ChunkType::Data),
            "the retry writes the missing placement"
        );
        assert!(
            inner.recent_placed_chunks.read().await.contains(&chunk_key),
            "the replay shortcut is created only after every placement holds the chunk"
        );
        Ok(())
    }

    /// A finished write on one module must not hide another indexed module that
    /// still has no data. Both module orders stay retryable. After the empty
    /// module is packed, the resend fills it and only then saves the replay key.
    #[tokio::test]
    async fn a_writable_module_does_not_hide_an_uninitialized_replica() -> eyre::Result<()> {
        use irys_domain::StorageModulesReadGuard;
        use irys_types::PartitionChunkOffset;

        for writable_first in [true, false] {
            let tmp = irys_testing_utils::utils::TempDirBuilder::new()
                .prefix("ingress-uninitialized-replica")
                .build();
            let (mut inner, _receivers) = test_ingress_inner(&tmp, 8, 8);
            let data: Vec<u8> = (0..64_u8).collect();
            let (data_root, proofs) = data_tree_with_proofs(&data)?;
            let writable = placed_module(&inner.config, 0, 0, "hdd0", data_root)?;
            let unpacked = unpacked_placed_module(&inner.config, 1, 0, "hdd1", data_root)?;
            let modules = if writable_first {
                vec![Arc::clone(&writable), Arc::clone(&unpacked)]
            } else {
                vec![Arc::clone(&unpacked), Arc::clone(&writable)]
            };
            inner.storage_modules_guard =
                StorageModulesReadGuard::new(Arc::new(std::sync::RwLock::new(modules)));
            let chunk = UnpackedChunk {
                data_root: DataRoot(data_root),
                data_size: 64,
                data_path: proofs[1].clone().into(),
                bytes: data[32..64].to_vec().into(),
                tx_offset: TxChunkOffset::from(1),
            };
            let chunk_key = chunk.chunk_key(&inner.config.data_tree_geometry());
            let offset = PartitionChunkOffset::from(1);

            let error = inner
                .handle_chunk_ingress_message(
                    chunk.clone(),
                    ChunkIngressSource::Sent,
                    ChunkBroadcastMode::Push,
                    ModuleWritePolicy::Await,
                )
                .await
                .expect_err("a missing replica keeps the ingest retryable");
            assert!(
                matches!(
                    error,
                    ChunkIngressError::Advisory(AdvisoryChunkIngressError::PartialWrite)
                ),
                "writable_first={writable_first}: {error:?}"
            );
            assert_eq!(
                writable.get_chunk_type(&offset),
                Some(irys_domain::ChunkType::Data),
                "the writable module keeps the copy it stored"
            );
            assert_eq!(
                unpacked.get_chunk_type(&offset),
                Some(irys_domain::ChunkType::Uninitialized),
                "the uninitialized module is still empty"
            );
            assert!(
                !inner.recent_placed_chunks.read().await.contains(&chunk_key),
                "a missing replica must not install the replay key"
            );

            unpacked.pack_with_zeros();
            inner
                .handle_chunk_ingress_message(
                    chunk,
                    ChunkIngressSource::Sent,
                    ChunkBroadcastMode::Push,
                    ModuleWritePolicy::Await,
                )
                .await?;
            assert_eq!(
                unpacked.get_chunk_type(&offset),
                Some(irys_domain::ChunkType::Data),
                "writable_first={writable_first}: the resend fills the replica after it is packed"
            );
        }
        Ok(())
    }

    /// One module indexes the same upload at two starts. Chunk 1 is entropy at
    /// the first start and uninitialized at the second. A write of the entropy
    /// offset must not hide the other offset. After that offset is packed, a
    /// resend fills it.
    #[tokio::test]
    async fn one_module_does_not_hide_an_uninitialized_offset_of_the_same_upload()
    -> eyre::Result<()> {
        use irys_domain::{ChunkType, StorageModuleInfo, StorageModulesReadGuard};
        use irys_types::{
            DataTransactionHeader, DataTransactionHeaderV1, DataTransactionHeaderV1WithMetadata,
            DataTransactionMetadata, LedgerChunkOffset, LedgerChunkRange, PartitionChunkOffset,
            ledger_chunk_offset_ii, partition::PartitionAssignment, partition_chunk_offset_ii,
        };
        use nodit::interval::ii;

        for writes in [ModuleWritePolicy::Await, ModuleWritePolicy::Enqueue] {
            let tmp = irys_testing_utils::utils::TempDirBuilder::new()
                .prefix("ingress-two-starts")
                .build();
            let (mut inner, _receivers) = test_ingress_inner(&tmp, 8, 8);
            let data: Vec<u8> = (0..64_u8).collect();
            let (data_root, proofs) = data_tree_with_proofs(&data)?;
            let storage_module = Arc::new(StorageModule::new(
                &StorageModuleInfo {
                    id: 0,
                    partition_assignment: Some(PartitionAssignment {
                        ledger_id: Some(irys_types::DataLedger::Submit.into()),
                        slot_index: Some(0),
                        miner_address: irys_types::IrysAddress::from([0xAA; 20]),
                        partition_hash: H256::random(),
                        packing: irys_types::partition_packing::PartitionPacking::legacy(
                            &inner.config.consensus,
                        ),
                    }),
                    submodules: vec![(partition_chunk_offset_ii!(0, 4), "hdd0".into())],
                },
                &inner.config,
            )?);
            let data_tx = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
                tx: DataTransactionHeaderV1 {
                    data_root: DataRoot(data_root),
                    data_size: 64,
                    ..Default::default()
                },
                metadata: DataTransactionMetadata::new(),
            });
            storage_module.index_transaction_data(
                &data_tx,
                &vec![5, 6, 7, 8],
                LedgerChunkRange(ledger_chunk_offset_ii!(0, 1)),
                0,
                DataLedger::Submit,
            )?;
            storage_module.index_transaction_data(
                &data_tx,
                &vec![9, 10, 11, 12],
                LedgerChunkRange(ledger_chunk_offset_ii!(2, 3)),
                0,
                DataLedger::Submit,
            )?;
            let entropy = PartitionChunkOffset::from(1);
            let unpacked = PartitionChunkOffset::from(3);
            let chunk_len = inner.config.consensus.chunk_size as usize;
            assert!(storage_module.write_chunk(entropy, vec![0_u8; chunk_len], ChunkType::Entropy));
            storage_module.force_sync_pending_chunks()?;
            inner.storage_modules_guard = StorageModulesReadGuard::new(Arc::new(
                std::sync::RwLock::new(vec![Arc::clone(&storage_module)]),
            ));
            let chunk = UnpackedChunk {
                data_root: DataRoot(data_root),
                data_size: 64,
                data_path: proofs[1].clone().into(),
                bytes: data[32..64].to_vec().into(),
                tx_offset: TxChunkOffset::from(1),
            };
            let chunk_key = chunk.chunk_key(&inner.config.data_tree_geometry());
            let commitment = chunk.data_commitment(&inner.config.data_tree_geometry());
            assert_eq!(
                storage_module
                    .partition_offsets_for_commitment_chunk(commitment, chunk.tx_offset)?,
                Some(vec![entropy, unpacked]),
                "{writes:?}: chunk 1 is funded at both starts"
            );
            assert_eq!(
                storage_module.get_chunk_type(&entropy),
                Some(ChunkType::Entropy)
            );
            assert_eq!(
                storage_module.get_chunk_type(&unpacked),
                Some(ChunkType::Uninitialized)
            );

            let error = inner
                .handle_chunk_ingress_message(
                    chunk.clone(),
                    ChunkIngressSource::Sent,
                    ChunkBroadcastMode::Push,
                    writes,
                )
                .await
                .expect_err("an uninitialized funded offset keeps the ingest partial");
            assert!(
                matches!(
                    error,
                    ChunkIngressError::Advisory(AdvisoryChunkIngressError::PartialWrite)
                ),
                "{writes:?}: {error:?}"
            );
            assert!(
                !inner.recent_placed_chunks.read().await.contains(&chunk_key),
                "{writes:?}: a missing offset must not install the replay key"
            );
            assert_eq!(
                storage_module.get_chunk_type(&unpacked),
                Some(ChunkType::Uninitialized),
                "{writes:?}: the uninitialized offset is still empty"
            );
            if writes == ModuleWritePolicy::Await {
                assert_eq!(
                    storage_module.get_chunk_type(&entropy),
                    Some(ChunkType::Data),
                    "the awaited write keeps the offset it stored"
                );
            } else {
                assert!(
                    storage_module.is_data_write_pending_at(entropy),
                    "the queued write keeps the offset it selected"
                );
                storage_module.force_sync_pending_chunks()?;
            }

            assert!(storage_module.write_chunk(
                unpacked,
                vec![0_u8; chunk_len],
                ChunkType::Entropy
            ));
            storage_module.force_sync_pending_chunks()?;
            inner
                .handle_chunk_ingress_message(
                    chunk,
                    ChunkIngressSource::Sent,
                    ChunkBroadcastMode::Push,
                    writes,
                )
                .await?;
            storage_module.force_sync_pending_chunks()?;
            assert_eq!(
                storage_module.get_chunk_type(&unpacked),
                Some(ChunkType::Data),
                "{writes:?}: the resend fills the offset after it is packed"
            );
        }
        Ok(())
    }

    /// The placed path uses the HTTP enqueue policy: the request returns with
    /// the module lane occupied, before packing changes the entropy offset.
    #[tokio::test]
    async fn placed_chunk_enqueue_policy_returns_before_module_packing() -> eyre::Result<()> {
        use irys_types::PartitionChunkOffset;

        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-placement-enqueue")
            .build();
        let (mut inner, _receivers) = test_ingress_inner(&tmp, 8, 8);
        let (storage_module, data, data_root, proofs) = place_upload_without_cache_row(&mut inner)?;
        let chunk = UnpackedChunk {
            data_root: DataRoot(data_root),
            data_size: 64,
            data_path: proofs[1].clone().into(),
            bytes: data[32..64].to_vec().into(),
            tx_offset: TxChunkOffset::from(1),
        };
        let offset = PartitionChunkOffset::from(1);

        inner
            .handle_chunk_ingress_message(
                chunk,
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Enqueue,
            )
            .await?;

        assert!(
            storage_module.is_data_write_pending_at(offset),
            "the placed body is queued on the module lane"
        );
        assert_eq!(
            storage_module.get_chunk_type(&offset),
            Some(irys_domain::ChunkType::Entropy),
            "the placed path returned before the lane packed the body"
        );
        storage_module.force_sync_pending_chunks()?;
        assert_eq!(
            storage_module.get_chunk_type(&offset),
            Some(irys_domain::ChunkType::Data)
        );
        Ok(())
    }

    fn chunk_past_the_partition(data: &[u8], data_root: H256, proofs: &[Vec<u8>]) -> UnpackedChunk {
        UnpackedChunk {
            data_root: DataRoot(data_root),
            data_size: 64,
            data_path: proofs[1].clone().into(),
            bytes: data[32..64].to_vec().into(),
            tx_offset: TxChunkOffset::from(1),
        }
    }

    /// The upload crosses the partition. Chunk 1 has no local offset. Success
    /// without a write would save a replay key for a copy this module does
    /// not hold. Both write policies must refuse that.
    #[tokio::test]
    async fn cross_partition_chunk_is_not_stored_for_either_write_policy() -> eyre::Result<()> {
        for writes in [ModuleWritePolicy::Await, ModuleWritePolicy::Enqueue] {
            let tmp = irys_testing_utils::utils::TempDirBuilder::new()
                .prefix("ingress-cross-partition")
                .build();
            let (mut inner, _receivers) = test_ingress_inner(&tmp, 8, 8);
            let (storage_module, data, data_root, proofs) =
                place_upload_crossing_partition(&mut inner)?;
            let chunk = chunk_past_the_partition(&data, data_root, &proofs);
            let chunk_key = chunk.chunk_key(&inner.config.data_tree_geometry());
            let commitment = chunk.data_commitment(&inner.config.data_tree_geometry());
            assert_eq!(
                storage_module
                    .partition_offsets_for_commitment_chunk(commitment, TxChunkOffset::from(0),)?,
                Some(vec![irys_types::PartitionChunkOffset::from(4)]),
                "chunk 0 of the upload lands on the last offset of this partition"
            );
            assert_eq!(
                storage_module
                    .partition_offsets_for_commitment_chunk(commitment, chunk.tx_offset)?,
                Some(vec![]),
                "chunk 1 is indexed and has no offset in this partition"
            );

            let result = inner
                .handle_chunk_ingress_message(
                    chunk,
                    ChunkIngressSource::Sent,
                    ChunkBroadcastMode::Push,
                    writes,
                )
                .await;
            assert!(
                !inner.recent_placed_chunks.read().await.contains(&chunk_key),
                "{writes:?} saved a replay key with no local copy: {result:?}"
            );
        }
        Ok(())
    }

    /// A sent chunk with no local offset uses the missing-placement park.
    /// A full pending map must fail the ingress. It must not report success.
    #[tokio::test]
    async fn cross_partition_send_propagates_a_failed_park() -> eyre::Result<()> {
        for writes in [ModuleWritePolicy::Await, ModuleWritePolicy::Enqueue] {
            let tmp = irys_testing_utils::utils::TempDirBuilder::new()
                .prefix("ingress-cross-partition-park")
                .build();
            let (mut inner, _receivers) = test_ingress_inner(&tmp, 0, 0);
            let (_storage_module, data, data_root, proofs) =
                place_upload_crossing_partition(&mut inner)?;
            let chunk = chunk_past_the_partition(&data, data_root, &proofs);
            let chunk_key = chunk.chunk_key(&inner.config.data_tree_geometry());

            let error = inner
                .handle_chunk_ingress_message(
                    chunk,
                    ChunkIngressSource::Sent,
                    ChunkBroadcastMode::Push,
                    writes,
                )
                .await
                .expect_err("a failed park is not a stored chunk");
            assert!(
                matches!(
                    error,
                    ChunkIngressError::Advisory(
                        AdvisoryChunkIngressError::PreHeaderOffsetExceedsCap
                    )
                ),
                "{writes:?}: {error:?}"
            );
            assert!(
                !inner.recent_placed_chunks.read().await.contains(&chunk_key),
                "{writes:?} saved a replay key after the park failed"
            );
        }
        Ok(())
    }

    /// An external fetch of a chunk this partition does not hold is not success.
    #[tokio::test]
    async fn fetched_cross_partition_chunk_reports_no_local_placement() -> eyre::Result<()> {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-cross-partition-fetch")
            .build();
        let (mut inner, _receivers) = test_ingress_inner(&tmp, 8, 8);
        let (_storage_module, data, data_root, proofs) =
            place_upload_crossing_partition(&mut inner)?;
        let chunk = chunk_past_the_partition(&data, data_root, &proofs);
        let chunk_key = chunk.chunk_key(&inner.config.data_tree_geometry());

        let error = inner
            .handle_chunk_ingress_message(
                chunk,
                ChunkIngressSource::Fetched,
                ChunkBroadcastMode::Announce,
                ModuleWritePolicy::Await,
            )
            .await
            .expect_err("a fetch with no local offset is not stored");
        match error {
            ChunkIngressError::Advisory(AdvisoryChunkIngressError::Other(message)) => {
                assert!(message.contains("no local storage placement"), "{message}");
            }
            other => panic!("expected the missing-placement advisory, got {other:?}"),
        }
        assert!(
            !inner.recent_placed_chunks.read().await.contains(&chunk_key),
            "a fetch with no local offset must not save the replay key"
        );
        Ok(())
    }

    /// Slot 1 is parked after it indexed upload chunk 1 on entropy. Slot 0
    /// still names the commitment, but chunk 1 is outside that slot. The parked
    /// module's entropy is not a placement: no write, no ingest count, no replay
    /// key. A fetch reports the missing placement. A send whose park fails
    /// reports the pending cap.
    #[tokio::test]
    async fn parked_replica_is_not_the_only_placement_for_either_write_policy() -> eyre::Result<()>
    {
        use irys_domain::ChunkType;
        use irys_types::PartitionChunkOffset;
        use std::sync::atomic::{AtomicU64, Ordering};

        for writes in [ModuleWritePolicy::Await, ModuleWritePolicy::Enqueue] {
            for source in [ChunkIngressSource::Sent, ChunkIngressSource::Fetched] {
                let pending_cap = if source == ChunkIngressSource::Sent {
                    0
                } else {
                    8
                };
                let tmp = irys_testing_utils::utils::TempDirBuilder::new()
                    .prefix("ingress-parked-replica")
                    .build();
                let (mut inner, _receivers) = test_ingress_inner(&tmp, pending_cap, pending_cap);
                let (slot0, slot1, data, data_root, proofs) =
                    place_upload_crossing_two_slots(&mut inner)?;
                let chunk = chunk_past_the_partition(&data, data_root, &proofs);
                let chunk_key = chunk.chunk_key(&inner.config.data_tree_geometry());
                let commitment = chunk.data_commitment(&inner.config.data_tree_geometry());
                let parked_offset = PartitionChunkOffset::from(0);
                assert_eq!(
                    slot0.partition_offsets_for_commitment_chunk(
                        commitment,
                        TxChunkOffset::from(0)
                    )?,
                    Some(vec![PartitionChunkOffset::from(4)]),
                    "{writes:?}/{source:?}: slot 0 holds upload chunk 0"
                );
                assert_eq!(
                    slot0.partition_offsets_for_commitment_chunk(commitment, chunk.tx_offset)?,
                    Some(vec![]),
                    "{writes:?}/{source:?}: upload chunk 1 is outside slot 0"
                );
                assert_eq!(
                    slot1.partition_offsets_for_commitment_chunk(commitment, chunk.tx_offset)?,
                    Some(vec![parked_offset]),
                    "{writes:?}/{source:?}: upload chunk 1 is slot 1 local offset 0"
                );
                assert_eq!(
                    slot1.get_chunk_type(&parked_offset),
                    Some(ChunkType::Entropy)
                );
                assert!(slot1.park_assignment().is_some());

                let ingested = Arc::new(AtomicU64::new(0));
                let result = super::super::metrics::CHUNK_INGESTED_OBSERVER
                    .scope(Arc::clone(&ingested), async {
                        inner
                            .handle_chunk_ingress_message(
                                chunk,
                                source,
                                ChunkBroadcastMode::Announce,
                                writes,
                            )
                            .await
                    })
                    .await;
                let has_key = inner.recent_placed_chunks.read().await.contains(&chunk_key);
                let count = ingested.load(Ordering::Relaxed);
                assert_eq!(
                    slot1.get_chunk_type(&parked_offset),
                    Some(ChunkType::Entropy),
                    "{writes:?}/{source:?}: the parked module must stay entropy"
                );
                assert!(
                    !slot1.is_data_write_pending_at(parked_offset),
                    "{writes:?}/{source:?}: the parked module must not queue the chunk"
                );
                assert_eq!(
                    count, 0,
                    "{writes:?}/{source:?}: a parked replica must not count an ingest"
                );
                assert!(
                    !has_key,
                    "{writes:?}/{source:?}: a parked replica must not install the replay key"
                );
                let error = result.expect_err("a parked replica is not a stored placement");
                match source {
                    ChunkIngressSource::Fetched => match error {
                        ChunkIngressError::Advisory(AdvisoryChunkIngressError::Other(message)) => {
                            assert!(
                                message.contains("no local storage placement"),
                                "{writes:?}: {message}"
                            );
                        }
                        other => panic!(
                            "{writes:?}: expected the missing-placement advisory, got {other:?}"
                        ),
                    },
                    ChunkIngressSource::Sent => assert!(
                        matches!(
                            error,
                            ChunkIngressError::Advisory(
                                AdvisoryChunkIngressError::PreHeaderOffsetExceedsCap
                            )
                        ),
                        "{writes:?}: {error:?}"
                    ),
                }
            }
        }
        Ok(())
    }

    /// The lane resolved the placement, then reset cleared it and queued
    /// entropy. The awaited write reserves nothing. Ingress must not count
    /// the chunk or save the replay key.
    #[tokio::test]
    async fn reset_during_awaited_write_does_not_count_or_remember_the_chunk() -> eyre::Result<()> {
        use irys_domain::EntropyWrite;
        use irys_types::PartitionChunkOffset;
        use std::sync::atomic::{AtomicU64, Ordering};

        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-reset-during-write")
            .build();
        let (mut inner, _receivers) = test_ingress_inner(&tmp, 8, 8);
        let (storage_module, data, data_root, proofs) = place_upload_without_cache_row(&mut inner)?;
        let chunk = UnpackedChunk {
            data_root: DataRoot(data_root),
            data_size: 64,
            data_path: proofs[1].clone().into(),
            bytes: data[32..64].to_vec().into(),
            tx_offset: TxChunkOffset::from(1),
        };
        let chunk_key = chunk.chunk_key(&inner.config.data_tree_geometry());
        let offset = PartitionChunkOffset::from(1);
        let ingested = Arc::new(AtomicU64::new(0));
        let ingested_thread = Arc::clone(&ingested);

        storage_module.pause_next_occupy_after_resolve_for_test();
        let worker = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");
            runtime.block_on(super::super::metrics::CHUNK_INGESTED_OBSERVER.scope(
                ingested_thread,
                async move {
                    let result = inner
                        .handle_chunk_ingress_message(
                            chunk,
                            ChunkIngressSource::Sent,
                            ChunkBroadcastMode::Push,
                            ModuleWritePolicy::Await,
                        )
                        .await;
                    let has_key = inner.recent_placed_chunks.read().await.contains(&chunk_key);
                    (result, has_key)
                },
            ))
        });

        let arrived =
            storage_module.occupy_resolve_pause_arrived_for_test(std::time::Duration::from_secs(5));
        if arrived {
            let assignment = storage_module
                .partition_assignment()
                .expect("the module is assigned before reset");
            let mut capacity = assignment;
            capacity.ledger_id = None;
            capacity.slot_index = None;
            capacity.partition_hash = H256::repeat_byte(0x11);
            storage_module
                .reset_with_assignment(Some(capacity), 1)
                .expect("reset");
            let packed_for = storage_module
                .partition_assignment()
                .expect("reset installed the capacity assignment")
                .entropy_identity();
            assert_eq!(
                storage_module.write_entropy_chunk(offset, vec![0x22; 32], packed_for),
                EntropyWrite::Queued,
                "post-reset entropy is queued under the new assignment"
            );
        }
        storage_module.release_occupy_resolve_pause_for_test();
        let (result, has_key) = worker.join().expect("ingress thread");

        assert!(arrived, "occupy did not pause after resolving placements");
        assert_ne!(
            storage_module.get_chunk_type(&offset),
            Some(irys_domain::ChunkType::Data),
            "the unreserved occupy must not pack the post-reset entropy"
        );
        let count = ingested.load(Ordering::Relaxed);
        assert!(
            result.is_err() && count == 0 && !has_key,
            "unreserved occupy was acknowledged: result={result:?} count={count} key={has_key}"
        );
        Ok(())
    }

    /// The writeable scan saw entropy. The module then resets before the lane's
    /// second placement lookup. The storage error is returned, the replay key
    /// stays clear, the ingest is not counted, and the sent body stays parked
    /// so the next header can drain it.
    #[tokio::test(flavor = "current_thread")]
    async fn reset_before_the_second_placement_lookup_parks_a_sent_body() -> eyre::Result<()> {
        use irys_database::cached_chunk_by_chunk_offset;
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

        for writes in [ModuleWritePolicy::Await, ModuleWritePolicy::Enqueue] {
            let tmp = irys_testing_utils::utils::TempDirBuilder::new()
                .prefix("ingress-reset-before-second-lookup")
                .build();
            let (mut inner, _receivers) = test_ingress_inner(&tmp, 8, 8);
            let (_storage_module, data, data_root, proofs) =
                place_upload_without_cache_row(&mut inner)?;
            let chunk = UnpackedChunk {
                data_root: DataRoot(data_root),
                data_size: 64,
                data_path: proofs[1].clone().into(),
                bytes: data[32..64].to_vec().into(),
                tx_offset: TxChunkOffset::from(1),
            };
            let geometry = inner.config.data_tree_geometry();
            let chunk_key = chunk.chunk_key(&geometry);
            let commitment = chunk.data_commitment(&geometry);
            let reset_ran = Arc::new(AtomicBool::new(false));
            let reset_flag = Arc::clone(&reset_ran);
            struct ClearOffsetHook;
            impl Drop for ClearOffsetHook {
                fn drop(&mut self) {
                    MODULE_WRITE_AFTER_OFFSETS.with(|hook| *hook.borrow_mut() = None);
                }
            }
            let clear_offset_hook = ClearOffsetHook;
            MODULE_WRITE_AFTER_OFFSETS.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move |module: &Arc<StorageModule>| {
                    module
                        .reset()
                        .expect("reset before the second placement lookup");
                    reset_flag.store(true, Ordering::SeqCst);
                }));
            });

            let ingested = Arc::new(AtomicU64::new(0));
            let result = super::super::metrics::CHUNK_INGESTED_OBSERVER
                .scope(Arc::clone(&ingested), async {
                    inner
                        .handle_chunk_ingress_message(
                            chunk.clone(),
                            ChunkIngressSource::Sent,
                            ChunkBroadcastMode::Push,
                            writes,
                        )
                        .await
                })
                .await;
            drop(clear_offset_hook);
            let has_key = inner.recent_placed_chunks.read().await.contains(&chunk_key);
            let count = ingested.load(Ordering::Relaxed);
            let parked = inner
                .pending_chunks
                .read()
                .await
                .get(&commitment)
                .and_then(|chunks| chunks.peek(&chunk.tx_offset))
                .is_some_and(|parked| parked.bytes == chunk.bytes);
            assert!(
                reset_ran.load(Ordering::SeqCst),
                "{writes:?}: the reset must run after the writeable scan"
            );
            assert!(
                result.is_err() && count == 0 && !has_key && parked,
                "{writes:?}: storage error was not parked: result={result:?} count={count} key={has_key} parked={parked}"
            );

            inner.chunk_data_writer = super::super::chunk_data_writer::ChunkDataWriter::spawn(
                inner.irys_db.clone(),
                inner.config.irys_signer().address(),
                inner.config.data_tree_geometry(),
                8,
                &tokio::runtime::Handle::current(),
            );
            insert_cached_data_root(&inner.irys_db, data_root, 64);
            inner.process_pending_chunks_for_root(commitment).await;
            inner.irys_db.view_cache_eyre(|tx| {
                let (_, cached) = cached_chunk_by_chunk_offset(tx, commitment, chunk.tx_offset)?
                    .expect("the header drains the parked body");
                assert_eq!(cached.chunk, Some(chunk.bytes.clone()));
                Ok(())
            })?;
        }
        Ok(())
    }

    /// Enqueue returns before the sweep packs. A pause cancels that queue.
    /// The replay key must still be clear, so the resend before the header
    /// can store the chunk.
    #[tokio::test]
    async fn cancelled_queued_write_is_stored_on_resend_before_the_header() -> eyre::Result<()> {
        use irys_types::PartitionChunkOffset;

        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-cancelled-enqueue")
            .build();
        let (mut inner, _receivers) = test_ingress_inner(&tmp, 8, 8);
        let (storage_module, data, data_root, proofs) = place_upload_without_cache_row(&mut inner)?;
        let chunk = UnpackedChunk {
            data_root: DataRoot(data_root),
            data_size: 64,
            data_path: proofs[1].clone().into(),
            bytes: data[32..64].to_vec().into(),
            tx_offset: TxChunkOffset::from(1),
        };
        let chunk_key = chunk.chunk_key(&inner.config.data_tree_geometry());
        let offset = PartitionChunkOffset::from(1);

        inner
            .handle_chunk_ingress_message(
                chunk.clone(),
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Enqueue,
            )
            .await?;
        let key_after_enqueue = inner.recent_placed_chunks.read().await.contains(&chunk_key);
        assert!(
            storage_module.is_data_write_pending_at(offset),
            "the body is queued"
        );
        assert_eq!(
            storage_module.get_chunk_type(&offset),
            Some(irys_domain::ChunkType::Entropy),
            "enqueue returned before the sweep"
        );

        storage_module.pause_data_writes();
        assert!(
            !storage_module.is_data_write_pending_at(offset),
            "pause cancels the queued write"
        );
        storage_module.resume_data_writes();
        inner
            .handle_chunk_ingress_message(
                chunk,
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Enqueue,
            )
            .await?;
        storage_module.force_sync_pending_chunks()?;
        assert_eq!(
            storage_module.get_chunk_type(&offset),
            Some(irys_domain::ChunkType::Data),
            "the resend after a cancelled queue must store the chunk (key after enqueue: {key_after_enqueue})"
        );
        assert!(
            !key_after_enqueue,
            "a queued write is not a stored copy, so it must not save the replay key"
        );
        Ok(())
    }

    /// The module is at its pending-memory ceiling and the pending map still
    /// has room. The sent body parks. The header's drain commits that body.
    #[tokio::test]
    async fn full_module_parks_a_sent_body_until_the_header_drains_it() -> eyre::Result<()> {
        use irys_database::cached_chunk_by_chunk_offset;
        use irys_domain::StorageModulesReadGuard;

        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-full-module-park")
            .build();
        let (mut inner, _receivers) = test_ingress_inner(&tmp, 8, 8);
        let mut node_config = inner.config.node_config.clone();
        node_config.storage.max_pending_write_bytes = Some(1);
        inner.config = irys_types::Config::new(node_config, inner.config.peer_id());

        let first = valid_single_chunk(vec![1; 32]);
        let second = valid_single_chunk(vec![2; 32]);
        let module = indexed_module(&inner.config, &[&first, &second]);
        inner.storage_modules_guard = StorageModulesReadGuard::new(Arc::new(
            std::sync::RwLock::new(vec![Arc::clone(&module)]),
        ));
        enqueue_chunk_to_assigned_modules(&[Arc::clone(&module)], &first)?;
        assert!(
            module.pending_write_bytes() >= module.pending_memory_ceiling_bytes(),
            "the first body fills the pending-memory ceiling"
        );

        let chunk_key = second.chunk_key(&inner.config.data_tree_geometry());
        let commitment = second.data_commitment(&inner.config.data_tree_geometry());
        assert_eq!(
            module.partition_offsets_for_commitment_chunk(commitment, second.tx_offset)?,
            Some(vec![irys_types::PartitionChunkOffset::from(1)]),
            "the second chunk has a local placement"
        );
        let error = inner
            .handle_chunk_ingress_message(
                second.clone(),
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Enqueue,
            )
            .await
            .expect_err("a full module does not accept the body");
        assert!(
            matches!(
                error,
                ChunkIngressError::Advisory(AdvisoryChunkIngressError::Overloaded)
            ),
            "{error:?}"
        );
        assert_eq!(
            inner
                .pending_chunks
                .read()
                .await
                .get(&commitment)
                .and_then(|chunks| chunks.peek(&second.tx_offset))
                .map(|parked| parked.bytes.clone()),
            Some(second.bytes.clone()),
            "the sent body is parked while the module is full"
        );
        assert!(
            !inner.recent_placed_chunks.read().await.contains(&chunk_key),
            "an incomplete module write must not save the replay key"
        );

        inner.chunk_data_writer = super::super::chunk_data_writer::ChunkDataWriter::spawn(
            inner.irys_db.clone(),
            inner.config.irys_signer().address(),
            inner.config.data_tree_geometry(),
            8,
            &tokio::runtime::Handle::current(),
        );
        insert_cached_data_root(&inner.irys_db, second.data_root.0, second.data_size);
        inner.process_pending_chunks_for_root(commitment).await;
        inner.irys_db.view_cache_eyre(|tx| {
            let (_, cached) = cached_chunk_by_chunk_offset(tx, commitment, TxChunkOffset::from(0))?
                .expect("the drain commits the parked body");
            assert_eq!(cached.chunk, Some(second.bytes.clone()));
            Ok(())
        })?;
        Ok(())
    }

    /// A forged chunk is rejected from its own commitment before ingress reads
    /// the matching placement. It is not parked or written.
    #[tokio::test]
    async fn invalid_chunk_is_rejected_before_a_placement_read() -> eyre::Result<()> {
        use irys_types::PartitionChunkOffset;

        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-placement-wrong-chunk")
            .build();
        let (mut inner, mut receivers) = test_ingress_inner(&tmp, 8, 8);
        let (storage_module, data, data_root, proofs) = place_upload_without_cache_row(&mut inner)?;
        let data_commitment = size_key(data_root, 64);
        let mut wrong_bytes = data[32..64].to_vec();
        wrong_bytes[0] ^= 1;
        let chunk = UnpackedChunk {
            data_root: DataRoot(data_root),
            data_size: 64,
            data_path: proofs[1].clone().into(),
            bytes: wrong_bytes.into(),
            tx_offset: TxChunkOffset::from(1),
        };

        let placement_reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        PLACEMENT_READ_OBSERVER.with(|observer| {
            *observer.borrow_mut() = Some(Arc::clone(&placement_reads));
        });
        let result = inner
            .handle_chunk_ingress_message(
                chunk,
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await;
        PLACEMENT_READ_OBSERVER.with(|observer| *observer.borrow_mut() = None);
        let error = result.expect_err("a chunk with a forged proof is rejected");
        assert_eq!(
            placement_reads.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "proof verification must run before any storage-module index read"
        );
        assert!(
            matches!(
                error,
                ChunkIngressError::Critical(CriticalChunkIngressError::InvalidProof)
            ),
            "{error:?}"
        );
        assert!(
            crate::data_sync_service::ingress_error_is_invalid_peer_data(&error),
            "a wrong chunk under an anchored commitment is the sender's fault"
        );
        for offset in 0..2_u32 {
            assert_eq!(
                storage_module.get_chunk_type(&PartitionChunkOffset::from(offset)),
                Some(irys_domain::ChunkType::Entropy),
                "nothing is written at offset {offset}"
            );
        }
        assert!(
            inner
                .pending_chunks
                .read()
                .await
                .get(&data_commitment)
                .is_none(),
            "a rejected chunk does not park"
        );
        assert_no_cache_state(&inner, data_commitment);
        assert!(
            receivers.gossip_broadcast.try_recv().is_err(),
            "a rejected chunk is not gossiped"
        );
        Ok(())
    }

    /// Once an honest pre-header chunk is parked, forged bytes for its exact
    /// commitment and offset fail verification and leave the honest body in place.
    #[tokio::test]
    async fn forged_chunk_cannot_replace_an_honest_parked_chunk() {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-park-reject-replacement")
            .build();
        let (inner, _receivers) = test_ingress_inner(&tmp, 8, 8);
        let honest = valid_single_chunk(vec![0x42; 32]);
        let data_commitment = honest.data_commitment(&irys_types::data_tree::Geometry::TESTING);
        inner
            .handle_chunk_ingress_message(
                honest.clone(),
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await
            .expect("valid chunk parks while its header is unknown");

        let mut forged = honest.clone();
        forged.bytes.0[0] ^= 1;
        let error = inner
            .handle_chunk_ingress_message(
                forged,
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await
            .expect_err("forged replacement must be rejected");

        assert!(matches!(
            error,
            ChunkIngressError::Critical(CriticalChunkIngressError::InvalidProof)
        ));
        let pending = inner.pending_chunks.read().await;
        assert_eq!(
            pending
                .get(&data_commitment)
                .and_then(|chunks| chunks.peek(&honest.tx_offset)),
            Some(&honest),
            "the honest parked chunk must not be replaced"
        );
    }

    /// A valid chunk with no placement and no cache row parks under its own
    /// commitment.
    #[tokio::test]
    async fn chunk_with_no_placement_and_no_cache_row_parks() -> eyre::Result<()> {
        use irys_types::PartitionChunkOffset;

        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-no-placement-no-row")
            .build();
        let (mut inner, _receivers) = test_ingress_inner(&tmp, 8, 8);
        let (storage_module, _data, _data_root, _proofs) =
            place_upload_without_cache_row(&mut inner)?;
        let (_, chunks) = valid_chunks(0x39, 3);
        let chunk = chunks[1].clone();
        let data_commitment = chunk.data_commitment(&irys_types::data_tree::Geometry::TESTING);

        inner
            .handle_chunk_ingress_message(
                chunk,
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await
            .expect("a chunk that waits for its header parks; it is not a fault");

        let pending = inner.pending_chunks.read().await;
        let parked = pending
            .get(&data_commitment)
            .expect("the chunk parks under its own commitment");
        assert!(parked.peek(&TxChunkOffset::from(1)).is_some());
        drop(pending);
        assert_eq!(
            storage_module.get_chunk_type(&PartitionChunkOffset::from(1)),
            Some(irys_domain::ChunkType::Entropy),
            "a parked chunk is not written to the module"
        );
        Ok(())
    }

    /// A second ingress while another write still occupies the offset must
    /// succeed. The body is already in the cache, so the sender should stop.
    /// The chunk key is not remembered: the occupying write may still fail.
    #[tokio::test]
    async fn in_flight_duplicate_write_returns_ok() -> eyre::Result<()> {
        use irys_domain::{StorageModule, StorageModuleInfo};
        use irys_testing_utils::utils::TempDirBuilder;
        use irys_types::{
            Config, ConsensusConfig, DataTransactionHeader, DataTransactionHeaderV1,
            DataTransactionMetadata, LedgerChunkOffset, LedgerChunkRange, NodeConfig,
            PartitionChunkOffset, TxChunkOffset, ledger_chunk_offset_ii,
            partition::PartitionAssignment, partition_chunk_offset_ii,
        };
        use nodit::interval::ii;
        use std::num::NonZeroUsize;
        use std::thread::JoinHandle;
        use std::time::Duration;

        let tmp = TempDirBuilder::new()
            .prefix("ingress_in_flight_dup")
            .with_tracing()
            .build();
        let node_config = NodeConfig {
            consensus: irys_types::ConsensusOptions::Custom(ConsensusConfig {
                chunk_size: 5,
                // Four segments do not divide five bytes.
                segments_per_chunk: 1,
                num_chunks_in_partition: 5,
                ..ConsensusConfig::testing()
            }),
            base_directory: tmp.path().to_path_buf(),
            ..NodeConfig::testing()
        };
        let config = Config::new_with_random_peer_id(node_config);
        let storage_module = Arc::new(StorageModule::new(
            &StorageModuleInfo {
                id: 0,
                partition_assignment: Some(PartitionAssignment {
                    ledger_id: Some(irys_types::DataLedger::Submit.into()),
                    slot_index: Some(0),
                    miner_address: irys_types::IrysAddress::from([0xAA; 20]),
                    partition_hash: H256::random(),
                    packing: irys_types::partition_packing::PartitionPacking::legacy(
                        &config.consensus,
                    ),
                }),
                submodules: vec![(partition_chunk_offset_ii!(0, 4), "hdd0".into())],
            },
            &config,
        )?);
        storage_module.pack_with_zeros();
        storage_module.force_sync_pending_chunks()?;
        let data_root = H256::random();
        let data_tx = DataTransactionHeader::V1(irys_types::DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1 {
                data_root: DataRoot(data_root),
                data_size: 5,
                ..Default::default()
            },
            metadata: DataTransactionMetadata::new(),
        });
        storage_module.index_transaction_data(
            &data_tx,
            &vec![5, 6, 7, 8],
            LedgerChunkRange(ledger_chunk_offset_ii!(0, 0)),
            0,
            DataLedger::Submit,
        )?;
        let chunk = UnpackedChunk {
            data_root: DataRoot(data_root),
            data_size: 5,
            data_path: vec![4, 3, 2, 1].into(),
            bytes: vec![0, 1, 2, 3, 4].into(),
            tx_offset: TxChunkOffset::from(0),
        };

        struct FinishWriter {
            module: Arc<StorageModule>,
            writer: Option<JoinHandle<Result<(), irys_domain::WriteDataChunkError>>>,
        }
        impl Drop for FinishWriter {
            fn drop(&mut self) {
                self.module.release_ingress_occupy_hold_for_test();
                if let Some(handle) = self.writer.take() {
                    drop(handle.join());
                }
            }
        }
        impl FinishWriter {
            fn finish(mut self) -> Result<(), irys_domain::WriteDataChunkError> {
                self.module.release_ingress_occupy_hold_for_test();
                let handle = self.writer.take().expect("writer thread");
                handle.join().expect("writer thread")
            }
        }

        storage_module.hold_ingress_after_occupy_for_test();
        let module = Arc::clone(&storage_module);
        let queued = chunk.clone();
        let hold = FinishWriter {
            module: Arc::clone(&storage_module),
            writer: Some(std::thread::spawn(move || module.write_data_chunk(&queued))),
        };
        assert!(
            storage_module.ingress_occupy_hold_arrived_for_test(Duration::from_secs(5)),
            "first write did not stop after occupying the offset"
        );
        assert!(
            storage_module.has_in_flight_index_for(&chunk),
            "precondition: the first write must still be queued"
        );
        let chunk_key = chunk.chunk_key(&config.data_tree_geometry());
        let recent = RwLock::new(LruCache::new(NonZeroUsize::new(8).expect("nonzero")));
        // A key left over from an earlier upload of the same data.
        recent.write().await.put(chunk_key, ());
        remember_after_module_writes(
            &recent,
            chunk_key,
            write_chunk_to_assigned_modules(&[Arc::clone(&storage_module)], &chunk).await,
        )
        .await
        .expect("an in-flight duplicate must not be rejected as Overloaded");
        assert!(
            !recent.read().await.contains(&chunk_key),
            "the occupying sender's retry must not stop at recent_valid_chunks"
        );
        assert!(
            storage_module.has_in_flight_index_for(&chunk),
            "the second call must not clear the in-flight placement"
        );
        hold.finish()
            .expect("paused write should finish after release");
        assert!(
            !storage_module.has_in_flight_index_for(&chunk),
            "the occupancy mark is gone once the first write finishes"
        );
        Ok(())
    }

    /// A duplicate accepted while another write occupies the offset must not
    /// absorb that write's retry. When the occupying write fails, its
    /// sender's retry reaches the storage module and writes the offset.
    #[tokio::test]
    async fn retry_after_a_failed_occupying_write_writes_the_offset() -> eyre::Result<()> {
        use irys_domain::{StorageModule, StorageModuleInfo, StorageModulesReadGuard};
        use irys_types::{
            DataTransactionHeader, DataTransactionHeaderV1, DataTransactionHeaderV1WithMetadata,
            DataTransactionMetadata, LedgerChunkOffset, LedgerChunkRange, PartitionChunkOffset,
            ledger_chunk_offset_ii, partition::PartitionAssignment, partition_chunk_offset_ii,
        };
        use nodit::interval::ii;
        use std::time::Duration;

        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-failed-occupier-retry")
            .build();
        let (mut inner, _receivers) = test_ingress_inner(&tmp, 8, 8);
        inner.chunk_data_writer = super::super::chunk_data_writer::ChunkDataWriter::spawn(
            inner.irys_db.clone(),
            inner.config.irys_signer().address(),
            inner.config.data_tree_geometry(),
            8,
            &tokio::runtime::Handle::current(),
        );
        let chunk = valid_single_chunk(vec![9_u8; 32]);
        insert_cached_data_root(&inner.irys_db, chunk.data_root.0, chunk.data_size);
        let storage_module = Arc::new(StorageModule::new(
            &StorageModuleInfo {
                id: 0,
                partition_assignment: Some(PartitionAssignment {
                    ledger_id: Some(irys_types::DataLedger::Submit.into()),
                    slot_index: Some(0),
                    miner_address: inner.config.node_config.miner_address(),
                    partition_hash: H256::random(),
                    packing: irys_types::partition_packing::PartitionPacking::legacy(
                        &inner.config.consensus,
                    ),
                }),
                submodules: vec![(partition_chunk_offset_ii!(0, 4), "hdd0".into())],
            },
            &inner.config,
        )?);
        storage_module.pack_with_zeros();
        storage_module.force_sync_pending_chunks()?;
        let data_tx = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1 {
                data_root: chunk.data_root,
                data_size: chunk.data_size,
                ..Default::default()
            },
            metadata: DataTransactionMetadata::new(),
        });
        storage_module.index_transaction_data(
            &data_tx,
            &vec![5, 6, 7, 8],
            LedgerChunkRange(ledger_chunk_offset_ii!(0, 0)),
            0,
            DataLedger::Submit,
        )?;
        inner.storage_modules_guard = StorageModulesReadGuard::new(Arc::new(
            std::sync::RwLock::new(vec![Arc::clone(&storage_module)]),
        ));
        let offset = PartitionChunkOffset::from(0_u32);

        storage_module.hold_ingress_after_occupy_for_test();
        let module = Arc::clone(&storage_module);
        let queued = chunk.clone();
        let occupier = std::thread::spawn(move || module.write_data_chunk(&queued));
        assert!(
            storage_module.ingress_occupy_hold_arrived_for_test(Duration::from_secs(5)),
            "the occupying write did not stop after taking the offset"
        );
        inner
            .ingest_chunk(
                Arc::new(chunk.clone()),
                PendingDrainRole::External,
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Announce,
                ModuleWritePolicy::Await,
            )
            .await
            .map_err(|failure| failure.error)?;

        // A pause after occupancy makes the held write stale.
        storage_module.pause_data_writes();
        storage_module.resume_data_writes();
        storage_module.release_ingress_occupy_hold_for_test();
        let occupied = occupier.join().expect("occupying writer thread");
        assert!(
            matches!(
                occupied,
                Err(irys_domain::WriteDataChunkError::WritesPaused)
            ),
            "the occupying write must fail after occupancy, got {occupied:?}"
        );
        assert!(!storage_module.is_data_write_pending_at(offset));
        assert!(!storage_module.is_data_chunk_durable_at(offset));

        inner
            .ingest_chunk(
                Arc::new(chunk),
                PendingDrainRole::External,
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Announce,
                ModuleWritePolicy::Await,
            )
            .await
            .map_err(|failure| failure.error)?;
        assert!(
            storage_module.is_data_write_pending_at(offset)
                || storage_module.is_data_chunk_durable_at(offset),
            "the retry must write the offset"
        );
        Ok(())
    }

    /// Closed cache writer: ingress reaches `queue_write` and fails before the
    /// batch commits. The drain must put that body back and schedule another drain.
    #[tokio::test]
    async fn drain_restores_chunk_when_precommit_database_error() {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-drain-restore")
            .build();
        let (inner, mut receivers) = test_ingress_inner(&tmp, 8, 8);
        let chunk = valid_single_chunk(vec![7_u8; 32]);
        let data_root = chunk.data_root;
        let data_key = chunk.data_commitment(&irys_types::data_tree::Geometry::TESTING);
        let tx_offset = chunk.tx_offset;
        insert_cached_data_root(&inner.irys_db, data_root.0, chunk.data_size);
        inner.pending_chunks.write().await.park(chunk);

        inner.process_pending_chunks_for_root(data_key).await;

        let pending = inner.pending_chunks.read().await;
        let parked = pending
            .get(&data_key)
            .and_then(|chunks| chunks.peek(&tx_offset));
        assert!(
            parked.is_some(),
            "pre-commit database error must put the chunk back on its data root"
        );
        drop(pending);

        assert!(
            receivers.chunk_ingress.try_recv().is_err(),
            "the redrain waits instead of spinning"
        );
        let (msg, _) = tokio::time::timeout(
            PENDING_DRAIN_RETRY_DELAY * 5,
            receivers.chunk_ingress.recv(),
        )
        .await
        .expect("pre-commit database error must schedule another drain")
        .expect("ingress channel open")
        .into_parts();
        assert!(matches!(
            msg,
            ChunkIngressMessage::ProcessPendingChunks(root) if root == data_key
        ));
    }

    /// The cache writer is closed on the first HTTP send. The verified body
    /// still parks, the database error is unchanged, and a recovered writer
    /// drains that body into the cache.
    #[tokio::test]
    async fn first_send_parks_a_verified_body_when_precommit_fails() -> eyre::Result<()> {
        use irys_database::cached_chunk_by_chunk_offset;

        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-precommit-first-send")
            .build();
        let (mut inner, _receivers) = test_ingress_inner(&tmp, 8, 8);
        let chunk = valid_single_chunk(vec![7_u8; 32]);
        let geometry = inner.config.data_tree_geometry();
        let commitment = chunk.data_commitment(&geometry);
        insert_cached_data_root(&inner.irys_db, chunk.data_root.0, chunk.data_size);

        let error = inner
            .handle_chunk_ingress_message(
                chunk.clone(),
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await
            .expect_err("a closed cache writer is a database error");
        assert!(
            matches!(
                error,
                ChunkIngressError::Critical(CriticalChunkIngressError::DatabaseError)
            ),
            "{error:?}"
        );
        assert_eq!(
            inner
                .pending_chunks
                .read()
                .await
                .get(&commitment)
                .and_then(|parked| parked.peek(&chunk.tx_offset))
                .map(|parked| parked.bytes.clone()),
            Some(chunk.bytes.clone()),
            "the verified body is parked while the cache batch is unavailable"
        );

        inner.chunk_data_writer = super::super::chunk_data_writer::ChunkDataWriter::spawn(
            inner.irys_db.clone(),
            inner.config.irys_signer().address(),
            geometry,
            8,
            &tokio::runtime::Handle::current(),
        );
        inner.process_pending_chunks_for_root(commitment).await;
        inner.irys_db.view_cache_eyre(|tx| {
            let (_, cached) = cached_chunk_by_chunk_offset(tx, commitment, chunk.tx_offset)?
                .expect("the header drain commits the parked body");
            assert_eq!(cached.chunk, Some(chunk.bytes.clone()));
            Ok(())
        })?;
        Ok(())
    }

    /// A pre-commit restore must put the popped chunk back even when parks
    /// that landed during the ingest already fill the per-root cap. Those
    /// siblings stay. The cap limits a new park, not a chunk the drain
    /// already accepted. The restore schedules another drain.
    #[tokio::test]
    async fn drain_restore_keeps_popped_chunk_when_per_root_cap_is_full() {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-drain-restore-cap")
            .build();
        let cap = 2_usize;
        let (inner, mut receivers) = test_ingress_inner(&tmp, cap, cap);
        let drained = valid_single_chunk(vec![7_u8; 32]);
        let data_root = drained.data_root;
        let data_key = drained.data_commitment(&irys_types::data_tree::Geometry::TESTING);
        insert_cached_data_root(&inner.irys_db, data_root.0, drained.data_size);
        {
            let mut pending = inner.pending_chunks.write().await;
            for offset in 1..=cap as u32 {
                pending.park(UnpackedChunk {
                    data_root,
                    data_size: drained.data_size,
                    data_path: Default::default(),
                    bytes: vec![offset as u8].into(),
                    tx_offset: TxChunkOffset::from(offset),
                });
            }
        }

        inner.finish_pending_drain(data_key, vec![drained]).await;

        let pending = inner.pending_chunks.read().await;
        let parked = pending
            .get(&data_key)
            .expect("acknowledged parks stay on the root");
        assert_eq!(parked.len(), cap + 1);
        assert!(
            parked.peek(&TxChunkOffset::from(1)).is_some(),
            "restore evicted an acknowledged parked sibling"
        );
        assert!(parked.peek(&TxChunkOffset::from(2)).is_some());
        assert!(
            parked.peek(&TxChunkOffset::from(0)).is_some(),
            "a popped chunk must be restored when the per-root cap is full"
        );
        drop(pending);

        let (msg, _) = tokio::time::timeout(
            PENDING_DRAIN_RETRY_DELAY * 5,
            receivers.chunk_ingress.recv(),
        )
        .await
        .expect("a restored chunk must schedule another drain")
        .expect("ingress channel open")
        .into_parts();
        assert!(matches!(
            msg,
            ChunkIngressMessage::ProcessPendingChunks(root) if root == data_key
        ));
    }

    /// An offset parked again during the ingest is replaced. The map does not
    /// grow, and the sibling that filled the cap stays.
    #[tokio::test]
    async fn drain_restore_replaces_reparked_offset_without_growing_the_map() {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-drain-restore-repark")
            .build();
        let cap = 2_usize;
        let (inner, mut receivers) = test_ingress_inner(&tmp, cap, cap);
        let drained = valid_single_chunk(vec![7_u8; 32]);
        let data_root = drained.data_root;
        let data_key = drained.data_commitment(&irys_types::data_tree::Geometry::TESTING);
        insert_cached_data_root(&inner.irys_db, data_root.0, drained.data_size);
        {
            let mut pending = inner.pending_chunks.write().await;
            pending.park(UnpackedChunk {
                data_root,
                data_size: drained.data_size,
                data_path: Default::default(),
                bytes: vec![1_u8].into(),
                tx_offset: TxChunkOffset::from(0),
            });
            pending.park(UnpackedChunk {
                data_root,
                data_size: drained.data_size,
                data_path: Default::default(),
                bytes: vec![2_u8].into(),
                tx_offset: TxChunkOffset::from(1),
            });
        }

        inner.finish_pending_drain(data_key, vec![drained]).await;

        let pending = inner.pending_chunks.read().await;
        let parked = pending.get(&data_key).expect("root stays parked");
        assert_eq!(
            parked.len(),
            cap,
            "replacing a re-parked offset must not grow the map"
        );
        assert_eq!(
            parked
                .peek(&TxChunkOffset::from(0))
                .expect("offset 0 replaced")
                .bytes
                .0,
            vec![7_u8; 32],
            "the popped chunk replaces the re-parked copy of the same offset"
        );
        assert!(parked.peek(&TxChunkOffset::from(1)).is_some());
        drop(pending);

        let (msg, _) = tokio::time::timeout(
            PENDING_DRAIN_RETRY_DELAY * 5,
            receivers.chunk_ingress.recv(),
        )
        .await
        .expect("replacing a popped chunk must schedule another drain")
        .expect("ingress channel open")
        .into_parts();
        assert!(matches!(
            msg,
            ChunkIngressMessage::ProcessPendingChunks(root) if root == data_key
        ));
    }

    /// A pre-header chunk that arrives during a drain is still rejected when the
    /// popped set already fills the cap. The popped chunks are restored. After
    /// the flag clears, the cap reject still applies.
    #[tokio::test]
    async fn pending_drain_rejects_a_new_preheader_chunk_when_the_popped_set_fills_the_cap() {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-drain-preheader")
            .build();
        let cap = 2_usize;
        let (inner, mut receivers) = test_ingress_inner(&tmp, cap, cap);
        let incoming = valid_chunk_with(CLAIMED_DATA_SIZE as usize, cap as u32, 0x55);
        let data_root = incoming.data_root.0;
        park_offsets(&inner, data_root, 0x55, 0..cap as u32).await;
        let (popped, _ticket) = pop_for_drain(&inner, data_root).await;

        let err = inner
            .handle_chunk_ingress_message(
                incoming.clone(),
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await
            .expect_err("a pre-header chunk must be rejected while the root is draining");
        assert!(
            matches!(
                err,
                ChunkIngressError::Advisory(AdvisoryChunkIngressError::PreHeaderOffsetExceedsCap)
            ),
            "{err:?}"
        );
        assert!(
            inner
                .pending_chunks
                .read()
                .await
                .get(&claim_key(data_root))
                .is_none(),
            "a rejected chunk must not occupy the drained root"
        );

        inner
            .finish_pending_drain(claim_key(data_root), popped)
            .await;

        {
            let pending = inner.pending_chunks.read().await;
            let parked = pending
                .get(&claim_key(data_root))
                .expect("popped chunks restored");
            assert_eq!(parked.len(), cap);
            assert_eq!(
                parked
                    .peek(&TxChunkOffset::from(0))
                    .expect("popped offset 0")
                    .bytes
                    .0,
                valid_chunk_with(CLAIMED_DATA_SIZE as usize, 0, 0x55)
                    .bytes
                    .0
            );
            assert!(parked.peek(&TxChunkOffset::from(1)).is_some());
            assert!(
                parked.peek(&TxChunkOffset::from(cap as u32)).is_none(),
                "a chunk past the cap is not parked"
            );
        }
        expect_no_redrain(&mut receivers).await;

        let err = inner
            .handle_chunk_ingress_message(
                incoming,
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await
            .expect_err("after the drain, a chunk past the cap still rejects");
        assert!(
            matches!(
                err,
                ChunkIngressError::Advisory(AdvisoryChunkIngressError::PreHeaderOffsetExceedsCap)
            ),
            "{err:?}"
        );
        let pending = inner.pending_chunks.read().await;
        assert_eq!(
            pending
                .get(&claim_key(data_root))
                .expect("root parked")
                .len(),
            cap
        );
        drop(pending);
        expect_no_redrain(&mut receivers).await;
    }

    /// The same offset arriving during a drain is replaced by the popped bytes.
    /// The offset stays. One follow-up runs, then stops.
    #[tokio::test]
    async fn same_offset_arriving_during_drain_keeps_the_popped_bytes() {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-drain-same-offset")
            .build();
        let cap = 4_usize;
        let (inner, mut receivers) = test_ingress_inner(&tmp, cap, cap);
        let incoming = valid_chunk_with(CLAIMED_DATA_SIZE as usize, 0, 0x5A);
        let data_root = incoming.data_root.0;
        park_offsets(&inner, data_root, 0x5A, [0_u32]).await;
        let (popped, ticket) = pop_for_drain(&inner, data_root).await;
        inner
            .handle_chunk_ingress_message(
                incoming,
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await
            .expect("the same offset parks while the root is draining");

        inner
            .finish_pending_drain(claim_key(data_root), popped)
            .await;
        drop(ticket);

        {
            let pending = inner.pending_chunks.read().await;
            let parked = pending
                .get(&claim_key(data_root))
                .expect("offset stays parked");
            assert_eq!(parked.len(), 1);
            assert_eq!(
                parked
                    .peek(&TxChunkOffset::from(0))
                    .expect("popped bytes replace the arrival")
                    .bytes
                    .0,
                valid_chunk_with(CLAIMED_DATA_SIZE as usize, 0, 0x5A)
                    .bytes
                    .0
            );
        }
        expect_delayed_redrain(&mut receivers, data_root).await;
        inner
            .process_pending_chunks_for_root(claim_key(data_root))
            .await;
        expect_no_redrain(&mut receivers).await;
    }

    /// Cancel drops the popped vec with the task. A chunk that parked during
    /// the drain stays in the map, and the ticket schedules one follow-up.
    #[tokio::test]
    async fn chunk_parked_during_drain_survives_cancel() {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-drain-cancel")
            .build();
        let cap = 4_usize;
        let (inner, mut receivers) = test_ingress_inner(&tmp, cap, cap);
        let incoming = valid_chunk_with(CLAIMED_DATA_SIZE as usize, 1, 0xC1);
        let data_root = incoming.data_root.0;
        park_offsets(&inner, data_root, 0xC1, [0_u32]).await;
        let (popped, ticket) = pop_for_drain(&inner, data_root).await;
        inner
            .handle_chunk_ingress_message(
                incoming,
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await
            .expect("the arrival parks before cancel");
        drop(popped);
        drop(ticket);

        {
            let pending = inner.pending_chunks.read().await;
            assert!(
                !pending.is_draining(&claim_key(data_root)),
                "cancel clears the drain flag"
            );
            let parked = pending
                .get(&claim_key(data_root))
                .expect("the arrival is still parked");
            assert!(parked.peek(&TxChunkOffset::from(1)).is_some());
            assert!(
                parked.peek(&TxChunkOffset::from(0)).is_none(),
                "the popped chunk was still in the cancelled task"
            );
        }
        expect_delayed_redrain(&mut receivers, data_root).await;
        expect_no_redrain(&mut receivers).await;
    }

    /// A chunk that arrives while its root is draining is not a cap reject.
    /// It stays parked. The drain schedules one follow-up. The follow-up does
    /// not schedule again when no further chunk arrives.
    #[tokio::test]
    async fn chunk_that_arrives_during_drain_stays_parked_and_one_follow_up_runs() {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-drain-arrival")
            .build();
        let cap = 4_usize;
        let (inner, mut receivers) = test_ingress_inner(&tmp, cap, cap);
        let first_arrival = valid_chunk_with(CLAIMED_DATA_SIZE as usize, 1, 0xA7);
        let data_root = first_arrival.data_root.0;
        inner.pending_chunks.write().await.park(valid_chunk_with(
            CLAIMED_DATA_SIZE as usize,
            0,
            0xA7,
        ));
        let (popped, ticket) = pop_for_drain(&inner, data_root).await;

        for incoming in [
            first_arrival,
            valid_chunk_with(CLAIMED_DATA_SIZE as usize, 2, 0xA7),
        ] {
            inner
                .handle_chunk_ingress_message(
                    incoming,
                    ChunkIngressSource::Sent,
                    ChunkBroadcastMode::Push,
                    ModuleWritePolicy::Await,
                )
                .await
                .expect("a chunk under the cap must be kept while the root is draining");
        }

        {
            let pending = inner.pending_chunks.read().await;
            let parked = pending
                .get(&claim_key(data_root))
                .expect("chunks that arrived during the drain stay parked");
            assert!(parked.peek(&TxChunkOffset::from(1)).is_some());
            assert!(parked.peek(&TxChunkOffset::from(2)).is_some());
            assert!(
                parked.peek(&TxChunkOffset::from(0)).is_none(),
                "the popped chunk is restored when the drain finishes"
            );
        }
        assert!(
            receivers.chunk_ingress.try_recv().is_err(),
            "the in-flight drain schedules the follow-up, not each park"
        );

        inner
            .finish_pending_drain(claim_key(data_root), popped)
            .await;
        drop(ticket);

        {
            let pending = inner.pending_chunks.read().await;
            let parked = pending
                .get(&claim_key(data_root))
                .expect("popped chunk restored");
            assert_eq!(parked.len(), 3);
            assert_eq!(
                parked
                    .peek(&TxChunkOffset::from(0))
                    .expect("popped offset")
                    .bytes
                    .0,
                valid_chunk_with(CLAIMED_DATA_SIZE as usize, 0, 0xA7)
                    .bytes
                    .0
            );
            assert!(parked.peek(&TxChunkOffset::from(1)).is_some());
            assert!(parked.peek(&TxChunkOffset::from(2)).is_some());
        }
        expect_delayed_redrain(&mut receivers, data_root).await;

        inner
            .process_pending_chunks_for_root(claim_key(data_root))
            .await;
        {
            let pending = inner.pending_chunks.read().await;
            let parked = pending
                .get(&claim_key(data_root))
                .expect("follow-up with no header leaves the chunks parked");
            assert_eq!(parked.len(), 3);
        }
        expect_no_redrain(&mut receivers).await;

        let other_size_chunk = valid_chunk_with(128, 3, 0xA8);
        let other_size_commitment =
            other_size_chunk.data_commitment(&irys_types::data_tree::Geometry::TESTING);
        inner
            .handle_chunk_ingress_message(
                other_size_chunk,
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await
            .expect("after the drain, a chunk of another size parks");
        {
            let pending = inner.pending_chunks.read().await;
            assert_eq!(
                pending
                    .get(&claim_key(data_root))
                    .expect("root parked")
                    .len(),
                3,
                "another size does not join this commitment"
            );
            assert_eq!(
                pending
                    .get(&other_size_commitment)
                    .expect("the other size parks under its own commitment")
                    .len(),
                1
            );
        }
        expect_no_redrain(&mut receivers).await;
    }

    /// The same offset was parked again while the drain held it, and the map
    /// is full. Put the popped bytes back over that offset. Do not grow.
    #[tokio::test]
    async fn ingress_cap_repark_replaces_same_offset_without_growing() {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-cap-repark-replace")
            .build();
        let cap = 2_usize;
        let (inner, mut receivers) = test_ingress_inner(&tmp, cap, cap);
        let popped = valid_chunk_with(CLAIMED_DATA_SIZE as usize, 0, 0x66);
        let data_root = popped.data_root.0;
        insert_cached_data_root(&inner.irys_db, data_root, 32);
        park_offsets(&inner, data_root, 0x66, 0..=1).await;
        let popped_bytes = popped.bytes.clone();

        inner
            .finish_pending_drain(claim_key(data_root), vec![popped])
            .await;

        let pending = inner.pending_chunks.read().await;
        let parked = pending
            .get(&claim_key(data_root))
            .expect("root stays parked");
        assert_eq!(
            parked.len(),
            cap,
            "a re-parked offset must not grow the map"
        );
        assert_eq!(
            parked
                .peek(&TxChunkOffset::from(0))
                .expect("offset 0 replaced")
                .bytes
                .0,
            popped_bytes.0,
            "the popped chunk replaces the re-parked copy of the same offset"
        );
        assert_eq!(
            parked
                .peek(&TxChunkOffset::from(1))
                .expect("sibling stays")
                .bytes
                .0,
            valid_chunk_with(CLAIMED_DATA_SIZE as usize, 1, 0x66)
                .bytes
                .0
        );
        drop(pending);
        // Replacing an offset that is already parked makes no progress.
        // Another drain would pop the same full root and replace it again.
        expect_no_redrain(&mut receivers).await;
    }

    /// Cap restores of new offsets stop at the configured per-root cap.
    /// Accepted siblings that already occupy the cap stay. Further offsets
    /// are not inserted, and a cap-only restore does not schedule a drain.
    #[tokio::test]
    async fn cap_restore_stops_growing_once_the_per_root_ceiling_is_full() {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-cap-ceiling")
            .build();
        let cap = 2_usize;
        // chunk_size in the test config is 32. 224 bytes covers offsets 0..=6.
        let data_size = 224_u64;
        let (inner, mut receivers) = test_ingress_inner(&tmp, cap, cap);
        let data_root = valid_chunk_with(data_size as usize, 0, 0x77).data_root.0;
        {
            let mut pending = inner.pending_chunks.write().await;
            for offset in 0..cap as u32 {
                pending.park(valid_chunk_with(data_size as usize, offset, 0x77));
            }
        }

        for offset in cap as u32..=6 {
            inner
                .finish_pending_drain(
                    size_key(data_root, data_size),
                    vec![valid_chunk_with(data_size as usize, offset, 0x77)],
                )
                .await;
        }

        let pending = inner.pending_chunks.read().await;
        let parked = pending
            .get(&size_key(data_root, data_size))
            .expect("root stays parked");
        assert_eq!(
            parked.len(),
            cap,
            "cap restores must not grow the per-root map"
        );
        assert_eq!(
            parked
                .peek(&TxChunkOffset::from(0))
                .expect("accepted offset 0 stays")
                .bytes
                .0,
            valid_chunk_with(data_size as usize, 0, 0x77).bytes.0
        );
        assert_eq!(
            parked
                .peek(&TxChunkOffset::from(1))
                .expect("accepted offset 1 stays")
                .bytes
                .0,
            valid_chunk_with(data_size as usize, 1, 0x77).bytes.0
        );
        for offset in cap as u32..=6 {
            assert!(
                parked.peek(&TxChunkOffset::from(offset)).is_none(),
                "offset {offset} is past the per-root ceiling"
            );
        }
        drop(pending);
        expect_no_redrain(&mut receivers).await;
    }

    /// A root that is already above the cap keeps every popped chunk on a
    /// drain, and does not schedule another drain when every chunk is a cap
    /// reject. A second drain stays at the same length.
    #[tokio::test]
    async fn over_cap_drain_keeps_popped_chunks_and_does_not_redrain() {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-cap-over-cap")
            .build();
        let cap = 2_usize;
        let extra = 3_usize;
        let total = cap + extra;
        let data_size = 224_u64;
        let (inner, mut receivers) = test_ingress_inner(&tmp, cap, cap);
        let data_root = valid_chunk_with(data_size as usize, 0, 0x79).data_root.0;
        {
            let mut pending = inner.pending_chunks.write().await;
            for offset in 0..cap as u32 {
                pending.park(valid_chunk_with(data_size as usize, offset, 0x79));
            }
            let cache = pending
                .get_mut(&size_key(data_root, data_size))
                .expect("root parked");
            cache.resize(std::num::NonZeroUsize::new(total).expect("over-cap size"));
            for offset in cap as u32..total as u32 {
                cache.put(
                    TxChunkOffset::from(offset),
                    valid_chunk_with(data_size as usize, offset, 0x79),
                );
            }
        }

        inner
            .process_pending_chunks_for_root(size_key(data_root, data_size))
            .await;

        {
            let pending = inner.pending_chunks.read().await;
            let parked = pending
                .get(&size_key(data_root, data_size))
                .expect("popped set is restored");
            assert_eq!(parked.len(), total, "an accepted popped chunk must stay");
            for offset in 0..total as u32 {
                assert_eq!(
                    parked
                        .peek(&TxChunkOffset::from(offset))
                        .unwrap_or_else(|| panic!("offset {offset} dropped"))
                        .bytes
                        .0,
                    valid_chunk_with(data_size as usize, offset, 0x79).bytes.0
                );
            }
        }
        expect_no_redrain(&mut receivers).await;

        inner
            .process_pending_chunks_for_root(size_key(data_root, data_size))
            .await;
        let pending = inner.pending_chunks.read().await;
        let parked = pending
            .get(&size_key(data_root, data_size))
            .expect("second drain restores the same set");
        assert_eq!(parked.len(), total, "a second cap-only drain must not grow");
        drop(pending);
        expect_no_redrain(&mut receivers).await;
    }

    /// A permanent reject in the same drain stays dropped. Cap rejects from
    /// the popped set are put back and do not schedule another drain.
    #[tokio::test]
    async fn ingress_cap_repark_keeps_only_the_cap_rejected_chunk() {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-cap-repark-mixed")
            .build();
        let cap = 2_usize;
        let (inner, mut receivers) = test_ingress_inner(&tmp, cap, cap);
        let first = valid_chunk_with(CLAIMED_DATA_SIZE as usize, 0, 0x88);
        let second = valid_chunk_with(CLAIMED_DATA_SIZE as usize, 1, 0x88);
        let data_root = first.data_root.0;
        {
            let mut pending = inner.pending_chunks.write().await;
            pending.park(first.clone());
            pending.park(second.clone());
            let cache = pending.get_mut(&claim_key(data_root)).expect("root parked");
            cache.resize(std::num::NonZeroUsize::new(cap + 1).expect("room for the reject"));
            let mut oversized = valid_chunk_with(CLAIMED_DATA_SIZE as usize, 2, 0x88);
            oversized.bytes = vec![1_u8; 33].into();
            cache.put(TxChunkOffset::from(2), oversized);
        }

        inner
            .process_pending_chunks_for_root(claim_key(data_root))
            .await;

        let pending = inner.pending_chunks.read().await;
        let parked = pending
            .get(&claim_key(data_root))
            .expect("cap rejects are restored");
        assert!(
            parked.peek(&TxChunkOffset::from(2)).is_none(),
            "oversized pre-header bytes stay dropped"
        );
        assert_eq!(parked.len(), cap);
        assert_eq!(
            parked
                .peek(&TxChunkOffset::from(0))
                .expect("offset 0 restored")
                .bytes
                .0,
            first.bytes.0
        );
        assert_eq!(
            parked
                .peek(&TxChunkOffset::from(1))
                .expect("offset 1 restored")
                .bytes
                .0,
            second.bytes.0
        );
        drop(pending);
        expect_no_redrain(&mut receivers).await;
    }

    /// One chunk was already processed under the current cache row (a recent
    /// key, the row and this node's ingress leaf), so its re-ingest returns
    /// Ok. The sibling is a cap restore. That schedules one drain. The next
    /// pass is cap-only and does not schedule again.
    ///
    /// A cache row covers every chunk of its commitment. So in one drain, an
    /// Ok and a cap restore need the row to change between two chunks (a
    /// header or a prune during the drain). To get the cap restore without
    /// that race, the sibling claims another size: it has no row, and the
    /// pre-header entry of its own commitment is full.
    #[tokio::test]
    async fn ok_chunk_and_cap_restore_schedules_one_drain_then_stops() -> eyre::Result<()> {
        use irys_database::store_signer_chunk_root;

        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-cap-one-drain")
            .build();
        let cap = 2_usize;
        let (inner, mut receivers) = test_ingress_inner(&tmp, cap, cap);
        let data_root = H256([0x46; 32]);
        let other_data_size = 128;
        let seen = chunk_with(data_root, 0, 0, CLAIMED_DATA_SIZE);
        let other = valid_chunk_with(other_data_size as usize, 1, 0x46);
        {
            let mut pending = inner.pending_chunks.write().await;
            pending.park(seen.clone());
            pending.put(claim_key(data_root), other);
            pending.park(valid_chunk_with(other_data_size as usize, 0, 0x46));
            pending.park(valid_chunk_with(other_data_size as usize, 2, 0x46));
        }
        insert_cached_data_root(&inner.irys_db, data_root, CLAIMED_DATA_SIZE);
        let address = inner.config.irys_signer().address();
        inner.irys_db.update_cache_eyre(|tx| {
            store_signer_chunk_root(
                tx,
                claim_key(data_root),
                address,
                seen.tx_offset,
                H256::zero(),
            )?;
            Ok(())
        })?;
        inner.recent_valid_chunks.write().await.put(
            seen.chunk_key(&irys_types::data_tree::Geometry::TESTING),
            (),
        );

        inner
            .process_pending_chunks_for_root(claim_key(data_root))
            .await;

        {
            let pending = inner.pending_chunks.read().await;
            let parked = pending
                .get(&claim_key(data_root))
                .expect("cap sibling restored");
            assert!(
                parked.peek(&TxChunkOffset::from(0)).is_none(),
                "the chunk that returned Ok is not put back"
            );
            assert_eq!(
                parked
                    .peek(&TxChunkOffset::from(1))
                    .expect("cap sibling stays")
                    .bytes
                    .0,
                valid_chunk_with(other_data_size as usize, 1, 0x46).bytes.0
            );
            assert_eq!(parked.len(), 1);
        }
        expect_delayed_redrain(&mut receivers, data_root).await;

        inner
            .process_pending_chunks_for_root(claim_key(data_root))
            .await;
        let pending = inner.pending_chunks.read().await;
        let parked = pending
            .get(&claim_key(data_root))
            .expect("second pass restores the sibling");
        assert_eq!(parked.len(), 1);
        assert!(parked.peek(&TxChunkOffset::from(1)).is_some());
        drop(pending);
        expect_no_redrain(&mut receivers).await;
        Ok(())
    }

    /// Popping a full root restores every chunk. Parks during that re-ingest
    /// are rejected, so the restore puts the popped set back and does not
    /// schedule another drain.
    #[tokio::test]
    async fn ingress_cap_full_root_drain_parks_every_popped_chunk() {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-cap-full-root")
            .build();
        let cap = 2_usize;
        let (inner, mut receivers) = test_ingress_inner(&tmp, cap, cap);
        let data_root = valid_chunk_with(CLAIMED_DATA_SIZE as usize, 0, 0x99)
            .data_root
            .0;
        park_offsets(&inner, data_root, 0x99, 0..cap as u32).await;

        inner
            .process_pending_chunks_for_root(claim_key(data_root))
            .await;

        let pending = inner.pending_chunks.read().await;
        let parked = pending
            .get(&claim_key(data_root))
            .expect("full root parks again");
        assert_eq!(parked.len(), cap);
        assert_eq!(
            parked
                .peek(&TxChunkOffset::from(0))
                .expect("offset 0")
                .bytes
                .0,
            valid_chunk_with(CLAIMED_DATA_SIZE as usize, 0, 0x99)
                .bytes
                .0
        );
        assert_eq!(
            parked
                .peek(&TxChunkOffset::from(1))
                .expect("offset 1")
                .bytes
                .0,
            valid_chunk_with(CLAIMED_DATA_SIZE as usize, 1, 0x99)
                .bytes
                .0
        );
        drop(pending);
        expect_no_redrain(&mut receivers).await;
    }

    /// A popped chunk that still fits parks on the success path. No retry.
    #[tokio::test]
    async fn ingress_cap_under_cap_parks_popped_preheader_chunk() {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-cap-under")
            .build();
        let cap = 2_usize;
        let (inner, mut receivers) = test_ingress_inner(&tmp, cap, cap);
        let popped = valid_chunk_with(CLAIMED_DATA_SIZE as usize, 0, 0xAA);
        let data_root = popped.data_root.0;
        park_offsets(&inner, data_root, 0xAA, [1_u32]).await;
        let popped_bytes = popped.bytes.clone();

        inner
            .finish_pending_drain(claim_key(data_root), vec![popped])
            .await;

        let pending = inner.pending_chunks.read().await;
        let parked = pending
            .get(&claim_key(data_root))
            .expect("root stays parked");
        assert_eq!(parked.len(), 2);
        assert_eq!(
            parked
                .peek(&TxChunkOffset::from(0))
                .expect("popped chunk parks")
                .bytes
                .0,
            popped_bytes.0
        );
        assert_eq!(
            parked
                .peek(&TxChunkOffset::from(1))
                .expect("sibling")
                .bytes
                .0,
            valid_chunk_with(CLAIMED_DATA_SIZE as usize, 1, 0xAA)
                .bytes
                .0
        );
        drop(pending);
        expect_no_redrain(&mut receivers).await;
    }

    /// A new ingress, not a drain, still rejects when the cap is full.
    #[tokio::test]
    async fn ingress_cap_preheader_park_rejects_a_new_chunk() {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-cap-first-preheader")
            .build();
        let cap = 2_usize;
        let (inner, mut receivers) = test_ingress_inner(&tmp, cap, cap);
        let incoming = valid_chunk_with(CLAIMED_DATA_SIZE as usize, 2, 0xBB);
        let data_root = incoming.data_root.0;
        park_offsets(&inner, data_root, 0xBB, 0..cap as u32).await;

        let err = inner
            .handle_chunk_ingress_message(
                incoming,
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await
            .expect_err("a new pre-header chunk must still reject at the cap");
        assert!(
            matches!(
                err,
                ChunkIngressError::Advisory(AdvisoryChunkIngressError::PreHeaderOffsetExceedsCap)
            ),
            "{err:?}"
        );
        let pending = inner.pending_chunks.read().await;
        let parked = pending
            .get(&claim_key(data_root))
            .expect("root stays parked");
        assert_eq!(parked.len(), cap);
        assert!(parked.peek(&TxChunkOffset::from(2)).is_none());
        assert_eq!(
            parked
                .peek(&TxChunkOffset::from(0))
                .expect("offset 0")
                .bytes
                .0,
            valid_chunk_with(CLAIMED_DATA_SIZE as usize, 0, 0xBB)
                .bytes
                .0
        );
        assert_eq!(
            parked
                .peek(&TxChunkOffset::from(1))
                .expect("offset 1")
                .bytes
                .0,
            valid_chunk_with(CLAIMED_DATA_SIZE as usize, 1, 0xBB)
                .bytes
                .0
        );
        drop(pending);
        expect_no_redrain(&mut receivers).await;
    }

    /// Uploads that `test_ingress_inner` parks at once.
    const PENDING_ENTRY_CAP: usize = 8;

    /// One chunk of the test config (`chunk_size` 32) is not enough for offsets 0..=2.
    const CLAIMED_DATA_SIZE: u64 = 96;

    /// Key of a chunk that claims `data_size` for `data_root`.
    fn size_key(data_root: H256, data_size: u64) -> DataCommitment {
        irys_types::data_tree::data_commitment(
            &irys_types::data_tree::Geometry::TESTING,
            DataRoot(data_root),
            data_size,
        )
    }

    /// Key of a chunk that claims `CLAIMED_DATA_SIZE` for `data_root`.
    fn claim_key(data_root: H256) -> DataCommitment {
        size_key(data_root, CLAIMED_DATA_SIZE)
    }

    fn chunk_with(data_root: H256, offset: u32, byte: u8, data_size: u64) -> UnpackedChunk {
        UnpackedChunk {
            data_root: DataRoot(data_root),
            data_size,
            data_path: Default::default(),
            bytes: vec![byte].into(),
            tx_offset: TxChunkOffset::from(offset),
        }
    }

    fn valid_chunks(seed: u8, chunk_count: usize) -> (H256, Vec<UnpackedChunk>) {
        let data: Vec<u8> = (0..chunk_count)
            .flat_map(|offset| vec![seed.wrapping_add(offset as u8); 32])
            .collect();
        let data_size = u64::try_from(data.len()).expect("test data length fits u64");
        let (data_root, proofs) = data_tree_with_proofs(&data).expect("valid test data tree");
        let chunks = proofs
            .into_iter()
            .enumerate()
            .map(|(offset, data_path)| UnpackedChunk {
                data_root: DataRoot(data_root),
                data_size,
                data_path: data_path.into(),
                bytes: data[offset * 32..(offset + 1) * 32].to_vec().into(),
                tx_offset: TxChunkOffset::from(
                    u32::try_from(offset).expect("test offset fits u32"),
                ),
            })
            .collect();
        (data_root, chunks)
    }

    fn valid_chunk_with(data_size: usize, offset: u32, seed: u8) -> UnpackedChunk {
        let data: Vec<_> = (0..data_size)
            .map(|index| seed.wrapping_add(index as u8))
            .collect();
        let (data_root, proofs) =
            data_tree_with_proofs(&data).expect("build valid pre-header chunk");
        let start = offset as usize * 32;
        let end = std::cmp::min(start + 32, data.len());
        UnpackedChunk {
            data_root: DataRoot(data_root),
            data_size: data_size as u64,
            data_path: proofs[offset as usize].clone().into(),
            bytes: data[start..end].to_vec().into(),
            tx_offset: TxChunkOffset::from(offset),
        }
    }

    async fn park_offsets(
        inner: &ChunkIngressServiceInner,
        data_root: H256,
        seed: u8,
        offsets: impl IntoIterator<Item = u32>,
    ) {
        let mut pending = inner.pending_chunks.write().await;
        for offset in offsets {
            let chunk = valid_chunk_with(CLAIMED_DATA_SIZE as usize, offset, seed);
            assert_eq!(chunk.data_root.0, data_root);
            pending.park(chunk);
        }
    }

    async fn pop_for_drain(
        inner: &ChunkIngressServiceInner,
        data_root: H256,
    ) -> (
        Vec<UnpackedChunk>,
        crate::chunk_ingress_service::pending_chunks::DrainTicket,
    ) {
        let mut pending = inner.pending_chunks.write().await;
        let chunks_map = pending.pop(&claim_key(data_root)).expect("parked root");
        let mut ticket = pending.begin_drain(claim_key(data_root), chunks_map.len());
        let senders = inner.service_senders.clone();
        ticket.set_gained_follow_up(move || {
            schedule_pending_drain_retry(senders, claim_key(data_root));
        });
        let chunks = chunks_map.into_iter().map(|(_, chunk)| chunk).collect();
        (chunks, ticket)
    }

    async fn expect_delayed_redrain(
        receivers: &mut crate::services::ServiceReceivers,
        data_root: H256,
    ) {
        assert!(
            receivers.chunk_ingress.try_recv().is_err(),
            "the redrain waits instead of spinning"
        );
        let (msg, _) = tokio::time::timeout(
            PENDING_DRAIN_RETRY_DELAY * 5,
            receivers.chunk_ingress.recv(),
        )
        .await
        .expect("a restored chunk must schedule another drain")
        .expect("ingress channel open")
        .into_parts();
        assert!(matches!(
            msg,
            ChunkIngressMessage::ProcessPendingChunks(root) if root == claim_key(data_root)
        ));
    }

    async fn expect_no_redrain(receivers: &mut crate::services::ServiceReceivers) {
        let received = tokio::time::timeout(
            PENDING_DRAIN_RETRY_DELAY * 2,
            receivers.chunk_ingress.recv(),
        )
        .await;
        assert!(
            received.is_err(),
            "this drain must not schedule another ProcessPendingChunks"
        );
    }

    /// A validation reject is permanent. The drain must not put it back.
    #[tokio::test]
    async fn drain_drops_validation_failure_without_redrain() {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-drain-drop")
            .build();
        let (inner, mut receivers) = test_ingress_inner(&tmp, 8, 8);
        let chunk = UnpackedChunk {
            data_root: DataRoot(H256([0x11; 32])),
            data_size: 33,
            data_path: Default::default(),
            bytes: vec![1_u8; 33].into(),
            tx_offset: TxChunkOffset::from(0),
        };
        let data_key = chunk.data_commitment(&irys_types::data_tree::Geometry::TESTING);
        let tx_offset = chunk.tx_offset;
        inner.pending_chunks.write().await.park(chunk);

        inner.process_pending_chunks_for_root(data_key).await;

        let pending = inner.pending_chunks.read().await;
        assert!(
            pending
                .get(&data_key)
                .and_then(|chunks| chunks.peek(&tx_offset))
                .is_none(),
            "validation failure must stay dropped"
        );
        assert!(receivers.chunk_ingress.try_recv().is_err());
    }

    /// Another size of the root is another commitment. A claim parks under its
    /// own key: it neither evicts nor shares the cap of a full sibling size.
    #[tokio::test]
    async fn claim_of_another_size_parks_without_sharing_a_full_cap() {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-claim-cap")
            .build();
        let (inner, _receivers) = test_ingress_inner(&tmp, 2, 2);
        let incoming = valid_chunk_with(CLAIMED_DATA_SIZE as usize, 2, 0x22);
        let data_root = incoming.data_root.0;
        insert_cached_data_root(&inner.irys_db, data_root, 10);
        {
            let mut pending = inner.pending_chunks.write().await;
            for offset in 0..2_u32 {
                pending.park(UnpackedChunk {
                    data_root: DataRoot(data_root),
                    data_size: 20,
                    data_path: Default::default(),
                    bytes: vec![offset as u8].into(),
                    tx_offset: TxChunkOffset::from(offset),
                });
            }
        }
        // `CLAIMED_DATA_SIZE` covers offset 2 at the test `chunk_size` of 32.
        inner
            .handle_chunk_ingress_message(
                incoming,
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await
            .expect("a claim with no header parks; it is not a peer fault");
        let pending = inner.pending_chunks.read().await;
        let sibling = pending
            .get(&size_key(data_root, 20))
            .expect("the full sibling size stays parked");
        assert_eq!(sibling.len(), 2);
        let claim = pending
            .get(&claim_key(data_root))
            .expect("the claim parks under its own commitment");
        assert_eq!(claim.len(), 1);
        assert!(claim.peek(&TxChunkOffset::from(2)).is_some());
    }

    /// Cheap body bounds reject an oversized pre-header chunk before proof
    /// verification, so it is not parked.
    #[tokio::test]
    async fn preheader_chunk_rejects_body_over_chunk_size() {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-claim-oversize-bytes")
            .build();
        let (inner, mut receivers) = test_ingress_inner(&tmp, 8, 8);
        let data_root = H256([0xC2; 32]);
        let mut incoming = chunk_with(data_root, 0, 0xAB, 33);
        // Test config `chunk_size` is 32. One byte over must not park.
        incoming.bytes = vec![1_u8; 33].into();

        let err = inner
            .handle_chunk_ingress_message(
                incoming,
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await
            .expect_err("a body over chunk_size must be rejected");
        assert!(
            matches!(
                err,
                ChunkIngressError::Advisory(AdvisoryChunkIngressError::PreHeaderOversizedBytes)
            ),
            "{err:?}"
        );
        assert!(
            inner
                .pending_chunks
                .read()
                .await
                .get(&size_key(data_root, 33))
                .is_none(),
            "a rejected chunk must not be parked"
        );
        assert!(receivers.chunk_ingress.try_recv().is_err());
    }

    /// A chunk with no cached header must prove its claimed root before it can
    /// consume a pending-cache slot.
    #[tokio::test]
    async fn preheader_chunk_rejects_invalid_proof_before_parking() {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-preheader-invalid-proof")
            .build();
        let (inner, mut receivers) = test_ingress_inner(&tmp, 8, 8);
        let mut incoming = valid_single_chunk(vec![0xA5; 32]);
        incoming.data_path.0[0] ^= 1;
        let commitment = incoming.data_commitment(&irys_types::data_tree::Geometry::TESTING);

        let error = inner
            .handle_chunk_ingress_message(
                incoming,
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await
            .expect_err("an invalid proof must be rejected before parking");
        assert!(
            matches!(
                error,
                ChunkIngressError::Critical(CriticalChunkIngressError::InvalidProof)
            ),
            "{error:?}"
        );
        assert!(inner.pending_chunks.read().await.get(&commitment).is_none());
        assert!(receivers.chunk_ingress.try_recv().is_err());
    }

    /// A cached header for a smaller claim does not validate a larger claim;
    /// the larger claim must still prove itself before parking.
    #[tokio::test]
    async fn unconfirmed_size_chunk_rejects_invalid_proof_before_parking() {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-unconfirmed-size-invalid-proof")
            .build();
        let (inner, mut receivers) = test_ingress_inner(&tmp, 8, 8);
        let data: Vec<u8> = (0..96_u8).collect();
        let (data_root, proofs) = data_tree_with_proofs(&data).expect("valid data tree");
        insert_cached_data_root(&inner.irys_db, data_root, 64);
        let mut incoming = UnpackedChunk {
            data_root: DataRoot(data_root),
            data_size: 96,
            data_path: proofs[1].clone().into(),
            bytes: data[32..64].to_vec().into(),
            tx_offset: TxChunkOffset::from(1),
        };
        incoming.data_path.0[0] ^= 1;
        let commitment = incoming.data_commitment(&irys_types::data_tree::Geometry::TESTING);

        let error = inner
            .handle_chunk_ingress_message(
                incoming,
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await
            .expect_err("an invalid proof must not park under an unconfirmed size");
        assert!(
            matches!(
                error,
                ChunkIngressError::Critical(CriticalChunkIngressError::InvalidProof)
            ),
            "{error:?}"
        );
        assert!(inner.pending_chunks.read().await.get(&commitment).is_none());
        assert!(receivers.chunk_ingress.try_recv().is_err());
    }

    /// Once a valid body is parked, another body at the same offset cannot
    /// replace it. The original body drains when its header arrives.
    #[tokio::test]
    async fn parked_valid_chunk_survives_replacement_and_drains() -> eyre::Result<()> {
        use irys_database::cached_chunk_by_chunk_offset;

        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-parked-body-retained")
            .build();
        let (mut inner, _receivers) = test_ingress_inner(&tmp, 8, 8);
        inner.chunk_data_writer = super::super::chunk_data_writer::ChunkDataWriter::spawn(
            inner.irys_db.clone(),
            inner.config.irys_signer().address(),
            inner.config.data_tree_geometry(),
            8,
            &tokio::runtime::Handle::current(),
        );
        let honest = valid_single_chunk(vec![0x5A; 32]);
        let commitment = honest.data_commitment(&irys_types::data_tree::Geometry::TESTING);
        inner
            .handle_chunk_ingress_message(
                honest.clone(),
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await
            .expect("valid chunk parks");

        let mut replacement = honest.clone();
        replacement.bytes.0[0] ^= 1;
        let error = inner
            .handle_chunk_ingress_message(
                replacement,
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await
            .expect_err("a different body must not replace the parked body");
        assert!(matches!(
            error,
            ChunkIngressError::Critical(CriticalChunkIngressError::InvalidProof)
        ));
        assert_eq!(
            inner
                .pending_chunks
                .read()
                .await
                .get(&commitment)
                .and_then(|chunks| chunks.peek(&honest.tx_offset)),
            Some(&honest)
        );

        insert_cached_data_root(&inner.irys_db, honest.data_root.0, honest.data_size);
        inner.process_pending_chunks_for_root(commitment).await;
        assert!(inner.pending_chunks.read().await.get(&commitment).is_none());
        inner.irys_db.view_cache_eyre(|tx| {
            let (_, cached) = cached_chunk_by_chunk_offset(tx, commitment, honest.tx_offset)?
                .expect("honest parked body drains into the cache");
            assert_eq!(cached.chunk, Some(honest.bytes.clone()));
            Ok(())
        })?;
        Ok(())
    }

    /// A chunk that waits for its header, with a proof longer than the pre-header max.
    #[tokio::test]
    async fn preheader_chunk_rejects_data_path_over_preheader_max() {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-claim-oversize-path")
            .build();
        let (inner, mut receivers) = test_ingress_inner(&tmp, 8, 8);
        let data_root = H256([0xC3; 32]);
        let mut incoming = chunk_with(data_root, 0, 0xAB, 64);
        let max_path = inner.config.mempool.max_preheader_data_path_bytes;
        incoming.data_path = vec![0_u8; max_path + 1].into();

        let err = inner
            .handle_chunk_ingress_message(
                incoming,
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await
            .expect_err("a data_path over the pre-header max must be rejected");
        assert!(
            matches!(
                err,
                ChunkIngressError::Advisory(AdvisoryChunkIngressError::PreHeaderOversizedDataPath)
            ),
            "{err:?}"
        );
        assert!(
            inner
                .pending_chunks
                .read()
                .await
                .get(&size_key(data_root, 64))
                .is_none(),
            "a rejected chunk must not be parked"
        );
        assert!(receivers.chunk_ingress.try_recv().is_err());
    }

    /// A path inside the config cap is still rejected when it is not a chunk path.
    /// A 36-byte path is a one-chunk path and is parked until its header arrives.
    #[tokio::test]
    async fn preheader_chunk_rejects_a_data_path_that_is_not_a_chunk_path() {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-claim-malformed-path")
            .build();
        let (inner, mut receivers) = test_ingress_inner(&tmp, 8, 8);
        let data_root = H256([0xC5; 32]);

        for length in [32_usize, 64] {
            let mut incoming = chunk_with(data_root, 0, 0xAB, 64);
            incoming.data_path = vec![0_u8; length].into();
            let err = inner
                .handle_chunk_ingress_message(
                    incoming,
                    ChunkIngressSource::Sent,
                    ChunkBroadcastMode::Push,
                    ModuleWritePolicy::Await,
                )
                .await
                .expect_err("a data path that is not a chunk path must be rejected");
            assert!(
                matches!(
                    err,
                    ChunkIngressError::Advisory(
                        AdvisoryChunkIngressError::PreHeaderMalformedDataPath
                    )
                ),
                "{length}: {err:?}"
            );
            assert!(
                inner
                    .pending_chunks
                    .read()
                    .await
                    .get(&size_key(data_root, 64))
                    .is_none(),
                "{length}: a rejected chunk must not be parked"
            );
        }

        // One chunk has a 36-byte path. The body matches that chunk, so the
        // length check lets it through and it waits for its header.
        let parked = valid_chunk_with(32, 0, 0xC6);
        assert_eq!(
            parked.data_path.0.len(),
            irys_data_tree::CHUNK_ROOT_ITEM_SIZE
        );
        let parked_root = parked.data_root.0;
        inner
            .handle_chunk_ingress_message(
                parked,
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await
            .expect("a one-chunk path is a chunk-path length and waits for its header");
        assert!(
            inner
                .pending_chunks
                .read()
                .await
                .get(&size_key(parked_root, 32))
                .is_some(),
            "a chunk-path length is parked, not rejected for its length"
        );
        assert!(receivers.chunk_ingress.try_recv().is_err());
    }

    /// `chunk_size` 32 and `data_size` 32 admit only offset 0.
    #[tokio::test]
    async fn preheader_chunk_rejects_offset_past_claimed_size() {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-claim-bad-offset")
            .build();
        let (inner, mut receivers) = test_ingress_inner(&tmp, 8, 8);
        // A real one-chunk path passes the length check. Offset 1 is past a
        // 32-byte claim, so the offset check is what rejects it.
        let mut incoming = valid_chunk_with(32, 0, 0xC4);
        let data_root = incoming.data_root.0;
        incoming.tx_offset = TxChunkOffset::from(1);

        let err = inner
            .handle_chunk_ingress_message(
                incoming,
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await
            .expect_err("a tx_offset past the claimed size must be rejected");
        assert!(
            matches!(
                err,
                ChunkIngressError::Advisory(AdvisoryChunkIngressError::PreHeaderInvalidOffset(_))
            ),
            "{err:?}"
        );
        assert!(
            inner
                .pending_chunks
                .read()
                .await
                .get(&size_key(data_root, 32))
                .is_none(),
            "a rejected chunk must not be parked"
        );
        assert!(receivers.chunk_ingress.try_recv().is_err());
    }

    /// A valid chunk inside the body, proof, and offset bounds is parked.
    #[tokio::test]
    async fn preheader_chunk_parks_when_body_path_and_offset_fit() {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-claim-bounded")
            .build();
        let (inner, mut receivers) = test_ingress_inner(&tmp, 8, 8);
        // 64 bytes is two chunks of 32, so offset 1 is the last valid offset.
        let incoming = valid_chunk_with(64, 1, 0xC5);
        let data_root = incoming.data_root.0;

        inner
            .handle_chunk_ingress_message(
                incoming,
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await
            .expect("a bounded chunk parks");
        let pending = inner.pending_chunks.read().await;
        let parked = pending
            .get(&size_key(data_root, 64))
            .expect("chunk is parked");
        assert_eq!(parked.len(), 1);
        assert_eq!(
            parked
                .peek(&TxChunkOffset::from(1))
                .expect("offset 1")
                .bytes
                .0
                .len(),
            32
        );
        drop(pending);
        assert!(
            receivers.chunk_ingress.try_recv().is_err(),
            "no header names this size, so no drain is scheduled"
        );
    }

    #[test]
    fn broadcast_mode_follows_http_admission() {
        use irys_types::gossip::v2::ChunkBroadcastMode;
        assert_eq!(
            broadcast_mode_for_admission(false),
            ChunkBroadcastMode::Announce
        );
        assert_eq!(broadcast_mode_for_admission(true), ChunkBroadcastMode::Push);
    }

    #[tokio::test]
    async fn ingest_broadcast_carries_the_requested_mode() {
        use irys_types::gossip::v2::ChunkBroadcastMode;
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-broadcast-mode")
            .build();
        let (mut inner, mut receivers) = test_ingress_inner(&tmp, 8, 8);
        inner.chunk_data_writer = super::super::chunk_data_writer::ChunkDataWriter::spawn(
            inner.irys_db.clone(),
            inner.config.irys_signer().address(),
            inner.config.data_tree_geometry(),
            8,
            &tokio::runtime::Handle::current(),
        );
        let chunk = valid_single_chunk(vec![7_u8; 32]);
        insert_cached_data_root(&inner.irys_db, chunk.data_root.0, chunk.data_size);

        inner
            .ingest_chunk(
                Arc::new(chunk),
                PendingDrainRole::External,
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Announce,
                ModuleWritePolicy::Await,
            )
            .await
            .map_err(|f| f.error)
            .expect("ingest");

        let msg = receivers
            .gossip_broadcast
            .try_recv()
            .expect("one broadcast");
        let (msg, _span) = msg.into_parts();
        assert_eq!(msg.chunk_mode, ChunkBroadcastMode::Announce);
    }

    #[tokio::test]
    async fn hot_generation_signs_once_after_an_unassigned_upload_is_complete() -> eyre::Result<()>
    {
        use irys_types::gossip::v2::{GossipBroadcastDataV2, GossipDataV2};

        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("hot-generation-complete-upload")
            .build();
        let data: Vec<u8> = (0..256_u16).map(|byte| byte as u8).collect();
        let (data_root, proofs) = data_tree_with_proofs(&data)?;
        let (mut inner, mut receivers, _data_commitment) = hot_generation_promotion_fixture(
            &tmp,
            false,
            false,
            1,
            &[],
            DataRoot(data_root),
            data.len() as u64,
            &[],
        )?;
        inner.chunk_data_writer = super::super::chunk_data_writer::ChunkDataWriter::spawn(
            inner.irys_db.clone(),
            inner.config.irys_signer().address(),
            inner.config.data_tree_geometry(),
            8,
            &tokio::runtime::Handle::current(),
        );

        let mut generated_proofs = Vec::new();
        for chunk_index in 0..8_u32 {
            let start = chunk_index as usize * 32;
            inner
                .handle_chunk_ingress_message(
                    UnpackedChunk {
                        data_root: DataRoot(data_root),
                        data_size: data.len() as u64,
                        data_path: proofs[chunk_index as usize].clone().into(),
                        bytes: data[start..start + 32].to_vec().into(),
                        tx_offset: TxChunkOffset::from(chunk_index),
                    },
                    ChunkIngressSource::Sent,
                    ChunkBroadcastMode::Push,
                    ModuleWritePolicy::Await,
                )
                .await?;
            tokio::task::yield_now().await;
            while let Ok(traced) = receivers.gossip_broadcast.try_recv() {
                let (message, _) = traced.into_parts();
                if let GossipBroadcastDataV2::Data(GossipDataV2::IngressProof(proof)) = message.data
                {
                    generated_proofs.push(proof);
                }
            }
            if chunk_index < 7 {
                assert!(
                    generated_proofs.is_empty(),
                    "an incomplete upload must not generate a partial proof"
                );
            }
        }

        if generated_proofs.is_empty() {
            let traced = tokio::time::timeout(
                std::time::Duration::from_secs(1),
                receivers.gossip_broadcast.recv(),
            )
            .await?
            .expect("a complete upload generates one proof");
            let (message, _) = traced.into_parts();
            if let GossipBroadcastDataV2::Data(GossipDataV2::IngressProof(proof)) = message.data {
                generated_proofs.push(proof);
            }
        }
        assert_eq!(generated_proofs.len(), 1);
        let tx_id = generated_proofs[0].tx_id;
        assert_eq!(
            (
                generated_proofs[0].chunk_start,
                generated_proofs[0].chunk_end
            ),
            (0, 8)
        );
        let stored = inner.irys_db.view_cache_eyre(|tx| {
            irys_database::ingress_proofs_by_tx_signer(
                tx,
                tx_id,
                inner.config.irys_signer().address(),
            )
        })?;
        assert_eq!(stored.len(), 1);
        assert_eq!(
            (stored[0].proof.chunk_start, stored[0].proof.chunk_end),
            (0, 8)
        );
        assert!(
            inner
                .ingress_proof_generation_state
                .whole_range_check_count()
                <= 2,
            "sequential arrivals must not repeatedly scan the whole upload"
        );
        assert!(
            receivers.chunk_ingress.try_recv().is_err(),
            "an uncontended upload does not schedule a proof check"
        );
        Ok(())
    }

    #[tokio::test]
    async fn hot_generation_signs_complete_upload_despite_staked_covering_proofs()
    -> eyre::Result<()> {
        use irys_types::gossip::v2::{GossipBroadcastDataV2, GossipDataV2};

        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("hot-generation-covered-upload")
            .build();
        let data: Vec<u8> = (0..64_u8).collect();
        let (data_root, proofs) = data_tree_with_proofs(&data)?;
        let remote_signers = [
            irys_types::IrysAddress::random(),
            irys_types::IrysAddress::random(),
        ];
        let (mut inner, mut receivers, data_commitment) = hot_generation_promotion_fixture(
            &tmp,
            false,
            false,
            2,
            &remote_signers,
            DataRoot(data_root),
            data.len() as u64,
            &[0],
        )?;
        inner.chunk_data_writer = super::super::chunk_data_writer::ChunkDataWriter::spawn(
            inner.irys_db.clone(),
            inner.config.irys_signer().address(),
            inner.config.data_tree_geometry(),
            8,
            &tokio::runtime::Handle::current(),
        );
        let anchor = inner
            .block_tree_read_guard
            .read()
            .get_latest_canonical_entry()
            .block_hash();
        let tx_id = inner.irys_db.view_cache_eyre(|tx| {
            Ok(tx
                .get::<CachedDataRoots>(data_commitment)?
                .expect("fixture root")
                .txid_set[0])
        })?;
        inner.irys_db.update_cache_eyre(|tx| {
            for &remote in &remote_signers {
                let mut proof = IngressProof::default();
                proof.tx_id = tx_id;
                proof.data_root = DataRoot(data_root);
                proof.data_size = data.len() as u64;
                proof.chunk_end = 2;
                proof.anchor = anchor;
                irys_database::store_external_ingress_proof_checked(
                    tx,
                    &proof,
                    remote,
                    &inner.config.data_tree_geometry(),
                    Some(1),
                    1,
                    1,
                    |_| Ok(Some(1)),
                )?;
            }
            Ok(())
        })?;

        inner
            .handle_chunk_ingress_message(
                UnpackedChunk {
                    data_root: DataRoot(data_root),
                    data_size: data.len() as u64,
                    data_path: proofs[1].clone().into(),
                    bytes: data[32..].to_vec().into(),
                    tx_offset: TxChunkOffset::from(1),
                },
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await?;

        let proof = tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                let traced = receivers
                    .gossip_broadcast
                    .recv()
                    .await
                    .expect("the gossip channel remains open");
                let (message, _) = traced.into_parts();
                if let GossipBroadcastDataV2::Data(GossipDataV2::IngressProof(proof)) = message.data
                {
                    break proof;
                }
            }
        })
        .await?;
        assert_eq!((proof.chunk_start, proof.chunk_end), (0, 2));
        let tx_id = proof.tx_id;
        let local_proofs = inner.irys_db.view_cache_eyre(|tx| {
            irys_database::ingress_proofs_by_tx_signer(
                tx,
                tx_id,
                inner.config.irys_signer().address(),
            )
        })?;
        assert_eq!(local_proofs.len(), 1);
        assert_eq!(
            (
                local_proofs[0].proof.chunk_start,
                local_proofs[0].proof.chunk_end
            ),
            (0, 2)
        );
        Ok(())
    }

    #[tokio::test]
    async fn proof_stored_after_snapshot_is_kept() -> eyre::Result<()> {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("precomputed-anchor-height-race")
            .build();
        let (inner, _, data_commitment) = hot_generation_promotion_fixture(
            &tmp,
            false,
            false,
            1,
            &[],
            DataRoot(H256::random()),
            64,
            &[],
        )?;
        let address = inner.config.irys_signer().address();
        let (tx_id, data_root) = inner.irys_db.view_cache_eyre(|tx| {
            let cached = tx
                .get::<CachedDataRoots>(data_commitment)?
                .expect("cached root");
            Ok((cached.txid_set[0], cached.data_root))
        })?;
        let mut trigger = IngressProof::default();
        trigger.tx_id = tx_id;
        trigger.data_root = data_root;
        trigger.data_size = 64;
        trigger.chunk_start = 1;
        trigger.chunk_end = 2;
        trigger.anchor = H256::repeat_byte(1);
        inner.irys_db.update_cache_eyre(|tx| {
            irys_database::store_external_ingress_proof_checked(
                tx,
                &trigger,
                address,
                &inner.config.data_tree_geometry(),
                Some(2),
                0,
                0,
                |_| Ok(Some(2)),
            )?;
            Ok(())
        })?;

        let mut wider = trigger.clone();
        wider.chunk_start = 0;
        wider.anchor = H256::repeat_byte(2);
        let mut narrower = wider.clone();
        narrower.chunk_end = 1;
        narrower.anchor = H256::repeat_byte(3);
        let inserted = std::cell::Cell::new(false);
        let outcome = store_ingress_proof_with_retry(
            &inner.irys_db,
            tx_id,
            address,
            narrower.anchor,
            Some(2),
            |anchor| {
                if !inserted.replace(true) {
                    assert_eq!(anchor, trigger.anchor);
                    assert_eq!(
                        inner.irys_db.update_cache_eyre(|tx| {
                            irys_database::store_external_ingress_proof_checked(
                                tx,
                                &wider,
                                address,
                                &inner.config.data_tree_geometry(),
                                Some(2),
                                0,
                                0,
                                |_| Ok(Some(2)),
                            )
                        })?,
                        irys_database::StoreOutcome::Replaced
                    );
                }
                Ok(Some(2))
            },
            |tx, anchor_heights| {
                irys_database::store_external_ingress_proof_checked(
                    tx,
                    &narrower,
                    address,
                    &inner.config.data_tree_geometry(),
                    Some(2),
                    0,
                    0,
                    |anchor| Ok(anchor_heights.get(&anchor).copied().flatten()),
                )
            },
        )?;
        assert_eq!(outcome, irys_database::StoreOutcome::DroppedAsDuplicate);
        let stored = inner
            .irys_db
            .view_cache_eyre(|tx| irys_database::ingress_proofs_by_tx_signer(tx, tx_id, address))?;
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].proof, wider);
        Ok(())
    }

    #[tokio::test]
    async fn cap_retry_does_not_evict_proof_stored_after_snapshot() -> eyre::Result<()> {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("precomputed-anchor-height-cap-race")
            .build();
        let (inner, _, data_commitment) = hot_generation_promotion_fixture(
            &tmp,
            false,
            false,
            1,
            &[],
            DataRoot(H256::random()),
            320,
            &[],
        )?;
        let address = inner.config.irys_signer().address();
        let (tx_id, data_root) = inner.irys_db.view_cache_eyre(|tx| {
            let cached = tx
                .get::<CachedDataRoots>(data_commitment)?
                .expect("cached root");
            Ok((cached.txid_set[0], cached.data_root))
        })?;
        let make_proof = |chunk_start: u32, anchor_byte: u8| {
            let mut proof = IngressProof::default();
            proof.tx_id = tx_id;
            proof.data_root = data_root;
            proof.data_size = 320;
            proof.chunk_start = chunk_start;
            proof.chunk_end = chunk_start + 1;
            proof.anchor = H256::repeat_byte(anchor_byte);
            proof
        };
        for index in 0..7_u8 {
            let proof = make_proof(u32::from(index), index + 1);
            inner.irys_db.update_cache_eyre(|tx| {
                irys_database::store_external_ingress_proof_checked(
                    tx,
                    &proof,
                    address,
                    &inner.config.data_tree_geometry(),
                    Some(101),
                    50,
                    0,
                    |_| Ok(Some(101)),
                )?;
                Ok(())
            })?;
        }

        let late = make_proof(7, 8);
        let incoming = make_proof(8, 9);
        let inserted = std::cell::Cell::new(false);
        let outcome = store_ingress_proof_with_retry(
            &inner.irys_db,
            tx_id,
            address,
            incoming.anchor,
            Some(100),
            |anchor| {
                if !inserted.replace(true) {
                    inner.irys_db.update_cache_eyre(|tx| {
                        irys_database::store_external_ingress_proof_checked(
                            tx,
                            &late,
                            address,
                            &inner.config.data_tree_geometry(),
                            Some(100),
                            50,
                            0,
                            |_| Ok(Some(101)),
                        )?;
                        Ok(())
                    })?;
                }
                Ok(Some(if anchor == late.anchor { 100 } else { 101 }))
            },
            |tx, anchor_heights| {
                irys_database::store_external_ingress_proof_checked(
                    tx,
                    &incoming,
                    address,
                    &inner.config.data_tree_geometry(),
                    Some(100),
                    50,
                    0,
                    |anchor| Ok(anchor_heights.get(&anchor).copied().flatten()),
                )
            },
        )?;
        assert_eq!(outcome, irys_database::StoreOutcome::RejectedOverLimit);
        let stored = inner
            .irys_db
            .view_cache_eyre(|tx| irys_database::ingress_proofs_by_tx_signer(tx, tx_id, address))?;
        assert_eq!(stored.len(), 8);
        assert!(stored.iter().any(|stored| stored.proof == late));
        assert!(stored.iter().all(|stored| stored.proof != incoming));
        Ok(())
    }

    #[tokio::test]
    async fn looked_up_unknown_anchor_is_still_replaced() -> eyre::Result<()> {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("precomputed-unknown-anchor")
            .build();
        let (inner, _, data_commitment) = hot_generation_promotion_fixture(
            &tmp,
            false,
            false,
            1,
            &[],
            DataRoot(H256::random()),
            64,
            &[],
        )?;
        let address = inner.config.irys_signer().address();
        let (tx_id, data_root) = inner.irys_db.view_cache_eyre(|tx| {
            let cached = tx
                .get::<CachedDataRoots>(data_commitment)?
                .expect("cached root");
            Ok((cached.txid_set[0], cached.data_root))
        })?;
        let mut unknown = IngressProof::default();
        unknown.tx_id = tx_id;
        unknown.data_root = data_root;
        unknown.data_size = 64;
        unknown.chunk_end = 1;
        unknown.anchor = H256::repeat_byte(1);
        inner.irys_db.update_cache_eyre(|tx| {
            irys_database::store_external_ingress_proof_checked(
                tx,
                &unknown,
                address,
                &inner.config.data_tree_geometry(),
                None,
                0,
                0,
                |_| Ok(None),
            )?;
            Ok(())
        })?;
        let mut incoming = unknown.clone();
        incoming.chunk_end = 1;
        incoming.anchor = H256::repeat_byte(2);
        let mut late = incoming.clone();
        late.chunk_start = 1;
        late.chunk_end = 2;
        late.anchor = H256::repeat_byte(3);
        let inserted = std::cell::Cell::new(false);
        let late_looked_up = std::cell::Cell::new(false);
        let outcome = store_ingress_proof_with_retry(
            &inner.irys_db,
            tx_id,
            address,
            incoming.anchor,
            Some(2),
            |anchor| {
                if anchor == late.anchor {
                    late_looked_up.set(true);
                    return Ok(Some(2));
                }
                assert_eq!(anchor, unknown.anchor);
                if !inserted.replace(true) {
                    inner.irys_db.update_cache_eyre(|tx| {
                        irys_database::store_external_ingress_proof_checked(
                            tx,
                            &late,
                            address,
                            &inner.config.data_tree_geometry(),
                            Some(2),
                            0,
                            0,
                            |_| Ok(None),
                        )?;
                        Ok(())
                    })?;
                }
                Ok(None)
            },
            |tx, anchor_heights| {
                irys_database::store_external_ingress_proof_checked(
                    tx,
                    &incoming,
                    address,
                    &inner.config.data_tree_geometry(),
                    Some(2),
                    0,
                    0,
                    |anchor| Ok(anchor_heights.get(&anchor).copied().flatten()),
                )
            },
        )?;
        assert_eq!(outcome, irys_database::StoreOutcome::Replaced);
        assert!(
            late_looked_up.get(),
            "the post-snapshot row must be retried"
        );
        let stored = inner
            .irys_db
            .view_cache_eyre(|tx| irys_database::ingress_proofs_by_tx_signer(tx, tx_id, address))?;
        assert_eq!(stored.len(), 2);
        assert!(stored.iter().any(|stored| stored.proof == incoming));
        assert!(stored.iter().any(|stored| stored.proof == late));
        Ok(())
    }

    #[tokio::test]
    async fn hot_generation_rechecks_after_the_last_chunk_loses_lease_contention()
    -> eyre::Result<()> {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("hot-generation-contention")
            .build();
        let data: Vec<u8> = (0..96_u8).collect();
        let (data_root, proofs) = data_tree_with_proofs(&data)?;
        let (mut inner, mut receivers, data_commitment) = hot_generation_promotion_fixture(
            &tmp,
            false,
            false,
            1,
            &[],
            DataRoot(data_root),
            data.len() as u64,
            &[0, 1],
        )?;
        inner.chunk_data_writer = super::super::chunk_data_writer::ChunkDataWriter::spawn(
            inner.irys_db.clone(),
            inner.config.irys_signer().address(),
            inner.config.data_tree_geometry(),
            8,
            &tokio::runtime::Handle::current(),
        );
        let tx_id = inner.irys_db.view_cache_eyre(|tx| {
            Ok(tx
                .get::<CachedDataRoots>(data_commitment)?
                .expect("cached root")
                .txid_set[0])
        })?;
        let lease = inner
            .ingress_proof_generation_state
            .try_acquire(tx_id, data_commitment, 0, 3)
            .expect("hold the whole-transaction generation lease");

        inner
            .handle_chunk_ingress_message(
                UnpackedChunk {
                    data_root: DataRoot(data_root),
                    data_size: data.len() as u64,
                    data_path: proofs[2].clone().into(),
                    bytes: data[64..96].to_vec().into(),
                    tx_offset: TxChunkOffset::from(2),
                },
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await?;
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while !inner
                .ingress_proof_generation_state
                .has_pending_check(tx_id, 0, 3)
            {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        assert!(
            receivers.chunk_ingress.try_recv().is_err(),
            "the pending check waits for the blocking lease"
        );

        drop(lease);
        let (message, _) = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            receivers.chunk_ingress.recv(),
        )
        .await?
        .expect("lease release schedules the lost check")
        .into_parts();
        assert!(matches!(
            message,
            ChunkIngressMessage::TryGenerateProofsForTxs(transactions)
                if transactions == vec![(tx_id, data_commitment)]
        ));
        assert!(receivers.chunk_ingress.try_recv().is_err());
        Ok(())
    }

    #[tokio::test]
    async fn hot_generation_signs_only_a_complete_assigned_slot_range() -> eyre::Result<()> {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("hot-generation-orphaned-promotion")
            .build();
        let (inner, mut receivers, data_commitment) = hot_generation_promotion_fixture(
            &tmp,
            false,
            true,
            1,
            &[],
            DataRoot(H256::random()),
            64,
            &[0],
        )?;

        inner.try_generate_ingress_proof_for_root(data_commitment)?;

        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            receivers.gossip_broadcast.recv(),
        )
        .await?
        .expect("a complete assigned slot range produces its exact proof");
        let tx_id = inner.irys_db.view_cache_eyre(|tx| {
            Ok(tx
                .get::<CachedDataRoots>(data_commitment)?
                .expect("cached root")
                .txid_set[0])
        })?;
        let ranges = inner.irys_db.view_cache_eyre(|tx| {
            Ok(irys_database::ingress_proofs_by_tx_signer(
                tx,
                tx_id,
                inner.config.irys_signer().address(),
            )?
            .into_iter()
            .map(|compact| (compact.proof.chunk_start, compact.proof.chunk_end))
            .collect::<Vec<_>>())
        })?;
        assert_eq!(ranges, vec![(0, 1)]);
        assert_eq!(
            inner
                .ingress_proof_generation_state
                .assigned_range_check_count(),
            2,
            "one whole-commitment check must scan both assigned ranges once"
        );
        Ok(())
    }

    #[tokio::test]
    async fn hot_generation_returns_when_every_transaction_is_promoted_on_branch()
    -> eyre::Result<()> {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("hot-generation-canonical-promotion")
            .build();
        let (inner, mut receivers, data_commitment) = hot_generation_promotion_fixture(
            &tmp,
            true,
            true,
            1,
            &[],
            DataRoot(H256::random()),
            64,
            &[0, 1],
        )?;

        inner.try_generate_ingress_proof_for_root(data_commitment)?;

        assert!(
            tokio::time::timeout(
                std::time::Duration::from_secs(1),
                receivers.gossip_broadcast.recv(),
            )
            .await
            .is_err(),
            "a canonically promoted commitment must not produce another proof"
        );
        assert!(inner.irys_db.view_cache_eyre(|tx| {
            let tx_id = tx
                .get::<CachedDataRoots>(data_commitment)?
                .expect("cached root")
                .txid_set[0];
            Ok(irys_database::ingress_proofs_by_tx_signer(
                tx,
                tx_id,
                inner.config.irys_signer().address(),
            )?
            .is_empty())
        })?);
        Ok(())
    }

    #[tokio::test]
    async fn hot_generation_signs_despite_unstaked_covering_proof() -> eyre::Result<()> {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("hot-generation-pending-stake")
            .build();
        let (inner, mut receivers, data_commitment) = hot_generation_promotion_fixture(
            &tmp,
            false,
            false,
            1,
            &[],
            DataRoot(H256::random()),
            64,
            &[0, 1],
        )?;
        let remote = irys_types::IrysAddress::random();
        let mut proof = IngressProof::default();
        let (tx_id, data_root) = inner.irys_db.view_cache_eyre(|tx| {
            let cached = irys_database::cached_data_root_by_commitment(tx, data_commitment)?
                .expect("fixture root");
            Ok((cached.txid_set[0], cached.data_root))
        })?;
        proof.tx_id = tx_id;
        proof.data_root = data_root;
        proof.data_size = 64;
        proof.chunk_end = 2;
        proof.anchor = inner.block_tree_read_guard.read().get_canonical_chain().0[0].block_hash();
        inner.irys_db.update_cache_eyre(|tx| {
            irys_database::store_external_ingress_proof_checked(
                tx,
                &proof,
                remote,
                &inner.config.data_tree_geometry(),
                Some(0),
                0,
                0,
                |_| Ok(Some(0)),
            )?;
            Ok(())
        })?;

        inner.try_generate_ingress_proof_for_root(data_commitment)?;
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            receivers.gossip_broadcast.recv(),
        )
        .await?
        .expect("another signer's covering proof must not suppress generation");
        Ok(())
    }

    #[test]
    fn upload_generation_revalidates_possession_after_tree_folding() -> eyre::Result<()> {
        use irys_database::tables::CachedChunksIndex;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("hot-generation-eviction-race")
            .build();
        let (inner, _, data_commitment) = runtime.block_on(async {
            hot_generation_promotion_fixture(
                &tmp,
                false,
                true,
                1,
                &[],
                DataRoot(H256::random()),
                64,
                &[0, 1],
            )
        })?;
        let cached = inner.irys_db.view_cache_eyre(|tx| {
            Ok(tx
                .get::<CachedDataRoots>(data_commitment)?
                .expect("cached data root"))
        })?;
        let (copied_root, leaves) = prepare_upload_proof_material(
            &inner.block_tree_read_guard,
            &inner.block_index_guard,
            &inner.irys_db,
            &inner.config,
            &inner.storage_modules_guard,
            cached.txid_set[0],
            data_commitment,
            cached.data_root,
            cached.data_size,
            0,
            2,
            &inner.ingress_proof_generation_state,
        )?;
        let db = inner.irys_db.clone();
        let tx_id = cached.txid_set[0];
        let lease = inner
            .ingress_proof_generation_state
            .try_acquire(tx_id, data_commitment, 0, 2)
            .expect("test generation lease");
        let result = generate_and_store_upload_ingress_proof_from_chunk_roots(
            &inner.block_tree_read_guard,
            &inner.block_index_guard,
            &inner.irys_db,
            &inner.config,
            &inner.storage_modules_guard,
            tx_id,
            data_commitment,
            cached.data_root,
            cached.data_size,
            0,
            2,
            copied_root,
            leaves,
            &inner.service_senders.gossip_broadcast,
            lease,
            move || {
                db.update_cache_eyre(|tx| {
                    tx.delete::<CachedChunksIndex>(data_commitment, None)?;
                    Ok(())
                })
                .expect("evict cached range before final revalidation");
            },
            || {},
        );
        assert!(result.is_err());
        Ok(())
    }

    #[test]
    fn upload_generation_rechecks_cached_possession_in_store_transaction() -> eyre::Result<()> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("upload-proof-store-possession-race")
            .build();
        let (inner, _, data_commitment) = runtime.block_on(async {
            hot_generation_promotion_fixture(
                &tmp,
                false,
                true,
                1,
                &[],
                DataRoot(H256::random()),
                64,
                &[0, 1],
            )
        })?;
        let cached = inner.irys_db.view_cache_eyre(|tx| {
            Ok(tx
                .get::<CachedDataRoots>(data_commitment)?
                .expect("cached data root"))
        })?;
        let tx_id = cached.txid_set[0];
        let (copied_root, leaves) = prepare_upload_proof_material(
            &inner.block_tree_read_guard,
            &inner.block_index_guard,
            &inner.irys_db,
            &inner.config,
            &inner.storage_modules_guard,
            tx_id,
            data_commitment,
            cached.data_root,
            cached.data_size,
            0,
            2,
            &inner.ingress_proof_generation_state,
        )?;
        let db = inner.irys_db.clone();
        let lease = inner
            .ingress_proof_generation_state
            .try_acquire(tx_id, data_commitment, 0, 2)
            .expect("test generation lease");
        let result = generate_and_store_upload_ingress_proof_from_chunk_roots(
            &inner.block_tree_read_guard,
            &inner.block_index_guard,
            &inner.irys_db,
            &inner.config,
            &inner.storage_modules_guard,
            tx_id,
            data_commitment,
            cached.data_root,
            cached.data_size,
            0,
            2,
            copied_root,
            leaves,
            &inner.service_senders.gossip_broadcast,
            lease,
            || {},
            move || {
                db.update_cache_eyre(|tx| {
                    let mut cursor = tx.cursor_dup_read::<CachedChunksIndex>()?;
                    let entry = cursor
                        .seek_by_key_subkey(data_commitment, 1)?
                        .filter(|entry| u32::from(entry.index) == 1)
                        .expect("cached offset exists after final revalidation");
                    drop(cursor);
                    tx.delete::<CachedChunksIndex>(data_commitment, Some(entry))?;
                    Ok(())
                })
                .expect("delete cached offset before proof store");
            },
        );
        assert!(matches!(
            result,
            Err(IngressProofGenerationError::IncompleteLeaves)
        ));
        assert!(inner.irys_db.view_cache_eyre(|tx| {
            Ok(irys_database::ingress_proofs_by_tx_signer(
                tx,
                tx_id,
                inner.config.irys_signer().address(),
            )?
            .is_empty())
        })?);
        Ok(())
    }

    #[test]
    fn upload_generation_stores_when_cached_possession_is_unchanged() -> eyre::Result<()> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("upload-proof-store-possession-control")
            .build();
        let (inner, _, data_commitment) = runtime.block_on(async {
            hot_generation_promotion_fixture(
                &tmp,
                false,
                true,
                1,
                &[],
                DataRoot(H256::random()),
                64,
                &[0, 1],
            )
        })?;
        let cached = inner.irys_db.view_cache_eyre(|tx| {
            Ok(tx
                .get::<CachedDataRoots>(data_commitment)?
                .expect("cached data root"))
        })?;
        let tx_id = cached.txid_set[0];
        let (copied_root, leaves) = prepare_upload_proof_material(
            &inner.block_tree_read_guard,
            &inner.block_index_guard,
            &inner.irys_db,
            &inner.config,
            &inner.storage_modules_guard,
            tx_id,
            data_commitment,
            cached.data_root,
            cached.data_size,
            0,
            2,
            &inner.ingress_proof_generation_state,
        )?;
        let lease = inner
            .ingress_proof_generation_state
            .try_acquire(tx_id, data_commitment, 0, 2)
            .expect("test generation lease");
        let (_, outcome) = generate_and_store_upload_ingress_proof_from_chunk_roots(
            &inner.block_tree_read_guard,
            &inner.block_index_guard,
            &inner.irys_db,
            &inner.config,
            &inner.storage_modules_guard,
            tx_id,
            data_commitment,
            cached.data_root,
            cached.data_size,
            0,
            2,
            copied_root,
            leaves,
            &inner.service_senders.gossip_broadcast,
            lease,
            || {},
            || {},
        )?;
        assert_eq!(outcome, irys_database::StoreOutcome::Stored);
        let own = inner.irys_db.view_cache_eyre(|tx| {
            irys_database::ingress_proofs_by_tx_signer(
                tx,
                tx_id,
                inner.config.irys_signer().address(),
            )
        })?;
        assert_eq!(own.len(), 1);
        assert_eq!((own[0].proof.chunk_start, own[0].proof.chunk_end), (0, 2));
        Ok(())
    }

    #[test]
    fn upload_generation_revalidates_promotion_after_tree_folding() -> eyre::Result<()> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("hot-generation-promotion-race")
            .build();
        let (inner, _, data_commitment) = runtime.block_on(async {
            hot_generation_promotion_fixture(
                &tmp,
                false,
                true,
                1,
                &[],
                DataRoot(H256::random()),
                64,
                &[0, 1],
            )
        })?;
        let cached = inner.irys_db.view_cache_eyre(|tx| {
            Ok(tx
                .get::<CachedDataRoots>(data_commitment)?
                .expect("cached data root"))
        })?;
        let tx_id = cached.txid_set[0];
        let (copied_root, leaves) = prepare_upload_proof_material(
            &inner.block_tree_read_guard,
            &inner.block_index_guard,
            &inner.irys_db,
            &inner.config,
            &inner.storage_modules_guard,
            tx_id,
            data_commitment,
            cached.data_root,
            cached.data_size,
            0,
            2,
            &inner.ingress_proof_generation_state,
        )?;
        let block_tree = inner.block_tree_read_guard.clone();
        let lease = inner
            .ingress_proof_generation_state
            .try_acquire(tx_id, data_commitment, 0, 2)
            .expect("test generation lease");
        let result = generate_and_store_upload_ingress_proof_from_chunk_roots(
            &inner.block_tree_read_guard,
            &inner.block_index_guard,
            &inner.irys_db,
            &inner.config,
            &inner.storage_modules_guard,
            tx_id,
            data_commitment,
            cached.data_root,
            cached.data_size,
            0,
            2,
            copied_root,
            leaves,
            &inner.service_senders.gossip_broadcast,
            lease,
            move || {
                let mut tree = block_tree.write();
                let tip_hash = tree.tip;
                let metadata = tree.blocks.get_mut(&tip_hash).expect("tip metadata");
                let mut header = (**metadata.block.header()).clone();
                header.data_ledgers[DataLedger::Publish]
                    .tx_ids
                    .0
                    .push(tx_id);
                let transactions = (**metadata.block.transactions()).clone();
                metadata.block =
                    Arc::new(SealedBlock::new_unchecked(Arc::new(header), transactions));
            },
            || {},
        );
        assert!(result.is_err());
        Ok(())
    }

    fn hot_generation_promotion_fixture(
        tmp: &impl AsRef<std::path::Path>,
        canonical_promotion: bool,
        assigned: bool,
        required_proof_count: u8,
        remote_stakers: &[irys_types::IrysAddress],
        data_root: DataRoot,
        data_size: u64,
        held_offsets: &[u32],
    ) -> eyre::Result<(
        ChunkIngressServiceInner,
        crate::services::ServiceReceivers,
        DataCommitment,
    )> {
        use irys_database::tables::CachedDataRoots;
        use irys_domain::{BlockTree, ChainState, EpochSnapshot};
        use irys_testing_utils::{IrysBlockHeaderTestExt as _, new_mock_signed_header};
        use irys_types::partition::PartitionAssignment;
        use irys_types::{CommitmentStatus, Config, DataLedger, H256List, NodeConfig, SealedBlock};

        let (mut inner, receivers) = test_ingress_inner(tmp, 8, 8);
        let mut node_config = NodeConfig::testing();
        node_config.consensus.get_mut().chunk_size = 32;
        node_config.consensus.get_mut().num_chunks_in_partition = 10;
        node_config.consensus.get_mut().num_chunks_in_recall_range = 2;
        node_config.consensus.get_mut().block_tree_depth = 1;
        node_config
            .consensus
            .get_mut()
            .mempool
            .tx_anchor_expiry_depth = 1;
        node_config
            .consensus
            .get_mut()
            .hardforks
            .frontier
            .number_of_ingress_proofs_total = required_proof_count;
        node_config
            .consensus
            .get_mut()
            .hardforks
            .frontier
            .number_of_ingress_proofs_from_assignees = u8::from(assigned);
        let config = Config::new_with_random_peer_id(node_config);
        let local_address = config.irys_signer().address();
        inner.config = config.clone();
        inner.ingress_address = local_address;

        let data_commitment = irys_types::data_tree::data_commitment(
            &config.data_tree_geometry(),
            data_root,
            data_size,
        );
        let txid = H256::random();
        let mut genesis = new_mock_signed_header();
        genesis.data_ledgers[DataLedger::Submit].total_chunks = 9;
        genesis.test_sign();
        let mut tip = new_mock_signed_header();
        tip.height = genesis.height + 1;
        tip.previous_block_hash = genesis.block_hash;
        tip.cumulative_diff = genesis.cumulative_diff + irys_types::U256::from(1);
        tip.data_ledgers[DataLedger::Submit].tx_ids = H256List(vec![txid]);
        let chunk_count = config.data_tree_geometry().chunk_count(data_size)?;
        tip.data_ledgers[DataLedger::Submit].total_chunks = 9 + u64::from(chunk_count);
        if canonical_promotion {
            tip.data_ledgers[DataLedger::Publish].tx_ids = H256List(vec![txid]);
            tip.data_ledgers[DataLedger::Publish].total_chunks = u64::from(chunk_count);
        }
        tip.test_sign();

        // The confirmed tx exists only in the live block tree. Proof work must
        // not wait for migration to write its transaction header.
        inner.irys_db.update_cache_eyre(|cache_tx| {
            cache_tx.put::<CachedDataRoots>(
                data_commitment,
                CachedDataRoot {
                    data_size,
                    txid_set: vec![txid],
                    block_set: vec![genesis.block_hash],
                    expiry_height: None,
                    cached_at: UnixTimestamp::now()?,
                    data_root,
                },
            )?;
            for &chunk_index in held_offsets {
                irys_database::cache_chunk(
                    cache_tx,
                    &UnpackedChunk {
                        data_root,
                        data_size,
                        data_path: Base64::default(),
                        bytes: Base64(vec![u8::try_from(chunk_index).unwrap_or(0); 32]),
                        tx_offset: TxChunkOffset::from(chunk_index),
                    },
                    &config.data_tree_geometry(),
                )?;
                irys_database::store_signer_chunk_root(
                    cache_tx,
                    data_commitment,
                    local_address,
                    TxChunkOffset::from(chunk_index),
                    H256::random(),
                )?;
            }
            Ok(())
        })?;

        let mut snapshot = EpochSnapshot::default();
        snapshot.commitment_state.stake_commitments.insert(
            local_address,
            irys_domain::StakeEntry {
                id: H256::random(),
                commitment_status: CommitmentStatus::Active,
                signer: local_address,
                amount: irys_types::U256::from(10_000_u64),
                reward_address: local_address,
            },
        );
        for &remote in remote_stakers {
            snapshot.commitment_state.stake_commitments.insert(
                remote,
                irys_domain::StakeEntry {
                    id: H256::random(),
                    commitment_status: CommitmentStatus::Active,
                    signer: remote,
                    amount: irys_types::U256::from(10_000_u64),
                    reward_address: remote,
                },
            );
        }
        snapshot.ledgers[DataLedger::Submit].allocate_slots(2, 0);
        for slot_index in 0..2_usize {
            let assignment = PartitionAssignment {
                partition_hash: H256::random(),
                miner_address: local_address,
                ledger_id: Some(DataLedger::Submit.into()),
                slot_index: Some(slot_index),
                packing: irys_types::partition_packing::PartitionPacking::legacy(
                    &irys_types::ConsensusConfig::testing(),
                ),
            };
            snapshot
                .partition_assignments
                .data_partitions
                .insert(assignment.partition_hash, assignment);
        }
        let snapshot = Arc::new(snapshot);
        let mut block_tree = BlockTree::new(&genesis, config.consensus.clone());
        block_tree
            .blocks
            .get_mut(&genesis.block_hash)
            .expect("genesis entry")
            .epoch_snapshot = Arc::clone(&snapshot);
        let mut submit_tx = irys_types::DataTransactionHeader::default();
        submit_tx.id = txid;
        submit_tx.data_root = data_root;
        submit_tx.data_size = data_size;
        let mut block_transactions = irys_types::BlockTransactions::default();
        block_transactions
            .data_txs
            .insert(DataLedger::Submit, vec![submit_tx.clone()]);
        if canonical_promotion {
            block_transactions
                .data_txs
                .insert(DataLedger::Publish, vec![submit_tx]);
        }
        let sealed_tip = Arc::new(SealedBlock::new_unchecked(
            Arc::new(tip.clone()),
            block_transactions,
        ));
        block_tree.add_common(
            tip.block_hash,
            &sealed_tip,
            Arc::new(irys_domain::CommitmentSnapshot::default()),
            Arc::clone(&snapshot),
            irys_domain::dummy_ema_snapshot(),
            ChainState::Onchain,
        )?;
        block_tree.mark_tip(&tip.block_hash)?;
        inner.block_tree_read_guard =
            irys_domain::BlockTreeReadGuard::new(Arc::new(std::sync::RwLock::new(block_tree)));
        // Depth 1 drops the parent. Index the tip that remains in the tree.
        inner
            .block_index_guard
            .read()
            .push_item(
                &irys_types::BlockIndexItem {
                    block_hash: tip.block_hash,
                    num_ledgers: 0,
                    ledgers: Vec::new(),
                },
                tip.height,
            )
            .expect("index the live tip");
        inner.ingress_proof_readiness_scheduler = IngressProofReadinessScheduler::new();
        inner.start_ingress_proof_readiness_workers(&tokio::runtime::Handle::current());

        Ok((inner, receivers, data_commitment))
    }

    /// Chain whose block-index tip is `indexed_through` and whose canonical tip is higher.
    /// `tight_window` sets the signing floor to `tip + 2 - 5`.
    fn upload_chain_fixture(
        tmp: &impl AsRef<std::path::Path>,
        tight_window: bool,
        tip_height: u64,
        indexed_through: u64,
    ) -> eyre::Result<(
        ChunkIngressServiceInner,
        crate::services::ServiceReceivers,
        DataCommitment,
        Vec<H256>,
    )> {
        use irys_database::tables::CachedDataRoots;
        use irys_domain::{BlockTree, ChainState, EpochSnapshot};
        use irys_testing_utils::{IrysBlockHeaderTestExt as _, new_mock_signed_header};
        use irys_types::partition::PartitionAssignment;
        use irys_types::{
            BlockIndexItem, CommitmentStatus, Config, DataLedger, H256List, NodeConfig, SealedBlock,
        };

        let (mut inner, receivers) = test_ingress_inner(tmp, 8, 8);
        let mut node_config = NodeConfig::testing();
        {
            let consensus = node_config.consensus.get_mut();
            consensus.chunk_size = 32;
            consensus.num_chunks_in_partition = 10;
            consensus.num_chunks_in_recall_range = 2;
            consensus.block_tree_depth = 40;
            if tight_window {
                consensus.block_migration_depth = 2;
                consensus.mempool.tx_anchor_expiry_depth = 5;
                consensus.mempool.ingress_proof_anchor_expiry_depth = 5;
            }
        }
        node_config
            .consensus
            .get_mut()
            .hardforks
            .frontier
            .number_of_ingress_proofs_total = 1;
        node_config
            .consensus
            .get_mut()
            .hardforks
            .frontier
            .number_of_ingress_proofs_from_assignees = 1;
        let config = Config::new_with_random_peer_id(node_config);
        let local_address = config.irys_signer().address();
        inner.config = config.clone();
        inner.ingress_address = local_address;

        let data_root = DataRoot(H256::random());
        let data_size = 64;
        let data_commitment = irys_types::data_tree::data_commitment(
            &config.data_tree_geometry(),
            data_root,
            data_size,
        );
        let txid = H256::random();
        let chunk_count = config.data_tree_geometry().chunk_count(data_size)?;
        inner.irys_db.update_cache_eyre(|cache_tx| {
            cache_tx.put::<CachedDataRoots>(
                data_commitment,
                CachedDataRoot {
                    data_size,
                    txid_set: vec![txid],
                    block_set: vec![H256::zero()],
                    expiry_height: None,
                    cached_at: UnixTimestamp::now()?,
                    data_root,
                },
            )?;
            for chunk_index in 0..chunk_count {
                irys_database::cache_chunk(
                    cache_tx,
                    &UnpackedChunk {
                        data_root,
                        data_size,
                        data_path: Base64::default(),
                        bytes: Base64(vec![u8::try_from(chunk_index).unwrap_or(0); 32]),
                        tx_offset: TxChunkOffset::from(chunk_index),
                    },
                    &config.data_tree_geometry(),
                )?;
                irys_database::store_signer_chunk_root(
                    cache_tx,
                    data_commitment,
                    local_address,
                    TxChunkOffset::from(chunk_index),
                    H256::random(),
                )?;
            }
            Ok(())
        })?;

        let mut snapshot = EpochSnapshot::default();
        snapshot.commitment_state.stake_commitments.insert(
            local_address,
            irys_domain::StakeEntry {
                id: H256::random(),
                commitment_status: CommitmentStatus::Active,
                signer: local_address,
                amount: irys_types::U256::from(10_000_u64),
                reward_address: local_address,
            },
        );
        snapshot.ledgers[DataLedger::Submit].allocate_slots(2, 0);
        for slot_index in 0..2_usize {
            let assignment = PartitionAssignment {
                partition_hash: H256::random(),
                miner_address: local_address,
                ledger_id: Some(DataLedger::Submit.into()),
                slot_index: Some(slot_index),
                packing: irys_types::partition_packing::PartitionPacking::legacy(
                    &irys_types::ConsensusConfig::testing(),
                ),
            };
            snapshot
                .partition_assignments
                .data_partitions
                .insert(assignment.partition_hash, assignment);
        }
        let snapshot = Arc::new(snapshot);

        let mut genesis = new_mock_signed_header();
        genesis.height = 0;
        genesis.test_sign();
        let mut hashes = vec![genesis.block_hash];
        let mut block_tree = BlockTree::new(&genesis, config.consensus.clone());
        block_tree
            .blocks
            .get_mut(&genesis.block_hash)
            .expect("genesis entry")
            .epoch_snapshot = Arc::clone(&snapshot);
        let mut parent_hash = genesis.block_hash;
        let mut parent_diff = genesis.cumulative_diff;
        let mut parent_chunks = 0_u64;
        for height in 1..=tip_height {
            let mut child = new_mock_signed_header();
            child.height = height;
            child.previous_block_hash = parent_hash;
            child.cumulative_diff = parent_diff + irys_types::U256::from(1);
            let mut transactions = irys_types::BlockTransactions::default();
            if height == tip_height {
                child.data_ledgers[DataLedger::Submit].tx_ids = H256List(vec![txid]);
                child.data_ledgers[DataLedger::Submit].total_chunks =
                    parent_chunks + u64::from(chunk_count);
                let mut submit_tx = irys_types::DataTransactionHeader::default();
                submit_tx.id = txid;
                submit_tx.data_root = data_root;
                submit_tx.data_size = data_size;
                transactions
                    .data_txs
                    .insert(DataLedger::Submit, vec![submit_tx]);
            } else {
                child.data_ledgers[DataLedger::Submit].total_chunks = parent_chunks;
            }
            child.test_sign();
            let sealed = Arc::new(SealedBlock::new_unchecked(
                Arc::new(child.clone()),
                transactions,
            ));
            block_tree.add_common(
                child.block_hash,
                &sealed,
                Arc::new(irys_domain::CommitmentSnapshot::default()),
                Arc::clone(&snapshot),
                irys_domain::dummy_ema_snapshot(),
                ChainState::Onchain,
            )?;
            block_tree.mark_tip(&child.block_hash)?;
            parent_chunks = child.data_ledgers[DataLedger::Submit].total_chunks;
            parent_diff = child.cumulative_diff;
            parent_hash = child.block_hash;
            hashes.push(child.block_hash);
        }
        inner.block_tree_read_guard =
            irys_domain::BlockTreeReadGuard::new(Arc::new(std::sync::RwLock::new(block_tree)));
        // The shared test inner indexes its own mock header. Drop that row so
        // the latest index item is a block on this chain.
        inner.block_index_guard.read().truncate_to_height(0)?;
        for (height, hash) in hashes.iter().copied().enumerate() {
            if u64::try_from(height).expect("height") > indexed_through {
                break;
            }
            inner.block_index_guard.read().push_item(
                &BlockIndexItem {
                    block_hash: hash,
                    num_ledgers: 0,
                    ledgers: Vec::new(),
                },
                u64::try_from(height).expect("height"),
            )?;
        }
        inner.irys_db.update_cache_eyre(|tx| {
            let mut cached = tx
                .get::<CachedDataRoots>(data_commitment)?
                .expect("cached root");
            cached.block_set = vec![hashes[0]];
            tx.put::<CachedDataRoots>(data_commitment, cached)?;
            Ok(())
        })?;
        Ok((inner, receivers, data_commitment, hashes))
    }

    fn sign_upload_range(
        inner: &ChunkIngressServiceInner,
        data_commitment: DataCommitment,
    ) -> Result<(IngressProof, irys_database::StoreOutcome), IngressProofGenerationError> {
        let cached = inner
            .irys_db
            .view_cache_eyre(|tx| Ok(tx.get::<CachedDataRoots>(data_commitment)?.expect("root")))
            .expect("read cached root");
        let tx_id = cached.txid_set[0];
        let (copied_root, leaves) = prepare_upload_proof_material(
            &inner.block_tree_read_guard,
            &inner.block_index_guard,
            &inner.irys_db,
            &inner.config,
            &inner.storage_modules_guard,
            tx_id,
            data_commitment,
            cached.data_root,
            cached.data_size,
            0,
            2,
            &inner.ingress_proof_generation_state,
        )?;
        let lease = inner
            .ingress_proof_generation_state
            .try_acquire(tx_id, data_commitment, 0, 2)
            .expect("generation lease");
        generate_and_store_upload_ingress_proof_from_chunk_roots(
            &inner.block_tree_read_guard,
            &inner.block_index_guard,
            &inner.irys_db,
            &inner.config,
            &inner.storage_modules_guard,
            tx_id,
            data_commitment,
            cached.data_root,
            cached.data_size,
            0,
            2,
            copied_root,
            leaves,
            &inner.service_senders.gossip_broadcast,
            lease,
            || {},
            || {},
        )
    }

    fn sign_upload_range_with_fold_hook(
        inner: &ChunkIngressServiceInner,
        data_commitment: DataCommitment,
        after_fold: impl FnOnce(),
    ) -> Result<(IngressProof, irys_database::StoreOutcome), IngressProofGenerationError> {
        let cached = inner
            .irys_db
            .view_cache_eyre(|tx| Ok(tx.get::<CachedDataRoots>(data_commitment)?.expect("root")))
            .expect("read cached root");
        let tx_id = cached.txid_set[0];
        let (copied_root, leaves) = prepare_upload_proof_material(
            &inner.block_tree_read_guard,
            &inner.block_index_guard,
            &inner.irys_db,
            &inner.config,
            &inner.storage_modules_guard,
            tx_id,
            data_commitment,
            cached.data_root,
            cached.data_size,
            0,
            2,
            &inner.ingress_proof_generation_state,
        )?;
        let lease = inner
            .ingress_proof_generation_state
            .try_acquire(tx_id, data_commitment, 0, 2)
            .expect("generation lease");
        generate_and_store_upload_ingress_proof_from_chunk_roots(
            &inner.block_tree_read_guard,
            &inner.block_index_guard,
            &inner.irys_db,
            &inner.config,
            &inner.storage_modules_guard,
            tx_id,
            data_commitment,
            cached.data_root,
            cached.data_size,
            0,
            2,
            copied_root,
            leaves,
            &inner.service_senders.gossip_broadcast,
            lease,
            after_fold,
            || {},
        )
    }

    /// Adds one empty canonical child and returns its hash.
    fn push_empty_canonical_child(block_tree: &irys_domain::BlockTreeReadGuard) -> H256 {
        use irys_domain::{ChainState, CommitmentSnapshot, dummy_ema_snapshot};
        use irys_testing_utils::{IrysBlockHeaderTestExt as _, new_mock_signed_header};
        use irys_types::{DataLedger, SealedBlock, U256};

        let mut tree = block_tree.write();
        let parent = tree.get_latest_canonical_entry().header().clone();
        let snapshot = tree.canonical_epoch_snapshot();
        let mut child = new_mock_signed_header();
        child.height = parent.height + 1;
        child.previous_block_hash = parent.block_hash;
        child.cumulative_diff = parent.cumulative_diff + U256::from(1);
        child.data_ledgers[DataLedger::Submit].total_chunks =
            parent.data_ledgers[DataLedger::Submit].total_chunks;
        child.test_sign();
        let sealed = Arc::new(SealedBlock::new_unchecked(
            Arc::new(child.clone()),
            irys_types::BlockTransactions::default(),
        ));
        tree.add_common(
            child.block_hash,
            &sealed,
            Arc::new(CommitmentSnapshot::default()),
            snapshot,
            dummy_ema_snapshot(),
            ChainState::Onchain,
        )
        .expect("add canonical child");
        tree.mark_tip(&child.block_hash)
            .expect("mark canonical child");
        child.block_hash
    }

    #[tokio::test]
    async fn upload_readiness_signs_at_the_latest_migrated_block() -> eyre::Result<()> {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("upload-migrated-anchor")
            .build();
        let (inner, mut receivers, data_commitment, hashes) =
            upload_chain_fixture(&tmp, false, 2, 1)?;
        inner.try_generate_ingress_proof_for_root(data_commitment)?;
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            receivers.gossip_broadcast.recv(),
        )
        .await?
        .expect("readiness generation gossips the proof");
        let tx_id = inner.irys_db.view_cache_eyre(|tx| {
            Ok(tx
                .get::<CachedDataRoots>(data_commitment)?
                .expect("root")
                .txid_set[0])
        })?;
        let anchor = inner.irys_db.view_cache_eyre(|tx| {
            Ok(irys_database::ingress_proofs_by_tx_signer(
                tx,
                tx_id,
                inner.config.irys_signer().address(),
            )?
            .into_iter()
            .next()
            .map(|compact| compact.proof.anchor))
        })?;
        assert_eq!(anchor, Some(hashes[1]));
        assert_ne!(hashes[1], hashes[2]);
        Ok(())
    }

    #[tokio::test]
    async fn upload_readiness_precheck_defers_before_acquiring_lease_when_block_index_lags()
    -> eyre::Result<()> {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("upload-readiness-anchor-lag")
            .build();
        let (inner, mut receivers, data_commitment, _hashes) =
            upload_chain_fixture(&tmp, true, 6, 0)?;
        let tx_id = inner.irys_db.view_cache_eyre(|tx| {
            Ok(tx
                .get::<CachedDataRoots>(data_commitment)?
                .expect("root")
                .txid_set[0])
        })?;
        // Hold the range lease so entering the per-unit loop would record a pending check.
        let held_lease = inner
            .ingress_proof_generation_state
            .try_acquire(tx_id, data_commitment, 0, 2)
            .expect("test owns generation lease");
        let metrics = crate::metrics::capture_test_metrics();

        let mut context = IngressProofReadinessContext::from(&inner);
        context.generate_inline = true;
        context.try_generate_ingress_proof_for_root(data_commitment)?;

        assert!(
            !inner
                .ingress_proof_generation_state
                .has_pending_check(tx_id, 0, 2),
            "lag precheck must short-circuit before the per-unit lease loop"
        );
        assert_eq!(metrics.migration_lag_warning_count("stalled"), 1);
        drop(held_lease);

        context.try_generate_ingress_proof_for_root(data_commitment)?;
        let address = inner.config.irys_signer().address();
        assert!(
            inner
                .irys_db
                .view_cache_eyre(|tx| {
                    irys_database::ingress_proofs_by_tx_signer(tx, tx_id, address)
                })?
                .is_empty()
        );
        assert!(receivers.gossip_broadcast.try_recv().is_err());
        assert_eq!(
            inner.ingress_proof_generation_state.reserve_retry(tx_id),
            Some(std::time::Duration::from_secs(1)),
            "lag deferral must not reserve a failure retry"
        );
        Ok(())
    }

    #[tokio::test]
    async fn upload_readiness_skips_anchor_precheck_when_no_units_are_complete() -> eyre::Result<()>
    {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("upload-readiness-incomplete-lag")
            .build();
        let (inner, _receivers, data_commitment, _hashes) = upload_chain_fixture(&tmp, true, 6, 0)?;
        inner.irys_db.update_cache_eyre(|tx| {
            tx.delete::<CachedChunksIndex>(data_commitment, None)?;
            Ok(())
        })?;
        let metrics = crate::metrics::capture_test_metrics();

        let mut context = IngressProofReadinessContext::from(&inner);
        context.generate_inline = true;
        context.try_generate_ingress_proof_for_root(data_commitment)?;

        assert_eq!(
            metrics.migration_lag_warning_count("stalled"),
            0,
            "anchor precheck must not run when complete_units is empty"
        );
        Ok(())
    }

    #[test]
    fn upload_generation_skips_until_the_index_meets_the_signing_floor() -> eyre::Result<()> {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("upload-anchor-floor")
            .build();
        let (inner, _receivers, data_commitment, hashes) = upload_chain_fixture(&tmp, true, 6, 0)?;
        let lagged = sign_upload_range(&inner, data_commitment);
        assert!(matches!(
            lagged,
            Err(IngressProofGenerationError::MigratedAnchorTooOld { .. })
        ));
        let tx_id = inner.irys_db.view_cache_eyre(|tx| {
            Ok(tx
                .get::<CachedDataRoots>(data_commitment)?
                .expect("root")
                .txid_set[0])
        })?;
        let address = inner.config.irys_signer().address();
        assert!(
            inner
                .irys_db
                .view_cache_eyre(|tx| {
                    irys_database::ingress_proofs_by_tx_signer(tx, tx_id, address)
                })?
                .is_empty()
        );

        inner.block_index_guard.read().push_item(
            &irys_types::BlockIndexItem {
                block_hash: hashes[5],
                num_ledgers: 0,
                ledgers: Vec::new(),
            },
            5,
        )?;
        let (proof, outcome) = sign_upload_range(&inner, data_commitment)?;
        assert_eq!(outcome, irys_database::StoreOutcome::Stored);
        assert_eq!(proof.anchor, hashes[5]);
        assert_ne!(proof.anchor, hashes[6]);
        Ok(())
    }

    /// The tip and the index move during the fold. The early anchor falls below
    /// the signing floor. The proof uses the index anchor selected after the fold.
    #[test]
    fn upload_generation_signs_the_index_anchor_selected_after_the_fold() -> eyre::Result<()> {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("upload-anchor-after-fold")
            .build();
        let (inner, _receivers, data_commitment, _hashes) = upload_chain_fixture(&tmp, true, 3, 3)?;
        let block_tree = inner.block_tree_read_guard.clone();
        let block_index = inner.block_index_guard.clone();
        let advanced = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = Arc::clone(&advanced);
        let (proof, outcome) =
            sign_upload_range_with_fold_hook(&inner, data_commitment, move || {
                let mut hashes = Vec::new();
                for _ in 0..4 {
                    let hash = push_empty_canonical_child(&block_tree);
                    let height = block_tree.read().get_latest_canonical_entry().height();
                    block_index
                        .read()
                        .push_item(
                            &irys_types::BlockIndexItem {
                                block_hash: hash,
                                num_ledgers: 0,
                                ledgers: Vec::new(),
                            },
                            height,
                        )
                        .expect("index child during the fold");
                    hashes.push(hash);
                }
                *recorded.lock().expect("advanced hashes") = hashes;
            })?;
        assert_eq!(outcome, irys_database::StoreOutcome::Stored);
        let anchor = *advanced
            .lock()
            .expect("advanced hashes")
            .last()
            .expect("indexed anchor");
        assert_eq!(proof.anchor, anchor);
        Ok(())
    }

    /// The tip moves during the fold and the index does not. The finished root
    /// is signed on the next attempt after the leaves are gone.
    #[test]
    fn upload_generation_reuses_a_finished_root_when_the_index_lags_after_the_fold()
    -> eyre::Result<()> {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("upload-root-after-lag")
            .build();
        let (inner, _receivers, data_commitment, _hashes) = upload_chain_fixture(&tmp, true, 3, 3)?;
        let block_tree = inner.block_tree_read_guard.clone();
        let advanced = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = Arc::clone(&advanced);
        let once = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let lagged = sign_upload_range_with_fold_hook(&inner, data_commitment, move || {
            if once.swap(true, std::sync::atomic::Ordering::AcqRel) {
                return;
            }
            let mut hashes = Vec::new();
            for _ in 0..4 {
                hashes.push(push_empty_canonical_child(&block_tree));
            }
            *recorded.lock().expect("advanced hashes") = hashes;
        });
        assert!(matches!(
            lagged,
            Err(IngressProofGenerationError::MigratedAnchorTooOld { .. })
        ));
        let hashes = advanced.lock().expect("advanced hashes").clone();
        for (offset, hash) in hashes.iter().copied().enumerate() {
            inner.block_index_guard.read().push_item(
                &irys_types::BlockIndexItem {
                    block_hash: hash,
                    num_ledgers: 0,
                    ledgers: Vec::new(),
                },
                4 + u64::try_from(offset)?,
            )?;
        }
        inner.irys_db.update_cache_eyre(|tx| {
            irys_database::delete_ingress_chunk_roots_by_commitment(tx, data_commitment)?;
            Ok(())
        })?;

        let (proof, outcome) = sign_upload_range_with_fold_hook(&inner, data_commitment, || {})?;

        assert_eq!(outcome, irys_database::StoreOutcome::Stored);
        assert_eq!(proof.anchor, *hashes.last().expect("indexed anchor"));
        Ok(())
    }

    /// Adds `steps` empty canonical children. The post-store hook uses this
    /// after the proof store commits.
    fn advance_canonical_tip(block_tree: &irys_domain::BlockTreeReadGuard, steps: u64) {
        use irys_domain::{ChainState, CommitmentSnapshot, dummy_ema_snapshot};
        use irys_testing_utils::{IrysBlockHeaderTestExt as _, new_mock_signed_header};
        use irys_types::{DataLedger, SealedBlock, U256};

        for _ in 0..steps {
            let mut tree = block_tree.write();
            let parent = tree.get_latest_canonical_entry().header().clone();
            let snapshot = tree.canonical_epoch_snapshot();
            let mut child = new_mock_signed_header();
            child.height = parent.height + 1;
            child.previous_block_hash = parent.block_hash;
            child.cumulative_diff = parent.cumulative_diff + U256::from(1);
            child.data_ledgers[DataLedger::Submit].total_chunks =
                parent.data_ledgers[DataLedger::Submit].total_chunks;
            child.test_sign();
            let sealed = Arc::new(SealedBlock::new_unchecked(
                Arc::new(child.clone()),
                irys_types::BlockTransactions::default(),
            ));
            tree.add_common(
                child.block_hash,
                &sealed,
                Arc::new(CommitmentSnapshot::default()),
                snapshot,
                dummy_ema_snapshot(),
                ChainState::Onchain,
            )
            .expect("add canonical child after the store");
            tree.mark_tip(&child.block_hash)
                .expect("mark canonical child after the store");
        }
    }

    /// The tip moves after the store commits. The stored proof stays. Gossip stays empty.
    #[test]
    fn upload_generation_keeps_the_proof_when_the_tip_passes_the_signing_floor_after_the_store()
    -> eyre::Result<()> {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("upload-post-store-floor")
            .build();
        let (inner, mut receivers, data_commitment, hashes) =
            upload_chain_fixture(&tmp, true, 3, 3)?;
        let block_tree = inner.block_tree_read_guard.clone();
        let hook_ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ran = Arc::clone(&hook_ran);
        let _hook_guard =
            crate::chunk_ingress_service::ingress_proofs::PostStoreSigningFloorHookGuard;
        crate::chunk_ingress_service::ingress_proofs::set_post_store_signing_floor_hook(
            move || {
                // Tip 3 accepts anchor height 3. Four more blocks put the floor at 4.
                advance_canonical_tip(&block_tree, 4);
                ran.store(true, std::sync::atomic::Ordering::Release);
            },
        );

        let lagged = sign_upload_range(&inner, data_commitment);

        assert!(
            hook_ran.load(std::sync::atomic::Ordering::Acquire),
            "the post-store signing-floor read did not run"
        );
        assert!(matches!(
            lagged,
            Err(IngressProofGenerationError::MigratedAnchorTooOld {
                anchor_height: 3,
                min_anchor_height: 4,
            })
        ));
        let tx_id = inner.irys_db.view_cache_eyre(|tx| {
            Ok(tx
                .get::<CachedDataRoots>(data_commitment)?
                .expect("root")
                .txid_set[0])
        })?;
        let address = inner.config.irys_signer().address();
        let anchors = inner.irys_db.view_cache_eyre(|tx| {
            Ok(
                irys_database::ingress_proofs_by_tx_signer(tx, tx_id, address)?
                    .into_iter()
                    .map(|compact| compact.proof.anchor)
                    .collect::<Vec<_>>(),
            )
        })?;
        assert_eq!(anchors, vec![hashes[3]]);
        assert!(receivers.gossip_broadcast.try_recv().is_err());
        Ok(())
    }

    #[test]
    fn generate_and_store_signs_at_the_latest_migrated_block() -> eyre::Result<()> {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("public-migrated-anchor")
            .build();
        let (inner, _receivers, data_commitment, hashes) = upload_chain_fixture(&tmp, false, 2, 1)?;
        let tx_id = inner.irys_db.view_cache_eyre(|tx| {
            Ok(tx
                .get::<CachedDataRoots>(data_commitment)?
                .expect("root")
                .txid_set[0])
        })?;
        let (proof, outcome) =
            crate::chunk_ingress_service::ingress_proofs::generate_and_store_ingress_proof(
                &inner.block_tree_read_guard,
                &inner.block_index_guard,
                &inner.irys_db,
                &inner.config,
                tx_id,
                data_commitment,
                0,
                2,
                None,
                &inner.service_senders.gossip_broadcast,
                &inner.ingress_proof_generation_state,
            )?;
        assert_eq!(outcome, irys_database::StoreOutcome::Stored);
        assert_eq!(proof.anchor, hashes[1]);
        assert_ne!(proof.anchor, hashes[2]);
        Ok(())
    }

    fn test_ingress_inner(
        tmp: &impl AsRef<std::path::Path>,
        max_chunks_per_item: usize,
        preheader_cap: usize,
    ) -> (ChunkIngressServiceInner, crate::services::ServiceReceivers) {
        use irys_domain::{BlockTree, BlockTreeReadGuard, StorageModulesReadGuard};
        use irys_testing_utils::new_mock_signed_header;
        use irys_types::{Config, NodeConfig};
        use reth::tasks::TaskExecutor;
        use std::num::NonZeroUsize;

        let mut node_config = NodeConfig::testing();
        {
            let consensus = node_config.consensus.get_mut();
            consensus.chunk_size = 32;
            consensus.num_chunks_in_partition = 5;
        }
        node_config.base_directory = tmp.as_ref().to_path_buf();
        node_config.mempool.max_chunks_per_item = max_chunks_per_item;
        node_config.mempool.max_preheader_chunks_per_item = preheader_cap;
        let config = Config::new_with_random_peer_id(node_config);

        let irys_db = DatabaseProvider::for_testing(
            &(tmp.as_ref().join("db")),
            &(tmp.as_ref().join("db")).join("cache"),
        )
        .expect("open test database");

        let (service_senders, receivers) = crate::test_helpers::build_test_service_senders();
        let ingress_proof_generation_state =
            super::super::IngressProofGenerationState::new(service_senders.chunk_ingress.clone());
        let genesis = new_mock_signed_header();
        let block_tree_read_guard = BlockTreeReadGuard::new(std::sync::Arc::new(
            std::sync::RwLock::new(BlockTree::new(&genesis, config.consensus.clone())),
        ));
        let block_index = irys_domain::BlockIndex::new_for_testing(irys_db.clone());
        block_index
            .push_item(
                &irys_types::BlockIndexItem {
                    block_hash: genesis.block_hash,
                    num_ledgers: 0,
                    ledgers: Vec::new(),
                },
                genesis.height,
            )
            .expect("index the test genesis block");
        let block_index_guard = irys_domain::BlockIndexReadGuard::new(block_index);
        let ingress_address = config.irys_signer().address();
        let max_pending_ingress_proofs = config.mempool.max_pending_ingress_proofs;
        let inner = ChunkIngressServiceInner {
            block_tree_read_guard,
            block_index_guard,
            config,
            exec: TaskExecutor::test(),
            irys_db,
            message_handler_semaphore: std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
            control_plane_semaphore: std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
            max_concurrent_tasks: 1,
            max_control_plane_tasks: 1,
            service_senders,
            storage_modules_guard: StorageModulesReadGuard::new(std::sync::Arc::new(
                std::sync::RwLock::new(Vec::new()),
            )),
            recent_valid_chunks: RwLock::new(LruCache::new(NonZeroUsize::new(8).expect("nonzero"))),
            recent_placed_chunks: RwLock::new(LruCache::new(
                NonZeroUsize::new(8).expect("nonzero"),
            )),
            pending_chunks: std::sync::Arc::new(RwLock::new(
                super::super::PriorityPendingChunks::new(PENDING_ENTRY_CAP, preheader_cap),
            )),
            pending_ingress_proofs: std::sync::Mutex::new(
                super::super::pending_ingress_proofs::PendingIngressProofs::new(
                    max_pending_ingress_proofs,
                ),
            ),
            chunk_data_writer: super::super::chunk_data_writer::ChunkDataWriter::closed_for_test(),
            ingress_proof_generation_state,
            ingress_proof_readiness_scheduler: IngressProofReadinessScheduler::closed_for_test(),
            http_ingress_open: std::sync::Arc::new(std::sync::Mutex::new(true)),
            ingress_address,
        };
        (inner, receivers)
    }

    fn insert_cached_data_root(db: &DatabaseProvider, data_root: H256, data_size: u64) {
        use irys_database::cache_data_root;
        use irys_types::{
            DataTransactionHeader, DataTransactionHeaderV1, DataTransactionHeaderV1WithMetadata,
            DataTransactionMetadata,
        };

        let header = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1 {
                data_root: DataRoot(data_root),
                data_size,
                ..Default::default()
            },
            metadata: DataTransactionMetadata::new(),
        });
        db.update_cache_eyre(|tx| {
            cache_data_root(tx, &header, None, &irys_types::data_tree::Geometry::TESTING)
                .map(|_| ())
        })
        .expect("insert cached data root");
    }

    fn valid_single_chunk(bytes: Vec<u8>) -> UnpackedChunk {
        let data_size = bytes.len() as u64;
        let (data_root, proofs) = data_tree_with_proofs(&bytes).expect("one-chunk data tree");
        UnpackedChunk {
            data_root: DataRoot(data_root),
            data_size,
            data_path: proofs[0].clone().into(),
            bytes: bytes.into(),
            tx_offset: TxChunkOffset::from(0),
        }
    }

    /// One Submit-ledger module over partition offsets 0..=4 on `config`,
    /// packed with entropy and synced. Each chunk is indexed as its own
    /// single-chunk root at the ledger offset equal to its slice position.
    fn indexed_module(
        config: &irys_types::Config,
        chunks: &[&UnpackedChunk],
    ) -> Arc<StorageModule> {
        use irys_domain::StorageModuleInfo;
        use irys_types::{
            DataTransactionHeader, DataTransactionHeaderV1, DataTransactionHeaderV1WithMetadata,
            DataTransactionMetadata, LedgerChunkOffset, LedgerChunkRange, PartitionChunkOffset,
            ledger_chunk_offset_ii, partition::PartitionAssignment, partition_chunk_offset_ii,
        };
        use nodit::interval::ii;

        let module = Arc::new(
            StorageModule::new(
                &StorageModuleInfo {
                    id: 0,
                    partition_assignment: Some(PartitionAssignment {
                        ledger_id: Some(irys_types::DataLedger::Submit.into()),
                        slot_index: Some(0),
                        miner_address: irys_types::IrysAddress::from([0xAA; 20]),
                        partition_hash: H256::random(),
                        packing: irys_types::partition_packing::PartitionPacking::legacy(
                            &config.consensus,
                        ),
                    }),
                    submodules: vec![(partition_chunk_offset_ii!(0, 4), "hdd0".into())],
                },
                config,
            )
            .expect("storage module"),
        );
        module.pack_with_zeros();
        module.force_sync_pending_chunks().expect("sync entropy");
        for (ledger_offset, chunk) in (0_u64..).zip(chunks) {
            let header = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
                tx: DataTransactionHeaderV1 {
                    data_root: chunk.data_root,
                    data_size: chunk.data_size,
                    // The path leaf must name Submit, not the header default.
                    ledger_id: u32::from(DataLedger::Submit),
                    ..Default::default()
                },
                metadata: DataTransactionMetadata::new(),
            });
            // Distinct leaves need distinct paths, just as in a real ledger tree.
            let (_, proofs) = irys_types::DataTransactionLedger::merklize_tx_root(
                header.ledger_id,
                std::slice::from_ref(&header),
                module.config.consensus.chunk_size,
            )
            .unwrap();
            module
                .index_transaction_data(
                    &header,
                    &proofs[0].proof,
                    LedgerChunkRange(ledger_chunk_offset_ii!(ledger_offset, ledger_offset)),
                    0,
                    DataLedger::Submit,
                )
                .expect("index transaction");
        }
        module
    }

    /// 5-byte chunks, 5-chunk partitions. `max_pending_write_bytes` sets
    /// the module's pending-memory ceiling (floored at one 5-byte chunk).
    fn five_byte_config(
        tmp: &std::path::Path,
        max_pending_write_bytes: Option<u64>,
    ) -> irys_types::Config {
        use irys_types::{ConsensusConfig, NodeConfig};
        let mut node_config = NodeConfig::testing();
        node_config.consensus = irys_types::ConsensusOptions::Custom(ConsensusConfig {
            chunk_size: 5,
            // Four segments do not divide five bytes.
            segments_per_chunk: 1,
            num_chunks_in_partition: 5,
            ..ConsensusConfig::testing()
        });
        node_config.base_directory = tmp.to_path_buf();
        node_config.storage.max_pending_write_bytes = max_pending_write_bytes;
        irys_types::Config::new_with_random_peer_id(node_config)
    }

    fn five_byte_chunk(byte: u8) -> UnpackedChunk {
        UnpackedChunk {
            data_root: DataRoot(H256::from([byte; 32])),
            data_size: 5,
            data_path: vec![byte; 4].into(),
            bytes: vec![byte; 5].into(),
            tx_offset: TxChunkOffset::from(0),
        }
    }

    #[tokio::test]
    async fn enqueue_to_modules_returns_before_the_sweep_packs_the_body() -> eyre::Result<()> {
        use irys_domain::ChunkType;
        use irys_types::PartitionChunkOffset;

        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress_enqueue_no_wait")
            .build();
        let config = five_byte_config(tmp.path(), None);
        let chunk = five_byte_chunk(1);
        let module = indexed_module(&config, &[&chunk]);
        let offset = PartitionChunkOffset::from(0);

        let writes = enqueue_chunk_to_assigned_modules(&[Arc::clone(&module)], &chunk)?;

        assert_eq!(writes, ModuleWriteOutcome::Written);
        assert!(
            module.is_data_write_pending_at(offset),
            "body queued on the lane"
        );
        assert_eq!(
            module.get_chunk_type(&offset),
            Some(ChunkType::Entropy),
            "nothing swept the body before the call returned"
        );
        module.force_sync_pending_chunks()?;
        assert_eq!(module.get_chunk_type(&offset), Some(ChunkType::Data));
        assert!(module.is_data_chunk_durable_at(offset));
        Ok(())
    }

    #[tokio::test]
    async fn enqueue_to_modules_skips_a_module_at_its_pending_memory_ceiling() -> eyre::Result<()> {
        use irys_domain::ChunkType;
        use irys_types::PartitionChunkOffset;

        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress_enqueue_ceiling")
            .build();
        // Ceiling = max(1, num_writes_before_sync (1) × 5 × 1 submodule) = 5 bytes.
        let config = five_byte_config(tmp.path(), Some(1));
        let first = five_byte_chunk(1);
        let second = five_byte_chunk(2);
        let module = indexed_module(&config, &[&first, &second]);

        enqueue_chunk_to_assigned_modules(&[Arc::clone(&module)], &first)?;
        assert!(
            module.pending_write_bytes() >= module.pending_memory_ceiling_bytes(),
            "the first body fills the ceiling"
        );

        let skipped_before = super::super::metrics::test_module_writes_skipped();
        let writes = enqueue_chunk_to_assigned_modules(&[Arc::clone(&module)], &second)?;

        assert_eq!(
            writes,
            ModuleWriteOutcome::Paused,
            "a skip is not an in-flight placement"
        );
        assert_eq!(
            super::super::metrics::test_module_writes_skipped(),
            skipped_before + 1
        );
        let second_offset = PartitionChunkOffset::from(1);
        assert!(!module.is_data_write_pending_at(second_offset));
        module.force_sync_pending_chunks()?;
        assert_eq!(
            module.get_chunk_type(&PartitionChunkOffset::from(0)),
            Some(ChunkType::Data)
        );
        assert_eq!(
            module.get_chunk_type(&second_offset),
            Some(ChunkType::Entropy),
            "the skipped body is left for data sync"
        );
        Ok(())
    }

    #[tokio::test]
    async fn enqueue_to_modules_reports_a_queued_duplicate_as_in_flight() -> eyre::Result<()> {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress_enqueue_duplicate")
            .build();
        let config = five_byte_config(tmp.path(), None);
        let chunk = five_byte_chunk(1);
        let module = indexed_module(&config, &[&chunk]);
        let chunk_key = chunk.chunk_key(&config.data_tree_geometry());
        let recent = RwLock::new(LruCache::new(
            std::num::NonZeroUsize::new(8).expect("nonzero"),
        ));

        let first = enqueue_chunk_to_assigned_modules(&[Arc::clone(&module)], &chunk);
        assert_eq!(first.as_ref().ok(), Some(&ModuleWriteOutcome::Written));
        let duplicate = enqueue_chunk_to_assigned_modules(&[Arc::clone(&module)], &chunk);
        assert_eq!(duplicate.as_ref().ok(), Some(&ModuleWriteOutcome::InFlight));

        remember_after_module_writes(&recent, chunk_key, duplicate).await?;
        assert!(
            !recent.read().await.contains(&chunk_key),
            "an in-flight placement is accepted but not remembered"
        );
        Ok(())
    }

    #[test]
    fn module_write_policy_enqueues_only_http_without_the_rollback_switch() {
        assert_eq!(
            module_write_policy_for_admission(true, false),
            ModuleWritePolicy::Enqueue
        );
        assert_eq!(
            module_write_policy_for_admission(true, true),
            ModuleWritePolicy::Await
        );
        assert_eq!(
            module_write_policy_for_admission(false, false),
            ModuleWritePolicy::Await
        );
        assert_eq!(
            module_write_policy_for_admission(false, true),
            ModuleWritePolicy::Await
        );
    }

    /// An ingress inner with a spawned chunk writer and one storage module
    /// indexing every chunk in `chunks` (32-byte chunks, see
    /// `test_ingress_inner`).
    fn ingress_inner_with_module(
        tmp: &impl AsRef<std::path::Path>,
        chunks: &[&UnpackedChunk],
    ) -> (
        ChunkIngressServiceInner,
        crate::services::ServiceReceivers,
        Arc<StorageModule>,
    ) {
        use irys_domain::StorageModulesReadGuard;

        let (mut inner, receivers) = test_ingress_inner(tmp, 8, 8);
        inner.chunk_data_writer = super::super::chunk_data_writer::ChunkDataWriter::spawn(
            inner.irys_db.clone(),
            inner.config.irys_signer().address(),
            inner.config.data_tree_geometry(),
            8,
            &tokio::runtime::Handle::current(),
        );
        let module = indexed_module(&inner.config, chunks);
        inner.storage_modules_guard = StorageModulesReadGuard::new(Arc::new(
            std::sync::RwLock::new(vec![Arc::clone(&module)]),
        ));
        for chunk in chunks {
            insert_cached_data_root(&inner.irys_db, chunk.data_root.0, chunk.data_size);
        }
        (inner, receivers, module)
    }

    /// HTTP ingest returns once every body is cached, queued on the module
    /// and pushed to peers. No disk lane runs here, so nothing packs the
    /// bodies until the test forces a sync.
    #[tokio::test]
    async fn http_ingest_returns_before_the_module_sweep() {
        use irys_domain::ChunkType;
        use irys_types::PartitionChunkOffset;

        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-http-no-wait")
            .build();
        let chunks: Vec<UnpackedChunk> = (1_u8..=3)
            .map(|byte| valid_single_chunk(vec![byte; 32]))
            .collect();
        let chunk_refs: Vec<&UnpackedChunk> = chunks.iter().collect();
        let (inner, mut receivers, module) = ingress_inner_with_module(&tmp, &chunk_refs);

        for chunk in &chunks {
            inner
                .ingest_chunk(
                    Arc::new(chunk.clone()),
                    PendingDrainRole::External,
                    ChunkIngressSource::Sent,
                    ChunkBroadcastMode::Push,
                    ModuleWritePolicy::Enqueue,
                )
                .await
                .map_err(|failure| failure.error)
                .expect("ingest");
        }

        for (offset, chunk) in (0_u32..).zip(&chunks) {
            let offset = PartitionChunkOffset::from(offset);
            let cached = inner
                .irys_db
                .view_cache_eyre(|tx| {
                    irys_database::cached_unpacked_chunk(
                        tx,
                        chunk.data_commitment(&inner.config.data_tree_geometry()),
                        TxChunkOffset::from(0),
                        &inner.config.data_tree_geometry(),
                    )
                })
                .expect("read cache");
            assert!(cached.is_some(), "body committed to the chunk cache");
            assert!(
                module.is_data_write_pending_at(offset),
                "body queued on the module"
            );
            assert_eq!(
                module.get_chunk_type(&offset),
                Some(ChunkType::Entropy),
                "the handler returned before the sweep"
            );
            let (msg, _span) = receivers
                .gossip_broadcast
                .try_recv()
                .expect("one broadcast per chunk")
                .into_parts();
            assert_eq!(msg.chunk_mode, ChunkBroadcastMode::Push);
        }

        module.force_sync_pending_chunks().expect("sweep and flush");
        for offset in 0_u32..3 {
            let offset = PartitionChunkOffset::from(offset);
            assert_eq!(module.get_chunk_type(&offset), Some(ChunkType::Data));
            assert!(module.is_data_chunk_durable_at(offset));
        }
    }

    /// The waiting policy (gossip, data sync, pending drain, and HTTP with
    /// the rollback switch on) drives the sweep itself when no lane runs,
    /// so the body is packed before the handler returns.
    #[tokio::test]
    async fn await_policy_ingest_returns_after_the_module_sweep() {
        use irys_domain::ChunkType;
        use irys_types::PartitionChunkOffset;

        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-await-sweep")
            .build();
        let chunk = valid_single_chunk(vec![9_u8; 32]);
        let (inner, _receivers, module) = ingress_inner_with_module(&tmp, &[&chunk]);

        inner
            .ingest_chunk(
                Arc::new(chunk),
                PendingDrainRole::External,
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await
            .map_err(|failure| failure.error)
            .expect("ingest");

        assert_eq!(
            module.get_chunk_type(&PartitionChunkOffset::from(0)),
            Some(ChunkType::Data)
        );
    }

    /// One module returns backpressure after its offset check. The next
    /// module still receives the chunk, and the outcome stays in flight.
    #[tokio::test]
    async fn backpressure_on_one_module_does_not_skip_the_next() -> eyre::Result<()> {
        use irys_domain::ChunkType;
        use irys_types::PartitionChunkOffset;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;

        let busy_tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress_backpressure_busy")
            .build();
        let next_tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress_backpressure_next")
            .build();
        let chunk = five_byte_chunk(1);
        let busy = indexed_module(&five_byte_config(busy_tmp.path(), None), &[&chunk]);
        let next = indexed_module(&five_byte_config(next_tmp.path(), None), &[&chunk]);
        let offset = PartitionChunkOffset::from(0);

        struct BusyWriter {
            module: Arc<StorageModule>,
            writer: Option<std::thread::JoinHandle<Result<(), WriteDataChunkError>>>,
        }
        impl Drop for BusyWriter {
            fn drop(&mut self) {
                self.module.release_ingress_occupy_hold_for_test();
                if let Some(handle) = self.writer.take() {
                    drop(handle.join());
                }
            }
        }
        impl BusyWriter {
            fn finish(mut self) -> Result<(), WriteDataChunkError> {
                self.module.release_ingress_occupy_hold_for_test();
                let handle = self.writer.take().expect("occupying writer");
                handle.join().expect("occupying writer thread")
            }
        }

        struct ClearHooks;
        impl Drop for ClearHooks {
            fn drop(&mut self) {
                MODULE_WRITE_AFTER_OFFSETS.with(|hook| *hook.borrow_mut() = None);
                MODULE_WRITE_OBSERVER.with(|observer| *observer.borrow_mut() = None);
            }
        }
        let _clear_hooks = ClearHooks;

        let visits = Arc::new(AtomicUsize::new(0));
        MODULE_WRITE_OBSERVER.with(|observer| {
            *observer.borrow_mut() = Some(Arc::clone(&visits));
        });

        let writer_slot: Arc<Mutex<Option<BusyWriter>>> = Arc::new(Mutex::new(None));
        let slot = Arc::clone(&writer_slot);
        let queued_chunk = chunk.clone();
        MODULE_WRITE_AFTER_OFFSETS.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |module: &Arc<StorageModule>| {
                if slot.lock().expect("writer slot").is_some() {
                    return;
                }
                module.hold_ingress_after_occupy_for_test();
                let writing = Arc::clone(module);
                let body = queued_chunk.clone();
                let handle = std::thread::spawn(move || writing.write_data_chunk(&body));
                *slot.lock().expect("writer slot") = Some(BusyWriter {
                    module: Arc::clone(module),
                    writer: Some(handle),
                });
                assert!(
                    module.ingress_occupy_hold_arrived_for_test(Duration::from_secs(5)),
                    "the first module did not stop after occupying the offset"
                );
            }));
        });

        let outcome =
            write_chunk_to_assigned_modules(&[Arc::clone(&busy), Arc::clone(&next)], &chunk).await;

        assert!(
            matches!(outcome, Ok(ModuleWriteOutcome::InFlight)),
            "expected InFlight, got {outcome:?}"
        );
        assert_eq!(
            visits.load(Ordering::Relaxed),
            2,
            "backpressure must not stop the loop before the next module"
        );
        assert_eq!(next.get_chunk_type(&offset), Some(ChunkType::Data));
        assert!(
            busy.has_in_flight_index_for(&chunk),
            "the first module's placement stays with the occupying writer"
        );
        assert_eq!(
            busy.get_chunk_type(&offset),
            Some(ChunkType::Entropy),
            "the rejected write must not pack the busy module"
        );

        let writer = writer_slot
            .lock()
            .expect("writer slot")
            .take()
            .expect("the hook occupied the first module");
        writer.finish()?;
        Ok(())
    }

    #[tokio::test]
    async fn module_index_failure_does_not_block_a_healthy_module() -> eyre::Result<()> {
        use irys_types::PartitionChunkOffset;

        let failed_tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress_failed_module_index")
            .build();
        let healthy_tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress_healthy_module_index")
            .build();
        let chunk = five_byte_chunk(1);
        let failed = indexed_module(&five_byte_config(failed_tmp.path(), None), &[&chunk]);
        let healthy = indexed_module(&five_byte_config(healthy_tmp.path(), None), &[&chunk]);
        failed.fail_data_root_index_reads(true);

        let result =
            write_chunk_to_assigned_modules(&[Arc::clone(&failed), Arc::clone(&healthy)], &chunk)
                .await;

        assert_eq!(result?, ModuleWriteOutcome::PartialWrite);
        healthy.force_sync_pending_chunks()?;
        assert!(healthy.is_data_chunk_durable_at(PartitionChunkOffset::from(0)));
        assert!(matches!(
            write_chunk_to_assigned_modules(&[failed], &chunk).await,
            Err(ChunkIngressError::Critical(
                CriticalChunkIngressError::DatabaseError
            ))
        ));
        Ok(())
    }

    #[tokio::test]
    async fn enqueue_skips_a_failed_module_index_and_queues_on_a_healthy_module() -> eyre::Result<()>
    {
        use irys_types::PartitionChunkOffset;

        let failed_tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress_enqueue_failed_module_index")
            .build();
        let healthy_tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress_enqueue_healthy_module_index")
            .build();
        let chunk = five_byte_chunk(1);
        let failed = indexed_module(&five_byte_config(failed_tmp.path(), None), &[&chunk]);
        let healthy = indexed_module(&five_byte_config(healthy_tmp.path(), None), &[&chunk]);
        failed.fail_data_root_index_reads(true);

        let result =
            enqueue_chunk_to_assigned_modules(&[Arc::clone(&failed), Arc::clone(&healthy)], &chunk);

        assert_eq!(result?, ModuleWriteOutcome::PartialWrite);
        assert!(healthy.is_data_write_pending_at(PartitionChunkOffset::from(0)));
        assert!(matches!(
            enqueue_chunk_to_assigned_modules(&[failed], &chunk),
            Err(ChunkIngressError::Critical(
                CriticalChunkIngressError::DatabaseError
            ))
        ));
        Ok(())
    }

    #[tokio::test]
    async fn ingress_continues_after_one_module_lookup_fails() -> eyre::Result<()> {
        use irys_domain::StorageModulesReadGuard;
        use irys_types::PartitionChunkOffset;

        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-partial-module-lookup")
            .build();
        let failed_tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-partial-module-lookup-failed")
            .build();
        let chunk = valid_single_chunk(vec![8_u8; 32]);
        let (mut inner, mut receivers, healthy) = ingress_inner_with_module(&tmp, &[&chunk]);
        let (failed_inner, _receivers) = test_ingress_inner(&failed_tmp, 8, 8);
        let failed = indexed_module(&failed_inner.config, &[&chunk]);
        failed.fail_data_root_index_reads(true);
        inner.storage_modules_guard =
            StorageModulesReadGuard::new(Arc::new(std::sync::RwLock::new(vec![
                Arc::clone(&failed),
                Arc::clone(&healthy),
            ])));
        inner.ingress_proof_readiness_scheduler = IngressProofReadinessScheduler::new();

        let chunk_key = chunk.chunk_key(&inner.config.data_tree_geometry());
        let commitment = chunk.data_commitment(&inner.config.data_tree_geometry());
        let offset = PartitionChunkOffset::from(0);

        inner
            .handle_chunk_ingress_message(
                chunk.clone(),
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await?;

        healthy.force_sync_pending_chunks()?;
        assert!(healthy.is_data_chunk_durable_at(offset));
        assert!(
            !failed.is_data_chunk_durable_at(offset),
            "the failed module does not hold the chunk"
        );
        assert!(
            inner
                .ingress_proof_readiness_scheduler
                .pending
                .lock()
                .expect("readiness pending set lock poisoned")
                .contains(&commitment),
            "a partial module write must schedule a proof check"
        );
        let (broadcast, _) = receivers
            .gossip_broadcast
            .try_recv()
            .expect("the accepted chunk is broadcast")
            .into_parts();
        assert_eq!(broadcast.chunk_mode, ChunkBroadcastMode::Push);
        assert!(
            !inner.recent_valid_chunks.read().await.contains(&chunk_key),
            "a partial module write must not be remembered"
        );

        failed.fail_data_root_index_reads(false);
        inner
            .handle_chunk_ingress_message(
                chunk,
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await?;
        failed.force_sync_pending_chunks()?;
        healthy.force_sync_pending_chunks()?;
        assert!(healthy.is_data_chunk_durable_at(offset));
        assert!(
            failed.is_data_chunk_durable_at(offset),
            "the resend stores the chunk on the module that recovered"
        );
        inner.ingress_proof_readiness_scheduler.shutdown();
        Ok(())
    }

    /// A body that is already cached still retries a module that missed it.
    /// The retry does not count another ingest, broadcast the chunk again, or
    /// schedule another proof check. The worker has already taken the first
    /// check off the pending set.
    #[tokio::test]
    async fn duplicate_cache_chunk_retries_the_module_and_skips_rebroadcast() -> eyre::Result<()> {
        use irys_domain::StorageModulesReadGuard;
        use irys_types::PartitionChunkOffset;

        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-duplicate-module-retry")
            .build();
        let failed_tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-duplicate-module-retry-failed")
            .build();
        let chunk = valid_single_chunk(vec![8_u8; 32]);
        let (mut inner, mut receivers, healthy) = ingress_inner_with_module(&tmp, &[&chunk]);
        let (failed_inner, _receivers) = test_ingress_inner(&failed_tmp, 8, 8);
        let failed = indexed_module(&failed_inner.config, &[&chunk]);
        failed.fail_data_root_index_reads(true);
        inner.storage_modules_guard =
            StorageModulesReadGuard::new(Arc::new(std::sync::RwLock::new(vec![
                Arc::clone(&failed),
                Arc::clone(&healthy),
            ])));
        inner.ingress_proof_readiness_scheduler = IngressProofReadinessScheduler::new();
        let commitment = chunk.data_commitment(&inner.config.data_tree_geometry());
        let offset = PartitionChunkOffset::from(0);
        let ingested = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));

        super::super::metrics::CHUNK_INGESTED_OBSERVER
            .scope(std::sync::Arc::clone(&ingested), async {
                inner
                    .handle_chunk_ingress_message(
                        chunk.clone(),
                        ChunkIngressSource::Sent,
                        ChunkBroadcastMode::Push,
                        ModuleWritePolicy::Await,
                    )
                    .await
            })
            .await?;
        assert_eq!(
            ingested.load(std::sync::atomic::Ordering::Relaxed),
            1,
            "the first copy counts one ingest"
        );
        receivers
            .gossip_broadcast
            .try_recv()
            .expect("the first copy is broadcast");
        assert!(
            receivers.gossip_broadcast.try_recv().is_err(),
            "the first copy is broadcast once"
        );
        assert!(
            inner
                .ingress_proof_readiness_scheduler
                .pending
                .lock()
                .expect("readiness pending set lock poisoned")
                .contains(&commitment),
            "the first copy schedules a proof check"
        );
        healthy.force_sync_pending_chunks()?;
        assert!(healthy.is_data_chunk_durable_at(offset));

        inner
            .ingress_proof_readiness_scheduler
            .remove_pending(commitment);
        failed.fail_data_root_index_reads(false);
        super::super::metrics::CHUNK_INGESTED_OBSERVER
            .scope(std::sync::Arc::clone(&ingested), async {
                inner
                    .handle_chunk_ingress_message(
                        chunk,
                        ChunkIngressSource::Sent,
                        ChunkBroadcastMode::Push,
                        ModuleWritePolicy::Await,
                    )
                    .await
            })
            .await?;

        assert!(
            receivers.gossip_broadcast.try_recv().is_err(),
            "a duplicate cache write must not be broadcast again"
        );
        assert!(
            !inner
                .ingress_proof_readiness_scheduler
                .pending
                .lock()
                .expect("readiness pending set lock poisoned")
                .contains(&commitment),
            "a duplicate cache write must not schedule another proof check"
        );
        assert_eq!(
            ingested.load(std::sync::atomic::Ordering::Relaxed),
            1,
            "a duplicate cache write must not count another ingest"
        );
        failed.force_sync_pending_chunks()?;
        assert!(
            failed.is_data_chunk_durable_at(offset),
            "the duplicate still writes the module that missed the chunk"
        );
        inner.ingress_proof_readiness_scheduler.shutdown();
        Ok(())
    }

    /// The only module's index read fails after the cache commits. That fresh
    /// commit still broadcasts and schedules one proof check, then returns the
    /// error with replay enabled. The resend is a duplicate: it fills the
    /// recovered module and does not broadcast or schedule again.
    #[tokio::test]
    async fn fresh_cache_commit_broadcasts_once_when_its_only_module_lookup_fails()
    -> eyre::Result<()> {
        use irys_types::PartitionChunkOffset;

        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-only-module-lookup-fails")
            .build();
        let chunk = valid_single_chunk(vec![9_u8; 32]);
        let (mut inner, mut receivers, module) = ingress_inner_with_module(&tmp, &[&chunk]);
        module.fail_data_root_index_reads(true);
        inner.ingress_proof_readiness_scheduler = IngressProofReadinessScheduler::new();

        let geometry = inner.config.data_tree_geometry();
        let chunk_key = chunk.chunk_key(&geometry);
        let commitment = chunk.data_commitment(&geometry);
        let offset = PartitionChunkOffset::from(0);

        let failure = inner
            .ingest_chunk(
                Arc::new(chunk.clone()),
                PendingDrainRole::External,
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await
            .expect_err("the only module lookup fails");
        assert!(matches!(
            failure.error,
            ChunkIngressError::Critical(CriticalChunkIngressError::DatabaseError)
        ));
        assert!(
            failure.body_committed,
            "the cache commit stands when the module lookup fails"
        );
        assert!(
            !inner.recent_valid_chunks.read().await.contains(&chunk_key),
            "replay stays enabled after the failed module lookup"
        );
        receivers
            .gossip_broadcast
            .try_recv()
            .expect("the fresh cache commit is broadcast once");
        assert!(
            receivers.gossip_broadcast.try_recv().is_err(),
            "the fresh cache commit is broadcast once"
        );
        assert!(
            inner
                .ingress_proof_readiness_scheduler
                .pending
                .lock()
                .expect("readiness pending set lock poisoned")
                .contains(&commitment),
            "the fresh cache commit schedules one proof check"
        );

        // Drop the first check so a second schedule is visible.
        inner
            .ingress_proof_readiness_scheduler
            .remove_pending(commitment);
        module.fail_data_root_index_reads(false);
        inner
            .ingest_chunk(
                Arc::new(chunk),
                PendingDrainRole::External,
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await
            .map_err(|failure| failure.error)?;
        assert!(
            receivers.gossip_broadcast.try_recv().is_err(),
            "the duplicate stays quiet"
        );
        assert!(
            !inner
                .ingress_proof_readiness_scheduler
                .pending
                .lock()
                .expect("readiness pending set lock poisoned")
                .contains(&commitment),
            "the duplicate does not schedule another proof check"
        );
        module.force_sync_pending_chunks()?;
        assert!(
            module.is_data_chunk_durable_at(offset),
            "the resend fills the recovered module"
        );
        inner.ingress_proof_readiness_scheduler.shutdown();
        Ok(())
    }

    /// A placement that already stored the chunk must not survive a later
    /// partial write. After the cache row is gone, the retry fills the module
    /// that missed it instead of parking and returning.
    #[tokio::test]
    async fn a_later_partial_write_drops_the_placement_replay_key() -> eyre::Result<()> {
        use irys_domain::StorageModulesReadGuard;
        use irys_types::PartitionChunkOffset;

        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-partial-drops-placement-key")
            .build();
        let (mut inner, _receivers) = test_ingress_inner(&tmp, 8, 8);
        let (stored, data, data_root, proofs) = place_upload_without_cache_row(&mut inner)?;
        let chunk = UnpackedChunk {
            data_root: DataRoot(data_root),
            data_size: 64,
            data_path: proofs[1].clone().into(),
            bytes: data[32..64].to_vec().into(),
            tx_offset: TxChunkOffset::from(1),
        };
        let chunk_key = chunk.chunk_key(&inner.config.data_tree_geometry());
        let data_commitment = size_key(data_root, 64);

        inner
            .handle_chunk_ingress_message(
                chunk.clone(),
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await?;
        assert!(
            inner.recent_placed_chunks.read().await.contains(&chunk_key),
            "the first placement records the replay key"
        );

        // The second send has a cache row, so it writes the body through the
        // cache writer before the module write.
        inner.chunk_data_writer = super::super::chunk_data_writer::ChunkDataWriter::spawn(
            inner.irys_db.clone(),
            inner.config.irys_signer().address(),
            inner.config.data_tree_geometry(),
            8,
            &tokio::runtime::Handle::current(),
        );
        let missed = placed_module(&inner.config, 1, 0, "hdd1", data_root)?;
        missed.fail_data_root_index_reads(true);
        inner.storage_modules_guard =
            StorageModulesReadGuard::new(Arc::new(std::sync::RwLock::new(vec![
                Arc::clone(&stored),
                Arc::clone(&missed),
            ])));
        insert_cached_data_root(&inner.irys_db, data_root, 64);
        inner
            .handle_chunk_ingress_message(
                chunk.clone(),
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await?;
        assert!(
            !inner.recent_placed_chunks.read().await.contains(&chunk_key),
            "a partial write must drop the earlier placement key"
        );

        missed.fail_data_root_index_reads(false);
        prune_cache_row(&inner, data_commitment)?;
        inner
            .handle_chunk_ingress_message(
                chunk,
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await?;
        missed.force_sync_pending_chunks()?;
        assert_eq!(
            missed.get_chunk_type(&PartitionChunkOffset::from(1)),
            Some(irys_domain::ChunkType::Data),
            "the retry writes the module that the partial write skipped"
        );
        Ok(())
    }

    /// The cache row is pruned between the ingress read and the cache write, so
    /// the module write is the only copy of the body. A placement key from an
    /// earlier success is already set. A failed module lookup must drop that
    /// key, or the resend skips the module write. The retry fills the skipped
    /// module.
    #[tokio::test]
    async fn pruned_cache_root_uses_the_placement_and_retries_a_skipped_module() -> eyre::Result<()>
    {
        use irys_database::tables::CachedDataRoots;
        use irys_domain::StorageModulesReadGuard;
        use irys_types::PartitionChunkOffset;

        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-pruned-placed-partial")
            .build();
        let failed_tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-pruned-placed-partial-failed")
            .build();
        let chunk = Arc::new(valid_single_chunk(vec![8_u8; 32]));
        let (mut inner, mut receivers, healthy) = ingress_inner_with_module(&tmp, &[&chunk]);
        let (failed_inner, _failed_receivers) = test_ingress_inner(&failed_tmp, 8, 8);
        let failed = indexed_module(&failed_inner.config, &[&chunk]);
        failed.fail_data_root_index_reads(true);
        inner.storage_modules_guard =
            StorageModulesReadGuard::new(Arc::new(std::sync::RwLock::new(vec![
                Arc::clone(&failed),
                Arc::clone(&healthy),
            ])));

        let geometry = inner.config.data_tree_geometry();
        let commitment = chunk.data_commitment(&geometry);
        let chunk_key = chunk.chunk_key(&geometry);
        inner.recent_placed_chunks.write().await.put(chunk_key, ());
        inner.ingress_proof_readiness_scheduler = IngressProofReadinessScheduler::new();
        let db = inner.irys_db.clone();
        inner.chunk_data_writer =
            super::super::chunk_data_writer::ChunkDataWriter::spawn_with_before_write_for_test(
                inner.irys_db.clone(),
                inner.config.irys_signer().address(),
                geometry,
                8,
                &tokio::runtime::Handle::current(),
                Arc::new(move || {
                    db.update_cache_eyre(|tx| {
                        tx.delete::<CachedDataRoots>(commitment, None)?;
                        Ok(())
                    })
                    .expect("prune cached data root before writer transaction");
                }),
            );

        let failure = inner
            .ingest_chunk(
                Arc::clone(&chunk),
                PendingDrainRole::External,
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await
            .expect_err("a skipped module with no cached body needs a retry");
        assert!(matches!(
            failure.error,
            ChunkIngressError::Advisory(AdvisoryChunkIngressError::PartialWrite)
        ));
        assert!(should_restore_pending_chunk_on_drain_error(
            &failure.error,
            failure.body_committed
        ));
        assert!(
            receivers.gossip_broadcast.try_recv().is_err(),
            "an uncached body must not be gossiped"
        );
        assert!(
            !inner
                .ingress_proof_readiness_scheduler
                .pending
                .lock()
                .expect("readiness pending set lock poisoned")
                .contains(&commitment),
            "a pruned cache row must not schedule a proof check"
        );
        healthy.force_sync_pending_chunks()?;
        assert!(healthy.is_data_chunk_durable_at(PartitionChunkOffset::from(0)));
        assert!(
            !inner.recent_placed_chunks.read().await.contains(&chunk_key),
            "a failed placement must drop the replay key"
        );

        failed.fail_data_root_index_reads(false);
        inner
            .ingest_chunk(
                chunk,
                PendingDrainRole::External,
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await
            .map_err(|failure| failure.error)
            .expect("the retry writes the module that failed");
        failed.force_sync_pending_chunks()?;
        assert!(failed.is_data_chunk_durable_at(PartitionChunkOffset::from(0)));
        inner.ingress_proof_readiness_scheduler.shutdown();
        Ok(())
    }

    /// The cache row disappears before commit, so the queued module write is
    /// the only copy. A placement key from an earlier success is already set.
    /// Pause cancels that queue. The resend must write the module instead of
    /// stopping on the old key.
    #[tokio::test]
    async fn pruned_cache_enqueue_cancel_does_not_reuse_the_placement_key() -> eyre::Result<()> {
        use irys_database::tables::CachedDataRoots;
        use irys_types::PartitionChunkOffset;

        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-pruned-enqueue-cancel")
            .build();
        let chunk = Arc::new(valid_single_chunk(vec![8_u8; 32]));
        let (mut inner, _receivers, module) = ingress_inner_with_module(&tmp, &[&chunk]);
        let geometry = inner.config.data_tree_geometry();
        let commitment = chunk.data_commitment(&geometry);
        let chunk_key = chunk.chunk_key(&geometry);
        let offset = PartitionChunkOffset::from(0);
        inner.recent_placed_chunks.write().await.put(chunk_key, ());
        let db = inner.irys_db.clone();
        inner.chunk_data_writer =
            super::super::chunk_data_writer::ChunkDataWriter::spawn_with_before_write_for_test(
                inner.irys_db.clone(),
                inner.config.irys_signer().address(),
                geometry,
                8,
                &tokio::runtime::Handle::current(),
                Arc::new(move || {
                    db.update_cache_eyre(|tx| {
                        tx.delete::<CachedDataRoots>(commitment, None)?;
                        Ok(())
                    })
                    .expect("prune cached data root before writer transaction");
                }),
            );

        inner
            .ingest_chunk(
                Arc::clone(&chunk),
                PendingDrainRole::External,
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Enqueue,
            )
            .await
            .map_err(|failure| failure.error)?;
        assert!(
            module.is_data_write_pending_at(offset),
            "the pruned row still queues the only copy"
        );
        module.pause_data_writes();
        assert!(
            !module.is_data_write_pending_at(offset),
            "pause cancels the queued write"
        );
        let key_after_cancel = inner.recent_placed_chunks.read().await.contains(&chunk_key);
        module.resume_data_writes();
        inner
            .ingest_chunk(
                Arc::clone(&chunk),
                PendingDrainRole::External,
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Enqueue,
            )
            .await
            .map_err(|failure| failure.error)?;
        module.force_sync_pending_chunks()?;
        assert_eq!(
            module.get_chunk_type(&offset),
            Some(irys_domain::ChunkType::Data),
            "the resend must write the module (stale key after cancel: {key_after_cancel})"
        );
        assert!(
            !key_after_cancel,
            "a cancelled enqueue must drop the earlier placement key"
        );
        Ok(())
    }

    /// The body is in the cache, and the module placement is not stored yet.
    /// That result must drop an earlier placement key. The cache's own replay
    /// key stays, so a later cache hit still skips re-gossip.
    #[tokio::test]
    async fn cached_unconfirmed_write_drops_the_placement_replay_key() -> eyre::Result<()> {
        use irys_domain::StorageModulesReadGuard;

        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-cached-drops-placement-key")
            .build();
        let (mut inner, _receivers) = test_ingress_inner(&tmp, 8, 8);
        let data: Vec<u8> = (0..64_u8).collect();
        let (data_root, proofs) = data_tree_with_proofs(&data)?;
        let storage_module = unpacked_placed_module(&inner.config, 0, 0, "hdd0", data_root)?;
        inner.storage_modules_guard = StorageModulesReadGuard::new(Arc::new(
            std::sync::RwLock::new(vec![Arc::clone(&storage_module)]),
        ));
        inner.chunk_data_writer = super::super::chunk_data_writer::ChunkDataWriter::spawn(
            inner.irys_db.clone(),
            inner.config.irys_signer().address(),
            inner.config.data_tree_geometry(),
            8,
            &tokio::runtime::Handle::current(),
        );
        let chunk = UnpackedChunk {
            data_root: DataRoot(data_root),
            data_size: 64,
            data_path: proofs[1].clone().into(),
            bytes: data[32..64].to_vec().into(),
            tx_offset: TxChunkOffset::from(1),
        };
        let chunk_key = chunk.chunk_key(&inner.config.data_tree_geometry());
        insert_cached_data_root(&inner.irys_db, data_root, 64);
        inner.recent_placed_chunks.write().await.put(chunk_key, ());

        inner
            .handle_chunk_ingress_message(
                chunk,
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await?;
        assert!(
            inner.recent_valid_chunks.read().await.contains(&chunk_key),
            "the cache replay key still records a committed body"
        );
        assert!(
            !inner.recent_placed_chunks.read().await.contains(&chunk_key),
            "an unconfirmed module result must drop the placement key"
        );
        Ok(())
    }

    #[tokio::test]
    async fn chunk_whose_cache_root_is_pruned_before_write_parks_without_side_effects() {
        use irys_database::tables::CachedDataRoots;

        let tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("ingress-pruned-before-write")
            .build();
        let (mut inner, mut receivers) = test_ingress_inner(&tmp, 8, 8);
        let chunk = valid_single_chunk(vec![6_u8; 32]);
        let geometry = inner.config.data_tree_geometry();
        let commitment = chunk.data_commitment(&geometry);
        let tx_offset = chunk.tx_offset;
        insert_cached_data_root(&inner.irys_db, chunk.data_root.0, chunk.data_size);

        let db = inner.irys_db.clone();
        let prune_key = commitment;
        let writer_ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let writer_ran_flag = Arc::clone(&writer_ran);
        inner.chunk_data_writer =
            super::super::chunk_data_writer::ChunkDataWriter::spawn_with_before_write_for_test(
                inner.irys_db.clone(),
                inner.config.irys_signer().address(),
                geometry,
                8,
                &tokio::runtime::Handle::current(),
                Arc::new(move || {
                    writer_ran_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                    db.update_cache_eyre(|tx| {
                        tx.delete::<CachedDataRoots>(prune_key, None)?;
                        Ok(())
                    })
                    .expect("prune cached data root before writer transaction");
                }),
            );

        inner
            .handle_chunk_ingress_message(
                chunk,
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await
            .expect("a sent chunk whose cache row disappeared should park");
        assert!(
            writer_ran.load(std::sync::atomic::Ordering::SeqCst),
            "the cache write must run and observe the pruned row"
        );

        let pending = inner.pending_chunks.read().await;
        assert!(
            pending
                .get(&commitment)
                .and_then(|chunks| chunks.peek(&tx_offset))
                .is_some(),
            "the body remains recoverable when its header arrives again"
        );
        drop(pending);
        assert!(
            receivers.gossip_broadcast.try_recv().is_err(),
            "an uncommitted body must not be gossiped"
        );
        let address = inner.config.irys_signer().address();
        inner
            .irys_db
            .view_cache_eyre(|tx| {
                assert!(
                    irys_database::cached_chunk_by_chunk_offset(tx, commitment, tx_offset)?
                        .is_none()
                );
                assert!(
                    irys_database::cached_ingress_chunk_root(
                        tx.inner(),
                        commitment,
                        address,
                        tx_offset
                    )?
                    .is_none(),
                    "the writer must not persist a leaf for a pruned commitment"
                );
                Ok(())
            })
            .expect("read cache");
    }
}
