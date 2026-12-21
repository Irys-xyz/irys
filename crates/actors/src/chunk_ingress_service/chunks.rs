use super::ChunkIngressServiceInner;
use super::ingress_proofs::{
    IngressProofGenerationError, ProofContext, ProofTarget,
    generate_and_store_ingress_proof_from_chunk_roots,
};
#[cfg(test)]
use super::ingress_proofs::{find_reusable_ingress_root, store_ingress_proof_with_retry};
use super::metrics::{
    record_cache_commit_duration, record_chunk_duplicate, record_chunk_error,
    record_chunk_ingested, record_enqueue_duration, record_flush_failure,
    record_module_write_skipped, record_validation_duration,
};
use super::{ChunkIngressMessage, ChunkIngressSource};
use crate::ingress_proof_coverage::{held_upload_intervals, range_is_held};

use irys_data_tree::{SizeError, VerifyError};
use irys_database::db::DatabaseProviderCacheExt as _;
use irys_database::tables::CachedChunksIndex;
use irys_database::{CacheChunkOutcome, DatabaseProvider};
use irys_domain::{
    DataChunkWrite, IngressEnqueueError, IngressEnqueueOutcome, StorageModule,
    StorageModulesReadGuard, WriteDataChunkError,
};
use irys_types::gossip::v2::{ChunkBroadcastMode, GossipBroadcastMessageV2};
use irys_types::{
    ChunkKey, DataCommitment, H256, IngressProof, SendTraced as _, chunk::UnpackedChunk,
    data_tree::verify_data_chunk,
};
use irys_utils::ElapsedMs as _;
use lru::LruCache;
use reth_db::cursor::DbDupCursorRO as _;
use std::collections::BTreeSet;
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

    fn lock_pending(&self) -> std::sync::MutexGuard<'_, BTreeSet<DataCommitment>> {
        self.pending
            .lock()
            .expect("readiness pending set lock poisoned")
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
            || self.lock_pending().contains(&data_commitment)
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
        if generation_state.record_pending_root_check_if_active(data_commitment)
            || !self.lock_pending().insert(data_commitment)
        {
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
        self.lock_pending().remove(&data_commitment);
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
    /// Runs before delivery, after the assignment snapshot. Await also
    /// resolves writable offsets before the hook. Enqueue resolves them in the lane.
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

/// What [`deliver_chunk_to_assigned_modules`] did with a chunk.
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
    policy: ModuleWritePolicy,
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
        !(policy == ModuleWritePolicy::Enqueue && module.is_data_write_pending_at(*offset))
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

/// Delivers `chunk` to each assigned storage module using `policy`:
/// - [`ModuleWritePolicy::Await`]: awaits disk-lane packing.
/// - [`ModuleWritePolicy::Enqueue`]: publishes to each assigned module's disk lane
///   without waiting for the sweep. A module at its pending-memory ceiling is
///   skipped: the body stays in the chunk cache, and data sync writes it from there.
async fn deliver_chunk_to_assigned_modules(
    modules: &[Arc<StorageModule>],
    chunk: &UnpackedChunk,
    policy: ModuleWritePolicy,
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
            if policy == ModuleWritePolicy::Await
                && let Some(barrier) = MODULE_WRITE_BARRIER.with(|barrier| barrier.borrow().clone())
            {
                barrier.wait().await;
            }
            let snapshot = sm.assignment_snapshot();
            snapshots.push(snapshot);
            // A parked module keeps its index and its entropy. Those rows are
            // not a placement, so they are not read or written.
            if !assignment_evidences(&snapshot) {
                continue;
            }
            if policy == ModuleWritePolicy::Enqueue {
                // The lane resolves and reserves the offsets in one operation.
                // A successful queue alone does not prove every funded copy
                // was writable (a second offset may be uninitialized).
                #[cfg(test)]
                MODULE_WRITE_AFTER_OFFSETS.with(|hook| {
                    if let Some(hook) = hook.borrow_mut().as_mut() {
                        hook(sm);
                    }
                });
                let outcome = match sm.enqueue_ingress_chunk(chunk) {
                    Ok(outcome) => outcome,
                    Err(IngressEnqueueError::Lookup(error)) => {
                        skipped_any = true;
                        warn!(?error, storage_module = sm.id, data_root = ?chunk.data_root,
                            tx_offset = %chunk.tx_offset, "Skipping storage module whose writeable offsets could not be resolved");
                        continue;
                    }
                    Err(IngressEnqueueError::Write(WriteDataChunkError::WritesPaused)) => {
                        IngressEnqueueOutcome::WritesPaused
                    }
                    Err(IngressEnqueueError::Write(error)) => {
                        error!(?error, storage_module = sm.id, data_root = ?chunk.data_root,
                            tx_offset = %chunk.tx_offset, "Failed to queue chunk");
                        return Err(ChunkIngressError::Critical(
                            CriticalChunkIngressError::Other(format!(
                                "Failed to write chunk to storage_module {}",
                                sm.id
                            )),
                        ));
                    }
                };
                checked_any = true;
                match outcome {
                    IngressEnqueueOutcome::Queued => {
                        wrote_any = true;
                        not_stored |= funded_replica_missing(sm, &snapshot, chunk, policy);
                    }
                    IngressEnqueueOutcome::NotWriteable { in_flight: true } => in_flight = true,
                    IngressEnqueueOutcome::NotWriteable { in_flight: false } => {
                        // A reset during enqueue can remove every offset. Do not
                        // retry that as an ordinary scan with no local placement.
                        if !sm.assignment_unchanged(&snapshot) {
                            lane_answered = true;
                            not_stored = true;
                            continue;
                        }
                        match local_placement(sm, chunk).0 {
                            LocalPlacement::NotData => not_stored = true,
                            LocalPlacement::Data => confirmed_data = true,
                            LocalPlacement::Outside | LocalPlacement::Absent => {}
                        }
                    }
                    IngressEnqueueOutcome::AtMemoryCeiling => {
                        record_module_write_skipped();
                        debug!(storage_module = sm.id, data_root = %chunk.data_root,
                            tx_offset = %chunk.tx_offset, "storage module at its pending-memory ceiling; leaving the body to data sync");
                        paused = true;
                    }
                    IngressEnqueueOutcome::WritesPaused => paused = true,
                }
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
                    if funded_replica_missing(sm, &snapshot, chunk, policy) {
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
                Err(AdvisoryChunkIngressError::PreHeaderOffsetExceedsCap.into())
            }
            super::pending_chunks::DrainAdmission::RejectCap { occupied } => {
                warn!(
                    "Dropping {kind} chunk for {} at offset {}: cache full ({}/{})",
                    &data_root, &tx_offset, occupied, cap
                );
                Err(AdvisoryChunkIngressError::PreHeaderOffsetExceedsCap.into())
            }
            super::pending_chunks::DrainAdmission::Idle if current >= cap => {
                warn!(
                    "Dropping {kind} chunk for {} at offset {}: cache full ({}/{})",
                    &data_root, &tx_offset, current, cap
                );
                Err(AdvisoryChunkIngressError::PreHeaderOffsetExceedsCap.into())
            }
            admission @ (super::pending_chunks::DrainAdmission::Accept
            | super::pending_chunks::DrainAdmission::Idle) => {
                pending.put(data_commitment, Arc::unwrap_or_clone(chunk));
                Ok(admission == super::pending_chunks::DrainAdmission::Accept)
            }
        }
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
                let chunk = Arc::unwrap_or_clone(chunk);
                let tx_offset = chunk.tx_offset;
                // Cap restores stay within the popped set. A transient error may
                // add that set on top of chunks that were already parked.
                let ceiling = if cap_limited {
                    configured_cap.max(popped_len)
                } else {
                    configured_cap.saturating_add(popped_len).max(popped_len)
                };
                if let Some(parked) = pending.get_mut(&data_commitment) {
                    if parked.peek(&tx_offset).is_none() {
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
                            let new_cap =
                                std::num::NonZeroUsize::new(parked.len().saturating_add(1))
                                    .expect("a non-empty cache grows by one slot");
                            parked.resize(new_cap);
                        }
                    }
                    parked.put(tx_offset, chunk);
                } else {
                    pending.put(data_commitment, chunk);
                }
                kept_cap_restore |= cap_limited;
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
            return self
                .ingest_without_cache_row(
                    chunk,
                    data_commitment,
                    chunk_len,
                    chunk_key,
                    role,
                    source,
                    writes,
                    false,
                    chunk_size,
                )
                .await;
        };

        // The commitment binds the size, so the cached size is the size this
        // chunk claims. Compute the signer leaf immediately after proof
        // verification while the 256 KiB chunk is still hot in L2 cache, so
        // the dedicated MDBX writer thread stays purely I/O-bound without
        // paying a cross-thread `spawn_blocking` hop for ~140 us of SHA-NI.
        let verify_and_hash = || {
            let chunk_len = verify_anchored_chunk(
                &geometry,
                data_commitment,
                cached_data_root.data_size,
                chunk.as_ref(),
            )?;
            let signer_chunk_root = irys_types::generate_signer_chunk_root(
                &geometry,
                &chunk.bytes.0,
                self.ingress_address,
            )
            .map_err(|error| {
                error!(
                    ?error,
                    data_root = %chunk.data_root,
                    tx_offset = %chunk.tx_offset,
                    "Failed to compute signer chunk root"
                );
                CriticalChunkIngressError::DatabaseError
            })?;
            Ok::<_, CriticalChunkIngressError>((chunk_len, signer_chunk_root))
        };
        let (chunk_len, signer_chunk_root) =
            if tokio::runtime::Handle::try_current().is_ok_and(|handle| {
                handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread
            }) {
                tokio::task::block_in_place(verify_and_hash)
            } else {
                verify_and_hash()
            }?;

        // The background writer batches concurrent MDBX writes on a dedicated
        // blocking thread, returning only after the exact batch containing this
        // chunk commits.
        let storage_start = Instant::now();
        let queued_write = match self
            .chunk_data_writer
            .queue_write(Arc::clone(&chunk), signer_chunk_root)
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
                return self
                    .ingest_without_cache_row(
                        chunk,
                        data_commitment,
                        chunk_len,
                        chunk_key,
                        role,
                        source,
                        writes,
                        true,
                        chunk_size,
                    )
                    .await;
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
        let write_result = self
            .deliver_to_assigned_modules(chunk.as_ref(), writes)
            .await;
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

    /// Fallback path when no `CachedDataRoot` row exists at read time or commit
    /// time: deliver to local storage placements if any, else reject external
    /// fetches or park sent chunks until their header arrives.
    #[expect(clippy::too_many_arguments)]
    async fn ingest_without_cache_row(
        &self,
        chunk: Arc<UnpackedChunk>,
        data_commitment: DataCommitment,
        chunk_len: u64,
        chunk_key: ChunkKey,
        role: PendingDrainRole,
        source: ChunkIngressSource,
        writes: ModuleWritePolicy,
        check_bounds_before_park: bool,
        chunk_size: u64,
    ) -> Result<(), IngressFailure> {
        let external_fetch =
            source == ChunkIngressSource::Fetched && role == PendingDrainRole::External;
        match self.has_storage_placement(data_commitment).await {
            Ok(true) => {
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
            Ok(false) if external_fetch => {
                return Err(AdvisoryChunkIngressError::NoLocalPlacement.into());
            }
            Ok(false) => {}
            Err(error) if external_fetch => {
                warn!(?error, chunk.data_commitment = %data_commitment, "Failed to read storage placements for a fetched chunk");
                return Err(CriticalChunkIngressError::DatabaseError.into());
            }
            Err(error) => {
                warn!(?error, chunk.data_commitment = %data_commitment, "Failed to read storage placements; parking the chunk")
            }
        }
        if check_bounds_before_park {
            self.check_unconfirmed_chunk_bounds(chunk.as_ref(), chunk_size)?;
        }
        self.park_until_header(data_commitment, chunk, role).await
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

    /// Clone Arcs and drop the modules guard before awaiting SM ACK so a
    /// drain wait does not hold the std RwLock.
    async fn deliver_to_assigned_modules(
        &self,
        chunk: &UnpackedChunk,
        writes: ModuleWritePolicy,
    ) -> Result<ModuleWriteOutcome, ChunkIngressError> {
        let modules: Vec<_> = self.storage_modules_guard.read().clone();
        let span = match writes {
            ModuleWritePolicy::Await => info_span!("chunk.write_storage_modules"),
            ModuleWritePolicy::Enqueue => info_span!("chunk.enqueue_storage_modules"),
        };
        deliver_chunk_to_assigned_modules(&modules, chunk, writes)
            .instrument(span)
            .await
    }

    /// True when any assigned storage module holds a placement keyed by
    /// `data_commitment`. A module whose read fails is logged and skipped; an
    /// error is returned only when no module answered.
    async fn has_storage_placement(&self, data_commitment: DataCommitment) -> eyre::Result<bool> {
        let modules: Vec<_> = self
            .storage_modules_guard
            .read()
            .iter()
            .filter(|sm| {
                sm.partition_assignment()
                    .is_some_and(|a| a.ledger_id.is_some() && a.slot_index.is_some())
            })
            .cloned()
            .collect();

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
                        if !placements.0.is_empty() {
                            return Ok(true);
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
                _ => Ok(false),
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
        // `deliver_to_assigned_modules` writes only where this commitment has a placement.
        let outcome = self
            .deliver_to_assigned_modules(chunk.as_ref(), writes)
            .await;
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
                    return Err(AdvisoryChunkIngressError::NoLocalPlacement.into());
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
    fn proof_ctx(&self) -> ProofContext<'_> {
        ProofContext {
            block_tree: &self.block_tree_read_guard,
            block_index: &self.block_index_guard,
            db: &self.irys_db,
            config: &self.config,
        }
    }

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
            let latest = block_tree.get_latest_canonical_entry();
            (
                latest.block_hash(),
                latest.height(),
                latest.header().timestamp.to_secs(),
                block_tree.canonical_epoch_snapshot(),
            )
        };
        if !epoch_snapshot.is_staked(local_address) {
            return Ok(());
        }
        let anchor_expiry = u64::from(
            self.config
                .consensus
                .mempool
                .ingress_proof_anchor_expiry_depth,
        );
        let minimum_usable_anchor_height = latest_height.saturating_sub(anchor_expiry);
        let live_submit_modules = crate::ingress_proof_coverage::live_submit_modules(
            &self.storage_modules_guard,
            &epoch_snapshot,
        );
        let mut tx_ids = cdr.txid_set.clone();
        tx_ids.sort_unstable();
        tx_ids.dedup();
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
                    Ok(placements) if !placements.is_empty() => placements,
                    Ok(_) => continue,
                    Err(error) => {
                        warn!(%tx_id, ?error, "Skipped ingress proof generation for one transaction");
                        continue;
                    }
                };
            let assigned_ranges = crate::ingress_proof_coverage::assigned_slot_ranges_to_prove(
                &self.config,
                latest_timestamp,
                &epoch_snapshot,
                local_address,
                &canonical_placements,
            );

            let usable_own_proofs = match self.proof_ctx().usable_local_proofs_lenient(
                tx_id,
                minimum_usable_anchor_height,
                latest_height,
            ) {
                Ok(proofs) => proofs,
                Err(error) => {
                    error!(?data_commitment, %tx_id, ?error, "Database error loading ingress proofs");
                    continue;
                }
            };
            let assigned_units = assigned_ranges
                .iter()
                .map(|range| (range.chunk_start, range.chunk_end))
                .filter(|&(chunk_start, chunk_end)| {
                    !usable_own_proofs.iter().any(|proof| {
                        proof.chunk_start <= chunk_start && proof.chunk_end >= chunk_end
                    })
                })
                .collect::<BTreeSet<_>>();

            let mut complete_units = Vec::new();
            let check_range_held =
                |chunk_start: u32, chunk_end: u32, label: &str| match held_upload_intervals(
                    &self.irys_db,
                    &live_submit_modules,
                    data_commitment,
                    &canonical_placements,
                    chunk_start,
                    chunk_end,
                    None,
                ) {
                    Ok(held) => range_is_held(&held, chunk_start, chunk_end),
                    Err(error) => {
                        warn!(%tx_id, chunk_start, chunk_end, ?error, "Skipped unreadable {label}");
                        false
                    }
                };
            for &(chunk_start, chunk_end) in &assigned_units {
                #[cfg(test)]
                self.ingress_proof_generation_state
                    .record_assigned_range_check();
                if check_range_held(chunk_start, chunk_end, "held range") {
                    complete_units.push((chunk_start, chunk_end));
                }
            }

            let whole_unit = (0, chunk_count);
            let own_proof_covers_whole = usable_own_proofs
                .iter()
                .any(|proof| proof.chunk_start == 0 && proof.chunk_end >= chunk_count);
            if !own_proof_covers_whole
                && !assigned_units.contains(&whole_unit)
                && match whole_upload_may_be_held(
                    &self.irys_db,
                    &live_submit_modules,
                    data_commitment,
                    &canonical_placements,
                    chunk_count,
                ) {
                    Ok(may_be_complete) => may_be_complete,
                    Err(error) => {
                        warn!(%tx_id, ?error, "Skipped unreadable whole-transaction prefilter");
                        false
                    }
                }
            {
                #[cfg(test)]
                self.ingress_proof_generation_state
                    .record_whole_range_check();
                if check_range_held(0, chunk_count, "whole-transaction range") {
                    complete_units.push(whole_unit);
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
                let ctx = self.clone();
                let target = ProofTarget {
                    tx_id,
                    data_commitment,
                    data_root: cdr.data_root,
                    data_size,
                    chunk_start,
                    chunk_end,
                };
                let runtime_handle = tokio::runtime::Handle::current();
                let generate = move || {
                    let proof_ctx = ctx.proof_ctx();
                    match prepare_upload_proof_material_for(
                        proof_ctx,
                        &ctx.storage_modules_guard,
                        target,
                        &ctx.ingress_proof_generation_state,
                    )
                    .and_then(|(copied_root, leaves)| {
                        generate_and_store_upload_ingress_proof_for(
                            proof_ctx,
                            &ctx.storage_modules_guard,
                            target,
                            copied_root,
                            leaves,
                            &ctx.service_senders.gossip_broadcast,
                            generation_lease,
                            || {},
                            || {},
                        )
                    }) {
                        Ok(_) => ctx.ingress_proof_generation_state.clear_retries(tx_id),
                        Err(error) if error.is_benign() => {
                            debug!(proof.data_commitment = ?data_commitment, "Skipped ingress proof generation: {error}");
                        }
                        Err(error) => {
                            warn!(proof.data_commitment = ?data_commitment, "Failed to generate ingress proof: {error}");
                            if let Some(delay) =
                                ctx.ingress_proof_generation_state.reserve_retry(tx_id)
                            {
                                let retry_state = ctx.ingress_proof_generation_state.clone();
                                let retry_sender = ctx.service_senders.chunk_ingress.clone();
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
        Self::other(err.to_string(), critical)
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
    /// A fetched body has no local offset under the current assignments.
    NoLocalPlacement,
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
            Self::NoLocalPlacement => "no_local_placement",
            Self::Other(_) => "other",
        }
    }
}

fn reject_fresh_upload_proof(
    ctx: ProofContext<'_>,
    target: ProofTarget,
    latest_height: u64,
) -> Result<(), IngressProofGenerationError> {
    let expiry = u64::from(
        ctx.config
            .consensus
            .mempool
            .ingress_proof_anchor_expiry_depth,
    );
    let covered = ctx
        .has_covering_local_proof(
            target.tx_id,
            target.chunk_start,
            target.chunk_end,
            latest_height.saturating_sub(expiry),
            None,
        )
        .map_err(|error| IngressProofGenerationError::GenerationFailed(error.to_string()))?;
    if covered {
        return Err(IngressProofGenerationError::AlreadyGenerating);
    }
    Ok(())
}

fn prepare_upload_proof_material_for(
    ctx: ProofContext<'_>,
    storage_modules: &StorageModulesReadGuard,
    target: ProofTarget,
    generation_state: &super::ingress_proofs::IngressProofGenerationState,
) -> Result<(Option<irys_types::IngressRoot>, Vec<H256>), IngressProofGenerationError> {
    let revalidated = ctx.revalidate_held_range(storage_modules, target, None, None)?;
    reject_fresh_upload_proof(ctx, target, revalidated.tip_height)?;
    let copied_root = ctx
        .find_reusable_root(generation_state, target)
        .map_err(|error| IngressProofGenerationError::GenerationFailed(error.to_string()))?;
    // Index lag makes the anchor unusable. Do not read leaves for that attempt.
    ctx.latest_migrated_anchor()?;
    let leaves = if copied_root.is_some() {
        Vec::new()
    } else {
        let roots = crate::ingress_proof_coverage::held_ingress_chunk_roots(
            ctx.db,
            &revalidated.modules,
            target.data_commitment,
            target.data_size,
            ctx.config.irys_signer().address(),
            &revalidated.placements,
            &ctx.config.data_tree_geometry(),
            &[(target.chunk_start, target.chunk_end)],
        )
        .map_err(|error| IngressProofGenerationError::GenerationFailed(error.to_string()))?;
        (target.chunk_start..target.chunk_end)
            .map(|offset| roots.get(&offset).copied())
            .collect::<Option<Vec<_>>>()
            .ok_or(IngressProofGenerationError::IncompleteLeaves)?
    };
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
fn generate_and_store_upload_ingress_proof_for(
    ctx: ProofContext<'_>,
    storage_modules: &StorageModulesReadGuard,
    target: ProofTarget,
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
        ctx,
        target.tx_id,
        target.data_commitment,
        target.chunk_start,
        target.chunk_end,
        copied_root,
        chunk_roots,
        gossip_sender,
        generation_lease,
        after_fold,
        || {
            let revalidated = ctx.revalidate_held_range(storage_modules, target, None, None)?;
            reject_fresh_upload_proof(ctx, target, revalidated.tip_height)?;
            let module_intervals = crate::ingress_proof_coverage::live_submit_module_intervals(
                &revalidated.modules,
                target.data_commitment,
                &revalidated.placements,
                target.chunk_start,
                target.chunk_end,
                None,
            )
            .map_err(|error| IngressProofGenerationError::GenerationFailed(error.to_string()))?;
            after_revalidation();
            // This tip tightens the store floor. The sign step reads the index again.
            Ok((revalidated.tip_height, module_intervals))
        },
        |tx, module_intervals| {
            // Module-held chunks are checked at the final revalidation only.
            if !cache_holds_upload_offsets_not_in_modules(
                tx,
                target.data_commitment,
                module_intervals,
                target.chunk_start,
                target.chunk_end,
            )? {
                return Err(IngressProofGenerationError::IncompleteLeaves.into());
            }
            // A visible own proof means its bytes were held when prune could first see it.
            Ok(())
        },
    )
}

/// Wait before redraining a data root after a pre-commit error or a chunk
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
        pub(super) static PLACEMENT_READ_OBSERVER: std::cell::RefCell<Option<Arc<AtomicUsize>>> =
            const { std::cell::RefCell::new(None) };
        /// Optional counter incremented before each storage-module write attempt.
        pub(super) static MODULE_WRITE_OBSERVER: std::cell::RefCell<Option<Arc<AtomicUsize>>> =
            const { std::cell::RefCell::new(None) };
        /// Optional counter incremented before each cached-data-commitment row read.
        pub(super) static CACHE_ROW_READ_OBSERVER: std::cell::RefCell<Option<Arc<AtomicUsize>>> =
            const { std::cell::RefCell::new(None) };
    }

    use super::*;
    use crate::chunk_ingress_service::IngressProofGenerationState;
    use crate::chunk_ingress_service::chunk_data_writer::ChunkDataWriter;
    use crate::chunk_ingress_service::ingress_proofs::{
        PostStoreSigningFloorHookGuard, generate_and_store_ingress_proof,
        set_post_store_signing_floor_hook,
    };
    use crate::chunk_ingress_service::metrics::{
        CHUNK_INGESTED_OBSERVER, test_module_writes_skipped,
    };
    use crate::chunk_ingress_service::pending_chunks::{DrainTicket, PriorityPendingChunks};
    use crate::chunk_ingress_service::pending_ingress_proofs::PendingIngressProofs;
    use crate::data_sync_service::ingress_error_is_invalid_peer_data;
    use crate::services::ServiceReceivers;
    use irys_database::db_cache::{CachedDataRoot, CachedIngressChunkRootKey};
    use irys_database::tables::{
        CachedChunks, CachedChunksIndex, CachedDataRoots, CachedIngressChunkRoots,
        CompactCachedIngressProof, IngressProofs,
    };
    use irys_database::{
        DatabaseProviderTestExt as _, StoreOutcome, cache_data_root, cached_chunk_by_chunk_offset,
        cached_data_root_by_commitment, cached_ingress_chunk_root, cached_unpacked_chunk,
        complete_ingress_chunk_roots, delete_cached_chunks_by_data_commitment,
        delete_ingress_chunk_roots_by_commitment, ingress_proofs_by_tx_signer,
        store_external_ingress_proof_checked, store_signer_chunk_root,
    };
    use irys_domain::{
        BlockIndex, BlockIndexReadGuard, BlockTree, BlockTreeReadGuard, ChainState, ChunkType,
        CommitmentSnapshot, EntropyWrite, EpochSnapshot, RegistrationPausePoint, StakeEntry,
        StorageModuleInfo, dummy_ema_snapshot,
    };
    use irys_testing_utils::utils::TempDirBuilder;
    use irys_testing_utils::{IrysBlockHeaderTestExt as _, new_mock_signed_header};
    use irys_types::gossip::v2::{GossipBroadcastDataV2, GossipDataV2};
    use irys_types::partition::PartitionAssignment;
    use irys_types::partition_packing::PartitionPacking;
    use irys_types::{
        Base64, BlockIndexItem, CommitmentStatus, Config, ConsensusConfig, ConsensusOptions,
        DataLedger, DataRoot, DataTransactionHeader, DataTransactionHeaderV1,
        DataTransactionHeaderV1WithMetadata, DataTransactionLedger, DataTransactionMetadata,
        H256List, IrysAddress, LedgerChunkOffset, LedgerChunkRange, NodeConfig,
        PartitionChunkOffset, SealedBlock, TxChunkOffset, U256, UnixTimestamp,
        ledger_chunk_offset_ii, partition_chunk_offset_ii,
    };
    use nodit::interval::ii;
    use reth::tasks::TaskExecutor;
    use std::num::NonZeroUsize;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    use std::time::Duration;

    const PENDING_ENTRY_CAP: usize = 8;
    const CLAIMED_DATA_SIZE: u64 = 96;

    // -------------------------------------------------------------------------
    // Shared compact test helpers & guards
    // -------------------------------------------------------------------------

    trait ParkUnderCommitment {
        fn park(&mut self, chunk: UnpackedChunk);
    }

    impl ParkUnderCommitment for PriorityPendingChunks {
        fn park(&mut self, chunk: UnpackedChunk) {
            let key = chunk.data_commitment(&irys_types::data_tree::Geometry::TESTING);
            self.put(key, chunk);
        }
    }

    /// Resets every test thread-local hook/observer on drop.
    struct HookResetGuard;
    impl Drop for HookResetGuard {
        fn drop(&mut self) {
            PLACEMENT_READ_FAULT_MODULES.with(|f| f.borrow_mut().clear());
            PLACEMENT_READ_OBSERVER.with(|o| *o.borrow_mut() = None);
            MODULE_WRITE_OBSERVER.with(|o| *o.borrow_mut() = None);
            CACHE_ROW_READ_OBSERVER.with(|o| *o.borrow_mut() = None);
            MODULE_WRITE_BARRIER.with(|b| *b.borrow_mut() = None);
            MODULE_WRITE_AFTER_OFFSETS.with(|h| *h.borrow_mut() = None);
            LOCAL_PLACEMENT_BEFORE_CHUNK_TYPE.with(|h| *h.borrow_mut() = None);
            AFTER_MODULE_OBSERVATION.with(|h| *h.borrow_mut() = None);
        }
    }

    struct OccupiedWriterGuard {
        module: Arc<StorageModule>,
        writer: Option<std::thread::JoinHandle<Result<(), WriteDataChunkError>>>,
    }
    impl Drop for OccupiedWriterGuard {
        fn drop(&mut self) {
            self.module.release_ingress_occupy_hold_for_test();
            if let Some(h) = self.writer.take() {
                drop(h.join());
            }
        }
    }
    impl OccupiedWriterGuard {
        fn start(module: &Arc<StorageModule>, chunk: &UnpackedChunk) -> Self {
            module.hold_ingress_after_occupy_for_test();
            let m = Arc::clone(module);
            let body = chunk.clone();
            let guard = Self {
                module: Arc::clone(module),
                writer: Some(std::thread::spawn(move || m.write_data_chunk(&body))),
            };
            assert!(
                module.ingress_occupy_hold_arrived_for_test(Duration::from_secs(5)),
                "occupying write did not stop after taking the offset"
            );
            guard
        }
        fn finish(mut self) -> Result<(), WriteDataChunkError> {
            self.module.release_ingress_occupy_hold_for_test();
            self.writer.take().expect("writer").join().expect("thread")
        }
    }

    struct ReadinessWorkerCleanup<F: Fn()> {
        scheduler: IngressProofReadinessScheduler,
        release_workers: F,
    }
    impl<F: Fn()> Drop for ReadinessWorkerCleanup<F> {
        fn drop(&mut self) {
            self.scheduler.shutdown();
            (self.release_workers)();
        }
    }

    async fn write_chunk_to_assigned_modules(
        modules: &[Arc<StorageModule>],
        chunk: &UnpackedChunk,
    ) -> Result<ModuleWriteOutcome, ChunkIngressError> {
        deliver_chunk_to_assigned_modules(modules, chunk, ModuleWritePolicy::Await).await
    }

    fn enqueue_chunk_to_assigned_modules(
        modules: &[Arc<StorageModule>],
        chunk: &UnpackedChunk,
    ) -> Result<ModuleWriteOutcome, ChunkIngressError> {
        use std::task::{Context, Poll, Waker};
        let mut fut = std::pin::pin!(deliver_chunk_to_assigned_modules(
            modules,
            chunk,
            ModuleWritePolicy::Enqueue,
        ));
        let mut cx = Context::from_waker(Waker::noop());
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(res) => res,
            Poll::Pending => unreachable!("Enqueue policy never suspends"),
        }
    }

    impl ChunkIngressServiceInner {
        fn with_writer(&mut self) {
            self.chunk_data_writer = ChunkDataWriter::spawn(
                self.irys_db.clone(),
                self.config.irys_signer().address(),
                self.config.data_tree_geometry(),
                8,
                &tokio::runtime::Handle::current(),
            );
        }

        fn with_before_write_hook(&mut self, hook: Arc<dyn Fn() + Send + Sync>) {
            self.chunk_data_writer = ChunkDataWriter::spawn_with_before_write_for_test(
                self.irys_db.clone(),
                self.config.irys_signer().address(),
                self.config.data_tree_geometry(),
                8,
                &tokio::runtime::Handle::current(),
                hook,
            );
        }

        fn set_modules(&mut self, modules: Vec<Arc<StorageModule>>) {
            self.storage_modules_guard =
                StorageModulesReadGuard::new(Arc::new(std::sync::RwLock::new(modules)));
        }

        async fn send(&self, chunk: UnpackedChunk) -> Result<(), ChunkIngressError> {
            self.handle_chunk_ingress_message(
                chunk,
                ChunkIngressSource::Sent,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await
        }

        async fn send_with(
            &self,
            chunk: UnpackedChunk,
            source: ChunkIngressSource,
            writes: ModuleWritePolicy,
        ) -> Result<(), ChunkIngressError> {
            self.handle_chunk_ingress_message(chunk, source, ChunkBroadcastMode::Push, writes)
                .await
        }

        async fn fetch(&self, chunk: UnpackedChunk) -> Result<(), ChunkIngressError> {
            self.handle_chunk_ingress_message(
                chunk,
                ChunkIngressSource::Fetched,
                ChunkBroadcastMode::Push,
                ModuleWritePolicy::Await,
            )
            .await
        }

        async fn parked_chunk(
            &self,
            commitment: DataCommitment,
            offset: u32,
        ) -> Option<UnpackedChunk> {
            self.pending_chunks
                .read()
                .await
                .get(&commitment)
                .and_then(|p| p.peek(&TxChunkOffset::from(offset)))
                .cloned()
        }

        async fn has_recent_valid(&self, chunk: &UnpackedChunk) -> bool {
            let key = chunk.chunk_key(&self.config.data_tree_geometry());
            self.recent_valid_chunks.read().await.contains(&key)
        }

        async fn has_recent_placed(&self, chunk: &UnpackedChunk) -> bool {
            let key = chunk.chunk_key(&self.config.data_tree_geometry());
            self.recent_placed_chunks.read().await.contains(&key)
        }

        fn cached_bytes(
            &self,
            commitment: DataCommitment,
            offset: u32,
        ) -> eyre::Result<Option<Base64>> {
            self.irys_db.view_cache_eyre(|tx| {
                Ok(
                    cached_chunk_by_chunk_offset(tx, commitment, TxChunkOffset::from(offset))?
                        .and_then(|(_, c)| c.chunk),
                )
            })
        }

        fn first_tx_id(&self, commitment: DataCommitment) -> eyre::Result<H256> {
            self.irys_db.view_cache_eyre(|tx| {
                Ok(tx
                    .get::<CachedDataRoots>(commitment)?
                    .expect("cached root")
                    .txid_set[0])
            })
        }

        fn own_proofs(&self, tx_id: H256) -> eyre::Result<Vec<CompactCachedIngressProof>> {
            let addr = self.config.irys_signer().address();
            self.irys_db
                .view_cache_eyre(|tx| ingress_proofs_by_tx_signer(tx, tx_id, addr))
        }
    }

    fn tmp_dir(prefix: &str) -> irys_testing_utils::tempfile::TempDir {
        TempDirBuilder::new().prefix(prefix).build()
    }

    fn size_key(data_root: H256, data_size: u64) -> DataCommitment {
        irys_types::data_tree::data_commitment(
            &irys_types::data_tree::Geometry::TESTING,
            DataRoot(data_root),
            data_size,
        )
    }

    fn claim_key(data_root: H256) -> DataCommitment {
        size_key(data_root, CLAIMED_DATA_SIZE)
    }

    fn readiness_test_commitment(index: usize) -> DataCommitment {
        let mut bytes = [0_u8; 32];
        bytes[..8].copy_from_slice(&u64::try_from(index + 1).unwrap().to_be_bytes());
        DataCommitment(H256::from(bytes))
    }

    fn spawn_test_readiness_workers(
        scheduler: &IngressProofReadinessScheduler,
        generation_state: &IngressProofGenerationState,
        check: &IngressProofReadinessCheck,
    ) {
        for _ in 0..INGRESS_PROOF_READINESS_WORKERS {
            tokio::spawn(run_ingress_proof_readiness_worker(
                scheduler.clone(),
                generation_state.clone(),
                TaskExecutor::test(),
                Arc::clone(check),
            ));
        }
    }

    async fn wait_for_module_write_attempts(observer: &AtomicUsize, expected: usize) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while observer.load(Ordering::Relaxed) < expected {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("module write attempts did not reach barrier");
    }

    fn data_tree_with_proofs(data: &[u8]) -> eyre::Result<(H256, Vec<Vec<u8>>)> {
        let tree =
            irys_data_tree::DataTree::from_bytes(irys_types::data_tree::Geometry::TESTING, data)?;
        let data_root = H256(*tree.data_root().as_bytes());
        let proofs = (0..tree.chunk_count())
            .map(|i| {
                tree.chunk_proof(i)
                    .map(irys_data_tree::DataPath::into_bytes)
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok((data_root, proofs))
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

    fn valid_chunks(seed: u8, chunk_count: usize) -> (H256, Vec<UnpackedChunk>) {
        let data: Vec<u8> = (0..chunk_count)
            .flat_map(|off| vec![seed.wrapping_add(off as u8); 32])
            .collect();
        let data_size = u64::try_from(data.len()).unwrap();
        let (data_root, proofs) = data_tree_with_proofs(&data).unwrap();
        let chunks = proofs
            .into_iter()
            .enumerate()
            .map(|(off, proof)| UnpackedChunk {
                data_root: DataRoot(data_root),
                data_size,
                data_path: proof.into(),
                bytes: data[off * 32..(off + 1) * 32].to_vec().into(),
                tx_offset: TxChunkOffset::from(u32::try_from(off).unwrap()),
            })
            .collect();
        (data_root, chunks)
    }

    fn valid_chunk_with(data_size: usize, offset: u32, seed: u8) -> UnpackedChunk {
        let data: Vec<u8> = (0..data_size).map(|i| seed.wrapping_add(i as u8)).collect();
        let (data_root, proofs) = data_tree_with_proofs(&data).unwrap();
        let start = offset as usize * 32;
        let end = (start + 32).min(data.len());
        UnpackedChunk {
            data_root: DataRoot(data_root),
            data_size: data_size as u64,
            data_path: proofs[offset as usize].clone().into(),
            bytes: data[start..end].to_vec().into(),
            tx_offset: TxChunkOffset::from(offset),
        }
    }

    fn chunk_1_of_64(data: &[u8], data_root: H256, proofs: &[Vec<u8>]) -> UnpackedChunk {
        UnpackedChunk {
            data_root: DataRoot(data_root),
            data_size: 64,
            data_path: proofs[1].clone().into(),
            bytes: data[32..64].to_vec().into(),
            tx_offset: TxChunkOffset::from(1),
        }
    }

    fn test_ingress_inner(
        tmp: &impl AsRef<Path>,
        max_chunks_per_item: usize,
        preheader_cap: usize,
    ) -> (ChunkIngressServiceInner, ServiceReceivers) {
        let mut node_config = NodeConfig::testing();
        {
            let c = node_config.consensus.get_mut();
            c.chunk_size = 32;
            c.num_chunks_in_partition = 5;
        }
        node_config.base_directory = tmp.as_ref().to_path_buf();
        node_config.mempool.max_chunks_per_item = max_chunks_per_item;
        node_config.mempool.max_preheader_chunks_per_item = preheader_cap;
        let config = Config::new_with_random_peer_id(node_config);
        let irys_db = DatabaseProvider::for_testing(
            &tmp.as_ref().join("db"),
            &tmp.as_ref().join("db").join("cache"),
        )
        .expect("open test database");
        let (service_senders, receivers) = crate::test_helpers::build_test_service_senders();
        let ingress_proof_generation_state =
            IngressProofGenerationState::new(service_senders.chunk_ingress.clone());
        let genesis = new_mock_signed_header();
        let block_tree_read_guard = BlockTreeReadGuard::new(Arc::new(std::sync::RwLock::new(
            BlockTree::new(&genesis, config.consensus.clone()),
        )));
        let block_index = BlockIndex::new_for_testing(irys_db.clone());
        block_index
            .push_item(
                &BlockIndexItem {
                    block_hash: genesis.block_hash,
                    num_ledgers: 0,
                    ledgers: Vec::new(),
                },
                genesis.height,
            )
            .expect("index genesis");
        let ingress_address = config.irys_signer().address();
        let max_pending_ingress_proofs = config.mempool.max_pending_ingress_proofs;
        let inner = ChunkIngressServiceInner {
            block_tree_read_guard,
            block_index_guard: BlockIndexReadGuard::new(block_index),
            config,
            exec: TaskExecutor::test(),
            irys_db,
            message_handler_semaphore: Arc::new(tokio::sync::Semaphore::new(1)),
            control_plane_semaphore: Arc::new(tokio::sync::Semaphore::new(1)),
            max_concurrent_tasks: 1,
            max_control_plane_tasks: 1,
            service_senders,
            storage_modules_guard: StorageModulesReadGuard::new(Arc::new(std::sync::RwLock::new(
                Vec::new(),
            ))),
            recent_valid_chunks: RwLock::new(LruCache::new(NonZeroUsize::new(8).unwrap())),
            recent_placed_chunks: RwLock::new(LruCache::new(NonZeroUsize::new(8).unwrap())),
            pending_chunks: Arc::new(RwLock::new(PriorityPendingChunks::new(
                PENDING_ENTRY_CAP,
                preheader_cap,
            ))),
            pending_ingress_proofs: Mutex::new(PendingIngressProofs::new(
                max_pending_ingress_proofs,
            )),
            chunk_data_writer: ChunkDataWriter::closed_for_test(),
            ingress_proof_generation_state,
            ingress_proof_readiness_scheduler: IngressProofReadinessScheduler::closed_for_test(),
            http_ingress_open: Arc::new(Mutex::new(true)),
            ingress_address,
        };
        (inner, receivers)
    }

    fn insert_cached_data_root(db: &DatabaseProvider, data_root: H256, data_size: u64) {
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

    fn make_module(
        config: &Config,
        id: usize,
        ledger: Option<u32>,
        slot: Option<usize>,
        path: &str,
        pack: bool,
    ) -> eyre::Result<Arc<StorageModule>> {
        let m = Arc::new(StorageModule::new(
            &StorageModuleInfo {
                id,
                partition_assignment: Some(PartitionAssignment {
                    ledger_id: ledger,
                    slot_index: slot,
                    miner_address: IrysAddress::from([0xAA; 20]),
                    partition_hash: H256::random(),
                    packing: PartitionPacking::legacy(&config.consensus),
                }),
                submodules: vec![(partition_chunk_offset_ii!(0, 4), path.into())],
            },
            config,
        )?);
        if pack {
            m.pack_with_zeros();
            m.force_sync_pending_chunks()?;
        }
        Ok(m)
    }

    fn index_64b(
        module: &StorageModule,
        data_root: H256,
        start: u64,
        end: u64,
        proof: &[u8],
    ) -> eyre::Result<()> {
        let tx = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1 {
                data_root: DataRoot(data_root),
                data_size: 64,
                ..Default::default()
            },
            metadata: DataTransactionMetadata::new(),
        });
        module.index_transaction_data(
            &tx,
            &proof.to_vec(),
            LedgerChunkRange(ledger_chunk_offset_ii!(start, end)),
            0,
            DataLedger::Submit,
        )?;
        Ok(())
    }

    fn assigned_module(
        config: &Config,
        id: usize,
        slot: usize,
        path: &str,
    ) -> eyre::Result<Arc<StorageModule>> {
        make_module(
            config,
            id,
            Some(DataLedger::Submit.into()),
            Some(slot),
            path,
            false,
        )
    }

    fn placed_module_indexed(
        config: &Config,
        id: usize,
        slot: usize,
        path: &str,
        data_root: H256,
        start: u64,
        end: u64,
    ) -> eyre::Result<Arc<StorageModule>> {
        let m = make_module(
            config,
            id,
            Some(DataLedger::Submit.into()),
            Some(slot),
            path,
            true,
        )?;
        index_64b(&m, data_root, start, end, &[5, 6, 7, 8])?;
        Ok(m)
    }

    fn placed_module(
        config: &Config,
        id: usize,
        slot: usize,
        path: &str,
        data_root: H256,
    ) -> eyre::Result<Arc<StorageModule>> {
        placed_module_indexed(config, id, slot, path, data_root, 0, 1)
    }

    fn unpacked_placed_module(
        config: &Config,
        id: usize,
        slot: usize,
        path: &str,
        data_root: H256,
    ) -> eyre::Result<Arc<StorageModule>> {
        let m = assigned_module(config, id, slot, path)?;
        index_64b(&m, data_root, 0, 1, &[5, 6, 7, 8])?;
        Ok(m)
    }

    /// Places a 64-byte two-chunk upload at ledger offsets 0..=1 on one packed module.
    fn place_upload_without_cache_row(
        inner: &mut ChunkIngressServiceInner,
    ) -> eyre::Result<(
        Arc<StorageModule>,
        Vec<u8>,
        H256,
        Vec<Vec<u8>>,
        UnpackedChunk,
    )> {
        let data: Vec<u8> = (0..64_u8).collect();
        let (data_root, proofs) = data_tree_with_proofs(&data)?;
        let sm = placed_module(&inner.config, 0, 0, "hdd0", data_root)?;
        inner.set_modules(vec![Arc::clone(&sm)]);
        let chunk = chunk_1_of_64(&data, data_root, &proofs);
        Ok((sm, data, data_root, proofs, chunk))
    }

    fn place_upload_crossing_partition(
        inner: &mut ChunkIngressServiceInner,
    ) -> eyre::Result<(Arc<StorageModule>, UnpackedChunk)> {
        let data: Vec<u8> = (0..64_u8).collect();
        let (data_root, proofs) = data_tree_with_proofs(&data)?;
        let sm = placed_module_indexed(&inner.config, 0, 0, "hdd0", data_root, 4, 5)?;
        inner.set_modules(vec![Arc::clone(&sm)]);
        Ok((sm, chunk_1_of_64(&data, data_root, &proofs)))
    }

    fn place_upload_crossing_two_slots(
        inner: &mut ChunkIngressServiceInner,
    ) -> eyre::Result<(Arc<StorageModule>, Arc<StorageModule>, UnpackedChunk)> {
        let data: Vec<u8> = (0..64_u8).collect();
        let (data_root, proofs) = data_tree_with_proofs(&data)?;
        let slot0 = placed_module_indexed(&inner.config, 0, 0, "hdd0", data_root, 4, 5)?;
        let slot1 = placed_module_indexed(&inner.config, 1, 1, "hdd1", data_root, 4, 5)?;
        inner.set_modules(vec![Arc::clone(&slot0), Arc::clone(&slot1)]);
        Ok((slot0, slot1, chunk_1_of_64(&data, data_root, &proofs)))
    }

    fn indexed_module(config: &Config, chunks: &[&UnpackedChunk]) -> Arc<StorageModule> {
        let m = make_module(
            config,
            0,
            Some(DataLedger::Submit.into()),
            Some(0),
            "hdd0",
            true,
        )
        .expect("storage module");
        for (ledger_offset, chunk) in (0_u64..).zip(chunks) {
            let header = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
                tx: DataTransactionHeaderV1 {
                    data_root: chunk.data_root,
                    data_size: chunk.data_size,
                    ledger_id: u32::from(DataLedger::Submit),
                    ..Default::default()
                },
                metadata: DataTransactionMetadata::new(),
            });
            let (_, proofs) = DataTransactionLedger::merklize_tx_root(
                header.ledger_id,
                std::slice::from_ref(&header),
                m.config.consensus.chunk_size,
            )
            .unwrap();
            m.index_transaction_data(
                &header,
                &proofs[0].proof,
                LedgerChunkRange(ledger_chunk_offset_ii!(ledger_offset, ledger_offset)),
                0,
                DataLedger::Submit,
            )
            .expect("index transaction");
        }
        m
    }

    fn ingress_inner_with_module(
        tmp: &impl AsRef<Path>,
        chunks: &[&UnpackedChunk],
    ) -> (
        ChunkIngressServiceInner,
        ServiceReceivers,
        Arc<StorageModule>,
    ) {
        let (mut inner, receivers) = test_ingress_inner(tmp, 8, 8);
        inner.with_writer();
        let module = indexed_module(&inner.config, chunks);
        inner.set_modules(vec![Arc::clone(&module)]);
        for chunk in chunks {
            insert_cached_data_root(&inner.irys_db, chunk.data_root.0, chunk.data_size);
        }
        (inner, receivers, module)
    }

    fn five_byte_config(tmp: &Path, max_pending_write_bytes: Option<u64>) -> Config {
        let mut node_config = NodeConfig::testing();
        node_config.consensus = ConsensusOptions::Custom(ConsensusConfig {
            chunk_size: 5,
            segments_per_chunk: 1,
            num_chunks_in_partition: 5,
            ..ConsensusConfig::testing()
        });
        node_config.base_directory = tmp.to_path_buf();
        node_config.storage.max_pending_write_bytes = max_pending_write_bytes;
        Config::new_with_random_peer_id(node_config)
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

    fn ingress_leaf_count(
        tx: &impl irys_database::reth_db::transaction::DbTx,
        data_commitment: DataCommitment,
        address: IrysAddress,
    ) -> eyre::Result<usize> {
        let mut cursor = tx.cursor_dup_read::<CachedIngressChunkRoots>()?;
        let key = CachedIngressChunkRootKey {
            data_commitment,
            address,
        };
        Ok(cursor.walk_dup(Some(key), None)?.count())
    }

    fn prune_cache_row(
        inner: &ChunkIngressServiceInner,
        data_commitment: DataCommitment,
    ) -> eyre::Result<()> {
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

    fn assert_no_cache_state(inner: &ChunkIngressServiceInner, data_commitment: DataCommitment) {
        let address = inner.config.irys_signer().address();
        inner
            .irys_db
            .view_cache_eyre(|tx| {
                assert!(cached_data_root_by_commitment(tx, data_commitment)?.is_none());
                for i in 0..2_u32 {
                    assert!(
                        cached_chunk_by_chunk_offset(tx, data_commitment, TxChunkOffset::from(i))?
                            .is_none()
                    );
                }
                assert_eq!(ingress_leaf_count(tx.inner(), data_commitment, address)?, 0);
                assert!(ingress_proofs_by_tx_signer(tx, H256::zero(), address)?.is_empty());
                Ok(())
            })
            .expect("read chunk cache");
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
    ) -> (Vec<UnpackedChunk>, DrainTicket) {
        let mut pending = inner.pending_chunks.write().await;
        let map = pending.pop(&claim_key(data_root)).expect("parked root");
        let mut ticket = pending.begin_drain(claim_key(data_root), map.len());
        let senders = inner.service_senders.clone();
        ticket.set_gained_follow_up(move || {
            schedule_pending_drain_retry(senders, claim_key(data_root));
        });
        (map.into_iter().map(|(_, c)| c).collect(), ticket)
    }

    async fn expect_delayed_redrain(receivers: &mut ServiceReceivers, data_key: DataCommitment) {
        assert!(receivers.chunk_ingress.try_recv().is_err());
        let (msg, _) = tokio::time::timeout(
            PENDING_DRAIN_RETRY_DELAY * 5,
            receivers.chunk_ingress.recv(),
        )
        .await
        .expect("restored chunk must schedule another drain")
        .expect("ingress channel open")
        .into_parts();
        assert!(matches!(msg, ChunkIngressMessage::ProcessPendingChunks(r) if r == data_key));
    }

    async fn expect_no_redrain(receivers: &mut ServiceReceivers) {
        assert!(
            tokio::time::timeout(
                PENDING_DRAIN_RETRY_DELAY * 2,
                receivers.chunk_ingress.recv()
            )
            .await
            .is_err(),
            "drain must not schedule another ProcessPendingChunks"
        );
    }

    fn staked_submit_snapshot(local: IrysAddress, remotes: &[IrysAddress]) -> Arc<EpochSnapshot> {
        let mut snapshot = EpochSnapshot::default();
        for &signer in std::iter::once(&local).chain(remotes) {
            snapshot.commitment_state.stake_commitments.insert(
                signer,
                StakeEntry {
                    id: H256::random(),
                    commitment_status: CommitmentStatus::Active,
                    signer,
                    amount: U256::from(10_000_u64),
                    reward_address: signer,
                },
            );
        }
        snapshot.ledgers[DataLedger::Submit].allocate_slots(2, 0);
        for slot_index in 0..2_usize {
            let pa = PartitionAssignment {
                partition_hash: H256::random(),
                miner_address: local,
                ledger_id: Some(DataLedger::Submit.into()),
                slot_index: Some(slot_index),
                packing: PartitionPacking::legacy(&ConsensusConfig::testing()),
            };
            snapshot
                .partition_assignments
                .data_partitions
                .insert(pa.partition_hash, pa);
        }
        Arc::new(snapshot)
    }

    fn seed_cached_upload(
        db: &DatabaseProvider,
        config: &Config,
        txid: H256,
        data_root: DataRoot,
        data_size: u64,
        block_hash: H256,
        held_offsets: &[u32],
    ) -> eyre::Result<DataCommitment> {
        let geometry = config.data_tree_geometry();
        let local_address = config.irys_signer().address();
        let commitment = irys_types::data_tree::data_commitment(&geometry, data_root, data_size);
        db.update_cache_eyre(|tx| {
            tx.put::<CachedDataRoots>(
                commitment,
                CachedDataRoot {
                    data_size,
                    txid_set: vec![txid],
                    block_set: vec![block_hash],
                    expiry_height: None,
                    cached_at: UnixTimestamp::now()?,
                    data_root,
                },
            )?;
            for &idx in held_offsets {
                irys_database::cache_chunk(
                    tx,
                    &UnpackedChunk {
                        data_root,
                        data_size,
                        data_path: Base64::default(),
                        bytes: Base64(vec![u8::try_from(idx).unwrap_or(0); 32]),
                        tx_offset: TxChunkOffset::from(idx),
                    },
                    &geometry,
                )?;
                store_signer_chunk_root(
                    tx,
                    commitment,
                    local_address,
                    TxChunkOffset::from(idx),
                    H256::random(),
                )?;
            }
            Ok(())
        })?;
        Ok(commitment)
    }

    fn push_block_index_item(
        guard: &BlockIndexReadGuard,
        hash: H256,
        height: u64,
    ) -> eyre::Result<()> {
        guard.read().push_item(
            &BlockIndexItem {
                block_hash: hash,
                num_ledgers: 0,
                ledgers: Vec::new(),
            },
            height,
        )
    }

    fn push_empty_canonical_child(block_tree: &BlockTreeReadGuard) -> H256 {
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
        tree.mark_tip(&child.block_hash).expect("mark tip");
        child.block_hash
    }

    #[expect(clippy::too_many_arguments)]
    fn hot_generation_promotion_fixture(
        tmp: &impl AsRef<Path>,
        canonical_promotion: bool,
        assigned: bool,
        required_proof_count: u8,
        remote_stakers: &[IrysAddress],
        data_root: DataRoot,
        data_size: u64,
        held_offsets: &[u32],
    ) -> eyre::Result<(ChunkIngressServiceInner, ServiceReceivers, DataCommitment)> {
        let (mut inner, receivers) = test_ingress_inner(tmp, 8, 8);
        let mut node_config = NodeConfig::testing();
        {
            let c = node_config.consensus.get_mut();
            c.chunk_size = 32;
            c.num_chunks_in_partition = 10;
            c.num_chunks_in_recall_range = 2;
            c.block_tree_depth = 1;
            c.mempool.tx_anchor_expiry_depth = 1;
            c.hardforks.frontier.number_of_ingress_proofs_total = required_proof_count;
            c.hardforks.frontier.number_of_ingress_proofs_from_assignees = u8::from(assigned);
        }
        let config = Config::new_with_random_peer_id(node_config);
        let local_address = config.irys_signer().address();
        inner.config = config.clone();
        inner.ingress_address = local_address;

        let txid = H256::random();
        let mut genesis = new_mock_signed_header();
        genesis.data_ledgers[DataLedger::Submit].total_chunks = 9;
        genesis.test_sign();
        let chunk_count = config.data_tree_geometry().chunk_count(data_size)?;
        let mut tip = new_mock_signed_header();
        tip.height = genesis.height + 1;
        tip.previous_block_hash = genesis.block_hash;
        tip.cumulative_diff = genesis.cumulative_diff + U256::from(1);
        tip.data_ledgers[DataLedger::Submit].tx_ids = H256List(vec![txid]);
        tip.data_ledgers[DataLedger::Submit].total_chunks = 9 + u64::from(chunk_count);
        if canonical_promotion {
            tip.data_ledgers[DataLedger::Publish].tx_ids = H256List(vec![txid]);
            tip.data_ledgers[DataLedger::Publish].total_chunks = u64::from(chunk_count);
        }
        tip.test_sign();

        let commitment = seed_cached_upload(
            &inner.irys_db,
            &config,
            txid,
            data_root,
            data_size,
            genesis.block_hash,
            held_offsets,
        )?;
        let snapshot = staked_submit_snapshot(local_address, remote_stakers);
        let mut block_tree = BlockTree::new(&genesis, config.consensus.clone());
        block_tree
            .blocks
            .get_mut(&genesis.block_hash)
            .unwrap()
            .epoch_snapshot = Arc::clone(&snapshot);
        let mut submit_tx = DataTransactionHeader::default();
        submit_tx.id = txid;
        submit_tx.data_root = data_root;
        submit_tx.data_size = data_size;
        let mut txs = irys_types::BlockTransactions::default();
        txs.data_txs
            .insert(DataLedger::Submit, vec![submit_tx.clone()]);
        if canonical_promotion {
            txs.data_txs.insert(DataLedger::Publish, vec![submit_tx]);
        }
        let sealed_tip = Arc::new(SealedBlock::new_unchecked(Arc::new(tip.clone()), txs));
        block_tree.add_common(
            tip.block_hash,
            &sealed_tip,
            Arc::new(CommitmentSnapshot::default()),
            snapshot,
            dummy_ema_snapshot(),
            ChainState::Onchain,
        )?;
        block_tree.mark_tip(&tip.block_hash)?;
        inner.block_tree_read_guard =
            BlockTreeReadGuard::new(Arc::new(std::sync::RwLock::new(block_tree)));
        push_block_index_item(&inner.block_index_guard, tip.block_hash, tip.height)?;
        inner.ingress_proof_readiness_scheduler = IngressProofReadinessScheduler::new();
        inner.start_ingress_proof_readiness_workers(&tokio::runtime::Handle::current());
        Ok((inner, receivers, commitment))
    }

    fn upload_chain_fixture(
        tmp: &impl AsRef<Path>,
        tight_window: bool,
        tip_height: u64,
        indexed_through: u64,
    ) -> eyre::Result<(
        ChunkIngressServiceInner,
        ServiceReceivers,
        DataCommitment,
        Vec<H256>,
    )> {
        let (mut inner, receivers) = test_ingress_inner(tmp, 8, 8);
        let mut node_config = NodeConfig::testing();
        {
            let c = node_config.consensus.get_mut();
            c.chunk_size = 32;
            c.num_chunks_in_partition = 10;
            c.num_chunks_in_recall_range = 2;
            c.block_tree_depth = 40;
            c.hardforks.frontier.number_of_ingress_proofs_total = 1;
            c.hardforks.frontier.number_of_ingress_proofs_from_assignees = 1;
            if tight_window {
                c.block_migration_depth = 2;
                c.mempool.tx_anchor_expiry_depth = 5;
                c.mempool.ingress_proof_anchor_expiry_depth = 5;
            }
        }
        let config = Config::new_with_random_peer_id(node_config);
        let local_address = config.irys_signer().address();
        inner.config = config.clone();
        inner.ingress_address = local_address;

        let data_root = DataRoot(H256::random());
        let data_size = 64;
        let txid = H256::random();
        let chunk_count = config.data_tree_geometry().chunk_count(data_size)?;
        let snapshot = staked_submit_snapshot(local_address, &[]);

        let mut genesis = new_mock_signed_header();
        genesis.height = 0;
        genesis.test_sign();
        let mut hashes = vec![genesis.block_hash];
        let mut block_tree = BlockTree::new(&genesis, config.consensus.clone());
        block_tree
            .blocks
            .get_mut(&genesis.block_hash)
            .unwrap()
            .epoch_snapshot = Arc::clone(&snapshot);
        let (mut parent_hash, mut parent_diff, mut parent_chunks) =
            (genesis.block_hash, genesis.cumulative_diff, 0_u64);
        for height in 1..=tip_height {
            let mut child = new_mock_signed_header();
            child.height = height;
            child.previous_block_hash = parent_hash;
            child.cumulative_diff = parent_diff + U256::from(1);
            let mut txs = irys_types::BlockTransactions::default();
            if height == tip_height {
                child.data_ledgers[DataLedger::Submit].tx_ids = H256List(vec![txid]);
                child.data_ledgers[DataLedger::Submit].total_chunks =
                    parent_chunks + u64::from(chunk_count);
                let mut submit_tx = DataTransactionHeader::default();
                submit_tx.id = txid;
                submit_tx.data_root = data_root;
                submit_tx.data_size = data_size;
                txs.data_txs.insert(DataLedger::Submit, vec![submit_tx]);
            } else {
                child.data_ledgers[DataLedger::Submit].total_chunks = parent_chunks;
            }
            child.test_sign();
            let sealed = Arc::new(SealedBlock::new_unchecked(Arc::new(child.clone()), txs));
            block_tree.add_common(
                child.block_hash,
                &sealed,
                Arc::new(CommitmentSnapshot::default()),
                Arc::clone(&snapshot),
                dummy_ema_snapshot(),
                ChainState::Onchain,
            )?;
            block_tree.mark_tip(&child.block_hash)?;
            parent_chunks = child.data_ledgers[DataLedger::Submit].total_chunks;
            parent_diff = child.cumulative_diff;
            parent_hash = child.block_hash;
            hashes.push(child.block_hash);
        }
        inner.block_tree_read_guard =
            BlockTreeReadGuard::new(Arc::new(std::sync::RwLock::new(block_tree)));
        inner.block_index_guard.read().truncate_to_height(0)?;
        for (h, hash) in hashes.iter().copied().enumerate() {
            let h = u64::try_from(h)?;
            if h > indexed_through {
                break;
            }
            push_block_index_item(&inner.block_index_guard, hash, h)?;
        }
        let offsets: Vec<u32> = (0..chunk_count).collect();
        let commitment = seed_cached_upload(
            &inner.irys_db,
            &config,
            txid,
            data_root,
            data_size,
            hashes[0],
            &offsets,
        )?;
        Ok((inner, receivers, commitment, hashes))
    }

    fn sign_upload_range_with_hooks(
        inner: &ChunkIngressServiceInner,
        data_commitment: DataCommitment,
        after_fold: impl FnOnce(),
        after_revalidation: impl FnOnce(),
    ) -> Result<(IngressProof, StoreOutcome), IngressProofGenerationError> {
        let cached = inner
            .irys_db
            .view_cache_eyre(|tx| Ok(tx.get::<CachedDataRoots>(data_commitment)?.expect("root")))
            .expect("read cached root");
        let target = ProofTarget {
            tx_id: cached.txid_set[0],
            data_commitment,
            data_root: cached.data_root,
            data_size: cached.data_size,
            chunk_start: 0,
            chunk_end: 2,
        };
        let ctx = ProofContext {
            block_tree: &inner.block_tree_read_guard,
            block_index: &inner.block_index_guard,
            db: &inner.irys_db,
            config: &inner.config,
        };
        let (copied_root, leaves) = prepare_upload_proof_material_for(
            ctx,
            &inner.storage_modules_guard,
            target,
            &inner.ingress_proof_generation_state,
        )?;
        let lease = inner
            .ingress_proof_generation_state
            .try_acquire(target.tx_id, data_commitment, 0, 2)
            .expect("generation lease");
        generate_and_store_upload_ingress_proof_for(
            ctx,
            &inner.storage_modules_guard,
            target,
            copied_root,
            leaves,
            &inner.service_senders.gossip_broadcast,
            lease,
            after_fold,
            after_revalidation,
        )
    }

    // -------------------------------------------------------------------------
    // 1. Readiness scheduler & pure gate/error/policy invariants
    // -------------------------------------------------------------------------

    #[tokio::test]
    async fn readiness_scheduling_deduplicates_and_skips_unstaked() -> eyre::Result<()> {
        let _hooks = HookResetGuard;
        let cache_row_reads = Arc::new(AtomicUsize::new(0));
        CACHE_ROW_READ_OBSERVER.with(|o| *o.borrow_mut() = Some(Arc::clone(&cache_row_reads)));

        // Confirmed txs sharing a commitment schedule one readiness check without inline cache reads.
        let tmp = tmp_dir("confirmed-readiness-scheduling");
        let (mut inner, _receivers, commitment) = hot_generation_promotion_fixture(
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
        inner
            .handle_message(ChunkIngressMessage::TryGenerateProofsForTxs(vec![
                (H256::random(), commitment),
                (H256::random(), commitment),
            ]))
            .await;
        assert_eq!(cache_row_reads.load(Ordering::Relaxed), 0);
        {
            let pending = inner
                .ingress_proof_readiness_scheduler
                .pending
                .lock()
                .unwrap();
            assert_eq!(pending.len(), 1);
            assert!(pending.contains(&commitment));
        }
        inner.ingress_proof_readiness_scheduler.shutdown();

        // Unstaked node returns before reading the cache row.
        let tmp2 = tmp_dir("unstaked-readiness-cache-read");
        let (unstaked, _) = test_ingress_inner(&tmp2, 8, 8);
        unstaked.try_generate_ingress_proof_for_root(readiness_test_commitment(0))?;
        assert_eq!(cache_row_reads.load(Ordering::Relaxed), 0);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ingress_proof_readiness_workers_check_every_commitment_with_bounded_concurrency() {
        const COMMITMENT_COUNT: usize = INGRESS_PROOF_READINESS_WORKERS + 3;
        let scheduler = IngressProofReadinessScheduler::new();
        let generation_state = IngressProofGenerationState::default();
        let (active, max_active) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let (started_tx, mut started_rx) = mpsc::unbounded_channel();
        let (finished_tx, mut finished_rx) = mpsc::unbounded_channel();
        let check: IngressProofReadinessCheck = Arc::new({
            let (active, max_active, gate) = (
                Arc::clone(&active),
                Arc::clone(&max_active),
                Arc::clone(&gate),
            );
            move |c| {
                let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                max_active.fetch_max(now, Ordering::SeqCst);
                started_tx.send(c).unwrap();
                let (open, wake) = &*gate;
                let mut g = open.lock().unwrap();
                while !*g {
                    g = wake.wait(g).unwrap();
                }
                active.fetch_sub(1, Ordering::SeqCst);
                finished_tx.send(c).unwrap();
            }
        });
        spawn_test_readiness_workers(&scheduler, &generation_state, &check);
        let release = Arc::clone(&gate);
        let _cleanup = ReadinessWorkerCleanup {
            scheduler: scheduler.clone(),
            release_workers: move || {
                *release.0.lock().unwrap() = true;
                release.1.notify_all();
            },
        };

        for i in 0..COMMITMENT_COUNT {
            scheduler
                .schedule(&generation_state, readiness_test_commitment(i))
                .await;
        }
        for _ in 0..INGRESS_PROOF_READINESS_WORKERS {
            started_rx.recv().await.unwrap();
        }
        tokio::task::yield_now().await;
        assert_eq!(
            active.load(Ordering::SeqCst),
            INGRESS_PROOF_READINESS_WORKERS
        );
        assert!(started_rx.try_recv().is_err());

        *gate.0.lock().unwrap() = true;
        gate.1.notify_all();
        let mut checked = BTreeSet::new();
        for _ in 0..COMMITMENT_COUNT {
            checked.insert(finished_rx.recv().await.unwrap());
        }
        assert_eq!(checked.len(), COMMITMENT_COUNT);
        assert_eq!(
            max_active.load(Ordering::SeqCst),
            INGRESS_PROOF_READINESS_WORKERS
        );
    }

    #[test]
    fn ingress_proof_readiness_change_during_check_runs_exactly_once_more() {
        let scheduler = IngressProofReadinessScheduler::new();
        let generation_state = IngressProofGenerationState::default();
        let commitment = readiness_test_commitment(0);
        let invocations = Arc::new(AtomicUsize::new(0));
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let check: IngressProofReadinessCheck = Arc::new({
            let (invocations, release_rx) = (Arc::clone(&invocations), Arc::clone(&release_rx));
            move |_| {
                if invocations.fetch_add(1, Ordering::SeqCst) == 0 {
                    started_tx.send(()).unwrap();
                    release_rx.lock().unwrap().recv().unwrap();
                }
            }
        });
        let thread_state = generation_state.clone();
        let worker = std::thread::spawn(move || {
            run_ingress_proof_readiness_check_loop(&scheduler, &thread_state, commitment, &check);
        });
        started_rx.recv().unwrap();
        for _ in 0..8 {
            assert!(generation_state.record_pending_root_check_if_active(commitment));
        }
        release_tx.send(()).unwrap();
        worker.join().unwrap();
        assert_eq!(invocations.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ingress_proof_readiness_overflow_waits_until_a_worker_frees_capacity() {
        let scheduler = IngressProofReadinessScheduler::new();
        let generation_state = IngressProofGenerationState::default();
        let permits = Arc::new((Mutex::new(0_usize), std::sync::Condvar::new()));
        let (started_tx, mut started_rx) = mpsc::unbounded_channel();
        let check: IngressProofReadinessCheck = Arc::new({
            let permits = Arc::clone(&permits);
            move |c| {
                started_tx.send(c).unwrap();
                let mut avail = permits.0.lock().unwrap();
                while *avail == 0 {
                    avail = permits.1.wait(avail).unwrap();
                }
                *avail -= 1;
            }
        });
        spawn_test_readiness_workers(&scheduler, &generation_state, &check);
        let release = Arc::clone(&permits);
        let _cleanup = ReadinessWorkerCleanup {
            scheduler: scheduler.clone(),
            release_workers: move || {
                *release.0.lock().unwrap() += INGRESS_PROOF_READINESS_WORKERS;
                release.1.notify_all();
            },
        };

        for i in 0..INGRESS_PROOF_READINESS_WORKERS {
            scheduler
                .schedule(&generation_state, readiness_test_commitment(i))
                .await;
        }
        for _ in 0..INGRESS_PROOF_READINESS_WORKERS {
            started_rx.recv().await.unwrap();
        }
        for i in INGRESS_PROOF_READINESS_WORKERS
            ..INGRESS_PROOF_READINESS_WORKERS + INGRESS_PROOF_READINESS_PENDING_CAPACITY
        {
            scheduler
                .schedule(&generation_state, readiness_test_commitment(i))
                .await;
        }
        let overflow = scheduler.schedule(
            &generation_state,
            readiness_test_commitment(
                INGRESS_PROOF_READINESS_WORKERS + INGRESS_PROOF_READINESS_PENDING_CAPACITY,
            ),
        );
        tokio::pin!(overflow);
        assert!(futures::poll!(&mut overflow).is_pending());
        *permits.0.lock().unwrap() += 1;
        permits.1.notify_one();
        overflow.await;
    }

    #[test]
    fn ingress_gate_error_classification_and_admission_policies() {
        let cdr = |block_set, txid_set, expiry_height| CachedDataRoot {
            data_size: 64,
            txid_set,
            block_set,
            expiry_height,
            cached_at: UnixTimestamp::from_secs(0),
            data_root: Default::default(),
        };
        assert!(!should_skip_ingress_proof_generation(&cdr(
            vec![H256::random()],
            vec![H256::random()],
            None,
        )));
        assert!(should_skip_ingress_proof_generation(&cdr(
            vec![],
            vec![H256::random()],
            Some(100),
        )));

        assert!(should_schedule_pending_drain_after_park(Ok(true)));
        assert!(!should_schedule_pending_drain_after_park(Ok(false)));
        assert!(!should_schedule_pending_drain_after_park(Err(())));

        let db_err = ChunkIngressError::Critical(CriticalChunkIngressError::DatabaseError);
        let overloaded = ChunkIngressError::Advisory(AdvisoryChunkIngressError::Overloaded);
        assert!(should_restore_pending_chunk_on_drain_error(&db_err, false));
        assert!(!should_restore_pending_chunk_on_drain_error(&db_err, true));
        assert!(should_restore_pending_chunk_on_drain_error(
            &overloaded,
            false
        ));
        assert!(!should_restore_pending_chunk_on_drain_error(
            &overloaded,
            true
        ));
        assert!(!should_restore_pending_chunk_on_drain_error(
            &ChunkIngressError::Critical(CriticalChunkIngressError::Other("sm".into())),
            true,
        ));
        for err in [
            ChunkIngressError::Critical(CriticalChunkIngressError::InvalidProof),
            ChunkIngressError::Critical(CriticalChunkIngressError::InvalidChunkSize),
            ChunkIngressError::Critical(CriticalChunkIngressError::InvalidDataSize),
            ChunkIngressError::Critical(CriticalChunkIngressError::InvalidOffset("offset".into())),
            ChunkIngressError::Advisory(AdvisoryChunkIngressError::PreHeaderOversizedBytes),
            ChunkIngressError::Advisory(AdvisoryChunkIngressError::PreHeaderOversizedDataPath),
            ChunkIngressError::Advisory(AdvisoryChunkIngressError::PreHeaderMalformedDataPath),
            ChunkIngressError::Advisory(AdvisoryChunkIngressError::PreHeaderOffsetExceedsCap),
            ChunkIngressError::Advisory(AdvisoryChunkIngressError::PreHeaderInvalidOffset(
                "o".into(),
            )),
        ] {
            assert!(
                !should_restore_pending_chunk_on_drain_error(&err, false),
                "{err:?}"
            );
        }

        for failure in [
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
        ] {
            let err = ChunkIngressError::Critical(ingest_error_for_verify_failure(failure));
            assert!(is_permanent_chunk_reject(&err));
            assert!(ingress_error_is_invalid_peer_data(&err));
        }

        assert_eq!(
            broadcast_mode_for_admission(false),
            ChunkBroadcastMode::Announce
        );
        assert_eq!(broadcast_mode_for_admission(true), ChunkBroadcastMode::Push);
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

    // -------------------------------------------------------------------------
    // 2. Data tree commitment & size-binding invariants (#1904/#1947/#1949)
    // -------------------------------------------------------------------------

    #[tokio::test]
    async fn unconfirmed_size_chunks_park_under_own_commitment_and_evict_independently()
    -> eyre::Result<()> {
        let data: Vec<u8> = (0..96_u8).collect();
        let (data_root, proofs) = data_tree_with_proofs(&data)?;
        let last_chunk = UnpackedChunk {
            data_root: DataRoot(data_root),
            data_size: 96,
            data_path: proofs[2].clone().into(),
            bytes: data[64..96].to_vec().into(),
            tx_offset: TxChunkOffset::from(2),
        };
        let (short_key, long_key) = (size_key(data_root, 64), size_key(data_root, 96));

        // 1. Parks under its own commitment when only a 64-byte header exists; 96-byte header drains it.
        {
            let tmp = tmp_dir("ingress-own-commitment");
            let (mut inner, _) = test_ingress_inner(&tmp, 8, 8);
            inner.with_writer();
            insert_cached_data_root(&inner.irys_db, data_root, 64);
            inner.send(last_chunk.clone()).await?;
            assert!(inner.parked_chunk(long_key, 2).await.is_some());
            assert!(inner.pending_chunks.read().await.get(&short_key).is_none());

            insert_cached_data_root(&inner.irys_db, data_root, 96);
            inner.process_pending_chunks_for_root(long_key).await;
            assert!(inner.pending_chunks.read().await.get(&long_key).is_none());
            assert_eq!(
                inner.cached_bytes(long_key, 2)?,
                Some(last_chunk.bytes.clone())
            );
            assert!(inner.cached_bytes(short_key, 2)?.is_none());
        }

        // 2. Unknown-size parked chunk is evicted cleanly once the pending-entry cap fills.
        {
            let tmp = tmp_dir("ingress-unknown-size");
            let (inner, _) = test_ingress_inner(&tmp, 8, 8);
            insert_cached_data_root(&inner.irys_db, data_root, 64);
            inner.send(last_chunk.clone()).await?;
            assert!(inner.parked_chunk(long_key, 2).await.is_some());
            assert!(inner.pending_chunks.read().await.get(&short_key).is_none());
            for other in 1..=PENDING_ENTRY_CAP as u8 {
                for c in valid_chunks(other, 2).1 {
                    inner.send(c).await?;
                }
            }
            assert!(inner.pending_chunks.read().await.get(&long_key).is_none());
        }

        // 3. Another size of the same root neither evicts nor shares a full sibling's cap.
        {
            let tmp = tmp_dir("ingress-claim-cap");
            let (inner, _) = test_ingress_inner(&tmp, 2, 2);
            let incoming = valid_chunk_with(CLAIMED_DATA_SIZE as usize, 2, 0x22);
            let root = incoming.data_root.0;
            insert_cached_data_root(&inner.irys_db, root, 10);
            {
                let mut pending = inner.pending_chunks.write().await;
                for offset in 0..2_u32 {
                    pending.park(chunk_with(root, offset, offset as u8, 20));
                }
            }
            inner.send(incoming).await?;
            let pending = inner.pending_chunks.read().await;
            assert_eq!(pending.get(&size_key(root, 20)).unwrap().len(), 2);
            let claim = pending.get(&claim_key(root)).unwrap();
            assert_eq!(claim.len(), 1);
            assert!(claim.peek(&TxChunkOffset::from(2)).is_some());
        }
        Ok(())
    }

    #[tokio::test]
    async fn data_tree_commitment_rejects_wrong_length_other_size_and_forged_prefix()
    -> eyre::Result<()> {
        // 1. Wrong-length last chunk (9 bytes instead of 8 for 40-byte upload) is a peer fault.
        {
            let tmp = tmp_dir("ingress-wrong-length");
            let (inner, _) = test_ingress_inner(&tmp, 8, 8);
            let data: Vec<u8> = (0..40_u8).collect();
            let (data_root, proofs) = data_tree_with_proofs(&data)?;
            insert_cached_data_root(&inner.irys_db, data_root, 40);
            let mut nine = data[32..40].to_vec();
            nine.push(0);
            let chunk = UnpackedChunk {
                data_root: DataRoot(data_root),
                data_size: 40,
                data_path: proofs[1].clone().into(),
                bytes: nine.into(),
                tx_offset: TxChunkOffset::from(1),
            };
            let err = inner.send(chunk.clone()).await.unwrap_err();
            assert!(matches!(
                err,
                ChunkIngressError::Critical(CriticalChunkIngressError::InvalidChunkSize)
            ));
            assert!(ingress_error_is_invalid_peer_data(&err));
            assert!(!should_restore_pending_chunk_on_drain_error(&err, false));
            assert!(!inner.has_recent_valid(&chunk).await);
        }

        // 2. Two headers share a 96-byte tree root (sizes 64 and 96): only 96 completes.
        let data: Vec<u8> = (0..96_u8).collect();
        let (data_root, proofs) = data_tree_with_proofs(&data)?;
        let chunk_of = |data_size: u64, idx: u32| UnpackedChunk {
            data_root: DataRoot(data_root),
            data_size,
            data_path: proofs[idx as usize].clone().into(),
            bytes: data[idx as usize * 32..(idx as usize + 1) * 32]
                .to_vec()
                .into(),
            tx_offset: TxChunkOffset::from(idx),
        };
        {
            let tmp = tmp_dir("ingress-same-root-two-sizes");
            let (mut inner, _) = test_ingress_inner(&tmp, 8, 8);
            inner.with_writer();
            insert_cached_data_root(&inner.irys_db, data_root, 64);
            insert_cached_data_root(&inner.irys_db, data_root, 96);
            for (size, idx) in [(96, 2), (64, 1), (96, 0), (64, 0), (96, 1)] {
                let res = inner.send(chunk_of(size, idx)).await;
                if size == 96 {
                    res?;
                } else {
                    let err = res.unwrap_err();
                    assert!(matches!(
                        err,
                        ChunkIngressError::Critical(CriticalChunkIngressError::InvalidProof)
                    ));
                    assert!(ingress_error_is_invalid_peer_data(&err));
                }
            }
            for idx in 0..3_u32 {
                assert_eq!(
                    inner.cached_bytes(size_key(data_root, 96), idx)?,
                    Some(chunk_of(96, idx).bytes)
                );
            }
            for idx in 0..2_u32 {
                assert!(inner.cached_bytes(size_key(data_root, 64), idx)?.is_none());
            }
        }

        // 3. Prefix header (64 bytes of a 96-byte tree) rejects honest proofs & forged chunk-2 proof.
        {
            const PREFIX: u64 = 64;
            let tmp = tmp_dir("ingress-prefix-header");
            let (mut inner, _) = test_ingress_inner(&tmp, 8, 8);
            inner.with_writer();
            insert_cached_data_root(&inner.irys_db, data_root, PREFIX);
            for idx in 0..3_u32 {
                let err = inner.send(chunk_of(PREFIX, idx)).await.unwrap_err();
                assert!(ingress_error_is_invalid_peer_data(&err));
            }
            let mut forged = proofs[2].clone();
            assert_eq!(&forged[..4], &2_u32.to_be_bytes());
            forged[..4].copy_from_slice(&1_u32.to_be_bytes());
            let err = inner
                .send(UnpackedChunk {
                    data_root: DataRoot(data_root),
                    data_size: PREFIX,
                    data_path: forged.into(),
                    bytes: data[64..96].to_vec().into(),
                    tx_offset: TxChunkOffset::from(1),
                })
                .await
                .unwrap_err();
            assert!(ingress_error_is_invalid_peer_data(&err));

            let commitment = size_key(data_root, PREFIX);
            let addr = inner.config.irys_signer().address();
            inner.irys_db.view_cache_eyre(|tx| {
                assert!(
                    complete_ingress_chunk_roots(tx.inner(), commitment, addr, PREFIX, 32)?
                        .is_none()
                );
                assert!(ingress_proofs_by_tx_signer(tx, H256::zero(), addr)?.is_empty());
                Ok(())
            })?;
        }
        Ok(())
    }

    // -------------------------------------------------------------------------
    // 3. No-cache-row storage placement paths, replay & fault isolation
    // -------------------------------------------------------------------------

    #[tokio::test]
    async fn fetched_chunk_without_cache_row_placement_matrix() -> eyre::Result<()> {
        let _hooks = HookResetGuard;

        // 1. Valid placement & no cache row -> lands in module only (no cache/gossip/recent/park).
        {
            let tmp = tmp_dir("ingress-placement-no-row");
            let (mut inner, mut receivers) = test_ingress_inner(&tmp, 8, 8);
            let (sm, _, data_root, _, chunk) = place_upload_without_cache_row(&mut inner)?;
            let commitment = size_key(data_root, 64);

            inner.fetch(chunk.clone()).await?;
            assert_eq!(
                sm.get_chunk_type(&PartitionChunkOffset::from(1)),
                Some(ChunkType::Data)
            );
            sm.force_sync_pending_chunks()?;
            let stored = sm.read_chunks(partition_chunk_offset_ii!(1, 1))?;
            let (packed, kind) = stored.get(&PartitionChunkOffset::from(1)).unwrap();
            assert_eq!(
                (*kind, packed.as_slice()),
                (ChunkType::Data, chunk.bytes.0.as_slice())
            );
            assert_eq!(
                sm.get_chunk_type(&PartitionChunkOffset::from(0)),
                Some(ChunkType::Entropy)
            );
            assert!(inner.pending_chunks.read().await.get(&commitment).is_none());
            assert_no_cache_state(&inner, commitment);
            assert!(receivers.gossip_broadcast.try_recv().is_err());
            assert!(!inner.has_recent_valid(&chunk).await);
        }

        // 2. Bad data path -> InvalidProof and leaves entropy untouched.
        {
            let tmp = tmp_dir("ingress-fetched-bad-path");
            let (mut inner, _) = test_ingress_inner(&tmp, 8, 8);
            let (sm, _, _, _, mut chunk) = place_upload_without_cache_row(&mut inner)?;
            chunk.data_path.0[0] ^= 1;
            let err = inner.fetch(chunk).await.unwrap_err();
            assert!(matches!(
                err,
                ChunkIngressError::Critical(CriticalChunkIngressError::InvalidProof)
            ));
            assert_eq!(
                sm.get_chunk_type(&PartitionChunkOffset::from(1)),
                Some(ChunkType::Entropy)
            );
        }

        // 3. No cache row & no placement -> typed NoLocalPlacement and does not park.
        {
            let tmp = tmp_dir("ingress-fetched-no-placement");
            let (mut inner, _) = test_ingress_inner(&tmp, 8, 8);
            let (sm, ..) = place_upload_without_cache_row(&mut inner)?;
            let chunk = valid_chunk_with(96, 1, 0xF3);
            let commitment = chunk.data_commitment(&irys_types::data_tree::Geometry::TESTING);
            let err = inner.fetch(chunk).await.unwrap_err();
            assert!(matches!(
                err,
                ChunkIngressError::Advisory(AdvisoryChunkIngressError::NoLocalPlacement)
            ));
            assert!(inner.pending_chunks.read().await.get(&commitment).is_none());
            assert_eq!(
                sm.get_chunk_type(&PartitionChunkOffset::from(1)),
                Some(ChunkType::Entropy)
            );
        }

        // 4. Placement read failure on fetched chunk -> DatabaseError (non-peer-fault, non-Overloaded, no park).
        {
            let tmp = tmp_dir("ingress-fetched-read-fails");
            let (mut inner, _) = test_ingress_inner(&tmp, 8, 8);
            let (sm, _, data_root, _, chunk) = place_upload_without_cache_row(&mut inner)?;
            let commitment = size_key(data_root, 64);
            PLACEMENT_READ_FAULT_MODULES.with(|f| *f.borrow_mut() = vec![sm.id]);
            let err = inner.fetch(chunk).await.unwrap_err();
            PLACEMENT_READ_FAULT_MODULES.with(|f| f.borrow_mut().clear());
            assert!(matches!(
                err,
                ChunkIngressError::Critical(CriticalChunkIngressError::DatabaseError)
            ));
            assert!(!ingress_error_is_invalid_peer_data(&err));
            assert!(inner.pending_chunks.read().await.get(&commitment).is_none());
        }
        Ok(())
    }

    #[tokio::test]
    async fn sent_placed_chunk_park_drain_and_reupload_lifecycle() -> eyre::Result<()> {
        // 1. Sent placed chunk -> later header + resend caches body & writes ingress leaf.
        {
            let tmp = tmp_dir("ingress-placement-then-header");
            let (mut inner, _) = test_ingress_inner(&tmp, 8, 8);
            inner.with_writer();
            let (_, _, data_root, _, chunk) = place_upload_without_cache_row(&mut inner)?;
            let commitment = size_key(data_root, 64);
            inner.send(chunk.clone()).await?;
            assert_no_cache_state(&inner, commitment);

            insert_cached_data_root(&inner.irys_db, data_root, 64);
            inner.send(chunk.clone()).await?;
            assert_eq!(
                inner.cached_bytes(commitment, 1)?,
                Some(chunk.bytes.clone())
            );
            let addr = inner.config.irys_signer().address();
            assert_eq!(
                inner.irys_db.view_cache_eyre(|tx| ingress_leaf_count(
                    tx.inner(),
                    commitment,
                    addr
                ))?,
                1
            );
        }

        // 2. Sent placed chunk parks; drain without header restores it; header drains & caches;
        //    after prune, repeat send parks again and second header drains & writes leaf again.
        {
            let tmp = tmp_dir("ingress-placement-park-drain-repark");
            let (mut inner, _) = test_ingress_inner(&tmp, 8, 8);
            inner.with_writer();
            let (sm, _, data_root, _, chunk) = place_upload_without_cache_row(&mut inner)?;
            let commitment = size_key(data_root, 64);
            let addr = inner.config.irys_signer().address();

            inner.send(chunk.clone()).await?;
            assert_eq!(
                sm.get_chunk_type(&PartitionChunkOffset::from(1)),
                Some(ChunkType::Data)
            );
            assert_eq!(inner.parked_chunk(commitment, 1).await, Some(chunk.clone()));
            assert_no_cache_state(&inner, commitment);

            // Draining before header arrives must restore the sent chunk.
            inner.process_pending_chunks_for_root(commitment).await;
            assert_eq!(inner.parked_chunk(commitment, 1).await, Some(chunk.clone()));

            // First header drains into cache and writes ingress leaf.
            insert_cached_data_root(&inner.irys_db, data_root, 64);
            inner.process_pending_chunks_for_root(commitment).await;
            assert!(inner.pending_chunks.read().await.get(&commitment).is_none());
            assert_eq!(
                inner.cached_bytes(commitment, 1)?,
                Some(chunk.bytes.clone())
            );
            assert_eq!(
                inner.irys_db.view_cache_eyre(|tx| ingress_leaf_count(
                    tx.inner(),
                    commitment,
                    addr
                ))?,
                1
            );

            // Prune cache row; re-sending before second header parks again and drains again.
            prune_cache_row(&inner, commitment)?;
            assert_no_cache_state(&inner, commitment);
            inner.send(chunk.clone()).await?;
            assert!(inner.parked_chunk(commitment, 1).await.is_some());

            insert_cached_data_root(&inner.irys_db, data_root, 64);
            inner.process_pending_chunks_for_root(commitment).await;
            assert!(inner.pending_chunks.read().await.get(&commitment).is_none());
            assert_eq!(
                inner.cached_bytes(commitment, 1)?,
                Some(chunk.bytes.clone())
            );
            assert_eq!(
                inner.irys_db.view_cache_eyre(|tx| ingress_leaf_count(
                    tx.inner(),
                    commitment,
                    addr
                ))?,
                1
            );
        }
        Ok(())
    }

    #[tokio::test]
    #[tracing_test::traced_test]
    async fn cache_row_duplicate_and_header_first_reupload_after_prune() -> eyre::Result<()> {
        let tmp = tmp_dir("ingress-row-dup-and-reupload");
        let (mut inner, mut receivers) = test_ingress_inner(&tmp, 8, 8);
        inner.with_writer();
        let data: Vec<u8> = (0..64_u8).collect();
        let (data_root, proofs) = data_tree_with_proofs(&data)?;
        let commitment = size_key(data_root, 64);
        let chunk = chunk_1_of_64(&data, data_root, &proofs);
        let addr = inner.config.irys_signer().address();

        // First send under cache row gossips; second send hits recent-duplicate exit.
        insert_cached_data_root(&inner.irys_db, data_root, 64);
        inner.send(chunk.clone()).await?;
        assert!(receivers.gossip_broadcast.try_recv().is_ok());
        assert!(!logs_contain("already processed recently"));

        inner.send(chunk.clone()).await?;
        assert!(receivers.gossip_broadcast.try_recv().is_err());
        assert!(logs_contain("already processed recently"));

        // Prune leaves recent_valid_chunks key behind; second header-first upload still caches & gossips.
        prune_cache_row(&inner, commitment)?;
        assert_no_cache_state(&inner, commitment);
        assert!(inner.has_recent_valid(&chunk).await);

        insert_cached_data_root(&inner.irys_db, data_root, 64);
        inner.send(chunk.clone()).await?;
        assert!(receivers.gossip_broadcast.try_recv().is_ok());
        assert_eq!(
            inner.cached_bytes(commitment, 1)?,
            Some(chunk.bytes.clone())
        );
        assert_eq!(
            inner
                .irys_db
                .view_cache_eyre(|tx| ingress_leaf_count(tx.inner(), commitment, addr))?,
            1
        );
        Ok(())
    }

    #[tokio::test]
    async fn stale_recent_key_does_not_ack_a_concurrent_copy_before_module_writes()
    -> eyre::Result<()> {
        let _hooks = HookResetGuard;
        let tmp = tmp_dir("ingress-stale-key-concurrent");
        let (mut inner, mut receivers) = test_ingress_inner(&tmp, 8, 8);
        inner.with_writer();
        let (_, _, data_root, _, chunk) = place_upload_without_cache_row(&mut inner)?;
        let chunk_key = chunk.chunk_key(&inner.config.data_tree_geometry());
        insert_cached_data_root(&inner.irys_db, data_root, 64);
        inner.recent_valid_chunks.write().await.put(chunk_key, ());

        let attempts = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(tokio::sync::Barrier::new(3));
        MODULE_WRITE_OBSERVER.with(|o| *o.borrow_mut() = Some(Arc::clone(&attempts)));
        MODULE_WRITE_BARRIER.with(|b| *b.borrow_mut() = Some(Arc::clone(&barrier)));

        let inner = Arc::new(inner);
        let first = tokio::spawn({
            let (inner, chunk) = (Arc::clone(&inner), chunk.clone());
            async move { inner.send(chunk).await }
        });
        wait_for_module_write_attempts(&attempts, 1).await;
        assert!(!inner.has_recent_valid(&chunk).await);

        let second = tokio::spawn({
            let inner = Arc::clone(&inner);
            async move { inner.send(chunk).await }
        });
        wait_for_module_write_attempts(&attempts, 2).await;
        assert!(!second.is_finished());

        barrier.wait().await;
        first.await.expect("first task")?;
        second.await.expect("second task")?;
        assert!(receivers.gossip_broadcast.try_recv().is_ok());
        assert!(receivers.gossip_broadcast.try_recv().is_err());
        Ok(())
    }

    #[tokio::test]
    async fn placed_chunk_replay_shortcut_cap_safety_and_dedup() -> eyre::Result<()> {
        let _hooks = HookResetGuard;

        // 1. Replay skips placement read & park (even while a drain holds full cap).
        {
            let tmp = tmp_dir("ingress-placement-replay");
            let (mut inner, _) = test_ingress_inner(&tmp, 8, 8);
            let (sm, _, data_root, _, chunk) = place_upload_without_cache_row(&mut inner)?;
            let commitment = size_key(data_root, 64);
            inner.send(chunk.clone()).await?;
            assert!(inner.parked_chunk(commitment, 1).await.is_some());
            let _drain = inner.pending_chunks.read().await.begin_drain(commitment, 8);
            PLACEMENT_READ_FAULT_MODULES.with(|f| *f.borrow_mut() = vec![sm.id]);
            inner.send(chunk).await?;
            PLACEMENT_READ_FAULT_MODULES.with(|f| f.borrow_mut().clear());
        }

        // 2. Placed chunk past pending cap still stores and replays without rescanning/rewriting.
        {
            let tmp = tmp_dir("ingress-placement-cap-replay");
            let (mut inner, _) = test_ingress_inner(&tmp, 1, 1);
            let (sm, data, data_root, proofs, chunk) = place_upload_without_cache_row(&mut inner)?;
            let commitment = size_key(data_root, 64);
            inner.pending_chunks.write().await.park(UnpackedChunk {
                data_root: DataRoot(data_root),
                data_size: 64,
                data_path: proofs[0].clone().into(),
                bytes: data[0..32].to_vec().into(),
                tx_offset: TxChunkOffset::from(0),
            });
            let (reads, writes) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
            PLACEMENT_READ_OBSERVER.with(|o| *o.borrow_mut() = Some(Arc::clone(&reads)));
            MODULE_WRITE_OBSERVER.with(|o| *o.borrow_mut() = Some(Arc::clone(&writes)));
            inner.send(chunk.clone()).await?;
            inner.send(chunk.clone()).await?;
            PLACEMENT_READ_OBSERVER.with(|o| *o.borrow_mut() = None);
            MODULE_WRITE_OBSERVER.with(|o| *o.borrow_mut() = None);
            assert_eq!(
                sm.get_chunk_type(&PartitionChunkOffset::from(1)),
                Some(ChunkType::Data)
            );
            assert!(inner.has_recent_placed(&chunk).await);
            assert_eq!(
                (
                    reads.load(Ordering::Relaxed),
                    writes.load(Ordering::Relaxed)
                ),
                (1, 1)
            );
            assert_eq!(
                inner
                    .pending_chunks
                    .read()
                    .await
                    .get(&commitment)
                    .unwrap()
                    .len(),
                1
            );
        }

        // 3. Junk under stored placement key is verified & rejected before any index read;
        //    replay keeps first parked body; already-stored replay does not increment ingest count.
        {
            let tmp = tmp_dir("ingress-placement-junk-and-dedup");
            let (mut inner, _) = test_ingress_inner(&tmp, 8, 8);
            let (sm, _, data_root, _, honest) = place_upload_without_cache_row(&mut inner)?;
            let commitment = size_key(data_root, 64);
            let chunk_key = honest.chunk_key(&inner.config.data_tree_geometry());
            inner.send(honest.clone()).await?;
            assert!(inner.has_recent_placed(&honest).await);

            let mut junk = honest.clone();
            junk.bytes = vec![0xEE; 32].into();
            let reads_before = irys_domain::index_reads_for_test();
            inner.send(junk).await.unwrap_err();
            assert_eq!(irys_domain::index_reads_for_test(), reads_before);
            assert_eq!(
                inner.parked_chunk(commitment, 1).await,
                Some(honest.clone())
            );

            // Direct put on pending map cannot overwrite honest parked body; replay keeps honest.
            inner.pending_chunks.write().await.park(UnpackedChunk {
                bytes: vec![0xEE].into(),
                ..honest.clone()
            });
            assert_eq!(
                inner.parked_chunk(commitment, 1).await,
                Some(honest.clone())
            );
            inner.send(honest.clone()).await?;
            assert_eq!(
                inner.parked_chunk(commitment, 1).await,
                Some(honest.clone())
            );

            // Durable placement with replay key dropped succeeds without counting another ingest.
            sm.force_sync_pending_chunks()?;
            assert!(sm.is_data_chunk_durable_at(PartitionChunkOffset::from(1)));
            assert!(!sm.has_in_flight_index_for(&honest));
            inner.recent_placed_chunks.write().await.pop(&chunk_key);
            let ingested = Arc::new(AtomicU64::new(0));
            CHUNK_INGESTED_OBSERVER
                .scope(Arc::clone(&ingested), inner.send(honest.clone()))
                .await?;
            assert_eq!(ingested.load(Ordering::Relaxed), 0);
            assert!(inner.has_recent_placed(&honest).await);
        }
        Ok(())
    }

    #[tokio::test]
    async fn placement_lookup_faults_overload_and_pre_read_verification() -> eyre::Result<()> {
        let _hooks = HookResetGuard;

        // 1. Placement read skips capacity & failing modules; fails only if all data modules fail.
        {
            let tmp = tmp_dir("ingress-placement-module-fails");
            let (mut inner, _) = test_ingress_inner(&tmp, 8, 8);
            let (placed, _, data_root, _, _) = place_upload_without_cache_row(&mut inner)?;
            let commitment = size_key(data_root, 64);
            let failing = make_module(
                &inner.config,
                1,
                Some(DataLedger::Submit.into()),
                Some(1),
                "hdd1",
                false,
            )?;
            let capacity = make_module(&inner.config, 2, None, None, "hdd2", false)?;
            inner.set_modules(vec![
                Arc::clone(&capacity),
                Arc::clone(&failing),
                Arc::clone(&placed),
            ]);

            let reads = Arc::new(AtomicUsize::new(0));
            PLACEMENT_READ_OBSERVER.with(|o| *o.borrow_mut() = Some(Arc::clone(&reads)));
            PLACEMENT_READ_FAULT_MODULES.with(|f| *f.borrow_mut() = vec![capacity.id, failing.id]);
            assert!(inner.has_storage_placement(commitment).await?);
            assert_eq!(reads.load(Ordering::Relaxed), 2);
            PLACEMENT_READ_OBSERVER.with(|o| *o.borrow_mut() = None);
            PLACEMENT_READ_FAULT_MODULES.with(|f| *f.borrow_mut() = vec![failing.id, placed.id]);
            assert!(inner.has_storage_placement(commitment).await.is_err());
            PLACEMENT_READ_FAULT_MODULES.with(|f| f.borrow_mut().clear());
        }

        // 2. Failed placement read parks sent chunk; paused writes -> Overloaded; forged chunk
        //    rejected before placement read; unplaced valid chunk parks.
        {
            let tmp = tmp_dir("ingress-placement-faults-and-overload");
            let (mut inner, mut receivers) = test_ingress_inner(&tmp, 8, 8);
            let (sm, _, data_root, _, chunk) = place_upload_without_cache_row(&mut inner)?;
            let commitment = size_key(data_root, 64);

            // Forged chunk fails verification BEFORE reading placements.
            let mut forged = chunk.clone();
            forged.bytes.0[0] ^= 1;
            let reads = Arc::new(AtomicUsize::new(0));
            PLACEMENT_READ_OBSERVER.with(|o| *o.borrow_mut() = Some(Arc::clone(&reads)));
            let err = inner.send(forged).await.unwrap_err();
            PLACEMENT_READ_OBSERVER.with(|o| *o.borrow_mut() = None);
            assert_eq!(reads.load(Ordering::Relaxed), 0);
            assert!(matches!(
                err,
                ChunkIngressError::Critical(CriticalChunkIngressError::InvalidProof)
            ));
            assert!(ingress_error_is_invalid_peer_data(&err));
            assert!(inner.pending_chunks.read().await.get(&commitment).is_none());
            assert_no_cache_state(&inner, commitment);
            assert!(receivers.gossip_broadcast.try_recv().is_err());

            // Unplaced valid chunk parks without writing to module.
            let (_, other_chunks) = valid_chunks(0x39, 3);
            let other = other_chunks[1].clone();
            let other_commitment = other.data_commitment(&irys_types::data_tree::Geometry::TESTING);
            inner.send(other).await?;
            assert!(inner.parked_chunk(other_commitment, 1).await.is_some());
            assert_eq!(
                sm.get_chunk_type(&PartitionChunkOffset::from(1)),
                Some(ChunkType::Entropy)
            );

            // Placement read error parks sent chunk without writing.
            PLACEMENT_READ_FAULT_MODULES.with(|f| *f.borrow_mut() = vec![sm.id]);
            inner.send(chunk.clone()).await?;
            PLACEMENT_READ_FAULT_MODULES.with(|f| f.borrow_mut().clear());
            assert!(inner.parked_chunk(commitment, 1).await.is_some());
            assert_eq!(
                sm.get_chunk_type(&PartitionChunkOffset::from(1)),
                Some(ChunkType::Entropy)
            );

            // Paused writes -> Overloaded (not a peer fault).
            sm.pause_data_writes();
            let err = inner.send(chunk).await.unwrap_err();
            assert!(matches!(
                err,
                ChunkIngressError::Advisory(AdvisoryChunkIngressError::Overloaded)
            ));
            assert!(!ingress_error_is_invalid_peer_data(&err));
            assert_eq!(
                sm.get_chunk_type(&PartitionChunkOffset::from(1)),
                Some(ChunkType::Entropy)
            );
        }

        // 3. Uninitialized placement -> Overloaded, clears replay key, parks sent body.
        {
            let tmp = tmp_dir("ingress-placement-uninit");
            let (mut inner, _) = test_ingress_inner(&tmp, 8, 8);
            let data: Vec<u8> = (0..64_u8).collect();
            let (data_root, proofs) = data_tree_with_proofs(&data)?;
            let sm = unpacked_placed_module(&inner.config, 0, 0, "hdd0", data_root)?;
            inner.set_modules(vec![Arc::clone(&sm)]);
            let chunk = chunk_1_of_64(&data, data_root, &proofs);
            let commitment = chunk.data_commitment(&inner.config.data_tree_geometry());
            let err = inner.send(chunk.clone()).await.unwrap_err();
            assert!(matches!(
                err,
                ChunkIngressError::Advisory(AdvisoryChunkIngressError::Overloaded)
            ));
            assert_eq!(inner.parked_chunk(commitment, 1).await, Some(chunk.clone()));
            assert!(!inner.has_recent_placed(&chunk).await);
            assert_eq!(
                sm.get_chunk_type(&PartitionChunkOffset::from(1)),
                Some(ChunkType::Uninitialized)
            );
        }
        Ok(())
    }

    // -------------------------------------------------------------------------
    // 4. Placement races, rollbacks, multi-replica, cross-partition & resets
    // -------------------------------------------------------------------------

    fn arm_rollback_between_modules(
        first: &Arc<StorageModule>,
        second: &Arc<StorageModule>,
        commitment: DataCommitment,
        rolled: &Arc<AtomicBool>,
    ) {
        let (first, second, rolled) = (Arc::clone(first), Arc::clone(second), Arc::clone(rolled));
        AFTER_MODULE_OBSERVATION.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                for m in [&first, &second] {
                    m.rollback_unassigned_range(
                        PartitionChunkOffset::from(0),
                        PartitionChunkOffset::from(4),
                        std::slice::from_ref(&commitment),
                    )
                    .expect("rollback");
                }
                rolled.store(true, Ordering::SeqCst);
            }));
        });
    }

    fn data_and_uninitialized_pair(
        inner: &mut ChunkIngressServiceInner,
    ) -> eyre::Result<(Arc<StorageModule>, Arc<StorageModule>, UnpackedChunk)> {
        let data: Vec<u8> = (0..64_u8).collect();
        let (data_root, proofs) = data_tree_with_proofs(&data)?;
        let stored = placed_module(&inner.config, 0, 0, "hdd0", data_root)?;
        let unpacked = unpacked_placed_module(&inner.config, 1, 0, "hdd1", data_root)?;
        let chunk = chunk_1_of_64(&data, data_root, &proofs);
        let offset = PartitionChunkOffset::from(1);
        assert!(stored.write_chunk(offset, chunk.bytes.0.clone(), ChunkType::Data));
        stored.force_sync_pending_chunks()?;
        assert_eq!(
            unpacked.get_chunk_type(&offset),
            Some(ChunkType::Uninitialized)
        );
        inner.set_modules(vec![Arc::clone(&stored), Arc::clone(&unpacked)]);
        Ok((stored, unpacked, chunk))
    }

    #[tokio::test]
    async fn placement_rollback_and_parked_module_invalidate_replay_key() -> eyre::Result<()> {
        let _hooks = HookResetGuard;

        // 1. Sent replay does not confirm a placement rolled back between modules.
        {
            let tmp = tmp_dir("ingress-torn-replay");
            let (mut inner, _) = test_ingress_inner(&tmp, 8, 8);
            let (stored, unpacked, chunk) = data_and_uninitialized_pair(&mut inner)?;
            let geo = inner.config.data_tree_geometry();
            inner
                .recent_placed_chunks
                .write()
                .await
                .put(chunk.chunk_key(&geo), ());
            let rolled = Arc::new(AtomicBool::new(false));
            arm_rollback_between_modules(&stored, &unpacked, chunk.data_commitment(&geo), &rolled);
            let _ = inner.send(chunk.clone()).await;
            AFTER_MODULE_OBSERVATION.with(|h| *h.borrow_mut() = None);
            assert!(rolled.load(Ordering::SeqCst));
            assert!(!inner.has_recent_placed(&chunk).await);
        }

        // 2. External fetch does not confirm a placement rolled back between modules.
        {
            let tmp = tmp_dir("ingress-torn-fetch");
            let (mut inner, _) = test_ingress_inner(&tmp, 8, 8);
            let (stored, unpacked, chunk) = data_and_uninitialized_pair(&mut inner)?;
            let geo = inner.config.data_tree_geometry();
            let rolled = Arc::new(AtomicBool::new(false));
            arm_rollback_between_modules(&stored, &unpacked, chunk.data_commitment(&geo), &rolled);
            let ingested = Arc::new(AtomicU64::new(0));
            let res = CHUNK_INGESTED_OBSERVER
                .scope(
                    Arc::clone(&ingested),
                    inner.handle_chunk_ingress_message(
                        chunk.clone(),
                        ChunkIngressSource::Fetched,
                        ChunkBroadcastMode::Announce,
                        ModuleWritePolicy::Await,
                    ),
                )
                .await;
            AFTER_MODULE_OBSERVATION.with(|h| *h.borrow_mut() = None);
            assert!(rolled.load(Ordering::SeqCst));
            assert!(
                res.is_err()
                    && ingested.load(Ordering::Relaxed) == 0
                    && !inner.has_recent_placed(&chunk).await
            );
        }

        // 3. Parking the only module drops the replay key and enforces the pending cap.
        {
            let tmp = tmp_dir("ingress-parked-replay");
            let (mut inner, _) = test_ingress_inner(&tmp, 1, 1);
            let (sm, data, _, proofs, chunk) = place_upload_without_cache_row(&mut inner)?;
            let commitment = chunk.data_commitment(&inner.config.data_tree_geometry());
            inner.send(chunk.clone()).await?;
            assert!(inner.has_recent_placed(&chunk).await);
            assert!(sm.park_assignment().is_some());
            {
                let mut pending = inner.pending_chunks.write().await;
                pending.get_mut(&commitment).unwrap().pop(&chunk.tx_offset);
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
            let err = inner.send(chunk.clone()).await.unwrap_err();
            assert!(matches!(
                err,
                ChunkIngressError::Advisory(AdvisoryChunkIngressError::PreHeaderOffsetExceedsCap)
            ));
            assert!(!inner.has_recent_placed(&chunk).await);
        }

        // 4. Identical resend after rollback + reindex + repack fills the repacked entropy offset.
        {
            let tmp = tmp_dir("ingress-exact-pending-repack");
            let (mut inner, _) = test_ingress_inner(&tmp, 8, 8);
            let (sm, _, data_root, _, chunk) = place_upload_without_cache_row(&mut inner)?;
            let commitment = chunk.data_commitment(&inner.config.data_tree_geometry());
            let offset = PartitionChunkOffset::from(1);
            inner.send(chunk.clone()).await?;
            assert_eq!(inner.parked_chunk(commitment, 1).await, Some(chunk.clone()));

            sm.rollback_unassigned_range(
                PartitionChunkOffset::from(0),
                PartitionChunkOffset::from(4),
                std::slice::from_ref(&commitment),
            )?;
            index_64b(&sm, data_root, 0, 1, &[5, 6, 7, 8])?;
            sm.pack_with_zeros();
            assert_eq!(sm.get_chunk_type(&offset), Some(ChunkType::Entropy));
            assert!(inner.has_recent_placed(&chunk).await);

            inner.send(chunk).await?;
            sm.force_sync_pending_chunks()?;
            assert_eq!(sm.get_chunk_type(&offset), Some(ChunkType::Data));
        }
        Ok(())
    }

    #[rstest::rstest]
    #[case::completed_between_modules(false)]
    #[case::in_progress_spanning_scan(true)]
    #[tokio::test]
    async fn mid_scan_registration_does_not_confirm_one_copy(
        #[case] in_progress: bool,
    ) -> eyre::Result<()> {
        let _hooks = HookResetGuard;
        let offset = PartitionChunkOffset::from(1);

        // Check both write policies (Await & Enqueue) plus read-only replay.
        for (writes, replay_mode) in [
            (ModuleWritePolicy::Await, false),
            (ModuleWritePolicy::Enqueue, false),
            (ModuleWritePolicy::Await, true),
        ] {
            let tmp = tmp_dir("ingress-mid-scan-reg");
            let (mut inner, _) = test_ingress_inner(&tmp, 8, 8);
            let data: Vec<u8> = (0..64_u8).collect();
            let (data_root, proofs) = data_tree_with_proofs(&data)?;
            let absent = assigned_module(&inner.config, 0, 0, "hdd0")?;
            let entropy = placed_module(&inner.config, 1, 0, "hdd1", data_root)?;
            inner.set_modules(vec![Arc::clone(&absent), Arc::clone(&entropy)]);
            let chunk = chunk_1_of_64(&data, data_root, &proofs);
            let geo = inner.config.data_tree_geometry();
            if replay_mode {
                inner
                    .recent_placed_chunks
                    .write()
                    .await
                    .put(chunk.chunk_key(&geo), ());
            }

            let mut reg_thread = None;
            let mut held_snapshot = None;
            if in_progress {
                absent.pause_next_registration_at(RegistrationPausePoint::DuringCommit);
                let reg_mod = Arc::clone(&absent);
                reg_thread = Some(std::thread::spawn(move || {
                    index_64b(&reg_mod, data_root, 0, 1, &[5, 6, 7, 8])
                }));
                assert!(absent.wait_for_registration_pause(Duration::from_secs(5)));
                let snap = absent.assignment_snapshot();
                assert!(snap.registration_in_progress());
                held_snapshot = Some(snap);
            }

            let (absent_hook, entropy_hook, bytes) = (
                Arc::clone(&absent),
                Arc::clone(&entropy),
                chunk.bytes.0.clone(),
            );
            AFTER_MODULE_OBSERVATION.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move || {
                    if in_progress {
                        absent_hook.pause_next_registration_at(
                            RegistrationPausePoint::AfterCommitBeforeFinish,
                        );
                        absent_hook.release_registration_pause();
                        assert!(absent_hook.wait_for_registration_pause(Duration::from_secs(5)));
                    } else {
                        index_64b(&absent_hook, data_root, 0, 1, &[5, 6, 7, 8]).unwrap();
                        assert_eq!(
                            absent_hook.get_chunk_type(&offset),
                            Some(ChunkType::Uninitialized)
                        );
                    }
                    if replay_mode {
                        assert!(entropy_hook.write_chunk(offset, bytes.clone(), ChunkType::Data));
                        entropy_hook.force_sync_pending_chunks().unwrap();
                    }
                }));
            });

            let err = inner
                .send_with(chunk.clone(), ChunkIngressSource::Sent, writes)
                .await
                .unwrap_err();
            AFTER_MODULE_OBSERVATION.with(|h| *h.borrow_mut() = None);
            if replay_mode {
                assert!(matches!(
                    err,
                    ChunkIngressError::Advisory(
                        AdvisoryChunkIngressError::PartialWrite
                            | AdvisoryChunkIngressError::Overloaded
                    )
                ));
            } else {
                assert!(matches!(
                    err,
                    ChunkIngressError::Advisory(AdvisoryChunkIngressError::PartialWrite)
                ));
            }
            assert!(!inner.has_recent_placed(&chunk).await);
            if let Some(snap) = held_snapshot {
                assert_eq!(absent.assignment_snapshot(), snap);
                absent.release_registration_pause();
                reg_thread.take().unwrap().join().unwrap()?;
                assert!(!absent.assignment_snapshot().registration_in_progress());
            }
            if !replay_mode {
                if writes == ModuleWritePolicy::Await {
                    assert_eq!(entropy.get_chunk_type(&offset), Some(ChunkType::Data));
                } else {
                    assert!(entropy.is_data_write_pending_at(offset));
                    entropy.force_sync_pending_chunks()?;
                }
            }

            absent.pack_with_zeros();
            inner
                .send_with(chunk.clone(), ChunkIngressSource::Sent, writes)
                .await?;
            absent.force_sync_pending_chunks()?;
            entropy.force_sync_pending_chunks()?;
            assert_eq!(absent.get_chunk_type(&offset), Some(ChunkType::Data));
            assert_eq!(entropy.get_chunk_type(&offset), Some(ChunkType::Data));
            if writes == ModuleWritePolicy::Await {
                assert!(inner.has_recent_placed(&chunk).await);
            }
        }
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn fetched_chunk_is_not_acked_when_another_commitment_reuses_the_offset()
    -> eyre::Result<()> {
        let _hooks = HookResetGuard;
        let tmp = tmp_dir("ingress-placement-generation");
        let (mut inner, _) = test_ingress_inner(&tmp, 8, 8);
        let data: Vec<u8> = (0..64_u8).collect();
        let (data_root, proofs) = data_tree_with_proofs(&data)?;
        let sm = unpacked_placed_module(&inner.config, 0, 0, "hdd0", data_root)?;
        inner.set_modules(vec![Arc::clone(&sm)]);
        let chunk = chunk_1_of_64(&data, data_root, &proofs);
        let geo = inner.config.data_tree_geometry();
        let x_commitment = chunk.data_commitment(&geo);
        let offset = PartitionChunkOffset::from(1);
        assert_eq!(
            sm.partition_offsets_for_commitment_chunk(x_commitment, chunk.tx_offset)?,
            Some(vec![offset])
        );

        let (y_root, _) = data_tree_with_proofs(&(64..128_u8).collect::<Vec<_>>())?;
        let replaced = Arc::new(AtomicBool::new(false));
        let replaced_hook = Arc::clone(&replaced);
        LOCAL_PLACEMENT_BEFORE_CHUNK_TYPE.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |module: &StorageModule| {
                module
                    .rollback_unassigned_range(
                        PartitionChunkOffset::from(0),
                        PartitionChunkOffset::from(4),
                        std::slice::from_ref(&x_commitment),
                    )
                    .unwrap();
                index_64b(module, y_root, 0, 1, &[5, 6, 7, 8]).unwrap();
                assert!(module.write_chunk(offset, vec![0x5A; 32], ChunkType::Data));
                replaced_hook.store(true, Ordering::SeqCst);
            }));
        });

        let ingested = Arc::new(AtomicU64::new(0));
        let res = CHUNK_INGESTED_OBSERVER
            .scope(
                Arc::clone(&ingested),
                inner.handle_chunk_ingress_message(
                    chunk.clone(),
                    ChunkIngressSource::Fetched,
                    ChunkBroadcastMode::Announce,
                    ModuleWritePolicy::Await,
                ),
            )
            .await;
        assert!(replaced.load(Ordering::SeqCst));
        assert!(
            res.is_err()
                && ingested.load(Ordering::Relaxed) == 0
                && !inner.has_recent_placed(&chunk).await
        );
        Ok(())
    }

    #[tokio::test]
    async fn multi_replica_and_multi_offset_placements_require_full_coverage() -> eyre::Result<()> {
        let offset = PartitionChunkOffset::from(1);

        // 1. Two modules, one paused -> Overloaded, no replay key; resume + retry fills & remembers.
        {
            let tmp = tmp_dir("ingress-two-modules-paused");
            let (mut inner, _) = test_ingress_inner(&tmp, 8, 8);
            let (m1, _, data_root, _, chunk) = place_upload_without_cache_row(&mut inner)?;
            let m2 = placed_module(&inner.config, 1, 0, "hdd1", data_root)?;
            inner.set_modules(vec![Arc::clone(&m1), Arc::clone(&m2)]);
            m2.pause_data_writes();
            let err = inner.send(chunk.clone()).await.unwrap_err();
            assert!(matches!(
                err,
                ChunkIngressError::Advisory(AdvisoryChunkIngressError::Overloaded)
            ));
            assert_eq!(m1.get_chunk_type(&offset), Some(ChunkType::Data));
            assert_eq!(m2.get_chunk_type(&offset), Some(ChunkType::Entropy));
            assert!(!inner.has_recent_placed(&chunk).await);

            m2.resume_data_writes();
            inner.send(chunk.clone()).await?;
            assert_eq!(m2.get_chunk_type(&offset), Some(ChunkType::Data));
            assert!(inner.has_recent_placed(&chunk).await);
        }

        // 2. Writable + uninitialized replica in either order -> PartialWrite; pack + resend fills.
        for writable_first in [true, false] {
            let tmp = tmp_dir("ingress-uninit-replica");
            let (mut inner, _) = test_ingress_inner(&tmp, 8, 8);
            let data: Vec<u8> = (0..64_u8).collect();
            let (data_root, proofs) = data_tree_with_proofs(&data)?;
            let writable = placed_module(&inner.config, 0, 0, "hdd0", data_root)?;
            let unpacked = unpacked_placed_module(&inner.config, 1, 0, "hdd1", data_root)?;
            let mods = if writable_first {
                vec![Arc::clone(&writable), Arc::clone(&unpacked)]
            } else {
                vec![Arc::clone(&unpacked), Arc::clone(&writable)]
            };
            inner.set_modules(mods);
            let chunk = chunk_1_of_64(&data, data_root, &proofs);
            let err = inner.send(chunk.clone()).await.unwrap_err();
            assert!(matches!(
                err,
                ChunkIngressError::Advisory(AdvisoryChunkIngressError::PartialWrite)
            ));
            assert_eq!(writable.get_chunk_type(&offset), Some(ChunkType::Data));
            assert_eq!(
                unpacked.get_chunk_type(&offset),
                Some(ChunkType::Uninitialized)
            );
            assert!(!inner.has_recent_placed(&chunk).await);

            unpacked.pack_with_zeros();
            inner.send(chunk).await?;
            assert_eq!(unpacked.get_chunk_type(&offset), Some(ChunkType::Data));
        }

        // 3. One module indexing the same upload at two starts (entropy + uninitialized) for both policies.
        for writes in [ModuleWritePolicy::Await, ModuleWritePolicy::Enqueue] {
            let tmp = tmp_dir("ingress-two-starts");
            let (mut inner, _) = test_ingress_inner(&tmp, 8, 8);
            let data: Vec<u8> = (0..64_u8).collect();
            let (data_root, proofs) = data_tree_with_proofs(&data)?;
            let sm = assigned_module(&inner.config, 0, 0, "hdd0")?;
            index_64b(&sm, data_root, 0, 1, &[5, 6, 7, 8])?;
            index_64b(&sm, data_root, 2, 3, &[9, 10, 11, 12])?;
            let (entropy_off, uninit_off) =
                (PartitionChunkOffset::from(1), PartitionChunkOffset::from(3));
            assert!(sm.write_chunk(entropy_off, vec![0_u8; 32], ChunkType::Entropy));
            sm.force_sync_pending_chunks()?;
            inner.set_modules(vec![Arc::clone(&sm)]);
            let chunk = chunk_1_of_64(&data, data_root, &proofs);
            let commitment = chunk.data_commitment(&inner.config.data_tree_geometry());
            assert_eq!(
                sm.partition_offsets_for_commitment_chunk(commitment, chunk.tx_offset)?,
                Some(vec![entropy_off, uninit_off])
            );

            let err = inner
                .send_with(chunk.clone(), ChunkIngressSource::Sent, writes)
                .await
                .unwrap_err();
            assert!(matches!(
                err,
                ChunkIngressError::Advisory(AdvisoryChunkIngressError::PartialWrite)
            ));
            assert!(!inner.has_recent_placed(&chunk).await);
            assert_eq!(
                sm.get_chunk_type(&uninit_off),
                Some(ChunkType::Uninitialized)
            );
            if writes == ModuleWritePolicy::Await {
                assert_eq!(sm.get_chunk_type(&entropy_off), Some(ChunkType::Data));
            } else {
                assert!(sm.is_data_write_pending_at(entropy_off));
                sm.force_sync_pending_chunks()?;
            }

            assert!(sm.write_chunk(uninit_off, vec![0_u8; 32], ChunkType::Entropy));
            sm.force_sync_pending_chunks()?;
            inner
                .send_with(chunk, ChunkIngressSource::Sent, writes)
                .await?;
            sm.force_sync_pending_chunks()?;
            assert_eq!(sm.get_chunk_type(&uninit_off), Some(ChunkType::Data));
        }
        Ok(())
    }

    #[tokio::test]
    async fn cross_partition_and_parked_replica_placement_boundaries() -> eyre::Result<()> {
        for writes in [ModuleWritePolicy::Await, ModuleWritePolicy::Enqueue] {
            // 1. Cross-partition chunk has no local offset: no replay key saved.
            let tmp = tmp_dir("ingress-cross-part");
            let (mut inner, _) = test_ingress_inner(&tmp, 8, 8);
            let (sm, chunk) = place_upload_crossing_partition(&mut inner)?;
            let commitment = chunk.data_commitment(&inner.config.data_tree_geometry());
            assert_eq!(
                sm.partition_offsets_for_commitment_chunk(commitment, TxChunkOffset::from(0))?,
                Some(vec![PartitionChunkOffset::from(4)])
            );
            assert_eq!(
                sm.partition_offsets_for_commitment_chunk(commitment, chunk.tx_offset)?,
                Some(vec![])
            );
            let _ = inner
                .send_with(chunk.clone(), ChunkIngressSource::Sent, writes)
                .await;
            assert!(!inner.has_recent_placed(&chunk).await);

            // 2. Full pending map propagates PreHeaderOffsetExceedsCap on cross-partition send.
            let tmp = tmp_dir("ingress-cross-part-cap");
            let (mut inner, _) = test_ingress_inner(&tmp, 0, 0);
            let (_, chunk) = place_upload_crossing_partition(&mut inner)?;
            let err = inner
                .send_with(chunk.clone(), ChunkIngressSource::Sent, writes)
                .await
                .unwrap_err();
            assert!(matches!(
                err,
                ChunkIngressError::Advisory(AdvisoryChunkIngressError::PreHeaderOffsetExceedsCap)
            ));
            assert!(!inner.has_recent_placed(&chunk).await);

            // 3. Parked second slot is not a placement for Sent (cap=0) or Fetched (NoLocalPlacement).
            for source in [ChunkIngressSource::Sent, ChunkIngressSource::Fetched] {
                let cap = if source == ChunkIngressSource::Sent {
                    0
                } else {
                    8
                };
                let tmp = tmp_dir("ingress-parked-replica");
                let (mut inner, _) = test_ingress_inner(&tmp, cap, cap);
                let (_slot0, slot1, chunk) = place_upload_crossing_two_slots(&mut inner)?;
                let parked_off = PartitionChunkOffset::from(0);
                assert!(slot1.park_assignment().is_some());
                let ingested = Arc::new(AtomicU64::new(0));
                let err = CHUNK_INGESTED_OBSERVER
                    .scope(
                        Arc::clone(&ingested),
                        inner.handle_chunk_ingress_message(
                            chunk.clone(),
                            source,
                            ChunkBroadcastMode::Announce,
                            writes,
                        ),
                    )
                    .await
                    .unwrap_err();
                assert_eq!(slot1.get_chunk_type(&parked_off), Some(ChunkType::Entropy));
                assert!(!slot1.is_data_write_pending_at(parked_off));
                assert_eq!(ingested.load(Ordering::Relaxed), 0);
                assert!(!inner.has_recent_placed(&chunk).await);
                match source {
                    ChunkIngressSource::Fetched => assert!(matches!(
                        err,
                        ChunkIngressError::Advisory(AdvisoryChunkIngressError::NoLocalPlacement)
                    )),
                    ChunkIngressSource::Sent => assert!(matches!(
                        err,
                        ChunkIngressError::Advisory(
                            AdvisoryChunkIngressError::PreHeaderOffsetExceedsCap
                        )
                    )),
                }
            }
        }

        // 4. Fetched cross-partition chunk reports typed NoLocalPlacement.
        let tmp = tmp_dir("ingress-cross-part-fetch");
        let (mut inner, _) = test_ingress_inner(&tmp, 8, 8);
        let (_, chunk) = place_upload_crossing_partition(&mut inner)?;
        let err = inner
            .handle_chunk_ingress_message(
                chunk.clone(),
                ChunkIngressSource::Fetched,
                ChunkBroadcastMode::Announce,
                ModuleWritePolicy::Await,
            )
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            ChunkIngressError::Advisory(AdvisoryChunkIngressError::NoLocalPlacement)
        ));
        assert!(!inner.has_recent_placed(&chunk).await);
        Ok(())
    }

    #[tokio::test]
    async fn placed_chunk_enqueue_cancellation_and_memory_ceiling() -> eyre::Result<()> {
        let offset = PartitionChunkOffset::from(1);

        // 1. Enqueue returns before sweep; pause cancels queue; resend before header stores chunk.
        {
            let tmp = tmp_dir("ingress-placement-enqueue");
            let (mut inner, _) = test_ingress_inner(&tmp, 8, 8);
            let (sm, _, _, _, chunk) = place_upload_without_cache_row(&mut inner)?;
            inner
                .send_with(
                    chunk.clone(),
                    ChunkIngressSource::Sent,
                    ModuleWritePolicy::Enqueue,
                )
                .await?;
            assert!(sm.is_data_write_pending_at(offset));
            assert_eq!(sm.get_chunk_type(&offset), Some(ChunkType::Entropy));
            assert!(!inner.has_recent_placed(&chunk).await);

            sm.pause_data_writes();
            assert!(!sm.is_data_write_pending_at(offset));
            sm.resume_data_writes();
            inner
                .send_with(chunk, ChunkIngressSource::Sent, ModuleWritePolicy::Enqueue)
                .await?;
            sm.force_sync_pending_chunks()?;
            assert_eq!(sm.get_chunk_type(&offset), Some(ChunkType::Data));
        }

        // 2. Module at pending-memory ceiling returns Overloaded, parks sent body, header drains it.
        {
            let tmp = tmp_dir("ingress-full-module-park");
            let (mut inner, _) = test_ingress_inner(&tmp, 8, 8);
            let mut nc = inner.config.node_config.clone();
            nc.storage.max_pending_write_bytes = Some(1);
            inner.config = Config::new(nc, inner.config.peer_id());

            let (first, second) = (
                valid_single_chunk(vec![1; 32]),
                valid_single_chunk(vec![2; 32]),
            );
            let module = indexed_module(&inner.config, &[&first, &second]);
            inner.set_modules(vec![Arc::clone(&module)]);
            enqueue_chunk_to_assigned_modules(&[Arc::clone(&module)], &first)?;
            assert!(module.pending_write_bytes() >= module.pending_memory_ceiling_bytes());

            let commitment = second.data_commitment(&inner.config.data_tree_geometry());
            let err = inner
                .send_with(
                    second.clone(),
                    ChunkIngressSource::Sent,
                    ModuleWritePolicy::Enqueue,
                )
                .await
                .unwrap_err();
            assert!(matches!(
                err,
                ChunkIngressError::Advisory(AdvisoryChunkIngressError::Overloaded)
            ));
            assert_eq!(
                inner.parked_chunk(commitment, 0).await,
                Some(second.clone())
            );
            assert!(!inner.has_recent_placed(&second).await);

            inner.with_writer();
            insert_cached_data_root(&inner.irys_db, second.data_root.0, second.data_size);
            inner.process_pending_chunks_for_root(commitment).await;
            assert_eq!(inner.cached_bytes(commitment, 0)?, Some(second.bytes));
        }
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn module_reset_during_placed_write_leaves_replay_clear_and_parks() -> eyre::Result<()> {
        let _hooks = HookResetGuard;

        // 1. Reset during awaited occupy leaves post-reset entropy unpacked, no count, no replay key.
        {
            let tmp = tmp_dir("ingress-reset-during-write");
            let (mut inner, _) = test_ingress_inner(&tmp, 8, 8);
            let (sm, _, _, _, chunk) = place_upload_without_cache_row(&mut inner)?;
            let offset = PartitionChunkOffset::from(1);
            let ingested = Arc::new(AtomicU64::new(0));
            let ingested_t = Arc::clone(&ingested);

            sm.pause_next_occupy_after_resolve_for_test();
            let worker = std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                rt.block_on(CHUNK_INGESTED_OBSERVER.scope(ingested_t, async move {
                    let res = inner.send(chunk.clone()).await;
                    let has_key = inner.has_recent_placed(&chunk).await;
                    (res, has_key)
                }))
            });
            let arrived = sm.occupy_resolve_pause_arrived_for_test(Duration::from_secs(5));
            if arrived {
                let mut cap = sm.partition_assignment().unwrap();
                cap.ledger_id = None;
                cap.slot_index = None;
                cap.partition_hash = H256::repeat_byte(0x11);
                sm.reset_with_assignment(Some(cap), 1).unwrap();
                let packed_for = sm.partition_assignment().unwrap().entropy_identity();
                assert_eq!(
                    sm.write_entropy_chunk(offset, vec![0x22; 32], packed_for),
                    EntropyWrite::Queued
                );
            }
            sm.release_occupy_resolve_pause_for_test();
            let (res, has_key) = worker.join().unwrap();
            assert!(arrived);
            assert_ne!(sm.get_chunk_type(&offset), Some(ChunkType::Data));
            assert!(res.is_err() && ingested.load(Ordering::Relaxed) == 0 && !has_key);
        }

        // 2. Reset before second placement lookup (Await & Enqueue) parks sent body for later header.
        for writes in [ModuleWritePolicy::Await, ModuleWritePolicy::Enqueue] {
            let tmp = tmp_dir("ingress-reset-before-second-lookup");
            let (mut inner, _) = test_ingress_inner(&tmp, 8, 8);
            let (_, _, data_root, _, chunk) = place_upload_without_cache_row(&mut inner)?;
            let commitment = chunk.data_commitment(&inner.config.data_tree_geometry());
            let reset_ran = Arc::new(AtomicBool::new(false));
            let flag = Arc::clone(&reset_ran);
            MODULE_WRITE_AFTER_OFFSETS.with(|h| {
                *h.borrow_mut() = Some(Box::new(move |m: &Arc<StorageModule>| {
                    m.reset().unwrap();
                    flag.store(true, Ordering::SeqCst);
                }));
            });
            let ingested = Arc::new(AtomicU64::new(0));
            let res = CHUNK_INGESTED_OBSERVER
                .scope(
                    Arc::clone(&ingested),
                    inner.send_with(chunk.clone(), ChunkIngressSource::Sent, writes),
                )
                .await;
            MODULE_WRITE_AFTER_OFFSETS.with(|h| *h.borrow_mut() = None);
            assert!(reset_ran.load(Ordering::SeqCst));
            assert!(
                res.is_err()
                    && ingested.load(Ordering::Relaxed) == 0
                    && !inner.has_recent_placed(&chunk).await
            );
            assert_eq!(inner.parked_chunk(commitment, 1).await, Some(chunk.clone()));

            inner.with_writer();
            insert_cached_data_root(&inner.irys_db, data_root, 64);
            inner.process_pending_chunks_for_root(commitment).await;
            assert_eq!(inner.cached_bytes(commitment, 1)?, Some(chunk.bytes));
        }
        Ok(())
    }

    // -------------------------------------------------------------------------
    // 5. Pending drain, restore, per-root cap & pre-header hardening (#1907)
    // -------------------------------------------------------------------------

    #[tokio::test]
    async fn precommit_failure_parks_and_drain_restore_preserves_siblings() -> eyre::Result<()> {
        // 1. Closed cache writer on drain puts chunk back and schedules delayed redrain.
        {
            let tmp = tmp_dir("ingress-drain-restore");
            let (inner, mut receivers) = test_ingress_inner(&tmp, 8, 8);
            let chunk = valid_single_chunk(vec![7_u8; 32]);
            let key = chunk.data_commitment(&irys_types::data_tree::Geometry::TESTING);
            insert_cached_data_root(&inner.irys_db, chunk.data_root.0, chunk.data_size);
            inner.pending_chunks.write().await.park(chunk);

            inner.process_pending_chunks_for_root(key).await;
            assert!(inner.parked_chunk(key, 0).await.is_some());
            expect_delayed_redrain(&mut receivers, key).await;
        }

        // 2. Closed cache writer on first send returns DatabaseError, parks body, recovered writer drains it.
        {
            let tmp = tmp_dir("ingress-precommit-first-send");
            let (mut inner, _) = test_ingress_inner(&tmp, 8, 8);
            let chunk = valid_single_chunk(vec![7_u8; 32]);
            let commitment = chunk.data_commitment(&inner.config.data_tree_geometry());
            insert_cached_data_root(&inner.irys_db, chunk.data_root.0, chunk.data_size);
            let err = inner.send(chunk.clone()).await.unwrap_err();
            assert!(matches!(
                err,
                ChunkIngressError::Critical(CriticalChunkIngressError::DatabaseError)
            ));
            assert_eq!(inner.parked_chunk(commitment, 0).await, Some(chunk.clone()));

            inner.with_writer();
            inner.process_pending_chunks_for_root(commitment).await;
            assert_eq!(inner.cached_bytes(commitment, 0)?, Some(chunk.bytes));
        }

        // 3. Drain restore keeps popped chunk when per-root cap is full (growing by 1) and schedules redrain;
        //    replacing a reparked offset does not grow the map.
        for replace_same in [false, true] {
            let tmp = tmp_dir("ingress-drain-restore-cap");
            let cap = 2_usize;
            let (inner, mut receivers) = test_ingress_inner(&tmp, cap, cap);
            let drained = valid_single_chunk(vec![7_u8; 32]);
            let key = drained.data_commitment(&irys_types::data_tree::Geometry::TESTING);
            insert_cached_data_root(&inner.irys_db, drained.data_root.0, drained.data_size);
            {
                let mut pending = inner.pending_chunks.write().await;
                let range = if replace_same {
                    0..cap as u32
                } else {
                    1..(cap as u32 + 1)
                };
                for off in range {
                    pending.park(chunk_with(
                        drained.data_root.0,
                        off,
                        off as u8 + 1,
                        drained.data_size,
                    ));
                }
            }
            inner.finish_pending_drain(key, vec![drained]).await;
            {
                let pending = inner.pending_chunks.read().await;
                let parked = pending.get(&key).unwrap();
                assert_eq!(parked.len(), if replace_same { cap } else { cap + 1 });
                assert_eq!(
                    parked.peek(&TxChunkOffset::from(0)).unwrap().bytes.0,
                    vec![7_u8; 32]
                );
                assert!(parked.peek(&TxChunkOffset::from(1)).is_some());
                if !replace_same {
                    assert!(parked.peek(&TxChunkOffset::from(2)).is_some());
                }
            }
            expect_delayed_redrain(&mut receivers, key).await;
        }
        Ok(())
    }

    #[tokio::test]
    async fn in_flight_drain_admission_arrival_and_cancel_semantics() {
        // 1. Popped set fills cap -> new pre-header chunk rejected during and after drain, no redrain.
        let p1 = async {
            let tmp = tmp_dir("ingress-drain-preheader");
            let cap = 2_usize;
            let (inner, mut receivers) = test_ingress_inner(&tmp, cap, cap);
            let incoming = valid_chunk_with(CLAIMED_DATA_SIZE as usize, cap as u32, 0x55);
            let root = incoming.data_root.0;
            park_offsets(&inner, root, 0x55, 0..cap as u32).await;
            let (popped, _ticket) = pop_for_drain(&inner, root).await;

            let err = inner.send(incoming.clone()).await.unwrap_err();
            assert!(matches!(
                err,
                ChunkIngressError::Advisory(AdvisoryChunkIngressError::PreHeaderOffsetExceedsCap)
            ));
            assert!(
                inner
                    .pending_chunks
                    .read()
                    .await
                    .get(&claim_key(root))
                    .is_none()
            );

            inner.finish_pending_drain(claim_key(root), popped).await;
            {
                let pending = inner.pending_chunks.read().await;
                let parked = pending.get(&claim_key(root)).unwrap();
                assert_eq!(parked.len(), cap);
                assert_eq!(
                    parked.peek(&TxChunkOffset::from(0)).unwrap().bytes.0,
                    valid_chunk_with(CLAIMED_DATA_SIZE as usize, 0, 0x55)
                        .bytes
                        .0
                );
                assert!(parked.peek(&TxChunkOffset::from(1)).is_some());
                assert!(parked.peek(&TxChunkOffset::from(cap as u32)).is_none());
            }
            expect_no_redrain(&mut receivers).await;

            let err = inner.send(incoming).await.unwrap_err();
            assert!(matches!(
                err,
                ChunkIngressError::Advisory(AdvisoryChunkIngressError::PreHeaderOffsetExceedsCap)
            ));
            assert_eq!(
                inner
                    .pending_chunks
                    .read()
                    .await
                    .get(&claim_key(root))
                    .unwrap()
                    .len(),
                cap
            );
            expect_no_redrain(&mut receivers).await;
        };

        // 2. Same offset arriving during drain keeps popped bytes; one follow-up runs, then stops.
        let p2 = async {
            let tmp = tmp_dir("ingress-drain-same-offset");
            let (inner, mut receivers) = test_ingress_inner(&tmp, 4, 4);
            let incoming = valid_chunk_with(CLAIMED_DATA_SIZE as usize, 0, 0x5A);
            let root = incoming.data_root.0;
            park_offsets(&inner, root, 0x5A, [0_u32]).await;
            let (popped, ticket) = pop_for_drain(&inner, root).await;
            inner.send(incoming).await.unwrap();
            inner.finish_pending_drain(claim_key(root), popped).await;
            drop(ticket);
            assert_eq!(
                inner
                    .parked_chunk(claim_key(root), 0)
                    .await
                    .unwrap()
                    .bytes
                    .0,
                valid_chunk_with(CLAIMED_DATA_SIZE as usize, 0, 0x5A)
                    .bytes
                    .0
            );
            expect_delayed_redrain(&mut receivers, claim_key(root)).await;
            inner.process_pending_chunks_for_root(claim_key(root)).await;
            expect_no_redrain(&mut receivers).await;
        };

        // 3. Chunk parked during drain survives task cancel; ticket clears flag and schedules one follow-up.
        let p3 = async {
            let tmp = tmp_dir("ingress-drain-cancel");
            let (inner, mut receivers) = test_ingress_inner(&tmp, 4, 4);
            let incoming = valid_chunk_with(CLAIMED_DATA_SIZE as usize, 1, 0xC1);
            let root = incoming.data_root.0;
            park_offsets(&inner, root, 0xC1, [0_u32]).await;
            let (popped, ticket) = pop_for_drain(&inner, root).await;
            inner.send(incoming).await.unwrap();
            drop(popped);
            drop(ticket);
            {
                let pending = inner.pending_chunks.read().await;
                assert!(!pending.is_draining(&claim_key(root)));
                let parked = pending.get(&claim_key(root)).unwrap();
                assert!(parked.peek(&TxChunkOffset::from(1)).is_some());
                assert!(parked.peek(&TxChunkOffset::from(0)).is_none());
            }
            expect_delayed_redrain(&mut receivers, claim_key(root)).await;
            expect_no_redrain(&mut receivers).await;
        };

        // 4. Arrivals under cap during drain stay parked, trigger one follow-up, and other sizes park separately.
        let p4 = async {
            let tmp = tmp_dir("ingress-drain-arrival");
            let (inner, mut receivers) = test_ingress_inner(&tmp, 4, 4);
            let first = valid_chunk_with(CLAIMED_DATA_SIZE as usize, 1, 0xA7);
            let root = first.data_root.0;
            park_offsets(&inner, root, 0xA7, [0_u32]).await;
            let (popped, ticket) = pop_for_drain(&inner, root).await;
            for c in [first, valid_chunk_with(CLAIMED_DATA_SIZE as usize, 2, 0xA7)] {
                inner.send(c).await.unwrap();
            }
            assert!(receivers.chunk_ingress.try_recv().is_err());
            inner.finish_pending_drain(claim_key(root), popped).await;
            drop(ticket);
            assert_eq!(
                inner
                    .pending_chunks
                    .read()
                    .await
                    .get(&claim_key(root))
                    .unwrap()
                    .len(),
                3
            );
            expect_delayed_redrain(&mut receivers, claim_key(root)).await;
            inner.process_pending_chunks_for_root(claim_key(root)).await;
            assert_eq!(
                inner
                    .pending_chunks
                    .read()
                    .await
                    .get(&claim_key(root))
                    .unwrap()
                    .len(),
                3
            );
            expect_no_redrain(&mut receivers).await;

            let other = valid_chunk_with(128, 3, 0xA8);
            let other_key = other.data_commitment(&irys_types::data_tree::Geometry::TESTING);
            inner.send(other).await.unwrap();
            let pending = inner.pending_chunks.read().await;
            assert_eq!(pending.get(&claim_key(root)).unwrap().len(), 3);
            assert_eq!(pending.get(&other_key).unwrap().len(), 1);
            drop(pending);
            expect_no_redrain(&mut receivers).await;
        };

        tokio::join!(p1, p2, p3, p4);
    }

    #[tokio::test]
    async fn pending_drain_per_root_cap_and_redrain_termination() -> eyre::Result<()> {
        let cap = 2_usize;

        // 1. Repark replaces same offset without growing & does not redrain.
        let p1 = async {
            let tmp = tmp_dir("ingress-cap-repark-replace");
            let (inner, mut receivers) = test_ingress_inner(&tmp, cap, cap);
            let popped = valid_chunk_with(CLAIMED_DATA_SIZE as usize, 0, 0x66);
            let root = popped.data_root.0;
            insert_cached_data_root(&inner.irys_db, root, 32);
            park_offsets(&inner, root, 0x66, 0..=1).await;
            let popped_bytes = popped.bytes.0.clone();
            inner
                .finish_pending_drain(claim_key(root), vec![popped])
                .await;
            let pending = inner.pending_chunks.read().await;
            let parked = pending.get(&claim_key(root)).unwrap();
            assert_eq!(parked.len(), cap);
            assert_eq!(
                parked.peek(&TxChunkOffset::from(0)).unwrap().bytes.0,
                popped_bytes
            );
            drop(pending);
            expect_no_redrain(&mut receivers).await;
            Ok::<_, eyre::Report>(())
        };

        // 2. Cap restore stops growing once ceiling is full; no redrain.
        let p2 = async {
            let tmp = tmp_dir("ingress-cap-ceiling");
            let (inner, mut receivers) = test_ingress_inner(&tmp, cap, cap);
            let data_size = 224_u64;
            let root = valid_chunk_with(data_size as usize, 0, 0x77).data_root.0;
            {
                let mut pending = inner.pending_chunks.write().await;
                for off in 0..cap as u32 {
                    pending.park(valid_chunk_with(data_size as usize, off, 0x77));
                }
            }
            for off in cap as u32..=6 {
                inner
                    .finish_pending_drain(
                        size_key(root, data_size),
                        vec![valid_chunk_with(data_size as usize, off, 0x77)],
                    )
                    .await;
            }
            let pending = inner.pending_chunks.read().await;
            let parked = pending.get(&size_key(root, data_size)).unwrap();
            assert_eq!(parked.len(), cap);
            for off in cap as u32..=6 {
                assert!(parked.peek(&TxChunkOffset::from(off)).is_none());
            }
            drop(pending);
            expect_no_redrain(&mut receivers).await;
            Ok::<_, eyre::Report>(())
        };

        // 3. Over-cap root keeps every popped chunk across repeated drains without redrain.
        let p3 = async {
            let tmp = tmp_dir("ingress-cap-over-cap");
            let (inner, mut receivers) = test_ingress_inner(&tmp, cap, cap);
            let (total, data_size) = (cap + 3, 224_u64);
            let root = valid_chunk_with(data_size as usize, 0, 0x79).data_root.0;
            let key = size_key(root, data_size);
            {
                let mut pending = inner.pending_chunks.write().await;
                for off in 0..cap as u32 {
                    pending.park(valid_chunk_with(data_size as usize, off, 0x79));
                }
                let cache = pending.get_mut(&key).unwrap();
                cache.resize(NonZeroUsize::new(total).unwrap());
                for off in cap as u32..total as u32 {
                    cache.put(
                        TxChunkOffset::from(off),
                        valid_chunk_with(data_size as usize, off, 0x79),
                    );
                }
            }
            for _ in 0..2 {
                inner.process_pending_chunks_for_root(key).await;
                assert_eq!(
                    inner.pending_chunks.read().await.get(&key).unwrap().len(),
                    total
                );
                expect_no_redrain(&mut receivers).await;
            }
            Ok::<_, eyre::Report>(())
        };

        // 4. Permanent reject (oversized bytes) stays dropped while cap-rejected siblings restore.
        let p4 = async {
            let tmp = tmp_dir("ingress-cap-repark-mixed");
            let (inner, mut receivers) = test_ingress_inner(&tmp, cap, cap);
            let first = valid_chunk_with(CLAIMED_DATA_SIZE as usize, 0, 0x88);
            let second = valid_chunk_with(CLAIMED_DATA_SIZE as usize, 1, 0x88);
            let root = first.data_root.0;
            {
                let mut pending = inner.pending_chunks.write().await;
                pending.park(first.clone());
                pending.park(second.clone());
                let cache = pending.get_mut(&claim_key(root)).unwrap();
                cache.resize(NonZeroUsize::new(cap + 1).unwrap());
                let mut bad = valid_chunk_with(CLAIMED_DATA_SIZE as usize, 2, 0x88);
                bad.bytes = vec![1_u8; 33].into();
                cache.put(TxChunkOffset::from(2), bad);
            }
            inner.process_pending_chunks_for_root(claim_key(root)).await;
            let pending = inner.pending_chunks.read().await;
            let parked = pending.get(&claim_key(root)).unwrap();
            assert_eq!(parked.len(), cap);
            assert!(parked.peek(&TxChunkOffset::from(2)).is_none());
            drop(pending);
            expect_no_redrain(&mut receivers).await;
            Ok::<_, eyre::Report>(())
        };

        // 5. Ok chunk + cap restore schedules one drain, then second pass stops.
        let p5 = async {
            let tmp = tmp_dir("ingress-cap-one-drain");
            let (inner, mut receivers) = test_ingress_inner(&tmp, cap, cap);
            let root = H256([0x46; 32]);
            let seen = chunk_with(root, 0, 0, CLAIMED_DATA_SIZE);
            let other = valid_chunk_with(128, 1, 0x46);
            {
                let mut pending = inner.pending_chunks.write().await;
                pending.park(seen.clone());
                pending.put(claim_key(root), other);
                pending.park(valid_chunk_with(128, 0, 0x46));
                pending.park(valid_chunk_with(128, 2, 0x46));
            }
            insert_cached_data_root(&inner.irys_db, root, CLAIMED_DATA_SIZE);
            let addr = inner.config.irys_signer().address();
            inner.irys_db.update_cache_eyre(|tx| {
                store_signer_chunk_root(tx, claim_key(root), addr, seen.tx_offset, H256::zero())?;
                Ok(())
            })?;
            inner.recent_valid_chunks.write().await.put(
                seen.chunk_key(&irys_types::data_tree::Geometry::TESTING),
                (),
            );
            inner.process_pending_chunks_for_root(claim_key(root)).await;
            assert!(inner.parked_chunk(claim_key(root), 0).await.is_none());
            assert_eq!(
                inner
                    .pending_chunks
                    .read()
                    .await
                    .get(&claim_key(root))
                    .unwrap()
                    .len(),
                1
            );
            expect_delayed_redrain(&mut receivers, claim_key(root)).await;
            inner.process_pending_chunks_for_root(claim_key(root)).await;
            assert_eq!(
                inner
                    .pending_chunks
                    .read()
                    .await
                    .get(&claim_key(root))
                    .unwrap()
                    .len(),
                1
            );
            expect_no_redrain(&mut receivers).await;
            Ok::<_, eyre::Report>(())
        };

        // 6. Full-root drain, under-cap drain, new-chunk reject at cap, and standalone validation drop.
        let p6 = async {
            let tmp = tmp_dir("ingress-cap-misc");
            let (inner, mut receivers) = test_ingress_inner(&tmp, cap, cap);
            let root_full = valid_chunk_with(CLAIMED_DATA_SIZE as usize, 0, 0x99)
                .data_root
                .0;
            park_offsets(&inner, root_full, 0x99, 0..cap as u32).await;
            inner
                .process_pending_chunks_for_root(claim_key(root_full))
                .await;
            assert_eq!(
                inner
                    .pending_chunks
                    .read()
                    .await
                    .get(&claim_key(root_full))
                    .unwrap()
                    .len(),
                cap
            );
            expect_no_redrain(&mut receivers).await;

            // New pre-header chunk past cap rejects without modifying parked set.
            let err = inner
                .send(valid_chunk_with(CLAIMED_DATA_SIZE as usize, 2, 0x99))
                .await
                .unwrap_err();
            assert!(matches!(
                err,
                ChunkIngressError::Advisory(AdvisoryChunkIngressError::PreHeaderOffsetExceedsCap)
            ));
            assert!(inner.parked_chunk(claim_key(root_full), 2).await.is_none());

            // Under-cap popped chunk parks cleanly without redrain.
            let popped = valid_chunk_with(CLAIMED_DATA_SIZE as usize, 0, 0xAA);
            let root_under = popped.data_root.0;
            park_offsets(&inner, root_under, 0xAA, [1_u32]).await;
            inner
                .finish_pending_drain(claim_key(root_under), vec![popped])
                .await;
            assert_eq!(
                inner
                    .pending_chunks
                    .read()
                    .await
                    .get(&claim_key(root_under))
                    .unwrap()
                    .len(),
                2
            );
            expect_no_redrain(&mut receivers).await;

            // Standalone validation failure during drain stays dropped without redrain.
            let bad = UnpackedChunk {
                data_root: DataRoot(H256([0x11; 32])),
                data_size: 33,
                data_path: Default::default(),
                bytes: vec![1_u8; 33].into(),
                tx_offset: TxChunkOffset::from(0),
            };
            let bad_key = bad.data_commitment(&irys_types::data_tree::Geometry::TESTING);
            inner.pending_chunks.write().await.park(bad);
            inner.process_pending_chunks_for_root(bad_key).await;
            assert!(inner.parked_chunk(bad_key, 0).await.is_none());
            assert!(receivers.chunk_ingress.try_recv().is_err());
            Ok::<_, eyre::Report>(())
        };

        tokio::try_join!(p1, p2, p3, p4, p5, p6)?;
        Ok(())
    }

    #[tokio::test]
    async fn preheader_bounds_proof_validation_and_parked_body_integrity() -> eyre::Result<()> {
        let tmp = tmp_dir("ingress-preheader-hardening");
        let (mut inner, mut receivers) = test_ingress_inner(&tmp, 8, 8);
        inner.with_writer();

        // 1. Oversized body (> chunk_size 32) -> PreHeaderOversizedBytes.
        let mut oversized = chunk_with(H256([0xC2; 32]), 0, 0xAB, 33);
        oversized.bytes = vec![1_u8; 33].into();
        assert!(matches!(
            inner.send(oversized).await,
            Err(ChunkIngressError::Advisory(
                AdvisoryChunkIngressError::PreHeaderOversizedBytes
            ))
        ));

        // 2. Oversized data_path (> max_preheader_data_path_bytes) -> PreHeaderOversizedDataPath.
        let mut big_path = chunk_with(H256([0xC3; 32]), 0, 0xAB, 64);
        big_path.data_path =
            vec![0_u8; inner.config.mempool.max_preheader_data_path_bytes + 1].into();
        assert!(matches!(
            inner.send(big_path).await,
            Err(ChunkIngressError::Advisory(
                AdvisoryChunkIngressError::PreHeaderOversizedDataPath
            ))
        ));

        // 3. Non-chunk-path lengths (32, 64) -> PreHeaderMalformedDataPath; 36-byte one-chunk path parks.
        for len in [32_usize, 64] {
            let mut malformed = chunk_with(H256([0xC5; 32]), 0, 0xAB, 64);
            malformed.data_path = vec![0_u8; len].into();
            assert!(matches!(
                inner.send(malformed).await,
                Err(ChunkIngressError::Advisory(
                    AdvisoryChunkIngressError::PreHeaderMalformedDataPath
                ))
            ));
        }
        let one_chunk = valid_chunk_with(32, 0, 0xC6);
        assert_eq!(
            one_chunk.data_path.0.len(),
            irys_data_tree::CHUNK_ROOT_ITEM_SIZE
        );
        let one_key = size_key(one_chunk.data_root.0, 32);
        inner.send(one_chunk).await?;
        assert!(inner.pending_chunks.read().await.get(&one_key).is_some());

        // 4. Offset past claimed size -> PreHeaderInvalidOffset.
        let mut bad_off = valid_chunk_with(32, 0, 0xC4);
        bad_off.tx_offset = TxChunkOffset::from(1);
        assert!(matches!(
            inner.send(bad_off).await,
            Err(ChunkIngressError::Advisory(
                AdvisoryChunkIngressError::PreHeaderInvalidOffset(_)
            ))
        ));

        // 5. Invalid proof before parking (both no header and smaller-size header) -> InvalidProof.
        let mut bad_proof = valid_single_chunk(vec![0xA5; 32]);
        bad_proof.data_path.0[0] ^= 1;
        let bad_key = bad_proof.data_commitment(&irys_types::data_tree::Geometry::TESTING);
        assert!(matches!(
            inner.send(bad_proof).await,
            Err(ChunkIngressError::Critical(
                CriticalChunkIngressError::InvalidProof
            ))
        ));
        assert!(inner.pending_chunks.read().await.get(&bad_key).is_none());

        let data96: Vec<u8> = (0..96_u8).collect();
        let (root96, proofs96) = data_tree_with_proofs(&data96)?;
        insert_cached_data_root(&inner.irys_db, root96, 64);
        let mut unconfirmed_bad = UnpackedChunk {
            data_root: DataRoot(root96),
            data_size: 96,
            data_path: proofs96[1].clone().into(),
            bytes: data96[32..64].to_vec().into(),
            tx_offset: TxChunkOffset::from(1),
        };
        unconfirmed_bad.data_path.0[0] ^= 1;
        assert!(matches!(
            inner.send(unconfirmed_bad).await,
            Err(ChunkIngressError::Critical(
                CriticalChunkIngressError::InvalidProof
            ))
        ));
        assert!(
            inner
                .pending_chunks
                .read()
                .await
                .get(&size_key(root96, 96))
                .is_none()
        );

        // 6. Valid bounded chunk parks cleanly; forged replacement is rejected; header drains honest body.
        let bounded = valid_chunk_with(64, 1, 0xC5);
        let bounded_key = size_key(bounded.data_root.0, 64);
        inner.send(bounded).await?;
        assert_eq!(
            inner
                .parked_chunk(bounded_key, 1)
                .await
                .unwrap()
                .bytes
                .0
                .len(),
            32
        );

        let honest = valid_single_chunk(vec![0x5A; 32]);
        let honest_key = honest.data_commitment(&irys_types::data_tree::Geometry::TESTING);
        inner.send(honest.clone()).await?;
        let mut forged = honest.clone();
        forged.bytes.0[0] ^= 1;
        assert!(matches!(
            inner.send(forged).await,
            Err(ChunkIngressError::Critical(
                CriticalChunkIngressError::InvalidProof
            ))
        ));
        assert_eq!(
            inner.parked_chunk(honest_key, 0).await,
            Some(honest.clone())
        );

        insert_cached_data_root(&inner.irys_db, honest.data_root.0, honest.data_size);
        inner.process_pending_chunks_for_root(honest_key).await;
        assert!(inner.pending_chunks.read().await.get(&honest_key).is_none());
        assert_eq!(inner.cached_bytes(honest_key, 0)?, Some(honest.bytes));
        assert!(receivers.chunk_ingress.try_recv().is_err());
        Ok(())
    }

    // -------------------------------------------------------------------------
    // 6. Hot ingress proof generation, retry races, revalidation & anchor floor
    // -------------------------------------------------------------------------

    #[test_log::test(tokio::test)]
    async fn upload_root_copy_uses_held_index_metadata_without_loading_bodies() -> eyre::Result<()>
    {
        let tmp = tmp_dir("upload-root-copy-index");
        let data_root = DataRoot(H256::repeat_byte(0x63));
        let (inner, _, commitment) =
            hot_generation_promotion_fixture(&tmp, false, false, 1, &[], data_root, 64, &[0, 1])?;
        let target_tx = inner.first_tx_id(commitment)?;
        let source_tx = H256::repeat_byte(0x62);
        let copied_root = irys_types::IngressRoot(H256::repeat_byte(0x64));
        let signer = inner.config.irys_signer().address();
        let anchor = inner
            .block_tree_read_guard
            .read()
            .get_latest_canonical_entry()
            .block_hash();
        let mut source_proof = IngressProof::default();
        source_proof.tx_id = source_tx;
        source_proof.data_root = data_root;
        source_proof.data_size = 64;
        source_proof.chunk_end = 2;
        source_proof.ingress_root = copied_root;
        source_proof.anchor = anchor;

        inner.irys_db.update_cache_eyre(|tx| {
            let mut cached = tx.get::<CachedDataRoots>(commitment)?.unwrap();
            cached.txid_set.push(source_tx);
            tx.put::<CachedDataRoots>(commitment, cached)?;
            store_external_ingress_proof_checked(
                tx,
                &source_proof,
                signer,
                &inner.config.data_tree_geometry(),
                Some(0),
                0,
                0,
                |_| Ok(Some(0)),
            )?;
            let entries: Vec<_> = tx
                .cursor_dup_read::<CachedChunksIndex>()?
                .walk_dup(Some(commitment), None)?
                .map(|r| r.map(|(_, e)| e))
                .collect::<Result<_, _>>()?;
            for e in entries {
                tx.delete::<CachedChunks>(e.meta.chunk_key, None)?;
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
            find_reusable_ingress_root(
                &inner.ingress_proof_generation_state,
                &inner.irys_db,
                signer,
                ProofTarget {
                    tx_id: target_tx,
                    data_commitment: commitment,
                    data_root,
                    data_size: 64,
                    chunk_start: 0,
                    chunk_end: 2,
                },
            )?,
            Some(copied_root)
        );
        inner.try_generate_ingress_proof_for_root(commitment)?;
        tokio::time::timeout(Duration::from_secs(1), async {
            while inner.own_proofs(target_tx).unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        let copied = inner.own_proofs(target_tx)?;
        assert_eq!(copied.len(), 1);
        assert_eq!(copied[0].proof.ingress_root, copied_root);
        Ok(())
    }

    async fn recv_ingress_proof(receivers: &mut ServiceReceivers) -> eyre::Result<IngressProof> {
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                let (msg, _) = receivers
                    .gossip_broadcast
                    .recv()
                    .await
                    .expect("gossip channel open")
                    .into_parts();
                if let GossipBroadcastDataV2::Data(GossipDataV2::IngressProof(proof)) = msg.data {
                    break proof;
                }
            }
        })
        .await
        .map_err(Into::into)
    }

    #[tokio::test]
    async fn hot_generation_upload_completion_covering_proofs_and_lease_recheck() -> eyre::Result<()>
    {
        // 1. Unassigned 8-chunk upload signs once when complete without repeated whole-range scans.
        {
            let tmp = tmp_dir("hot-generation-complete-upload");
            let data: Vec<u8> = (0..256_u16).map(|b| b as u8).collect();
            let (data_root, proofs) = data_tree_with_proofs(&data)?;
            let (mut inner, mut receivers, _) = hot_generation_promotion_fixture(
                &tmp,
                false,
                false,
                1,
                &[],
                DataRoot(data_root),
                256,
                &[],
            )?;
            inner.with_writer();
            let mut generated = Vec::new();
            for idx in 0..8_u32 {
                inner
                    .send(UnpackedChunk {
                        data_root: DataRoot(data_root),
                        data_size: 256,
                        data_path: proofs[idx as usize].clone().into(),
                        bytes: data[idx as usize * 32..(idx as usize + 1) * 32]
                            .to_vec()
                            .into(),
                        tx_offset: TxChunkOffset::from(idx),
                    })
                    .await?;
                tokio::task::yield_now().await;
                while let Ok(traced) = receivers.gossip_broadcast.try_recv() {
                    if let GossipBroadcastDataV2::Data(GossipDataV2::IngressProof(p)) =
                        traced.into_parts().0.data
                    {
                        generated.push(p);
                    }
                }
                if idx < 7 {
                    assert!(generated.is_empty());
                }
            }
            if generated.is_empty() {
                generated.push(recv_ingress_proof(&mut receivers).await?);
            }
            assert_eq!(generated.len(), 1);
            assert_eq!((generated[0].chunk_start, generated[0].chunk_end), (0, 8));
            let stored = inner.own_proofs(generated[0].tx_id)?;
            assert_eq!(stored.len(), 1);
            assert_eq!(
                (stored[0].proof.chunk_start, stored[0].proof.chunk_end),
                (0, 8)
            );
            assert!(
                inner
                    .ingress_proof_generation_state
                    .whole_range_check_count()
                    <= 2
            );
            assert!(receivers.chunk_ingress.try_recv().is_err());
        }

        // 2. Complete upload still signs despite staked remote covering proofs.
        {
            let tmp = tmp_dir("hot-generation-covered-upload");
            let data: Vec<u8> = (0..64_u8).collect();
            let (data_root, proofs) = data_tree_with_proofs(&data)?;
            let remotes = [IrysAddress::random(), IrysAddress::random()];
            let (mut inner, mut receivers, commitment) = hot_generation_promotion_fixture(
                &tmp,
                false,
                false,
                2,
                &remotes,
                DataRoot(data_root),
                64,
                &[0],
            )?;
            inner.with_writer();
            let anchor = inner
                .block_tree_read_guard
                .read()
                .get_latest_canonical_entry()
                .block_hash();
            let tx_id = inner.first_tx_id(commitment)?;
            inner.irys_db.update_cache_eyre(|tx| {
                for &remote in &remotes {
                    let mut proof = IngressProof::default();
                    proof.tx_id = tx_id;
                    proof.data_root = DataRoot(data_root);
                    proof.data_size = 64;
                    proof.chunk_end = 2;
                    proof.anchor = anchor;
                    store_external_ingress_proof_checked(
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
            inner.send(chunk_1_of_64(&data, data_root, &proofs)).await?;
            let proof = recv_ingress_proof(&mut receivers).await?;
            assert_eq!((proof.chunk_start, proof.chunk_end), (0, 2));
            let local = inner.own_proofs(proof.tx_id)?;
            assert_eq!(local.len(), 1);
            assert_eq!(
                (local[0].proof.chunk_start, local[0].proof.chunk_end),
                (0, 2)
            );
        }

        // 3. Last chunk losing generation-lease contention records a pending check fired on drop.
        {
            let tmp = tmp_dir("hot-generation-contention");
            let data: Vec<u8> = (0..96_u8).collect();
            let (data_root, proofs) = data_tree_with_proofs(&data)?;
            let (mut inner, mut receivers, commitment) = hot_generation_promotion_fixture(
                &tmp,
                false,
                false,
                1,
                &[],
                DataRoot(data_root),
                96,
                &[0, 1],
            )?;
            inner.with_writer();
            let tx_id = inner.first_tx_id(commitment)?;
            let lease = inner
                .ingress_proof_generation_state
                .try_acquire(tx_id, commitment, 0, 3)
                .unwrap();
            inner
                .send(UnpackedChunk {
                    data_root: DataRoot(data_root),
                    data_size: 96,
                    data_path: proofs[2].clone().into(),
                    bytes: data[64..96].to_vec().into(),
                    tx_offset: TxChunkOffset::from(2),
                })
                .await?;
            tokio::time::timeout(Duration::from_secs(1), async {
                while !inner
                    .ingress_proof_generation_state
                    .has_pending_check(tx_id, 0, 3)
                {
                    tokio::task::yield_now().await;
                }
            })
            .await?;
            assert!(receivers.chunk_ingress.try_recv().is_err());
            drop(lease);
            let (msg, _) =
                tokio::time::timeout(Duration::from_secs(1), receivers.chunk_ingress.recv())
                    .await?
                    .unwrap()
                    .into_parts();
            assert!(matches!(
                msg,
                ChunkIngressMessage::TryGenerateProofsForTxs(txs) if txs == vec![(tx_id, commitment)]
            ));
            assert!(receivers.chunk_ingress.try_recv().is_err());
        }
        Ok(())
    }

    #[tokio::test]
    async fn hot_generation_assigned_range_promotion_and_unstaked_proof_rules() -> eyre::Result<()>
    {
        // 1. Complete assigned slot range produces only its exact range proof (0..1).
        {
            let tmp = tmp_dir("hot-gen-assigned-range");
            let (inner, mut receivers, commitment) = hot_generation_promotion_fixture(
                &tmp,
                false,
                true,
                1,
                &[],
                DataRoot(H256::random()),
                64,
                &[0],
            )?;
            inner.try_generate_ingress_proof_for_root(commitment)?;
            let _ = recv_ingress_proof(&mut receivers).await?;
            let tx_id = inner.first_tx_id(commitment)?;
            let ranges: Vec<_> = inner
                .own_proofs(tx_id)?
                .into_iter()
                .map(|c| (c.proof.chunk_start, c.proof.chunk_end))
                .collect();
            assert_eq!(ranges, vec![(0, 1)]);
            assert_eq!(
                inner
                    .ingress_proof_generation_state
                    .assigned_range_check_count(),
                2
            );
        }

        // 2. Canonically promoted commitment generates no proof.
        {
            let tmp = tmp_dir("hot-gen-promoted");
            let (inner, mut receivers, commitment) = hot_generation_promotion_fixture(
                &tmp,
                true,
                true,
                1,
                &[],
                DataRoot(H256::random()),
                64,
                &[0, 1],
            )?;
            inner.try_generate_ingress_proof_for_root(commitment)?;
            assert!(
                tokio::time::timeout(
                    Duration::from_millis(300),
                    receivers.gossip_broadcast.recv()
                )
                .await
                .is_err()
            );
            assert!(inner.own_proofs(inner.first_tx_id(commitment)?)?.is_empty());
        }

        // 3. Unstaked covering proof from another signer does not suppress local proof generation.
        {
            let tmp = tmp_dir("hot-gen-unstaked-remote");
            let (inner, mut receivers, commitment) = hot_generation_promotion_fixture(
                &tmp,
                false,
                false,
                1,
                &[],
                DataRoot(H256::random()),
                64,
                &[0, 1],
            )?;
            let (tx_id, data_root) = inner.irys_db.view_cache_eyre(|tx| {
                let c = cached_data_root_by_commitment(tx, commitment)?.unwrap();
                Ok((c.txid_set[0], c.data_root))
            })?;
            let mut proof = IngressProof::default();
            proof.tx_id = tx_id;
            proof.data_root = data_root;
            proof.data_size = 64;
            proof.chunk_end = 2;
            proof.anchor =
                inner.block_tree_read_guard.read().get_canonical_chain().0[0].block_hash();
            inner.irys_db.update_cache_eyre(|tx| {
                store_external_ingress_proof_checked(
                    tx,
                    &proof,
                    IrysAddress::random(),
                    &inner.config.data_tree_geometry(),
                    Some(0),
                    0,
                    0,
                    |_| Ok(Some(0)),
                )?;
                Ok(())
            })?;
            inner.try_generate_ingress_proof_for_root(commitment)?;
            let _ = recv_ingress_proof(&mut receivers).await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn store_ingress_proof_with_retry_handles_post_snapshot_races() -> eyre::Result<()> {
        let make_proof = |tx_id, data_root, data_size, start, end, anchor_byte| {
            let mut p = IngressProof::default();
            p.tx_id = tx_id;
            p.data_root = data_root;
            p.data_size = data_size;
            p.chunk_start = start;
            p.chunk_end = end;
            p.anchor = H256::repeat_byte(anchor_byte);
            p
        };

        // 1. Wider proof stored after snapshot is kept; narrower incoming dropped as duplicate.
        {
            let tmp = tmp_dir("retry-wider-kept");
            let (inner, _, commitment) = hot_generation_promotion_fixture(
                &tmp,
                false,
                false,
                1,
                &[],
                DataRoot(H256::random()),
                64,
                &[],
            )?;
            let addr = inner.config.irys_signer().address();
            let geo = inner.config.data_tree_geometry();
            let (tx_id, root) = inner.irys_db.view_cache_eyre(|tx| {
                let c = tx.get::<CachedDataRoots>(commitment)?.unwrap();
                Ok((c.txid_set[0], c.data_root))
            })?;
            let trigger = make_proof(tx_id, root, 64, 1, 2, 1);
            let wider = make_proof(tx_id, root, 64, 0, 2, 2);
            let narrower = make_proof(tx_id, root, 64, 0, 1, 3);
            inner.irys_db.update_cache_eyre(|tx| {
                store_external_ingress_proof_checked(
                    tx,
                    &trigger,
                    addr,
                    &geo,
                    Some(2),
                    0,
                    0,
                    |_| Ok(Some(2)),
                )?;
                Ok(())
            })?;
            let inserted = std::cell::Cell::new(false);
            let outcome = store_ingress_proof_with_retry(
                &inner.irys_db,
                tx_id,
                addr,
                narrower.anchor,
                Some(2),
                |anchor| {
                    if !inserted.replace(true) {
                        assert_eq!(anchor, trigger.anchor);
                        assert_eq!(
                            inner.irys_db.update_cache_eyre(|tx| {
                                store_external_ingress_proof_checked(
                                    tx,
                                    &wider,
                                    addr,
                                    &geo,
                                    Some(2),
                                    0,
                                    0,
                                    |_| Ok(Some(2)),
                                )
                            })?,
                            StoreOutcome::Replaced
                        );
                    }
                    Ok(Some(2))
                },
                |tx, heights| {
                    store_external_ingress_proof_checked(
                        tx,
                        &narrower,
                        addr,
                        &geo,
                        Some(2),
                        0,
                        0,
                        |a| Ok(heights.get(&a).copied().flatten()),
                    )
                },
            )?;
            assert_eq!(outcome, StoreOutcome::DroppedAsDuplicate);
            let stored = inner.own_proofs(tx_id)?;
            assert_eq!(stored.len(), 1);
            assert_eq!(stored[0].proof, wider);
        }

        // 2. Cap retry does not evict proof stored after snapshot.
        {
            let tmp = tmp_dir("retry-cap-race");
            let (inner, _, commitment) = hot_generation_promotion_fixture(
                &tmp,
                false,
                false,
                1,
                &[],
                DataRoot(H256::random()),
                320,
                &[],
            )?;
            let addr = inner.config.irys_signer().address();
            let geo = inner.config.data_tree_geometry();
            let (tx_id, root) = inner.irys_db.view_cache_eyre(|tx| {
                let c = tx.get::<CachedDataRoots>(commitment)?.unwrap();
                Ok((c.txid_set[0], c.data_root))
            })?;
            for i in 0..7_u8 {
                let p = make_proof(tx_id, root, 320, u32::from(i), u32::from(i) + 1, i + 1);
                inner.irys_db.update_cache_eyre(|tx| {
                    store_external_ingress_proof_checked(
                        tx,
                        &p,
                        addr,
                        &geo,
                        Some(101),
                        50,
                        0,
                        |_| Ok(Some(101)),
                    )?;
                    Ok(())
                })?;
            }
            let late = make_proof(tx_id, root, 320, 7, 8, 8);
            let incoming = make_proof(tx_id, root, 320, 8, 9, 9);
            let inserted = std::cell::Cell::new(false);
            let outcome = store_ingress_proof_with_retry(
                &inner.irys_db,
                tx_id,
                addr,
                incoming.anchor,
                Some(100),
                |anchor| {
                    if !inserted.replace(true) {
                        inner.irys_db.update_cache_eyre(|tx| {
                            store_external_ingress_proof_checked(
                                tx,
                                &late,
                                addr,
                                &geo,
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
                |tx, heights| {
                    store_external_ingress_proof_checked(
                        tx,
                        &incoming,
                        addr,
                        &geo,
                        Some(100),
                        50,
                        0,
                        |a| Ok(heights.get(&a).copied().flatten()),
                    )
                },
            )?;
            assert_eq!(outcome, StoreOutcome::RejectedOverLimit);
            let stored = inner.own_proofs(tx_id)?;
            assert_eq!(stored.len(), 8);
            assert!(stored.iter().any(|s| s.proof == late));
            assert!(stored.iter().all(|s| s.proof != incoming));
        }

        // 3. Unknown anchor is still replaced while post-snapshot row triggers a retry lookup.
        {
            let tmp = tmp_dir("retry-unknown-anchor");
            let (inner, _, commitment) = hot_generation_promotion_fixture(
                &tmp,
                false,
                false,
                1,
                &[],
                DataRoot(H256::random()),
                64,
                &[],
            )?;
            let addr = inner.config.irys_signer().address();
            let geo = inner.config.data_tree_geometry();
            let (tx_id, root) = inner.irys_db.view_cache_eyre(|tx| {
                let c = tx.get::<CachedDataRoots>(commitment)?.unwrap();
                Ok((c.txid_set[0], c.data_root))
            })?;
            let unknown = make_proof(tx_id, root, 64, 0, 1, 1);
            let incoming = make_proof(tx_id, root, 64, 0, 1, 2);
            let late = make_proof(tx_id, root, 64, 1, 2, 3);
            inner.irys_db.update_cache_eyre(|tx| {
                store_external_ingress_proof_checked(tx, &unknown, addr, &geo, None, 0, 0, |_| {
                    Ok(None)
                })?;
                Ok(())
            })?;
            let inserted = std::cell::Cell::new(false);
            let late_looked_up = std::cell::Cell::new(false);
            let outcome = store_ingress_proof_with_retry(
                &inner.irys_db,
                tx_id,
                addr,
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
                            store_external_ingress_proof_checked(
                                tx,
                                &late,
                                addr,
                                &geo,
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
                |tx, heights| {
                    store_external_ingress_proof_checked(
                        tx,
                        &incoming,
                        addr,
                        &geo,
                        Some(2),
                        0,
                        0,
                        |a| Ok(heights.get(&a).copied().flatten()),
                    )
                },
            )?;
            assert_eq!(outcome, StoreOutcome::Replaced);
            assert!(late_looked_up.get());
            let stored = inner.own_proofs(tx_id)?;
            assert_eq!(stored.len(), 2);
            assert!(
                stored.iter().any(|s| s.proof == incoming)
                    && stored.iter().any(|s| s.proof == late)
            );
        }
        Ok(())
    }

    #[test]
    fn upload_generation_revalidates_possession_and_promotion_across_fold_and_store()
    -> eyre::Result<()> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let setup = |prefix| {
            let tmp = tmp_dir(prefix);
            let (inner, _, commitment) = rt.block_on(async {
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
            Ok::<_, eyre::Report>((tmp, inner, commitment))
        };

        // 1. Control: unchanged cached possession stores cleanly.
        {
            let (_tmp, inner, commitment) = setup("upload-proof-control")?;
            let tx_id = inner.first_tx_id(commitment)?;
            let (_, outcome) = sign_upload_range_with_hooks(&inner, commitment, || {}, || {})?;
            assert_eq!(outcome, StoreOutcome::Stored);
            let own = inner.own_proofs(tx_id)?;
            assert_eq!(own.len(), 1);
            assert_eq!((own[0].proof.chunk_start, own[0].proof.chunk_end), (0, 2));
        }

        // 2. Evicting cached chunks after tree fold fails revalidation.
        {
            let (_tmp, inner, commitment) = setup("upload-proof-evict-fold")?;
            let db = inner.irys_db.clone();
            let res = sign_upload_range_with_hooks(
                &inner,
                commitment,
                move || {
                    db.update_cache_eyre(|tx| {
                        tx.delete::<CachedChunksIndex>(commitment, None)?;
                        Ok(())
                    })
                    .unwrap();
                },
                || {},
            );
            assert!(res.is_err());
        }

        // 3. Deleting one cached offset between final revalidation and store tx yields IncompleteLeaves.
        {
            let (_tmp, inner, commitment) = setup("upload-proof-evict-store")?;
            let tx_id = inner.first_tx_id(commitment)?;
            let db = inner.irys_db.clone();
            let res = sign_upload_range_with_hooks(
                &inner,
                commitment,
                || {},
                move || {
                    db.update_cache_eyre(|tx| {
                        let mut c = tx.cursor_dup_read::<CachedChunksIndex>()?;
                        let entry = c
                            .seek_by_key_subkey(commitment, 1)?
                            .filter(|e| u32::from(e.index) == 1)
                            .unwrap();
                        drop(c);
                        tx.delete::<CachedChunksIndex>(commitment, Some(entry))?;
                        Ok(())
                    })
                    .unwrap();
                },
            );
            assert!(matches!(
                res,
                Err(IngressProofGenerationError::IncompleteLeaves)
            ));
            assert!(inner.own_proofs(tx_id)?.is_empty());
        }

        // 4. Promoting tx on tip during tree fold aborts generation.
        {
            let (_tmp, inner, commitment) = setup("upload-proof-promote-fold")?;
            let tx_id = inner.first_tx_id(commitment)?;
            let bt = inner.block_tree_read_guard.clone();
            let res = sign_upload_range_with_hooks(
                &inner,
                commitment,
                move || {
                    let mut tree = bt.write();
                    let tip = tree.tip;
                    let meta = tree.blocks.get_mut(&tip).unwrap();
                    let mut hdr = (**meta.block.header()).clone();
                    hdr.data_ledgers[DataLedger::Publish].tx_ids.0.push(tx_id);
                    let txs = (**meta.block.transactions()).clone();
                    meta.block = Arc::new(SealedBlock::new_unchecked(Arc::new(hdr), txs));
                },
                || {},
            );
            assert!(res.is_err());
        }
        Ok(())
    }

    #[tokio::test]
    async fn upload_generation_migrated_anchor_and_signing_floor_invariants() -> eyre::Result<()> {
        // 1. Readiness & public generate_and_store both sign at latest migrated block (height 1, not tip 2).
        {
            let tmp = tmp_dir("upload-migrated-anchor");
            let (inner, mut receivers, commitment, hashes) =
                upload_chain_fixture(&tmp, false, 2, 1)?;
            inner.try_generate_ingress_proof_for_root(commitment)?;
            let _ = recv_ingress_proof(&mut receivers).await?;
            let tx_id = inner.first_tx_id(commitment)?;
            assert_eq!(inner.own_proofs(tx_id)?[0].proof.anchor, hashes[1]);
            assert_ne!(hashes[1], hashes[2]);
        }
        {
            let tmp = tmp_dir("public-migrated-anchor");
            let (inner, _, commitment, hashes) = upload_chain_fixture(&tmp, false, 2, 1)?;
            let tx_id = inner.first_tx_id(commitment)?;
            let (proof, outcome) = generate_and_store_ingress_proof(
                &inner.block_tree_read_guard,
                &inner.block_index_guard,
                &inner.irys_db,
                &inner.config,
                tx_id,
                commitment,
                0,
                2,
                &inner.service_senders.gossip_broadcast,
                &inner.ingress_proof_generation_state,
            )?;
            assert_eq!((outcome, proof.anchor), (StoreOutcome::Stored, hashes[1]));
        }

        // 2. Skips with MigratedAnchorTooOld until index meets signing floor, then signs at floor block.
        {
            let tmp = tmp_dir("upload-anchor-floor");
            let (inner, _, commitment, hashes) = upload_chain_fixture(&tmp, true, 6, 0)?;
            assert!(matches!(
                sign_upload_range_with_hooks(&inner, commitment, || {}, || {}),
                Err(IngressProofGenerationError::MigratedAnchorTooOld { .. })
            ));
            assert!(inner.own_proofs(inner.first_tx_id(commitment)?)?.is_empty());
            push_block_index_item(&inner.block_index_guard, hashes[5], 5)?;
            let (proof, outcome) = sign_upload_range_with_hooks(&inner, commitment, || {}, || {})?;
            assert_eq!((outcome, proof.anchor), (StoreOutcome::Stored, hashes[5]));
        }

        // 3. Tip & index advance during fold -> proof uses post-fold index anchor.
        {
            let tmp = tmp_dir("upload-anchor-after-fold");
            let (inner, _, commitment, _) = upload_chain_fixture(&tmp, true, 3, 3)?;
            let (bt, bi) = (
                inner.block_tree_read_guard.clone(),
                inner.block_index_guard.clone(),
            );
            let last_hash = Arc::new(Mutex::new(H256::zero()));
            let rec = Arc::clone(&last_hash);
            let (proof, outcome) = sign_upload_range_with_hooks(
                &inner,
                commitment,
                move || {
                    for _ in 0..4 {
                        let hash = push_empty_canonical_child(&bt);
                        let h = bt.read().get_latest_canonical_entry().height();
                        push_block_index_item(&bi, hash, h).unwrap();
                        *rec.lock().unwrap() = hash;
                    }
                },
                || {},
            )?;
            assert_eq!(
                (outcome, proof.anchor),
                (StoreOutcome::Stored, *last_hash.lock().unwrap())
            );
        }

        // 4. Tip advances during fold while index lags -> MigratedAnchorTooOld; finished root reused after index catches up & leaves deleted.
        {
            let tmp = tmp_dir("upload-root-after-lag");
            let (inner, _, commitment, _) = upload_chain_fixture(&tmp, true, 3, 3)?;
            let bt = inner.block_tree_read_guard.clone();
            let advanced = Arc::new(Mutex::new(Vec::new()));
            let rec = Arc::clone(&advanced);
            let lagged = sign_upload_range_with_hooks(
                &inner,
                commitment,
                move || {
                    let hashes: Vec<_> = (0..4).map(|_| push_empty_canonical_child(&bt)).collect();
                    *rec.lock().unwrap() = hashes;
                },
                || {},
            );
            assert!(matches!(
                lagged,
                Err(IngressProofGenerationError::MigratedAnchorTooOld { .. })
            ));
            let hashes = advanced.lock().unwrap().clone();
            for (off, hash) in hashes.iter().copied().enumerate() {
                push_block_index_item(&inner.block_index_guard, hash, 4 + off as u64)?;
            }
            inner.irys_db.update_cache_eyre(|tx| {
                delete_ingress_chunk_roots_by_commitment(tx, commitment)?;
                Ok(())
            })?;
            let (proof, outcome) = sign_upload_range_with_hooks(&inner, commitment, || {}, || {})?;
            assert_eq!(
                (outcome, proof.anchor),
                (StoreOutcome::Stored, *hashes.last().unwrap())
            );
        }

        // 5. Tip passes signing floor AFTER store commits -> stored proof stays, gossip stays empty.
        {
            let tmp = tmp_dir("upload-post-store-floor");
            let (inner, mut receivers, commitment, hashes) =
                upload_chain_fixture(&tmp, true, 3, 3)?;
            let bt = inner.block_tree_read_guard.clone();
            let ran = Arc::new(AtomicBool::new(false));
            let flag = Arc::clone(&ran);
            let _guard = PostStoreSigningFloorHookGuard;
            set_post_store_signing_floor_hook(move || {
                for _ in 0..4 {
                    push_empty_canonical_child(&bt);
                }
                flag.store(true, Ordering::Release);
            });
            let lagged = sign_upload_range_with_hooks(&inner, commitment, || {}, || {});
            assert!(ran.load(Ordering::Acquire));
            assert!(matches!(
                lagged,
                Err(IngressProofGenerationError::MigratedAnchorTooOld {
                    anchor_height: 3,
                    min_anchor_height: 4,
                })
            ));
            let anchors: Vec<_> = inner
                .own_proofs(inner.first_tx_id(commitment)?)?
                .into_iter()
                .map(|c| c.proof.anchor)
                .collect();
            assert_eq!(anchors, vec![hashes[3]]);
            assert!(receivers.gossip_broadcast.try_recv().is_err());
        }
        Ok(())
    }

    // -------------------------------------------------------------------------
    // 7. Module writes, occupancy, backpressure, lookup faults & cache prune
    // -------------------------------------------------------------------------

    #[tokio::test]
    async fn module_write_replay_key_occupancy_and_backpressure() -> eyre::Result<()> {
        let _hooks = HookResetGuard;
        let offset0 = PartitionChunkOffset::from(0);

        // 1. Failed SM write & paused write drop recent_valid_chunks; subsequent success remembers.
        {
            let tmp = tmp_dir("ingress-sm-fail-no-lru");
            let config = five_byte_config(tmp.path(), None);
            let chunk = five_byte_chunk(1);
            let sm = indexed_module(&config, &[&chunk]);
            let key = chunk.chunk_key(&config.data_tree_geometry());
            let recent = RwLock::new(LruCache::new(NonZeroUsize::new(8).unwrap()));

            recent.write().await.put(key, ());
            remember_after_module_writes(&recent, key, Ok(ModuleWriteOutcome::Paused)).await?;
            assert!(!recent.read().await.contains(&key));

            recent.write().await.put(key, ());
            sm.fail_next_index_commit();
            let first = write_chunk_to_assigned_modules(&[Arc::clone(&sm)], &chunk).await;
            remember_after_module_writes(&recent, key, first)
                .await
                .unwrap_err();
            assert!(!recent.read().await.contains(&key));

            remember_after_module_writes(
                &recent,
                key,
                write_chunk_to_assigned_modules(&[sm], &chunk).await,
            )
            .await?;
            assert!(recent.read().await.contains(&key));
        }

        // 2. In-flight duplicate write returns Ok without remembering key or clearing occupancy.
        {
            let tmp = tmp_dir("ingress-in-flight-dup");
            let config = five_byte_config(tmp.path(), None);
            let chunk = five_byte_chunk(2);
            let sm = indexed_module(&config, &[&chunk]);
            let key = chunk.chunk_key(&config.data_tree_geometry());
            let recent = RwLock::new(LruCache::new(NonZeroUsize::new(8).unwrap()));
            recent.write().await.put(key, ());

            let hold = OccupiedWriterGuard::start(&sm, &chunk);
            assert!(sm.has_in_flight_index_for(&chunk));
            remember_after_module_writes(
                &recent,
                key,
                write_chunk_to_assigned_modules(&[Arc::clone(&sm)], &chunk).await,
            )
            .await?;
            assert!(!recent.read().await.contains(&key));
            assert!(sm.has_in_flight_index_for(&chunk));
            hold.finish()?;
            assert!(!sm.has_in_flight_index_for(&chunk));
        }

        // 3. Retry after a failed occupying write stores the offset.
        {
            let tmp = tmp_dir("ingress-failed-occupier-retry");
            let chunk = valid_single_chunk(vec![9_u8; 32]);
            let (inner, _, sm) = ingress_inner_with_module(&tmp, &[&chunk]);
            let hold = OccupiedWriterGuard::start(&sm, &chunk);
            inner
                .ingest_chunk(
                    Arc::new(chunk.clone()),
                    PendingDrainRole::External,
                    ChunkIngressSource::Sent,
                    ChunkBroadcastMode::Announce,
                    ModuleWritePolicy::Await,
                )
                .await
                .map_err(|f| f.error)?;
            sm.pause_data_writes();
            sm.resume_data_writes();
            assert!(matches!(
                hold.finish(),
                Err(WriteDataChunkError::WritesPaused)
            ));
            assert!(!sm.is_data_write_pending_at(offset0) && !sm.is_data_chunk_durable_at(offset0));

            inner
                .ingest_chunk(
                    Arc::new(chunk),
                    PendingDrainRole::External,
                    ChunkIngressSource::Sent,
                    ChunkBroadcastMode::Announce,
                    ModuleWritePolicy::Await,
                )
                .await
                .map_err(|f| f.error)?;
            assert!(sm.is_data_write_pending_at(offset0) || sm.is_data_chunk_durable_at(offset0));
        }

        // 4. Backpressure on first module does not skip the next module; outcome stays InFlight.
        {
            let (busy_tmp, next_tmp) = (tmp_dir("ingress-bp-busy"), tmp_dir("ingress-bp-next"));
            let chunk = five_byte_chunk(1);
            let busy = indexed_module(&five_byte_config(busy_tmp.path(), None), &[&chunk]);
            let next = indexed_module(&five_byte_config(next_tmp.path(), None), &[&chunk]);
            let visits = Arc::new(AtomicUsize::new(0));
            MODULE_WRITE_OBSERVER.with(|o| *o.borrow_mut() = Some(Arc::clone(&visits)));
            let slot: Arc<Mutex<Option<OccupiedWriterGuard>>> = Arc::default();
            let (slot_hook, body) = (Arc::clone(&slot), chunk.clone());
            MODULE_WRITE_AFTER_OFFSETS.with(|h| {
                *h.borrow_mut() = Some(Box::new(move |m: &Arc<StorageModule>| {
                    let mut guard = slot_hook.lock().unwrap();
                    if guard.is_none() {
                        *guard = Some(OccupiedWriterGuard::start(m, &body));
                    }
                }));
            });
            let outcome =
                write_chunk_to_assigned_modules(&[Arc::clone(&busy), Arc::clone(&next)], &chunk)
                    .await;
            MODULE_WRITE_AFTER_OFFSETS.with(|h| *h.borrow_mut() = None);
            MODULE_WRITE_OBSERVER.with(|o| *o.borrow_mut() = None);
            assert_eq!(outcome?, ModuleWriteOutcome::InFlight);
            assert_eq!(visits.load(Ordering::Relaxed), 2);
            assert_eq!(next.get_chunk_type(&offset0), Some(ChunkType::Data));
            assert!(busy.has_in_flight_index_for(&chunk));
            assert_eq!(busy.get_chunk_type(&offset0), Some(ChunkType::Entropy));
            slot.lock().unwrap().take().unwrap().finish()?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn module_write_enqueue_vs_await_policy_and_broadcast_mode() -> eyre::Result<()> {
        let offset0 = PartitionChunkOffset::from(0);
        let offset1 = PartitionChunkOffset::from(1);

        // 1. Enqueue returns before sweep; duplicate enqueue reports InFlight without remembering.
        {
            let tmp = tmp_dir("ingress-enqueue-basic");
            let config = five_byte_config(tmp.path(), None);
            let chunk = five_byte_chunk(1);
            let sm = indexed_module(&config, &[&chunk]);
            let key = chunk.chunk_key(&config.data_tree_geometry());
            let recent = RwLock::new(LruCache::new(NonZeroUsize::new(8).unwrap()));

            assert_eq!(
                enqueue_chunk_to_assigned_modules(&[Arc::clone(&sm)], &chunk)?,
                ModuleWriteOutcome::Written
            );
            assert!(sm.is_data_write_pending_at(offset0));
            assert_eq!(sm.get_chunk_type(&offset0), Some(ChunkType::Entropy));

            let dup = enqueue_chunk_to_assigned_modules(&[Arc::clone(&sm)], &chunk);
            assert_eq!(dup.as_ref().ok(), Some(&ModuleWriteOutcome::InFlight));
            remember_after_module_writes(&recent, key, dup).await?;
            assert!(!recent.read().await.contains(&key));

            sm.force_sync_pending_chunks()?;
            assert_eq!(sm.get_chunk_type(&offset0), Some(ChunkType::Data));
            assert!(sm.is_data_chunk_durable_at(offset0));
        }

        // 2. Enqueue skips module at pending-memory ceiling (Paused + skip metric incremented).
        {
            let tmp = tmp_dir("ingress-enqueue-ceiling");
            let config = five_byte_config(tmp.path(), Some(1));
            let (first, second) = (five_byte_chunk(1), five_byte_chunk(2));
            let sm = indexed_module(&config, &[&first, &second]);
            enqueue_chunk_to_assigned_modules(&[Arc::clone(&sm)], &first)?;
            assert!(sm.pending_write_bytes() >= sm.pending_memory_ceiling_bytes());
            let before = test_module_writes_skipped();
            assert_eq!(
                enqueue_chunk_to_assigned_modules(&[Arc::clone(&sm)], &second)?,
                ModuleWriteOutcome::Paused
            );
            assert_eq!(test_module_writes_skipped(), before + 1);
            assert!(!sm.is_data_write_pending_at(offset1));
            sm.force_sync_pending_chunks()?;
            assert_eq!(sm.get_chunk_type(&offset0), Some(ChunkType::Data));
            assert_eq!(sm.get_chunk_type(&offset1), Some(ChunkType::Entropy));
        }

        // 3. HTTP Enqueue ingest caches, queues, pushes before sweep; Await packs before return;
        //    Announce mode is preserved on broadcast.
        {
            let tmp = tmp_dir("ingress-http-enqueue-await");
            let chunks: Vec<_> = (1_u8..=3)
                .map(|b| valid_single_chunk(vec![b; 32]))
                .collect();
            let refs: Vec<_> = chunks.iter().collect();
            let (inner, mut receivers, sm) = ingress_inner_with_module(&tmp, &refs);
            for chunk in &chunks {
                inner
                    .send_with(
                        chunk.clone(),
                        ChunkIngressSource::Sent,
                        ModuleWritePolicy::Enqueue,
                    )
                    .await?;
            }
            for (off, chunk) in (0_u32..).zip(&chunks) {
                let off = PartitionChunkOffset::from(off);
                let geo = inner.config.data_tree_geometry();
                assert!(
                    inner
                        .irys_db
                        .view_cache_eyre(|tx| {
                            cached_unpacked_chunk(
                                tx,
                                chunk.data_commitment(&geo),
                                TxChunkOffset::from(0),
                                &geo,
                            )
                        })?
                        .is_some()
                );
                assert!(sm.is_data_write_pending_at(off));
                assert_eq!(sm.get_chunk_type(&off), Some(ChunkType::Entropy));
                assert_eq!(
                    receivers
                        .gossip_broadcast
                        .try_recv()
                        .unwrap()
                        .into_parts()
                        .0
                        .chunk_mode,
                    ChunkBroadcastMode::Push
                );
            }
            sm.force_sync_pending_chunks()?;
            for off in 0_u32..3 {
                assert!(sm.is_data_chunk_durable_at(PartitionChunkOffset::from(off)));
            }
        }
        {
            let tmp = tmp_dir("ingress-await-and-announce");
            let chunk = valid_single_chunk(vec![9_u8; 32]);
            let (inner, mut receivers, sm) = ingress_inner_with_module(&tmp, &[&chunk]);
            inner
                .ingest_chunk(
                    Arc::new(chunk),
                    PendingDrainRole::External,
                    ChunkIngressSource::Sent,
                    ChunkBroadcastMode::Announce,
                    ModuleWritePolicy::Await,
                )
                .await
                .map_err(|f| f.error)?;
            assert_eq!(sm.get_chunk_type(&offset0), Some(ChunkType::Data));
            assert_eq!(
                receivers
                    .gossip_broadcast
                    .try_recv()
                    .unwrap()
                    .into_parts()
                    .0
                    .chunk_mode,
                ChunkBroadcastMode::Announce
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn module_index_lookup_failure_isolation_and_duplicate_retry() -> eyre::Result<()> {
        let offset0 = PartitionChunkOffset::from(0);

        // 1. Both Await and Enqueue skip a failed module index, deliver to healthy, and error if only module fails.
        for policy in [ModuleWritePolicy::Await, ModuleWritePolicy::Enqueue] {
            let (ft, ht) = (tmp_dir("ingress-fail-idx"), tmp_dir("ingress-ok-idx"));
            let chunk = five_byte_chunk(1);
            let failed = indexed_module(&five_byte_config(ft.path(), None), &[&chunk]);
            let healthy = indexed_module(&five_byte_config(ht.path(), None), &[&chunk]);
            failed.fail_data_root_index_reads(true);
            let res = deliver_chunk_to_assigned_modules(
                &[Arc::clone(&failed), Arc::clone(&healthy)],
                &chunk,
                policy,
            )
            .await?;
            assert_eq!(res, ModuleWriteOutcome::PartialWrite);
            if policy == ModuleWritePolicy::Await {
                healthy.force_sync_pending_chunks()?;
                assert!(healthy.is_data_chunk_durable_at(offset0));
            } else {
                assert!(healthy.is_data_write_pending_at(offset0));
            }
            assert!(matches!(
                deliver_chunk_to_assigned_modules(&[failed], &chunk, policy).await,
                Err(ChunkIngressError::Critical(
                    CriticalChunkIngressError::DatabaseError
                ))
            ));
        }

        // 2. Full ingress with one failing + one healthy module: broadcasts, schedules proof, drops replay key;
        //    duplicate retry fills recovered module without rebroadcasting, rescheduling, or recounting ingest.
        {
            let (tmp, ftmp) = (
                tmp_dir("ingress-partial-dup"),
                tmp_dir("ingress-partial-dup-f"),
            );
            let chunk = valid_single_chunk(vec![8_u8; 32]);
            let (mut inner, mut receivers, healthy) = ingress_inner_with_module(&tmp, &[&chunk]);
            let (f_inner, _) = test_ingress_inner(&ftmp, 8, 8);
            let failed = indexed_module(&f_inner.config, &[&chunk]);
            failed.fail_data_root_index_reads(true);
            inner.set_modules(vec![Arc::clone(&failed), Arc::clone(&healthy)]);
            inner.ingress_proof_readiness_scheduler = IngressProofReadinessScheduler::new();
            let commitment = chunk.data_commitment(&inner.config.data_tree_geometry());
            let ingested = Arc::new(AtomicU64::new(0));

            CHUNK_INGESTED_OBSERVER
                .scope(Arc::clone(&ingested), inner.send(chunk.clone()))
                .await?;
            assert_eq!(ingested.load(Ordering::Relaxed), 1);
            assert_eq!(
                receivers
                    .gossip_broadcast
                    .try_recv()
                    .unwrap()
                    .into_parts()
                    .0
                    .chunk_mode,
                ChunkBroadcastMode::Push
            );
            assert!(receivers.gossip_broadcast.try_recv().is_err());
            assert!(
                inner
                    .ingress_proof_readiness_scheduler
                    .pending
                    .lock()
                    .unwrap()
                    .contains(&commitment)
            );
            assert!(!inner.has_recent_valid(&chunk).await);
            healthy.force_sync_pending_chunks()?;
            assert!(
                healthy.is_data_chunk_durable_at(offset0)
                    && !failed.is_data_chunk_durable_at(offset0)
            );

            inner
                .ingress_proof_readiness_scheduler
                .remove_pending(commitment);
            failed.fail_data_root_index_reads(false);
            CHUNK_INGESTED_OBSERVER
                .scope(Arc::clone(&ingested), inner.send(chunk))
                .await?;
            assert_eq!(ingested.load(Ordering::Relaxed), 1);
            assert!(receivers.gossip_broadcast.try_recv().is_err());
            assert!(
                !inner
                    .ingress_proof_readiness_scheduler
                    .pending
                    .lock()
                    .unwrap()
                    .contains(&commitment)
            );
            failed.force_sync_pending_chunks()?;
            assert!(failed.is_data_chunk_durable_at(offset0));
            inner.ingress_proof_readiness_scheduler.shutdown();
        }

        // 3. Only module lookup fails after fresh cache commit: broadcasts & schedules once, returns body_committed=true;
        //    resend fills recovered module quietly.
        {
            let tmp = tmp_dir("ingress-only-mod-fail");
            let chunk = valid_single_chunk(vec![9_u8; 32]);
            let (mut inner, mut receivers, sm) = ingress_inner_with_module(&tmp, &[&chunk]);
            sm.fail_data_root_index_reads(true);
            inner.ingress_proof_readiness_scheduler = IngressProofReadinessScheduler::new();
            let commitment = chunk.data_commitment(&inner.config.data_tree_geometry());

            let failure = inner
                .ingest_chunk(
                    Arc::new(chunk.clone()),
                    PendingDrainRole::External,
                    ChunkIngressSource::Sent,
                    ChunkBroadcastMode::Push,
                    ModuleWritePolicy::Await,
                )
                .await
                .unwrap_err();
            assert!(matches!(
                failure.error,
                ChunkIngressError::Critical(CriticalChunkIngressError::DatabaseError)
            ));
            assert!(failure.body_committed);
            assert!(!inner.has_recent_valid(&chunk).await);
            assert!(receivers.gossip_broadcast.try_recv().is_ok());
            assert!(receivers.gossip_broadcast.try_recv().is_err());
            assert!(
                inner
                    .ingress_proof_readiness_scheduler
                    .pending
                    .lock()
                    .unwrap()
                    .contains(&commitment)
            );

            inner
                .ingress_proof_readiness_scheduler
                .remove_pending(commitment);
            sm.fail_data_root_index_reads(false);
            inner.send(chunk).await?;
            assert!(receivers.gossip_broadcast.try_recv().is_err());
            assert!(
                !inner
                    .ingress_proof_readiness_scheduler
                    .pending
                    .lock()
                    .unwrap()
                    .contains(&commitment)
            );
            sm.force_sync_pending_chunks()?;
            assert!(sm.is_data_chunk_durable_at(offset0));
            inner.ingress_proof_readiness_scheduler.shutdown();
        }
        Ok(())
    }

    #[tokio::test]
    async fn cache_row_prune_and_partial_write_placement_key_invariants() -> eyre::Result<()> {
        let offset0 = PartitionChunkOffset::from(0);
        let offset1 = PartitionChunkOffset::from(1);

        // 1. Later partial write drops earlier placement replay key so retry after prune fills skipped module.
        {
            let tmp = tmp_dir("ingress-partial-drops-key");
            let (mut inner, _) = test_ingress_inner(&tmp, 8, 8);
            let (stored, _, data_root, _, chunk) = place_upload_without_cache_row(&mut inner)?;
            let commitment = size_key(data_root, 64);
            inner.send(chunk.clone()).await?;
            assert!(inner.has_recent_placed(&chunk).await);

            inner.with_writer();
            let missed = placed_module(&inner.config, 1, 0, "hdd1", data_root)?;
            missed.fail_data_root_index_reads(true);
            inner.set_modules(vec![Arc::clone(&stored), Arc::clone(&missed)]);
            insert_cached_data_root(&inner.irys_db, data_root, 64);
            inner.send(chunk.clone()).await?;
            assert!(!inner.has_recent_placed(&chunk).await);

            missed.fail_data_root_index_reads(false);
            prune_cache_row(&inner, commitment)?;
            inner.send(chunk).await?;
            missed.force_sync_pending_chunks()?;
            assert_eq!(missed.get_chunk_type(&offset1), Some(ChunkType::Data));
        }

        // 2. Cache row pruned before writer commit with partial module lookup drops placement key & retries skipped module.
        {
            let (tmp, ftmp) = (
                tmp_dir("ingress-pruned-partial"),
                tmp_dir("ingress-pruned-partial-f"),
            );
            let chunk = valid_single_chunk(vec![8_u8; 32]);
            let (mut inner, mut receivers, healthy) = ingress_inner_with_module(&tmp, &[&chunk]);
            let (f_inner, _) = test_ingress_inner(&ftmp, 8, 8);
            let failed = indexed_module(&f_inner.config, &[&chunk]);
            failed.fail_data_root_index_reads(true);
            inner.set_modules(vec![Arc::clone(&failed), Arc::clone(&healthy)]);
            let geo = inner.config.data_tree_geometry();
            let commitment = chunk.data_commitment(&geo);
            inner
                .recent_placed_chunks
                .write()
                .await
                .put(chunk.chunk_key(&geo), ());
            inner.ingress_proof_readiness_scheduler = IngressProofReadinessScheduler::new();
            let db = inner.irys_db.clone();
            inner.with_before_write_hook(Arc::new(move || {
                db.update_cache_eyre(|tx| {
                    tx.delete::<CachedDataRoots>(commitment, None)?;
                    Ok(())
                })
                .unwrap();
            }));

            let failure = inner
                .ingest_chunk(
                    Arc::new(chunk.clone()),
                    PendingDrainRole::External,
                    ChunkIngressSource::Sent,
                    ChunkBroadcastMode::Push,
                    ModuleWritePolicy::Await,
                )
                .await
                .unwrap_err();
            assert!(matches!(
                failure.error,
                ChunkIngressError::Advisory(AdvisoryChunkIngressError::PartialWrite)
            ));
            assert!(should_restore_pending_chunk_on_drain_error(
                &failure.error,
                failure.body_committed
            ));
            assert!(receivers.gossip_broadcast.try_recv().is_err());
            assert!(
                !inner
                    .ingress_proof_readiness_scheduler
                    .pending
                    .lock()
                    .unwrap()
                    .contains(&commitment)
            );
            healthy.force_sync_pending_chunks()?;
            assert!(healthy.is_data_chunk_durable_at(offset0));
            assert!(!inner.has_recent_placed(&chunk).await);

            failed.fail_data_root_index_reads(false);
            inner.send(chunk).await?;
            failed.force_sync_pending_chunks()?;
            assert!(failed.is_data_chunk_durable_at(offset0));
            inner.ingress_proof_readiness_scheduler.shutdown();
        }

        // 3. Cache row pruned before commit + cancelled Enqueue drops earlier placement key so resend stores.
        {
            let tmp = tmp_dir("ingress-pruned-enqueue-cancel");
            let chunk = valid_single_chunk(vec![8_u8; 32]);
            let (mut inner, _, sm) = ingress_inner_with_module(&tmp, &[&chunk]);
            let geo = inner.config.data_tree_geometry();
            let commitment = chunk.data_commitment(&geo);
            inner
                .recent_placed_chunks
                .write()
                .await
                .put(chunk.chunk_key(&geo), ());
            let db = inner.irys_db.clone();
            inner.with_before_write_hook(Arc::new(move || {
                db.update_cache_eyre(|tx| {
                    tx.delete::<CachedDataRoots>(commitment, None)?;
                    Ok(())
                })
                .unwrap();
            }));
            inner
                .send_with(
                    chunk.clone(),
                    ChunkIngressSource::Sent,
                    ModuleWritePolicy::Enqueue,
                )
                .await?;
            assert!(sm.is_data_write_pending_at(offset0));
            sm.pause_data_writes();
            assert!(!sm.is_data_write_pending_at(offset0));
            assert!(!inner.has_recent_placed(&chunk).await);
            sm.resume_data_writes();
            inner
                .send_with(chunk, ChunkIngressSource::Sent, ModuleWritePolicy::Enqueue)
                .await?;
            sm.force_sync_pending_chunks()?;
            assert_eq!(sm.get_chunk_type(&offset0), Some(ChunkType::Data));
        }

        // 4. Cached unconfirmed module write keeps recent_valid_chunks but drops recent_placed_chunks.
        {
            let tmp = tmp_dir("ingress-cached-drops-placed");
            let (mut inner, _) = test_ingress_inner(&tmp, 8, 8);
            let data: Vec<u8> = (0..64_u8).collect();
            let (data_root, proofs) = data_tree_with_proofs(&data)?;
            let sm = unpacked_placed_module(&inner.config, 0, 0, "hdd0", data_root)?;
            inner.set_modules(vec![sm]);
            inner.with_writer();
            let chunk = chunk_1_of_64(&data, data_root, &proofs);
            insert_cached_data_root(&inner.irys_db, data_root, 64);
            inner
                .recent_placed_chunks
                .write()
                .await
                .put(chunk.chunk_key(&inner.config.data_tree_geometry()), ());
            inner.send(chunk.clone()).await?;
            assert!(inner.has_recent_valid(&chunk).await);
            assert!(!inner.has_recent_placed(&chunk).await);
        }

        // 5. Cache row pruned before write with no placement parks without gossip, body, or leaf.
        {
            let tmp = tmp_dir("ingress-pruned-before-write");
            let (mut inner, mut receivers) = test_ingress_inner(&tmp, 8, 8);
            let chunk = valid_single_chunk(vec![6_u8; 32]);
            let geo = inner.config.data_tree_geometry();
            let commitment = chunk.data_commitment(&geo);
            insert_cached_data_root(&inner.irys_db, chunk.data_root.0, chunk.data_size);
            let (db, ran) = (inner.irys_db.clone(), Arc::new(AtomicBool::new(false)));
            let flag = Arc::clone(&ran);
            inner.with_before_write_hook(Arc::new(move || {
                flag.store(true, Ordering::SeqCst);
                db.update_cache_eyre(|tx| {
                    tx.delete::<CachedDataRoots>(commitment, None)?;
                    Ok(())
                })
                .unwrap();
            }));
            inner.send(chunk.clone()).await?;
            assert!(ran.load(Ordering::SeqCst));
            assert!(inner.parked_chunk(commitment, 0).await.is_some());
            assert!(receivers.gossip_broadcast.try_recv().is_err());
            let addr = inner.config.irys_signer().address();
            inner.irys_db.view_cache_eyre(|tx| {
                assert!(cached_chunk_by_chunk_offset(tx, commitment, chunk.tx_offset)?.is_none());
                assert!(
                    cached_ingress_chunk_root(tx.inner(), commitment, addr, chunk.tx_offset)?
                        .is_none()
                );
                Ok(())
            })?;
        }
        Ok(())
    }
}
