/// # StorageModuleService
///
/// Manages storage modules and their lifecycle within the node.
///
/// This service:
/// - Monitors and applies partition assignments from the network
/// - Initializes storage modules when assigned partitions
/// - Maintains the global registry of active storage modules
/// - Coordinates with the epoch service for runtime updates
/// - Handles dynamic addition/removal of storage modules
///
/// Acts as the central authority for storage module membership, with other
/// components accessing this information through read guards to ensure
/// consistency throughout the system.
mod index_heal;
pub(crate) mod migration;

use crate::{packing_service::PackingRequest, services::ServiceSenders};
use index_heal::{HealOutcome, INDEX_HEAL_RETRY_INTERVAL, IndexHealCtx, heal_ledger_data_indexes};
use irys_database::DatabaseProvider;
use irys_domain::{
    BlockIndexReadGuard, BlockTreeReadGuard, DriveFault, EpochSnapshot, Held, StorageModule,
    StorageModulesReadGuard,
    drive_verdict::{
        self, ChainIdentity, DriveAction, DriveDecision, DriveFile, DriveVerdict, Verdict,
        VerdictInputs, WaitReason,
    },
    stop_node_for_drive_fault,
};
use irys_types::{
    Config, DataLedger, DataTransactionHeader, H256, IrysAddress, IrysBlockHeader,
    PartitionChunkRange, TokioServiceHandle, Traced, partition::PartitionAssignment,
};
use reth::tasks::shutdown::Shutdown;
use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
    thread::JoinHandle,
    time::Duration,
};
use tokio::sync::mpsc::UnboundedReceiver;
use tracing::{Instrument as _, error, info, warn};

// Messages that the StorageModuleService service supports
#[derive(Debug)]
pub enum StorageModuleServiceMessage {
    /// The canonical epoch snapshot changed (an epoch block, a reorg that
    /// orphaned the only epoch block, or startup). The service runs
    /// [`drive_verdict::decide`] over what its open modules record in memory
    /// and applies the result. Build it with
    /// [`StorageModuleServiceMessage::assignments_updated`].
    PartitionAssignmentsUpdated {
        /// This miner's assignments, from the canonical epoch snapshot.
        assignments: Arc<Vec<PartitionAssignment>>,
        /// The snapshot's epoch height. Verdicts are judged on it.
        epoch_height: u64,
        /// The snapshot's epoch block. A destructive transition applies only
        /// once the block index holds this block at `epoch_height`.
        epoch_block_hash: H256,
        /// The node was in sync with the network head when the epoch was
        /// processed. Only then is the packing file of a drive that is ours
        /// stamped as v2 when it is v1 or has no trusted identity.
        in_sync: bool,
        /// Signalled after every drive decision is applied, before index heal.
        /// A waiting or deferred drive is only parked. The signal does not
        /// mean every drive holds an epoch assignment. Startup waits on it.
        applied: Option<tokio::sync::oneshot::Sender<()>>,
    },
    /// Rollback marked this span `Uninitialized` and the packing channel did
    /// not accept it. `tick` resends it while any offset is still
    /// `Uninitialized`.
    RepackUninitialized {
        module_id: usize,
        range: PartitionChunkRange,
    },
    /// Index a newly migrated block's ledger transactions in all overlapping
    /// storage modules and notify `CacheService` once durable.
    BlockMigrated(
        Arc<IrysBlockHeader>,
        Arc<HashMap<DataLedger, Vec<DataTransactionHeader>>>,
    ),
}

impl StorageModuleServiceMessage {
    /// The assignments update for `snapshot`: `miner`'s assignments at the
    /// snapshot's epoch height.
    pub fn assignments_updated(
        snapshot: &EpochSnapshot,
        miner: IrysAddress,
        in_sync: bool,
    ) -> Self {
        Self::PartitionAssignmentsUpdated {
            assignments: Arc::new(snapshot.get_partition_assignments(miner)),
            epoch_height: snapshot.epoch_height,
            epoch_block_hash: snapshot.epoch_block.block_hash,
            in_sync,
            applied: None,
        }
    }

    /// This update, with a receiver that resolves after every drive decision
    /// is applied. A waiting or deferred drive is only parked. Dropped
    /// unresolved if the service fails first.
    pub fn with_applied_ack(self) -> (Self, tokio::sync::oneshot::Receiver<()>) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let msg = match self {
            Self::PartitionAssignmentsUpdated {
                assignments,
                epoch_height,
                epoch_block_hash,
                in_sync,
                ..
            } => Self::PartitionAssignmentsUpdated {
                assignments,
                epoch_height,
                epoch_block_hash,
                in_sync,
                applied: Some(tx),
            },
            other => other,
        };
        (msg, rx)
    }
}

#[derive(Debug)]
pub struct StorageModuleService {
    shutdown: Shutdown,
    msg_rx: UnboundedReceiver<Traced<StorageModuleServiceMessage>>,
    inner: StorageModuleServiceInner,
}

pub struct StorageModuleServiceInner {
    storage_modules: Arc<RwLock<Vec<Arc<StorageModule>>>>,
    block_index: BlockIndexReadGuard,
    block_tree: BlockTreeReadGuard,
    db: DatabaseProvider,
    service_senders: ServiceSenders,
    config: Config,
    /// Same signal as the run loop — migrate aborts mid-heal when shutdown fires.
    /// Not `Debug` (reth `Shutdown`); service type stays printable via outer handle.
    shutdown: Shutdown,
    /// Last heal pass left unrepaired work — run periodic heal until clear.
    index_heal_needs_retry: bool,
    /// This node's chain identity, from the genesis item startup read.
    identity: ChainIdentity,
    /// Verdict and action last logged per module id. INFO is logged only for
    /// a change.
    last_decisions: HashMap<usize, (DriveVerdict, DriveAction)>,
    /// Assignments no drive held or received at the last update.
    last_unplaced: Vec<H256>,
    /// The non-mining warning was logged (see
    /// [`Self::warn_if_assigned_without_mining`]).
    non_mining_warned: bool,
    /// The last update, while its epoch block is not in the block index
    /// yet. Its destructive transitions were deferred; each tick applies it
    /// again once the block is indexed. A newer update replaces it.
    unindexed: Option<UnindexedUpdate>,
    /// Spans the packing channel did not accept. `tick` sends them until the
    /// channel accepts. A range stays one interval, so a full partition is not
    /// expanded into one repair offset per chunk.
    pending_ranges: HashMap<usize, Vec<PendingSpan>>,
    /// Test stand-in for a periodic heal pass. `None` in every other test.
    #[cfg(test)]
    heal_probe: Option<Arc<HealScheduleProbe>>,
    /// Finalized-resize worker. Yields the activation hash once every module
    /// completed, `None` when any module must be retried on a later tick.
    resize_task: Option<tokio::task::JoinHandle<Option<H256>>>,
    /// Activation whose finalized resize every module completed; stops the
    /// per-tick worker spawn.
    resize_done: Option<H256>,
}

/// Counts 1s-arm runs between periodic heal passes. The pass sleeps for
/// `hold` and leaves the retry flag set, so the select order is what the
/// test measures.
#[cfg(test)]
struct HealScheduleProbe {
    hold: Duration,
    passes: std::sync::atomic::AtomicU64,
    /// 1s-arm runs since the previous periodic pass began.
    ticks_since_pass: std::sync::atomic::AtomicU64,
    /// 1s-arm runs after the first periodic pass returned, read at the
    /// start of the second pass.
    ticks_between_passes: std::sync::atomic::AtomicU64,
}

#[cfg(test)]
impl HealScheduleProbe {
    fn record_pass_start(&self) {
        use std::sync::atomic::Ordering::Relaxed;
        let pass = self.passes.fetch_add(1, Relaxed);
        if pass == 1 {
            self.ticks_between_passes
                .store(self.ticks_since_pass.load(Relaxed), Relaxed);
        }
        self.ticks_since_pass.store(0, Relaxed);
    }

    fn record_fast_tick(&self) {
        self.ticks_since_pass
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Send one packing request without blocking.
///
/// `Full` and `Closed` are [`PackSend::Deferred`]: the caller keeps the span.
/// An invalid request is [`PackSend::Rejected`] and is not retried.
pub(crate) fn send_packing_request(
    sender: &crate::packing_service::PackingSender,
    module: &Arc<StorageModule>,
    range: PartitionChunkRange,
) -> PackSend {
    let Ok(req) = PackingRequest::new(module.clone(), range) else {
        return PackSend::Rejected;
    };
    match sender.try_send(req) {
        Ok(()) => PackSend::Accepted,
        Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
            tracing::warn!(
                target = "irys::packing",
                storage_module.id = %module.id,
                storage_module.packing_interval = ?range,
                "Deferring packing request until the channel accepts it"
            );
            PackSend::Deferred
        }
        Err(tokio::sync::mpsc::error::TrySendError::Closed(_req)) => {
            tracing::error!(
                target = "irys::packing",
                storage_module.id = %module.id,
                storage_module.packing_interval = ?range,
                "Packing channel closed; failed to enqueue repacking request"
            );
            PackSend::Deferred
        }
    }
}

/// Outcome of one non-blocking send to the packing channel.
pub(crate) enum PackSend {
    Accepted,
    /// The channel is full or closed. The caller keeps the range.
    Deferred,
    /// The request is not valid. An unassigned module is not retried.
    Rejected,
}

/// An assignment update, kept while its epoch block is not in the block
/// index.
#[derive(Clone, Debug)]
struct UnindexedUpdate {
    assignments: Arc<Vec<PartitionAssignment>>,
    epoch_height: u64,
    epoch_block_hash: H256,
    in_sync: bool,
}

/// One span `tick` still has to send.
///
/// `while_uninitialized` is a rollback or assignment repack: only offsets
/// that are still `Uninitialized` are sent, and the span is dropped when
/// none remain. A checksum repair is sent whole, including when its label
/// is `Entropy`.
#[derive(Clone, Copy)]
struct PendingSpan {
    range: PartitionChunkRange,
    while_uninitialized: bool,
}

impl std::fmt::Debug for StorageModuleServiceInner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StorageModuleServiceInner")
            .field("index_heal_needs_retry", &self.index_heal_needs_retry)
            .finish_non_exhaustive()
    }
}

impl StorageModuleServiceInner {
    /// Create a new StorageModuleServiceInner instance
    #[expect(
        clippy::too_many_arguments,
        reason = "service constructor passes runtime dependencies directly"
    )]
    pub fn new(
        storage_modules: Arc<RwLock<Vec<Arc<StorageModule>>>>,
        block_index: BlockIndexReadGuard,
        block_tree: BlockTreeReadGuard,
        db: DatabaseProvider,
        service_senders: ServiceSenders,
        config: Config,
        identity: ChainIdentity,
        shutdown: Shutdown,
    ) -> Self {
        Self {
            storage_modules,
            block_index,
            block_tree,
            db,
            service_senders,
            config,
            shutdown,
            resize_task: None,
            resize_done: None,
            index_heal_needs_retry: true, // force heal until first pass reports clean
            identity,
            last_decisions: HashMap::new(),
            unindexed: None,
            last_unplaced: Vec::new(),
            non_mining_warned: false,
            pending_ranges: HashMap::new(),
            #[cfg(test)]
            heal_probe: None,
        }
    }

    fn index_heal_ctx(&self) -> IndexHealCtx<'_> {
        IndexHealCtx {
            storage_modules: &self.storage_modules,
            block_index: &self.block_index,
            block_tree: &self.block_tree,
            db: &self.db,
            service_senders: &self.service_senders,
            config: &self.config,
        }
    }

    async fn run_index_heal(&mut self) -> HealOutcome {
        let outcome = heal_ledger_data_indexes(&self.index_heal_ctx(), &self.shutdown).await;
        self.index_heal_needs_retry = outcome.needs_retry;
        outcome
    }

    /// Assignment updates go through [`Self::apply_assignment`], which stops
    /// the node on a drive fault. A repack only records its span. A migrated
    /// block indexes transactions infallibly (errors are logged; index heal
    /// repairs any skipped block).
    async fn on_message(&mut self, msg: StorageModuleServiceMessage) -> eyre::Result<()> {
        match msg {
            StorageModuleServiceMessage::RepackUninitialized { module_id, range } => {
                self.defer_uninitialized_repack(module_id, range);
                Ok(())
            }
            StorageModuleServiceMessage::BlockMigrated(block_header, all_txs) => {
                let guard = StorageModulesReadGuard::new(Arc::clone(&self.storage_modules));
                if let Err(error) = migration::on_block_migrated(
                    Arc::clone(&block_header),
                    all_txs,
                    self.block_index.read(),
                    &guard,
                    &self.service_senders,
                    &self.config,
                    #[cfg(test)]
                    None,
                )
                .await
                {
                    error!(
                        block.height = block_header.height,
                        block.hash = %block_header.block_hash,
                        ?error,
                        "chunk migration failed for block; continuing with later blocks"
                    );
                    // The failed registration does not retry its own rows.
                    // Those rows can belong to an assignment a rollback already
                    // removed. The heal replays the canonical block against
                    // the assignments that are current when it runs.
                    self.index_heal_needs_retry = true;
                }
                Ok(())
            }
            other => self.apply_assignment(other).await,
        }
    }

    async fn handle_message(&mut self, msg: StorageModuleServiceMessage) -> eyre::Result<()> {
        match msg {
            StorageModuleServiceMessage::PartitionAssignmentsUpdated {
                assignments,
                epoch_height,
                epoch_block_hash,
                in_sync,
                applied,
            } => {
                self.handle_partition_assignments_update(
                    UnindexedUpdate {
                        assignments,
                        epoch_height,
                        epoch_block_hash,
                        in_sync,
                    },
                    applied,
                )
                .await?
            }
            // `on_message` handles these. `apply_assignment` must not see them.
            StorageModuleServiceMessage::RepackUninitialized { .. }
            | StorageModuleServiceMessage::BlockMigrated(..) => {}
        }
        Ok(())
    }

    /// Try once. A full, closed, or rejected send is kept for `tick` only
    /// while an offset in the span is still `Uninitialized`.
    fn defer_uninitialized_repack(&mut self, module_id: usize, range: PartitionChunkRange) {
        let module = {
            let guard = self.storage_modules.read().unwrap();
            guard.iter().find(|module| module.id == module_id).cloned()
        };
        let Some(module) = module else {
            warn!(
                storage_module.id = module_id,
                "uninitialized repack has no storage module"
            );
            return;
        };
        if module.partition_assignment().is_none() {
            return;
        }
        let mut existing = self.pending_ranges.remove(&module_id).unwrap_or_default();
        let mut added = Vec::new();
        self.enqueue_uninitialized_span(&module, range, &mut added);
        for span in added {
            if !existing
                .iter()
                .any(|kept| kept.while_uninitialized && kept.range == span.range)
            {
                existing.push(span);
            }
        }
        if !existing.is_empty() {
            self.pending_ranges.insert(module_id, existing);
        }
    }

    /// Apply one assignment update. A drive transition fault stops the node
    /// inside `hold`, while its transition lock is held. Tests can opt in to
    /// receiving that fault here. Any other error aborts the service.
    async fn apply_assignment(&mut self, msg: StorageModuleServiceMessage) -> eyre::Result<()> {
        self.handle_message(msg).await
    }

    fn spawn_disk_lanes(&self) -> DiskLaneSet {
        let modules = {
            let guard = self.storage_modules.read().unwrap();
            guard.clone()
        };
        let mut single_handles = Vec::new();
        let mut hdd_groups: std::collections::BTreeMap<
            irys_domain::IoDeviceId,
            Vec<Arc<StorageModule>>,
        > = std::collections::BTreeMap::new();

        for module in modules {
            if module.media_class() == irys_types::MediaClass::Hdd {
                hdd_groups
                    .entry(module.io_device_id())
                    .or_default()
                    .push(module);
            } else {
                match module.spawn_disk_lane() {
                    Ok(Some(handle)) => single_handles.push((module, handle)),
                    Ok(None) => {}
                    Err(error) => {
                        error!(
                            "Couldn't start disk lane for storage_module {}: {error}",
                            module.id
                        );
                    }
                }
            }
        }

        let mut hdd_handles = Vec::new();
        for (device_id, group) in hdd_groups {
            let module_ids: Vec<usize> = group.iter().map(|m| m.id).collect();
            match StorageModule::spawn_hdd_device_lane(device_id, group.clone()) {
                Ok(Some((device, handle))) => {
                    tracing::info!(
                        %device_id,
                        ?module_ids,
                        "Started shared HDD device lane"
                    );
                    hdd_handles.push((device, group, handle));
                }
                Ok(None) => {}
                Err(error) => {
                    error!(
                        %device_id,
                        ?module_ids,
                        "Couldn't start shared HDD device lane: {error}"
                    );
                }
            }
        }

        DiskLaneSet {
            single_handles,
            hdd_handles,
        }
    }

    fn start_partition_resize(&mut self) -> eyre::Result<()> {
        if self.resize_task.is_some() {
            return Ok(());
        }
        let epoch = self.block_tree.read().canonical_epoch_snapshot();
        let Some(resize) = epoch.finalized_partition_resize(self.block_index.read())? else {
            return Ok(());
        };
        if self.resize_done == Some(resize.activation_hash) {
            return Ok(());
        }
        // Finality is irreversible. The block index is a shared read handle;
        // clone modules out of the registry lock before any disk IO and run
        // migration on the blocking pool rather than on this service's tick.
        let modules = self.storage_modules.read().unwrap().clone();
        self.resize_task = Some(tokio::task::spawn_blocking(move || {
            let mut all_done = true;
            for module in modules {
                match module.finalize_partition_resize(&resize) {
                    Ok(true) => tracing::info!(
                        storage_module.id = module.id,
                        activation.height = resize.activation_height,
                        retained_chunks = resize.params.partition_chunks,
                        "Completed finalized partition resize"
                    ),
                    Ok(false) => {}
                    Err(e) => {
                        all_done = false;
                        error!(
                            storage_module.id = module.id,
                            "partition resize failed; will retry: {e:?}"
                        );
                    }
                }
            }
            all_done.then_some(resize.activation_hash)
        }));
        Ok(())
    }

    #[tracing::instrument(level = "trace", skip_all)]
    async fn tick(&mut self) {
        if self
            .resize_task
            .as_ref()
            .is_some_and(tokio::task::JoinHandle::is_finished)
        {
            match self.resize_task.take().expect("finished task").await {
                Ok(Some(activation_hash)) => self.resize_done = Some(activation_hash),
                Ok(None) => {}
                Err(e) => error!("partition resize worker failed; will retry: {e:?}"),
            }
        }
        if let Err(e) = self.start_partition_resize() {
            error!("finalized partition resize failed; will retry: {e:?}");
        }
        let storage_modules = {
            let guard = self.storage_modules.read().unwrap();
            guard.clone()
        };

        for sm in storage_modules.iter() {
            // Repair stays queued while the lane is up. The lane early-continue
            // below must not skip it. Confirm recall suspects first, on this
            // thread: the mining thread must not take `sync_in_progress`.
            sm.confirm_crc_suspects();
            self.enqueue_crc_repairs(sm);
            self.enqueue_regrown_suffix(sm);
            if sm.disk_lane_running() {
                sm.wake_disk_lane();
                continue;
            }
            // The lane thread is the flush and the sweep. This path covers a
            // module whose thread failed to start.
            if sm.has_pending_writes() {
                // Check the configured per-submodule batch threshold once per
                // service tick, not once per ingested chunk.
                if let Err(e) = sm.sync_pending_chunks() {
                    error!(
                        "Couldn't sync buffered chunks for storage_module {}: {}",
                        sm.id, e
                    );
                }
                // `last_pending_write` is monotonic. Force only an idle tail;
                // active ingress continues to benefit from striped batches.
                if sm.has_pending_writes()
                    && sm.last_pending_write().elapsed() > Duration::from_secs(5)
                    && let Err(e) = sm.force_sync_pending_chunks()
                {
                    error!(
                        "Couldn't flush idle pending chunks for storage_module {}: {}",
                        sm.id, e
                    );
                }
            }
            sm.pump_entropy_reads();
        }
    }

    /// One verdict input per open module, in id order, from the module's
    /// in-memory record of its packing file. Files are never read here: every
    /// write path updates that record. Every configured drive is open, so the
    /// ids are the configured path indexes. Returns the inputs and the module
    /// id of each entry.
    fn runtime_drives(
        &self,
        modules: &BTreeMap<usize, Arc<StorageModule>>,
    ) -> (Vec<(PathBuf, DriveFile)>, Vec<usize>) {
        let ids: Vec<usize> = modules.keys().copied().collect();
        let drives = ids
            .iter()
            .map(|id| {
                let path = modules[id]
                    .first_submodule_path()
                    .map(Path::to_path_buf)
                    .unwrap_or_default();
                (path, DriveFile::Recorded(modules[id].recorded_params()))
            })
            .collect();
        (drives, ids)
    }

    /// Runs the drive verdict over the open modules and applies it. Only what
    /// differs from a module's in-memory state is changed. Destructive
    /// transitions wait until the epoch block is in the block index.
    #[tracing::instrument(level = "trace", skip_all, err, fields(epoch.height = update.epoch_height))]
    async fn handle_partition_assignments_update(
        &mut self,
        update: UnindexedUpdate,
        applied: Option<tokio::sync::oneshot::Sender<()>>,
    ) -> eyre::Result<()> {
        let modules: BTreeMap<usize, Arc<StorageModule>> = {
            let modules_guard = self.storage_modules.read().unwrap();
            modules_guard
                .iter()
                .map(|module| (module.id, module.clone()))
                .collect()
        };
        // Not indexed yet: apply it again once it is. Indexed under another
        // hash: an orphaned branch, never applied destructively. Each drive's
        // worker checks the index again under its recovery gate.
        let indexed = self.block_index.read().get_item(update.epoch_height);
        self.unindexed = indexed.is_none().then(|| update.clone());
        let indexed_hash = indexed.map(|item| item.block_hash);
        let indexed_at_handler = indexed_hash == Some(update.epoch_block_hash);
        let orphaned = indexed_hash.is_some_and(|hash| hash != update.epoch_block_hash);
        let UnindexedUpdate {
            assignments,
            epoch_height,
            epoch_block_hash,
            in_sync,
            ..
        } = update;
        let identity = self.identity;
        let (drives, ids) = self.runtime_drives(&modules);
        let inputs = VerdictInputs {
            drives: &drives,
            assignments: &assignments,
            epoch_height,
            in_sync,
            identity: &identity,
        };
        let verdict = drive_verdict::decide(&inputs);

        if orphaned {
            warn!(
                epoch.height = epoch_height,
                epoch.block_hash = %epoch_block_hash,
                "assignment update is from an orphaned branch: drives it would change are only parked"
            );
        } else {
            self.log_changed_decisions(&ids, &verdict, &inputs);
        }
        for decision in &verdict.decisions {
            let module = &modules[&ids[decision.id]];
            if orphaned {
                // An orphaned update places, moves, stamps and clears
                // nothing. A drive already on its assignment stays; any
                // other drive it would change is parked until the canonical
                // update decides.
                let stays = decision
                    .action
                    .assignment()
                    .is_some_and(|next| module.partition_assignment() == Some(next));
                if !stays {
                    self.idle_module(module);
                }
                continue;
            }
            self.apply_decision(
                module,
                decision,
                epoch_height,
                epoch_block_hash,
                indexed_at_handler,
            )
            .await?;
        }
        self.warn_if_assigned_without_mining(&modules);
        if let Some(applied) = applied {
            let _ = applied.send(());
        }

        // After assignments settle: gap-scan + index backfill for every local
        // SM on a data ledger. Incomplete blocks soft-skip and retry periodically.
        self.run_index_heal().await;

        Ok(())
    }

    /// Log each changed decision. Waits that need operator attention are
    /// WARN. Self-clearing waits and other decisions are INFO.
    fn log_changed_decisions(
        &mut self,
        ids: &[usize],
        verdict: &Verdict,
        inputs: &VerdictInputs<'_>,
    ) {
        macro_rules! log_decision {
            ($level:ident, $id:expr, $decision:expr, $recorded_hash:expr, $recorded_iterations:expr, $target:expr) => {
                $level!(
                    storage_module.id = $id,
                    storage_module.path = %$decision.path.display(),
                    drive.verdict = $decision.verdict.name(),
                    drive.reason = %$decision.verdict.reason(),
                    drive.action = $decision.action.name(),
                    partition.recorded_hash = ?$recorded_hash,
                    partition.recorded_iterations = ?$recorded_iterations,
                    partition.hash = ?$target.map(|pa| pa.partition_hash),
                    partition.packing = ?$target.map(|pa| pa.packing),
                    partition.ledger_id = ?$target.and_then(|pa| pa.ledger_id),
                    partition.slot_index = ?$target.and_then(|pa| pa.slot_index),
                    epoch.height = inputs.epoch_height,
                    "drive verdict changed"
                );
            };
        }
        for decision in &verdict.decisions {
            let id = ids[decision.id];
            let now = (decision.verdict.clone(), decision.action.clone());
            if self.last_decisions.get(&id) == Some(&now) {
                continue;
            }
            let target = decision.action.assignment();
            let wait_reason = match decision.verdict {
                DriveVerdict::Wait(reason) => Some(reason),
                DriveVerdict::Ours | DriveVerdict::Empty | DriveVerdict::Released => None,
            };
            let recorded_hash = wait_reason.map(|reason| match reason {
                WaitReason::DuplicateHolder(hash)
                | WaitReason::RecordedNewerThanEpoch(hash)
                | WaitReason::NoTrustedHeight(hash)
                | WaitReason::NotProvablyReleased(hash) => hash,
            });
            let recorded_iterations = match &inputs.drives[decision.id].1 {
                DriveFile::Recorded(params) => params.entropy_packing_iterations,
                DriveFile::Missing => None,
            };
            if matches!(
                wait_reason,
                Some(
                    WaitReason::DuplicateHolder(_)
                        | WaitReason::NotProvablyReleased(_)
                        | WaitReason::NoTrustedHeight(_)
                )
            ) {
                log_decision!(
                    warn,
                    id,
                    decision,
                    recorded_hash,
                    recorded_iterations,
                    target
                );
            } else {
                log_decision!(
                    info,
                    id,
                    decision,
                    recorded_hash,
                    recorded_iterations,
                    target
                );
            }
            self.last_decisions.insert(id, now);
        }
        let hashes: Vec<H256> = verdict.unplaced.iter().map(|a| a.partition_hash).collect();
        if hashes != self.last_unplaced {
            for assignment in &verdict.unplaced {
                warn!(
                    partition.hash = %assignment.partition_hash,
                    partition.ledger_id = ?assignment.ledger_id,
                    partition.slot_index = ?assignment.slot_index,
                    "no configured drive holds or receives this assigned partition"
                );
            }
            self.last_unplaced = hashes;
        }
    }

    /// A node converted from a mining mode keeps the partitions its drives
    /// hold. It will not mine them, and the network cannot reassign a slot
    /// that is still pledged, so the capacity is stranded. Say so once, after
    /// the first update that leaves a module assigned, rather than leaving
    /// the operator to infer it from packing on a node expected to go quiet.
    fn warn_if_assigned_without_mining(&mut self, modules: &BTreeMap<usize, Arc<StorageModule>>) {
        let node_mode = self.config.node_config.node_mode;
        if self.non_mining_warned || node_mode.mines() {
            return;
        }
        let assigned = modules
            .values()
            .filter(|module| module.partition_assignment().is_some())
            .count();
        if assigned > 0 {
            self.non_mining_warned = true;
            warn!(
                "node_mode {node_mode:?} does not mine, but {assigned} storage module(s) \
                 still hold partition assignments. This node keeps packing them and keeps \
                 their slots pledged without ever mining them. Submit unpledge commitments \
                 for those partitions if you meant to release the capacity."
            );
        }
    }

    /// Apply one drive's selected transition and pack what the module says.
    /// `hold` stops the node on a drive fault while the transition lock is
    /// held. Tests can opt in to receiving the fault. The transition runs on
    /// the blocking pool because a wipe or slot exit writes the whole drive.
    async fn apply_decision(
        &mut self,
        module: &Arc<StorageModule>,
        decision: &DriveDecision,
        epoch_height: u64,
        epoch_block_hash: H256,
        indexed_at_handler: bool,
    ) -> Result<(), DriveFault> {
        if decision.action == DriveAction::Idle {
            self.idle_module(module);
            return Ok(());
        }
        let action = decision.action.clone();
        let stamp_v2 = decision.stamp_v2;
        let drive = Arc::clone(module);
        let block_index = self.block_index.clone();
        // `hold` aborts on a fault or panic before its transition lock is
        // released. A cancelled task held no drive lock, so stop here.
        let held = match tokio::task::spawn_blocking(move || {
            // The shared recovery gate keeps a partition recovery from
            // truncating the block index until `hold` returns, so the epoch
            // checked here is still indexed when a destructive move runs.
            let _gate = drive.lock_index_recovery_shared();
            let indexed_hash = block_index
                .read()
                .get_item(epoch_height)
                .map(|item| item.block_hash);
            let epoch_indexed = indexed_hash == Some(epoch_block_hash);
            // A recovery after the handler's read can replace or remove this
            // epoch. Then the update is orphaned: it changes nothing, and a
            // drive not already on its assignment parks.
            let orphaned = !epoch_indexed && (indexed_hash.is_some() || indexed_at_handler);
            if orphaned {
                if drive.partition_assignment().is_some()
                    && drive.partition_assignment() == action.assignment()
                {
                    Ok(Held::Kept)
                } else {
                    Ok(Held::Deferred)
                }
            } else if action.is_destructive() && !epoch_indexed {
                Ok(Held::Deferred)
            } else {
                drive.hold(action, epoch_height, stamp_v2 && epoch_indexed)
            }
        })
        .await
        {
            Ok(held) => held?,
            Err(join) => {
                let fault = module.drive_fault(
                    "apply the drive transition",
                    eyre::eyre!("the blocking task did not finish: {join}"),
                );
                let message = format!("{fault}; stopping the node");
                error!("{message}");
                stop_node_for_drive_fault(&message);
            }
        };
        match held {
            Held::Deferred => {
                info!(
                    storage_module.id = module.id,
                    epoch.height = epoch_height,
                    "drive transition deferred: its epoch block is not in the block index or was replaced; the module is parked"
                );
                self.idle_module(module);
            }
            Held::Kept => {}
            Held::Adopted => self.enqueue_uninitialized(module),
            // Entropy and Data stay. Send only a span the channel has not
            // accepted that is still Uninitialized.
            Held::GainedLedger => self.enqueue_deferred_uninitialized(module),
            Held::LeftSlot(spans) => {
                info!(
                    storage_module.id = module.id,
                    packing.spans = spans.len(),
                    "storage module left its ledger slot; entropy kept, old slot data uninitialized"
                );
                // Repack spans the channel did not accept belong to the old
                // slot: the exit turned what still needs packing into
                // Uninitialized, sent below. A deferred checksum repair is
                // for entropy the exit kept, so it stays.
                if let Some(spans) = self.pending_ranges.get_mut(&module.id) {
                    spans.retain(|span| !span.while_uninitialized);
                    if spans.is_empty() {
                        self.pending_ranges.remove(&module.id);
                    }
                }
                self.enqueue_uninitialized(module);
            }
            Held::Reset(range) => self.enqueue_packing(module, PartitionChunkRange(range)),
            Held::Released(range) => {
                // The module is unassigned. Do not pack a span the channel deferred.
                self.pending_ranges.remove(&module.id);
                info!(
                    storage_module.id = module.id,
                    packing.interval = ?range,
                    "released storage module wiped; it records no partition now"
                );
            }
        }
        Ok(())
    }

    /// Apply the deferred update again once its epoch block is in the block
    /// index. A different block at that height means the update came from
    /// an orphaned branch: it is dropped, and the canonical update that
    /// replaced it decides.
    async fn retry_unindexed(&mut self) -> eyre::Result<()> {
        let Some(update) = &self.unindexed else {
            return Ok(());
        };
        let Some(item) = self.block_index.read().get_item(update.epoch_height) else {
            return Ok(());
        };
        let update = self.unindexed.take().expect("checked above");
        if item.block_hash != update.epoch_block_hash {
            info!(
                epoch.height = update.epoch_height,
                "deferred assignment update is not the indexed epoch block; dropped"
            );
            return Ok(());
        }
        self.apply_assignment(StorageModuleServiceMessage::PartitionAssignmentsUpdated {
            assignments: update.assignments,
            epoch_height: update.epoch_height,
            epoch_block_hash: update.epoch_block_hash,
            in_sync: update.in_sync,
            applied: None,
        })
        .await
    }

    /// Idle: no assignment in memory, file and bytes untouched.
    fn idle_module(&mut self, module: &Arc<StorageModule>) {
        if let Some(held) = module.park_assignment() {
            warn!(
                storage_module.id = module.id,
                partition.hash = %held.partition_hash,
                partition.ledger_id = ?held.ledger_id,
                partition.slot_index = ?held.slot_index,
                "storage module parked: the canonical epoch does not let it keep this assignment yet; its file and bytes are kept"
            );
        }
        // The module cannot pack. A span kept for a full channel is dropped.
        self.pending_ranges.remove(&module.id);
    }

    /// Send every Uninitialized span of `module`. A full channel keeps them.
    fn enqueue_uninitialized(&mut self, module: &Arc<StorageModule>) {
        let mut deferred = Vec::new();
        for interval in module.get_intervals(irys_domain::ChunkType::Uninitialized) {
            self.enqueue_uninitialized_span(module, PartitionChunkRange(interval), &mut deferred);
        }
        if !deferred.is_empty() {
            self.pending_ranges
                .entry(module.id)
                .or_default()
                .extend(deferred);
        }
    }

    /// Send the deferred spans. A rollback or assignment repack sends only
    /// the part that is still `Uninitialized`. A checksum repair is sent
    /// whole. A full channel keeps the span for `tick`.
    fn enqueue_deferred_uninitialized(&mut self, module: &Arc<StorageModule>) {
        let Some(waiting) = self.pending_ranges.remove(&module.id) else {
            return;
        };
        let mut deferred = Vec::new();
        for span in waiting {
            if span.while_uninitialized {
                self.enqueue_uninitialized_span(module, span.range, &mut deferred);
            } else if matches!(
                self.try_enqueue_packing(module, span.range),
                PackSend::Deferred
            ) {
                deferred.push(span);
            }
        }
        if !deferred.is_empty() {
            self.pending_ranges.insert(module.id, deferred);
        }
    }

    /// Ask the packing service to fill the range. A full or closed channel
    /// does not fail the assignment update: `tick` sends the span later.
    fn enqueue_packing(&mut self, module: &Arc<StorageModule>, range: PartitionChunkRange) {
        // This span replaces any range the channel has not accepted. The
        // reset already cleared the old bytes.
        self.pending_ranges.remove(&module.id);
        if matches!(self.try_enqueue_packing(module, range), PackSend::Deferred) {
            self.pending_ranges.insert(
                module.id,
                vec![PendingSpan {
                    range,
                    while_uninitialized: true,
                }],
            );
        }
    }

    /// No partition assignment is not a warning: packing cannot run.
    fn try_enqueue_packing(
        &self,
        module: &Arc<StorageModule>,
        range: PartitionChunkRange,
    ) -> PackSend {
        send_packing_request(&self.service_senders.packing_sender(), module, range)
    }

    /// Hand checksum mismatches and failed packs to the packing queue. A
    /// full channel keeps each range here, as one interval. An unassigned
    /// module drops both.
    fn enqueue_crc_repairs(&mut self, module: &Arc<StorageModule>) {
        if module.partition_assignment().is_none() {
            // The module cannot pack. Leaving the range queued makes every
            // later tick expand it and try again.
            let _dropped = module.take_crc_repair_ranges();
            let _dropped_packs = module.take_packing_ranges();
            self.pending_ranges.remove(&module.id);
            return;
        }

        let mut waiting = self.pending_ranges.remove(&module.id).unwrap_or_default();
        waiting.extend(
            module
                .take_crc_repair_ranges()
                .into_iter()
                .map(|interval| PendingSpan {
                    range: PartitionChunkRange(interval),
                    while_uninitialized: false,
                }),
        );
        // A failed pack left these spans uninitialized. Resend only the part
        // that still is.
        waiting.extend(
            module
                .take_packing_ranges()
                .into_iter()
                .map(|interval| PendingSpan {
                    range: PartitionChunkRange(interval),
                    while_uninitialized: true,
                }),
        );
        let mut deferred = Vec::new();
        for span in waiting {
            if span.while_uninitialized {
                self.enqueue_uninitialized_span(module, span.range, &mut deferred);
                continue;
            }
            match self.try_enqueue_packing(module, span.range) {
                PackSend::Accepted => {}
                PackSend::Deferred => deferred.push(span),
                PackSend::Rejected => {
                    // `new` failed while the module is still assigned: the
                    // range does not fit the partition. Put that range back.
                    // An assignment cleared during the send is not retried.
                    if module.partition_assignment().is_some() {
                        module.requeue_crc_repair_range(span.range.0);
                    }
                }
            }
        }
        if !deferred.is_empty() {
            self.pending_ranges.insert(module.id, deferred);
        }
    }

    /// Pack the suffix a growing partition bound re-exposed. Only its
    /// `Uninitialized` spans are sent; a span the channel does not accept is
    /// kept with the other deferred ranges and sent by a later tick.
    fn enqueue_regrown_suffix(&mut self, module: &Arc<StorageModule>) {
        let Some(range) = module.take_regrown_suffix() else {
            return;
        };
        if module.partition_assignment().is_none() {
            // Assignment packs the module up to the bound then in force.
            return;
        }
        let mut deferred = Vec::new();
        for overlap in module.uninitialized_spans_overlapping(range) {
            let span = PartitionChunkRange(overlap);
            match self.try_enqueue_packing(module, span) {
                PackSend::Accepted | PackSend::Rejected => {}
                PackSend::Deferred => deferred.push(PendingSpan {
                    range: span,
                    while_uninitialized: true,
                }),
            }
        }
        if !deferred.is_empty() {
            self.pending_ranges
                .entry(module.id)
                .or_default()
                .extend(deferred);
        }
    }

    /// Send offsets in `range` that are still `Uninitialized`. A full, closed,
    /// or rejected send stays in `deferred`. No such offset drops the span.
    fn enqueue_uninitialized_span(
        &mut self,
        module: &Arc<StorageModule>,
        range: PartitionChunkRange,
        deferred: &mut Vec<PendingSpan>,
    ) {
        for overlap in module.uninitialized_spans_overlapping(range.0) {
            let range = PartitionChunkRange(overlap);
            let kept = PendingSpan {
                range,
                while_uninitialized: true,
            };
            match self.try_enqueue_packing(module, range) {
                PackSend::Accepted => {}
                PackSend::Deferred => deferred.push(kept),
                PackSend::Rejected => {
                    if module.partition_assignment().is_some() {
                        deferred.push(kept);
                    }
                }
            }
        }
    }
}

/// mpsc style service wrapper for the Storage Module Service
impl StorageModuleService {
    /// Spawn a new StorageModule service
    #[expect(
        clippy::too_many_arguments,
        reason = "spawn_service passes runtime dependencies directly"
    )]
    #[tracing::instrument(level = "trace", skip_all, name = "spawn_service_storage_module")]
    pub fn spawn_service(
        rx: UnboundedReceiver<Traced<StorageModuleServiceMessage>>,
        storage_modules: Arc<RwLock<Vec<Arc<StorageModule>>>>,
        block_index: BlockIndexReadGuard,
        block_tree: BlockTreeReadGuard,
        db: DatabaseProvider,
        service_senders: ServiceSenders,
        config: &Config,
        identity: ChainIdentity,
        runtime_handle: tokio::runtime::Handle,
    ) -> TokioServiceHandle {
        tracing::info!("Spawning storage module service");

        let (shutdown_tx, shutdown_rx) = reth::tasks::shutdown::signal();
        // Clone for Inner so heal can bail on shutdown without threading cancel
        // through the message API. Shares the same signal as the run-loop poll.
        let shutdown_for_inner = shutdown_rx.clone();

        let config = config.clone();

        let handle = runtime_handle.spawn(
            async move {
                let pending_storage_module_service = Self {
                    shutdown: shutdown_rx,
                    msg_rx: rx,
                    inner: StorageModuleServiceInner::new(
                        storage_modules,
                        block_index,
                        block_tree,
                        db,
                        service_senders,
                        config,
                        identity,
                        shutdown_for_inner,
                    ),
                };
                pending_storage_module_service
                    .start()
                    .await
                    .expect("StorageModule Service encountered an irrecoverable error")
            }
            .instrument(tracing::Span::current()),
        );

        TokioServiceHandle {
            name: "storage_module_service".to_string(),
            handle,
            shutdown_signal: shutdown_tx,
        }
    }

    /// One periodic heal. A test probe sleeps in place of the real pass.
    async fn periodic_index_heal(&mut self) {
        #[cfg(test)]
        if let Some(probe) = self.inner.heal_probe.clone() {
            probe.record_pass_start();
            tokio::time::sleep(probe.hold).await;
            self.inner.index_heal_needs_retry = true;
            return;
        }
        self.inner.run_index_heal().await;
    }

    #[tracing::instrument(name = "storage_module_service_start", level = "trace", skip_all, err)]
    async fn start(mut self) -> eyre::Result<()> {
        tracing::info!("starting StorageModule Service");
        let _lanes = self.inner.spawn_disk_lanes();

        let mut interval = tokio::time::interval(Duration::from_secs(1));
        interval.tick().await; // Skip first immediate tick
        let mut heal_interval = tokio::time::interval(INDEX_HEAL_RETRY_INTERVAL);
        heal_interval.tick().await; // Skip the first immediate tick: the startup assignment update runs the first heal

        loop {
            tokio::select! {
                biased;

                _ = &mut self.shutdown => {
                    tracing::info!("Shutdown signal received for storage module service");
                    break;
                }
                msg = self.msg_rx.recv() => {
                    match msg {
                        Some(traced) => {
                            let (msg, parent_span) = traced.into_parts();
                            let span = tracing::trace_span!(parent: &parent_span, "storage_module_handle_message");
                            self.inner.on_message(msg).instrument(span).await?;
                        }
                        None => {
                            tracing::warn!("Message channel closed unexpectedly");
                            break;
                        }
                    }
                }
                // Only when the last pass left unrepaired work (multi-pass cap /
                // soft-skips). Healthy nodes stay quiet between epochs.
                _ = heal_interval.tick(), if self.inner.index_heal_needs_retry => {
                    let started = tokio::time::Instant::now();
                    self.periodic_index_heal().await;
                    // A pass that lasts one period returns with the next tick
                    // already due. This arm is ahead of the 1s arm, so another
                    // pass would start first. CRC repair runs only on that 1s
                    // arm. Wait one period from now.
                    if started.elapsed() >= INDEX_HEAL_RETRY_INTERVAL {
                        heal_interval.reset();
                    }
                }
                _ = interval.tick() => {
                    #[cfg(test)]
                    if let Some(probe) = &self.inner.heal_probe {
                        probe.record_fast_tick();
                    }
                    self.inner.retry_unindexed().await?;
                    self.inner.tick().await;
                }
            }
        }

        tracing::debug!(custom.amount_of_messages = ?self.msg_rx.len(), "processing last in-bound messages before shutdown");
        while let Ok(traced) = self.msg_rx.try_recv() {
            let (msg, parent_span) = traced.into_parts();
            let span = tracing::trace_span!(parent: &parent_span, "storage_module_handle_message");
            self.inner.on_message(msg).instrument(span).await?
        }

        if let Some(task) = self.inner.resize_task.take()
            && let Err(e) = task.await
        {
            error!("partition resize worker failed during shutdown: {e:?}");
        }
        tracing::info!("shutting down StorageModule Service gracefully");
        Ok(())
    }
}

struct DiskLaneSet {
    single_handles: Vec<(Arc<StorageModule>, JoinHandle<()>)>,
    hdd_handles: Vec<(
        Arc<irys_domain::HddDevice>,
        Vec<Arc<StorageModule>>,
        JoinHandle<()>,
    )>,
}

impl Drop for DiskLaneSet {
    fn drop(&mut self) {
        for (module, _) in &self.single_handles {
            module.stop_disk_lane();
        }
        for (device, modules, _) in &self.hdd_handles {
            device.request_stop();
            for module in modules {
                module.stop_disk_lane();
            }
        }
        for (_, handle) in self.single_handles.drain(..) {
            if let Err(payload) = handle.join() {
                error!("disk lane thread panicked: {payload:?}");
            }
        }
        for (_, _, handle) in self.hdd_handles.drain(..) {
            if let Err(payload) = handle.join() {
                error!("HDD device lane thread panicked: {payload:?}");
            }
        }
    }
}

#[cfg(test)]
mod assignment_reset_tests {
    use super::*;
    use crate::services::ServiceSenders;
    use irys_database::{
        DatabaseProvider, DatabaseProviderTestExt as _, db::IrysDatabaseExt as _,
        insert_block_header, insert_tx_header,
    };
    use irys_domain::{
        BlockIndex, BlockTree, BlockTreeReadGuard, ChunkType, PackingParams,
        RegistrationPausePoint, StorageModule, StorageModuleInfo,
        block_index_guard::BlockIndexReadGuard,
    };
    use irys_testing_utils::{
        IrysBlockHeaderTestExt as _, new_mock_signed_header, utils::TempDirBuilder,
    };
    use irys_types::{
        Config, ConsensusConfig, ConsensusOptions, DataLedger, H256, IrysAddress, LedgerIndexItem,
        NodeConfig, NodeMode, PartitionChunkOffset, StorageSubmodulesConfig, StorageSyncConfig, ii,
        partition::PartitionAssignment, partition_chunk_offset_ie, partition_chunk_offset_ii,
        partition_packing::PartitionPacking,
    };
    use rstest::rstest;
    use std::{
        os::unix::fs::{FileExt as _, PermissionsExt as _},
        sync::{
            Arc, RwLock,
            atomic::{AtomicU64, Ordering},
        },
        time::Duration,
    };
    use tokio::sync::mpsc::error::TrySendError;

    const GENESIS: H256 = H256::repeat_byte(0x9E);
    const INDEXED_HEIGHTS: std::ops::RangeInclusive<u64> = 0..=100;
    const UNINDEXED_HEIGHT: u64 = 500;

    fn epoch_hash(height: u64) -> H256 {
        H256::from_low_u64_be(0xE_0000 + height)
    }

    fn index_epoch(block_index: &BlockIndexReadGuard, height: u64) {
        block_index
            .read()
            .push_item(
                &irys_types::BlockIndexItem {
                    block_hash: epoch_hash(height),
                    ..Default::default()
                },
                height,
            )
            .expect("index item");
    }

    struct Harness {
        _tmp: irys_testing_utils::tempfile::TempDir,
        _shutdown_tx: reth::tasks::shutdown::Signal,
        receivers: crate::services::ServiceReceivers,
        inner: StorageModuleServiceInner,
        module: Arc<StorageModule>,
        path: PathBuf,
    }

    fn harness(ledger_id: Option<u32>) -> Harness {
        open_harness_with(ledger_id, |_| {}, true)
    }

    fn open_harness(ledger_id: Option<u32>, configure: impl FnOnce(&mut NodeConfig)) -> Harness {
        open_harness_with(ledger_id, configure, true)
    }

    fn open_harness_with(
        ledger_id: Option<u32>,
        configure: impl FnOnce(&mut NodeConfig),
        stamp_v2: bool,
    ) -> Harness {
        let tmp = TempDirBuilder::new().build();
        let mut node_config = NodeConfig::testing();
        node_config.node_mode = NodeMode::Miner;
        node_config.base_directory = tmp.path().to_path_buf();
        node_config.consensus = ConsensusOptions::Custom(ConsensusConfig {
            chunk_size: 32,
            num_chunks_in_partition: 10,
            ..ConsensusConfig::testing()
        });
        configure(&mut node_config);
        let submodules = StorageSubmodulesConfig::load_for_test(tmp.path().to_path_buf(), 1)
            .expect("submodules");
        let config = Config::new_with_random_peer_id(node_config);
        let assignment = PartitionAssignment {
            partition_hash: H256::repeat_byte(0x21),
            miner_address: config.node_config.miner_address(),
            ledger_id,
            slot_index: ledger_id.map(|_| 0),
            packing: PartitionPacking::legacy(&config.consensus),
        };
        let path = submodules.submodule_paths[0].clone();
        let module = open_module(&config, &path, Some(assignment));
        if stamp_v2 {
            module.assign_partition(assignment, 0).expect("stamp v2");
        }
        service_harness(tmp, config, module, path)
    }

    fn open_module(
        config: &Config,
        path: &Path,
        partition_assignment: Option<PartitionAssignment>,
    ) -> Arc<StorageModule> {
        let info = StorageModuleInfo {
            id: 0,
            partition_assignment,
            submodules: vec![(partition_chunk_offset_ie!(0, 10), path.to_path_buf())],
        };
        let module = StorageModule::new(&info, config).expect("storage module");
        module.set_chain_identity(GENESIS);
        Arc::new(module)
    }

    fn service_harness(
        tmp: irys_testing_utils::tempfile::TempDir,
        config: Config,
        module: Arc<StorageModule>,
        path: PathBuf,
    ) -> Harness {
        let db_dir = (0..)
            .map(|n| tmp.path().join(format!("chain-db-{n}")))
            .find(|dir| !dir.exists())
            .expect("free db dir");
        let db_env =
            DatabaseProvider::for_testing(&db_dir, &db_dir.join("cache")).expect("chain db");
        let block_index_guard =
            BlockIndexReadGuard::new(BlockIndex::new_for_testing(db_env.clone()));
        for height in INDEXED_HEIGHTS.chain([1500, 2000, 3000]) {
            index_epoch(&block_index_guard, height);
        }
        let block_tree = BlockTree::new(&new_mock_signed_header(), config.consensus.clone());
        let block_tree_guard = BlockTreeReadGuard::new(Arc::new(RwLock::new(block_tree)));
        let (service_senders, receivers) = ServiceSenders::new();
        let (shutdown_tx, shutdown_rx) = reth::tasks::shutdown::signal();
        let identity = ChainIdentity::new(&config, GENESIS);
        let inner = StorageModuleServiceInner::new(
            Arc::new(RwLock::new(vec![Arc::clone(&module)])),
            block_index_guard,
            block_tree_guard,
            db_env,
            service_senders,
            config,
            identity,
            shutdown_rx,
        );
        Harness {
            _tmp: tmp,
            _shutdown_tx: shutdown_tx,
            receivers,
            inner,
            module,
            path,
        }
    }

    fn parked_harness() -> (Harness, H256, IrysAddress) {
        let held = harness(None);
        write_synced_entropy(&held.module);
        let (hash, miner) = assigned_hash_and_miner(&held.module);
        let Harness {
            _tmp: tmp,
            inner,
            module,
            path,
            ..
        } = held;
        let config = inner.config.clone();
        drop(inner);
        drop(module);

        let parked = open_module(&config, &path, None);
        assert!(parked.partition_assignment().is_none());
        assert_eq!(chunk_type(&parked), Some(ChunkType::Entropy));
        (service_harness(tmp, config, parked, path), hash, miner)
    }

    fn assigned_hash_and_miner(module: &StorageModule) -> (H256, IrysAddress) {
        let a = module.partition_assignment().expect("assigned");
        (a.partition_hash, a.miner_address)
    }

    fn assignment(
        hash: H256,
        miner: IrysAddress,
        ledger: Option<DataLedger>,
        slot: Option<usize>,
    ) -> PartitionAssignment {
        PartitionAssignment {
            partition_hash: hash,
            miner_address: miner,
            ledger_id: ledger.map(Into::into),
            slot_index: slot,
            packing: PartitionPacking::legacy(&ConsensusConfig::testing()),
        }
    }

    fn capacity_assignment(hash: H256, miner: IrysAddress) -> PartitionAssignment {
        assignment(hash, miner, None, None)
    }

    fn capacity_update(hash: H256, miner: IrysAddress) -> Arc<Vec<PartitionAssignment>> {
        Arc::new(vec![capacity_assignment(hash, miner)])
    }

    fn publish_slot_update(
        hash: H256,
        miner: IrysAddress,
        slot: usize,
    ) -> Arc<Vec<PartitionAssignment>> {
        Arc::new(vec![assignment(
            hash,
            miner,
            Some(DataLedger::Publish),
            Some(slot),
        )])
    }

    fn publish_update(hash: H256, miner: IrysAddress) -> Arc<Vec<PartitionAssignment>> {
        publish_slot_update(hash, miner, 0)
    }

    fn explicit_unassign() -> Arc<Vec<PartitionAssignment>> {
        Arc::new(vec![])
    }

    fn update_msg_sync(
        assignments: Arc<Vec<PartitionAssignment>>,
        height: u64,
        in_sync: bool,
    ) -> StorageModuleServiceMessage {
        StorageModuleServiceMessage::PartitionAssignmentsUpdated {
            assignments,
            epoch_height: height,
            epoch_block_hash: epoch_hash(height),
            in_sync,
            applied: None,
        }
    }

    fn update_msg(
        assignments: Arc<Vec<PartitionAssignment>>,
        height: u64,
    ) -> StorageModuleServiceMessage {
        update_msg_sync(assignments, height, false)
    }

    async fn apply_update(
        harness: &mut Harness,
        assignments: Arc<Vec<PartitionAssignment>>,
        height: u64,
    ) {
        harness
            .inner
            .apply_assignment(update_msg(assignments, height))
            .await
            .expect("assignment update");
    }

    async fn message_fault(harness: &mut Harness, message: StorageModuleServiceMessage) -> String {
        harness.module.return_drive_faults_for_test(true);
        let err = harness
            .inner
            .handle_message(message)
            .await
            .expect_err("expected drive fault");
        err.downcast_ref::<DriveFault>()
            .unwrap_or_else(|| panic!("not a drive fault: {err:#}"))
            .to_string()
    }

    async fn update_fault(
        harness: &mut Harness,
        assignments: Arc<Vec<PartitionAssignment>>,
        height: u64,
    ) -> String {
        message_fault(harness, update_msg(assignments, height)).await
    }

    fn chunk_type(module: &StorageModule) -> Option<ChunkType> {
        module.get_chunk_type(&PartitionChunkOffset::from(0))
    }

    fn write_span(module: &StorageModule, from: u32, to: u32, kind: ChunkType) {
        for offset in from..=to {
            assert!(module.write_chunk(
                PartitionChunkOffset::from(offset),
                vec![0x5A_u8; 32],
                kind
            ));
        }
        module.force_sync_pending_chunks().expect("sync span");
    }

    fn write_synced_data(module: &StorageModule, byte: u8) {
        let offset = PartitionChunkOffset::from(0);
        assert!(module.write_chunk(offset, vec![byte; 32], ChunkType::Data));
        module.force_sync_pending_chunks().expect("sync data");
        assert_eq!(module.get_chunk_type(&offset), Some(ChunkType::Data));
    }

    fn write_synced_entropy(module: &StorageModule) {
        let offset = PartitionChunkOffset::from(0);
        assert!(module.write_chunk(offset, vec![0x5A_u8; 32], ChunkType::Entropy));
        module.force_sync_pending_chunks().expect("sync entropy");
        assert_eq!(module.get_chunk_type(&offset), Some(ChunkType::Entropy));
    }

    fn reset_marker(module: &StorageModule) -> bool {
        let (_, sm) = module
            .get_submodule_for_offset(PartitionChunkOffset::from(0))
            .expect("submodule");
        sm.db.reset_in_progress().expect("read reset marker")
    }

    fn set_reset_marker(module: &StorageModule) {
        let (_, sm) = module
            .get_submodule_for_offset(PartitionChunkOffset::from(0))
            .expect("submodule");
        sm.db.set_reset_in_progress().expect("set reset marker");
    }

    fn file_params(path: &Path) -> PackingParams {
        PackingParams::from_toml(path.join(irys_domain::PACKING_PARAMS_FILE_NAME))
            .expect("packing file")
    }

    fn file_slot(harness: &Harness) -> (Option<H256>, Option<u32>, Option<usize>) {
        let p = file_params(&harness.path);
        (p.partition_hash, p.ledger, p.slot)
    }

    fn corrupt_packing_params(path: &Path) -> Vec<u8> {
        let file = path.join(irys_domain::PACKING_PARAMS_FILE_NAME);
        let saved = std::fs::read(&file).expect("packing params");
        std::fs::write(&file, b"not-toml").expect("corrupt");
        saved
    }

    fn restore_packing_params(path: &Path, bytes: &[u8]) {
        std::fs::write(path.join(irys_domain::PACKING_PARAMS_FILE_NAME), bytes).expect("restore");
    }

    fn close_for_reopen(
        harness: Harness,
    ) -> (
        irys_testing_utils::tempfile::TempDir,
        Config,
        PathBuf,
        PartitionAssignment,
    ) {
        let config = harness.inner.config.clone();
        let pa = harness.module.partition_assignment().expect("assigned");
        let path = harness.path.clone();
        drop(harness.inner);
        drop(harness.module);
        (harness._tmp, config, path, pa)
    }

    fn reopen_module(config: &Config, path: &Path, pa: PartitionAssignment) -> StorageModule {
        StorageModule::new(
            &StorageModuleInfo {
                id: 0,
                partition_assignment: Some(pa),
                submodules: vec![(partition_chunk_offset_ie!(0, 10), path.to_path_buf())],
            },
            config,
        )
        .expect("reopen")
    }

    fn assert_reopen_chunk(harness: Harness, expected: ChunkType) {
        let (_tmp, config, path, pa) = close_for_reopen(harness);
        let reopened = reopen_module(&config, &path, pa);
        assert_eq!(chunk_type(&reopened), Some(expected));
        assert!(!reopened.reset_incomplete() && !reset_marker(&reopened));
    }

    async fn store_slot_one_with_data(height: u64, byte: u8) -> (Harness, H256, IrysAddress) {
        let mut h = harness(Some(DataLedger::Publish.into()));
        let (hash, miner) = assigned_hash_and_miner(&h.module);
        apply_update(&mut h, publish_slot_update(hash, miner, 1), height).await;
        assert_eq!(file_params(&h.path).last_updated_height, Some(height));
        assert_eq!(h.module.partition_assignment().unwrap().slot_index, Some(1));
        write_synced_data(&h.module, byte);
        let _ = drain_packing(&mut h);
        (h, hash, miner)
    }

    fn assert_parked_on_slot_one(h: &Harness, hash: H256) {
        assert!(h.module.partition_assignment().is_none());
        let recorded = h.module.recorded_params();
        assert_eq!(
            (recorded.partition_hash, recorded.slot),
            (Some(hash), Some(1))
        );
        assert_eq!(file_params(&h.path).last_updated_height, Some(50));
    }

    fn fill_packing_channel(h: &Harness) {
        let sender = h.inner.service_senders.packing_sender();
        let range = PartitionChunkRange(partition_chunk_offset_ii!(0, 0));
        loop {
            let req = PackingRequest::new(Arc::clone(&h.module), range).expect("assigned");
            match sender.try_send(req) {
                Ok(()) => {}
                Err(TrySendError::Full(_)) => break,
                Err(TrySendError::Closed(_)) => panic!("packing channel closed"),
            }
        }
    }

    fn drain_packing(h: &mut Harness) -> Vec<PackingRequest> {
        std::iter::from_fn(|| h.receivers.packing.try_recv().ok()).collect()
    }

    fn assert_full_partition_span(req: &PackingRequest) {
        assert_eq!(
            (*req.chunk_range().0.start(), *req.chunk_range().0.end()),
            (0, 9)
        );
    }

    fn span_1_to_3() -> PartitionChunkRange {
        PartitionChunkRange(partition_chunk_offset_ii!(1, 3))
    }

    /// Pop one filler, tick, then scan queued requests asserting `(want_start, want_end)` appears
    /// and every other item is a `[0..=0]` filler.
    async fn assert_single_slot_retry_sends_span(h: &mut Harness, want_start: u32, want_end: u32) {
        assert!(h.receivers.packing.try_recv().is_ok());
        h.inner.tick().await;
        let mut saw = false;
        for _ in 0..5_001 {
            let Ok(req) = h.receivers.packing.try_recv() else {
                break;
            };
            let (s, e) = (*req.chunk_range().0.start(), *req.chunk_range().0.end());
            if (s, e) == (want_start, want_end) {
                saw = true;
                break;
            }
            assert_eq!(e, 0, "unexpected packing range {req:?}");
        }
        assert!(saw, "expected range ({want_start}, {want_end}) to be sent");
    }

    async fn defer_slot_exit_pack(h: &mut Harness) {
        let (hash, miner) = assigned_hash_and_miner(&h.module);
        fill_packing_channel(h);
        apply_update(h, capacity_update(hash, miner), 4).await;
        assert_eq!(h.module.partition_assignment().unwrap().ledger_id, None);
        assert!(h.inner.pending_ranges.contains_key(&0));
        let uninit = h.module.get_intervals(ChunkType::Uninitialized);
        assert_eq!(uninit, vec![partition_chunk_offset_ii!(0, 9)]);
    }

    async fn deferred_span_is_sent_on_tick(h: &mut Harness) {
        let fillers = drain_packing(h);
        assert!(fillers.iter().all(|r| *r.chunk_range().0.end() == 0));
        h.inner.tick().await;
        let req = h.receivers.packing.try_recv().expect("deferred span sent");
        assert_full_partition_span(&req);
        assert!(!h.inner.pending_ranges.contains_key(&0));
    }

    /// Parked module adoption (keeps entropy), replacement (resets), and leaving a recorded slot.
    #[tokio::test]
    async fn parked_module_adoption_replacement_and_slot_exit() {
        // 1. Assigned its own partition -> keeps entropy, only Uninitialized > 0 packed, reopen agrees.
        let (mut h, hash, miner) = parked_harness();
        apply_update(&mut h, capacity_update(hash, miner), 5).await;
        assert_eq!(h.module.partition_hash(), Some(hash));
        assert_eq!(chunk_type(&h.module), Some(ChunkType::Entropy));
        assert!(!h.module.reset_incomplete() && !reset_marker(&h.module));
        for req in drain_packing(&mut h) {
            assert!(req.chunk_range().0.start() > PartitionChunkOffset::from(0));
        }
        assert_reopen_chunk(h, ChunkType::Entropy);

        // 2. Assigned another partition -> resets & packs.
        let (mut h, hash, miner) = parked_harness();
        let other = H256::repeat_byte(0x7E);
        assert_ne!(other, hash);
        apply_update(&mut h, capacity_update(other, miner), 5).await;
        assert_eq!(h.module.partition_hash(), Some(other));
        assert_eq!(chunk_type(&h.module), Some(ChunkType::Uninitialized));
        assert!(h.receivers.packing.try_recv().is_ok());

        // 3. Parked on recorded slot 1 (data@0, entropy@5..=9) -> moves to slot 2 keeping entropy.
        let (mut h, hash, miner) = store_slot_one_with_data(50, 0x24).await;
        write_span(&h.module, 5, 9, ChunkType::Entropy);
        apply_update(&mut h, explicit_unassign(), 10).await;
        assert_parked_on_slot_one(&h, hash);

        apply_update(&mut h, publish_slot_update(hash, miner, 2), 60).await;
        assert_eq!(h.module.partition_assignment().unwrap().slot_index, Some(2));
        assert_eq!(chunk_type(&h.module), Some(ChunkType::Uninitialized));
        assert_eq!(
            h.module.get_intervals(ChunkType::Entropy),
            vec![partition_chunk_offset_ii!(5, 9)]
        );
        assert!(!reset_marker(&h.module) && h.module.recorded_params().slot == Some(2));
        let spans: Vec<_> = drain_packing(&mut h)
            .iter()
            .map(|r| r.chunk_range().0)
            .collect();
        assert_eq!(spans, vec![partition_chunk_offset_ii!(0, 4)]);
    }

    /// Unchanged assignment, capacity->ledger, ledger->ledger, and ledger->capacity transitions.
    #[tokio::test]
    async fn assignment_transitions_keep_or_clear_bytes_and_entropy() {
        // 1. Unchanged Publish assignment keeps data & triggers no packing.
        let mut h = harness(Some(DataLedger::Publish.into()));
        write_synced_data(&h.module, 0x44);
        let (hash, miner) = assigned_hash_and_miner(&h.module);
        apply_update(&mut h, publish_update(hash, miner), 6).await;
        assert!(!h.module.reset_incomplete());
        assert_eq!(chunk_type(&h.module), Some(ChunkType::Data));
        assert_eq!(
            h.module.partition_assignment().unwrap().ledger_id,
            Some(DataLedger::Publish.into())
        );
        assert!(h.receivers.packing.try_recv().is_err());

        // 2. Capacity -> Publish keeps packed entropy & enqueues no packing.
        let mut h = harness(None);
        write_synced_entropy(&h.module);
        let (hash, miner) = assigned_hash_and_miner(&h.module);
        apply_update(&mut h, publish_update(hash, miner), 7).await;
        assert_eq!(
            h.module.partition_assignment().unwrap().ledger_id,
            Some(DataLedger::Publish.into())
        );
        assert_eq!(chunk_type(&h.module), Some(ChunkType::Entropy));
        assert!(h.receivers.packing.try_recv().is_err());

        // 3. Submit -> Publish slot 1 clears old data index, keeps entropy [5..=9], packs [0..=4].
        let mut h = harness(Some(DataLedger::Submit.into()));
        let (hash, miner) = assigned_hash_and_miner(&h.module);
        write_span(&h.module, 5, 9, ChunkType::Entropy);
        write_synced_data(&h.module, 0x11);
        apply_update(&mut h, publish_slot_update(hash, miner, 1), 8).await;
        let pa = h.module.partition_assignment().expect("assigned");
        assert_eq!(
            (pa.partition_hash, pa.ledger_id, pa.slot_index),
            (hash, Some(DataLedger::Publish.into()), Some(1))
        );
        assert_eq!(chunk_type(&h.module), Some(ChunkType::Uninitialized));
        assert_eq!(
            h.module.get_intervals(ChunkType::Entropy),
            vec![partition_chunk_offset_ii!(5, 9)]
        );
        assert_eq!(
            file_slot(&h),
            (Some(hash), Some(DataLedger::Publish.into()), Some(1))
        );
        assert_eq!(
            drain_packing(&mut h)
                .iter()
                .map(|r| r.chunk_range().0)
                .collect::<Vec<_>>(),
            vec![partition_chunk_offset_ii!(0, 4)]
        );

        // 4. Publish -> capacity installs capacity, keeps entropy [4..=9], packs [0..=3], records height.
        let mut h = harness(Some(DataLedger::Publish.into()));
        write_span(&h.module, 4, 9, ChunkType::Entropy);
        write_synced_data(&h.module, 0x62);
        let (hash, miner) = assigned_hash_and_miner(&h.module);
        apply_update(&mut h, capacity_update(hash, miner), 5).await;
        let pa = h.module.partition_assignment().expect("capacity");
        assert_eq!((pa.partition_hash, pa.ledger_id), (hash, None));
        assert_eq!(chunk_type(&h.module), Some(ChunkType::Uninitialized));
        assert_eq!(
            h.module.get_intervals(ChunkType::Entropy),
            vec![partition_chunk_offset_ii!(4, 9)]
        );
        assert!(!reset_marker(&h.module));
        let rec = h.module.recorded_params();
        assert_eq!((rec.ledger, rec.trusted_assigned_height()), (None, Some(5)));
        assert_eq!(
            drain_packing(&mut h)
                .iter()
                .map(|r| r.chunk_range().0)
                .collect::<Vec<_>>(),
            vec![partition_chunk_offset_ii!(0, 3)]
        );
        assert!(!h.inner.pending_ranges.contains_key(&0));
    }

    /// Released drive clears to Empty and receives a new assignment; unassign at the exact stored height still resets.
    #[tokio::test]
    async fn release_and_unassign_at_stored_height_clear_and_allow_reassignment() {
        let mut h = harness(Some(DataLedger::Publish.into()));
        write_synced_data(&h.module, 0x64);
        let (_, miner) = assigned_hash_and_miner(&h.module);
        apply_update(&mut h, explicit_unassign(), 5).await;
        assert!(h.module.partition_assignment().is_none());
        assert_eq!(chunk_type(&h.module), Some(ChunkType::Uninitialized));
        assert!(!reset_marker(&h.module));
        let rec = h.module.recorded_params();
        assert_eq!(
            (rec.partition_hash, rec.ledger, rec.genesis_hash),
            (None, None, Some(GENESIS))
        );
        assert!(rec.is_v2());
        assert!(h.receivers.packing.try_recv().is_err());

        let other = H256::repeat_byte(0x7D);
        apply_update(&mut h, capacity_update(other, miner), 6).await;
        assert_eq!(h.module.partition_hash(), Some(other));
        assert_full_partition_span(&h.receivers.packing.try_recv().expect("packs new partition"));

        // Exact stored height (50 == 50) is not stale: still resets cleanly.
        let (mut h, _, _) = store_slot_one_with_data(50, 0x33).await;
        apply_update(&mut h, explicit_unassign(), 50).await;
        assert!(h.module.partition_assignment().is_none() && !h.module.reset_incomplete());
        assert_eq!(chunk_type(&h.module), Some(ChunkType::Uninitialized));
        assert!(h.receivers.packing.try_recv().is_err());
    }

    /// Same hash with changed packing: indexed v2 resets & repacks; v1 (no trusted height) or unindexed parks.
    #[rstest]
    #[case::indexed_v2_resets(true, 5, true, None)]
    #[case::v1_without_trusted_height_parks(false, 5, false, Some("no trusted assigned height"))]
    #[case::unindexed_epoch_parks(true, UNINDEXED_HEIGHT, false, None)]
    #[tokio::test]
    async fn same_hash_new_packing_reset_and_park_guards(
        #[case] stamp_v2: bool,
        #[case] height: u64,
        #[case] expect_reset: bool,
        #[case] expect_reason_substr: Option<&str>,
    ) {
        let mut h = open_harness_with(None, |_| {}, stamp_v2);
        write_synced_entropy(&h.module);
        let (hash, miner) = assigned_hash_and_miner(&h.module);
        let mut next = capacity_assignment(hash, miner);
        next.packing = PartitionPacking::Sha256Matrix {
            iterations: next.packing.iterations() + 1,
        };
        apply_update(&mut h, Arc::new(vec![next]), height).await;
        let queued = drain_packing(&mut h);
        if expect_reset {
            assert_eq!(
                h.module.partition_assignment().map(|p| p.packing),
                Some(next.packing)
            );
            assert_eq!(chunk_type(&h.module), Some(ChunkType::Uninitialized));
            assert_eq!(queued.len(), 1);
            assert_eq!(queued[0].packing(), next.packing);
        } else {
            assert!(h.module.partition_assignment().is_none());
            assert_eq!(chunk_type(&h.module), Some(ChunkType::Entropy));
            assert!(!h.module.reset_incomplete());
            assert!(queued.is_empty());
            if let Some(sub) = expect_reason_substr {
                let reason = h.inner.last_decisions.get(&0).expect("decision").0.reason();
                assert!(reason.contains(sub), "{reason}");
            }
        }
    }

    /// Drive faults across slot exit (+ reopen repeatability), release wipe, capacity->ledger write, and v2 stamp.
    #[tokio::test]
    async fn drive_faults_on_slot_exit_release_capacity_to_ledger_and_v2_stamp() {
        // 1. Slot exit store failure -> drive fault; restore & reopen repeats exit keeping entropy.
        let mut h = harness(Some(DataLedger::Publish.into()));
        write_span(&h.module, 1, 9, ChunkType::Entropy);
        write_synced_data(&h.module, 0x57);
        let (hash, miner) = assigned_hash_and_miner(&h.module);
        let path = h.path.clone();
        let saved = corrupt_packing_params(&path);
        let msg = update_fault(&mut h, capacity_update(hash, miner), 4).await;
        assert!(
            msg.contains("storage module 0")
                && msg.contains("leave the ledger slot (keep-entropy reset) failed"),
            "{msg}"
        );
        assert_eq!(chunk_type(&h.module), Some(ChunkType::Uninitialized));

        restore_packing_params(&path, &saved);
        let (tmp, config, path, held) = close_for_reopen(h);
        assert_eq!(held.ledger_id, Some(DataLedger::Publish.into()));
        let reopened = open_module(&config, &path, None);
        let mut h = service_harness(tmp, config, reopened, path);
        apply_update(&mut h, capacity_update(hash, miner), 5).await;
        assert_eq!(
            h.module.partition_assignment(),
            Some(capacity_assignment(hash, miner))
        );
        assert_eq!(chunk_type(&h.module), Some(ChunkType::Uninitialized));
        assert_eq!(
            h.module.get_intervals(ChunkType::Entropy),
            vec![partition_chunk_offset_ii!(1, 9)]
        );
        assert_eq!(h.module.recorded_params().ledger, None);
        assert!(!reset_marker(&h.module));

        // 2. Release wipe failure -> drive fault, no marker, reopen keeps Data.
        let mut h = harness(Some(DataLedger::Publish.into()));
        write_synced_data(&h.module, 0x66);
        h.module.fail_next_reset_for_test();
        let msg = update_fault(&mut h, explicit_unassign(), 4).await;
        assert!(
            msg.contains("storage module 0")
                && msg.contains(&h.path.display().to_string())
                && msg.contains("wipe a released partition failed"),
            "{msg}"
        );
        assert!(!reset_marker(&h.module));
        assert_reopen_chunk(h, ChunkType::Data);

        // 3. Capacity->ledger write error (read-only dir) -> drive fault, assignment stays capacity, reopen keeps Entropy.
        struct WritableDir(PathBuf);
        impl Drop for WritableDir {
            fn drop(&mut self) {
                let mut perms = std::fs::metadata(&self.0).unwrap().permissions();
                perms.set_mode(0o755);
                std::fs::set_permissions(&self.0, perms).unwrap();
            }
        }
        let mut h = harness(None);
        write_synced_entropy(&h.module);
        let (hash, miner) = assigned_hash_and_miner(&h.module);
        let restore = WritableDir(h.path.clone());
        let mut ro = std::fs::metadata(&h.path).unwrap().permissions();
        ro.set_mode(0o555);
        std::fs::set_permissions(&h.path, ro).unwrap();
        let msg = update_fault(&mut h, publish_update(hash, miner), 6).await;
        assert!(
            msg.contains("storage module 0")
                && msg.contains("store the capacity-to-ledger assignment failed"),
            "{msg}"
        );
        assert_eq!(h.module.partition_assignment().unwrap().ledger_id, None);
        drop(restore);
        assert_reopen_chunk(h, ChunkType::Entropy);

        // 4. v2 stamp failure on unreadable file -> drive fault; verdict from memory stays Ours & Data kept.
        let mut h = open_harness_with(Some(DataLedger::Publish.into()), |_| {}, false);
        write_synced_data(&h.module, 0x61);
        let held = h.module.partition_assignment().expect("assigned");
        let _corrupted = corrupt_packing_params(&h.path);
        let msg = message_fault(&mut h, update_msg_sync(Arc::new(vec![held]), 5, true)).await;
        assert!(
            msg.contains("storage module 0") && msg.contains("rewrite packing params as v2 failed"),
            "{msg}"
        );
        assert_eq!(
            h.inner.last_decisions.get(&0).map(|(v, _)| v.clone()),
            Some(DriveVerdict::Ours)
        );
        assert_eq!(h.module.partition_assignment(), Some(held));
        assert_eq!(chunk_type(&h.module), Some(ChunkType::Data));
    }

    /// Open recovery keeps entropy when no reset marker was written, and finishes the wipe when durable.
    #[test]
    fn reopen_recovery_respects_reset_marker_durability() {
        let h = harness(None);
        write_synced_entropy(&h.module);
        h.module.fail_next_reset_for_test();
        assert!(
            h.module
                .reset()
                .expect_err("injected")
                .to_string()
                .contains("injected")
        );
        assert!(h.module.reset_incomplete() && !reset_marker(&h.module));
        assert_reopen_chunk(h, ChunkType::Entropy);

        let h = harness(None);
        write_synced_entropy(&h.module);
        set_reset_marker(&h.module);
        assert!(reset_marker(&h.module) && chunk_type(&h.module) == Some(ChunkType::Entropy));
        let (_tmp, config, path, pa) = close_for_reopen(h);
        let reopened = reopen_module(&config, &path, pa);
        assert_eq!(chunk_type(&reopened), Some(ChunkType::Uninitialized));
        assert!(!reopened.reset_incomplete() && !reset_marker(&reopened));
        assert_eq!(reopened.partition_assignment().unwrap().ledger_id, None);
    }

    /// Destructive transitions (slot exit, release, replacement) defer until their epoch block is indexed;
    /// non-destructive transitions (capacity->ledger, keep) apply immediately.
    #[tokio::test]
    async fn unindexed_epoch_defers_destructive_and_applies_non_destructive() {
        // 1. Slot exit waits for indexing, then applies on `retry_unindexed`.
        let mut h = harness(Some(DataLedger::Publish.into()));
        write_synced_data(&h.module, 0x44);
        let (hash, miner) = assigned_hash_and_miner(&h.module);
        let before = file_slot(&h);
        apply_update(&mut h, capacity_update(hash, miner), UNINDEXED_HEIGHT).await;
        assert!(h.module.partition_assignment().is_none() && file_slot(&h) == before);
        assert_eq!(chunk_type(&h.module), Some(ChunkType::Data));
        assert!(h.receivers.packing.try_recv().is_err());
        h.inner.retry_unindexed().await.expect("still unindexed");
        assert!(h.module.partition_assignment().is_none());

        index_epoch(&h.inner.block_index, UNINDEXED_HEIGHT);
        h.inner.retry_unindexed().await.expect("indexed now");
        assert_eq!(
            h.module.partition_assignment(),
            Some(capacity_assignment(hash, miner))
        );
        assert_eq!(file_slot(&h), (Some(hash), None, None));
        assert_eq!(chunk_type(&h.module), Some(ChunkType::Uninitialized));
        assert!(h.inner.unindexed.is_none());

        // 2. Release and replacement to another partition defer the same way.
        for replace in [false, true] {
            let mut h = harness(Some(DataLedger::Publish.into()));
            write_synced_data(&h.module, 0x45);
            let (hash, miner) = assigned_hash_and_miner(&h.module);
            let other = capacity_assignment(H256::repeat_byte(0x77), miner);
            let update = if replace {
                Arc::new(vec![other])
            } else {
                explicit_unassign()
            };
            apply_update(&mut h, update, UNINDEXED_HEIGHT).await;
            assert!(h.module.partition_assignment().is_none());
            assert_eq!(file_slot(&h).0, Some(hash));
            assert_eq!(chunk_type(&h.module), Some(ChunkType::Data));
            assert!(!reset_marker(&h.module));

            index_epoch(&h.inner.block_index, UNINDEXED_HEIGHT);
            h.inner.retry_unindexed().await.expect("indexed");
            let expected = replace.then_some(other);
            assert_eq!(h.module.partition_assignment(), expected);
            assert_eq!(file_slot(&h).0, expected.map(|p| p.partition_hash));
            assert_eq!(chunk_type(&h.module), Some(ChunkType::Uninitialized));
        }

        // 3. Non-destructive capacity->ledger and keep apply immediately before indexing.
        let mut h = harness(None);
        let (hash, miner) = assigned_hash_and_miner(&h.module);
        apply_update(&mut h, publish_update(hash, miner), UNINDEXED_HEIGHT).await;
        let gained = h.module.partition_assignment().expect("assigned");
        assert_eq!(gained.ledger_id, Some(DataLedger::Publish.into()));
        assert_eq!(
            file_slot(&h),
            (Some(hash), gained.ledger_id, gained.slot_index)
        );
        apply_update(&mut h, publish_update(hash, miner), UNINDEXED_HEIGHT + 1).await;
        assert_eq!(h.module.partition_assignment(), Some(gained));
    }

    /// Orphaned epoch updates (both destructive and non-destructive) and worker-level races
    /// (epoch replaced or truncated after handler read) only park the drive without modifying disk state.
    #[tokio::test]
    async fn orphaned_epoch_and_worker_recovery_races_park_drives() {
        // 1. Orphaned destructive slot exit parks, keeps file/data, skips retry & decision log.
        let mut h = harness(Some(DataLedger::Publish.into()));
        write_synced_data(&h.module, 0x46);
        let (hash, miner) = assigned_hash_and_miner(&h.module);
        let before = file_slot(&h);
        h.inner
            .block_index
            .read()
            .push_item(
                &irys_types::BlockIndexItem {
                    block_hash: H256::repeat_byte(0xAB),
                    ..Default::default()
                },
                UNINDEXED_HEIGHT,
            )
            .expect("push");
        let last_decisions = h.inner.last_decisions.clone();
        apply_update(&mut h, capacity_update(hash, miner), UNINDEXED_HEIGHT).await;
        assert!(h.module.partition_assignment().is_none() && file_slot(&h) == before);
        assert_eq!(chunk_type(&h.module), Some(ChunkType::Data));
        assert!(h.inner.unindexed.is_none() && h.inner.last_decisions == last_decisions);

        // 2. Orphaned non-destructive capacity->ledger also parks without touching file.
        let mut h = harness(None);
        let (hash, miner) = assigned_hash_and_miner(&h.module);
        let before = file_slot(&h);
        h.inner
            .block_index
            .read()
            .push_item(
                &irys_types::BlockIndexItem {
                    block_hash: H256::repeat_byte(0xAC),
                    ..Default::default()
                },
                UNINDEXED_HEIGHT,
            )
            .expect("push");
        apply_update(&mut h, publish_update(hash, miner), UNINDEXED_HEIGHT).await;
        assert!(
            h.module.partition_assignment().is_none()
                && file_slot(&h) == before
                && h.inner.unindexed.is_none()
        );

        // 3. Worker checks index under recovery gate: replaced epoch hash OR truncated index parks.
        for truncate in [false, true] {
            let mut h = harness(None);
            let (hash, miner) = assigned_hash_and_miner(&h.module);
            let decision = DriveDecision {
                id: 0,
                path: PathBuf::new(),
                verdict: DriveVerdict::Ours,
                action: DriveAction::GainLedger(publish_update(hash, miner)[0]),
                stamp_v2: false,
            };
            let params_path = h.path.join(irys_domain::PACKING_PARAMS_FILE_NAME);
            let before_file = std::fs::read(&params_path).expect("file");
            let before_rec = h.module.recorded_params();
            let block_hash = if truncate {
                h.inner
                    .block_index
                    .read()
                    .truncate_to_height(49)
                    .expect("truncate");
                epoch_hash(50)
            } else {
                H256::repeat_byte(0xAD)
            };
            let module = Arc::clone(&h.module);
            h.inner
                .apply_decision(&module, &decision, 50, block_hash, true)
                .await
                .expect("no drive fault");
            assert!(h.module.partition_assignment().is_none());
            assert_eq!(h.module.recorded_params(), before_rec);
            assert_eq!(std::fs::read(&params_path).expect("file"), before_file);
        }
    }

    /// Epoch-height monotonicity: older-epoch resends (unassign or ledger exit) park the drive;
    /// startup slot change records epoch height, rejects older epoch with Wait, and releases at newer epoch.
    #[tokio::test]
    async fn epoch_height_monotonicity_and_orphaned_epoch_resends() {
        // 1. Orphaned-epoch unassign resend at 40 parks drive recorded at 50; epoch 60 releases it.
        let (mut h, hash, _) = store_slot_one_with_data(50, 0xE1).await;
        h.inner
            .apply_assignment(update_msg_sync(explicit_unassign(), 40, true))
            .await
            .expect("resend");
        assert_parked_on_slot_one(&h, hash);
        assert_eq!(chunk_type(&h.module), Some(ChunkType::Data));
        assert!(!reset_marker(&h.module) && h.receivers.packing.try_recv().is_err());

        apply_update(&mut h, explicit_unassign(), 60).await;
        assert!(
            h.module.partition_assignment().is_none()
                && h.module.recorded_params().partition_hash.is_none()
        );
        assert_eq!(chunk_type(&h.module), Some(ChunkType::Uninitialized));

        // 2. Orphaned-epoch ledger-exit resend at 40 parks with RecordedNewerThanEpoch reason & file intact.
        let (mut h, hash, miner) = store_slot_one_with_data(50, 0xE2).await;
        let params_path = h.path.join(irys_domain::PACKING_PARAMS_FILE_NAME);
        let file_before = std::fs::read(&params_path).expect("file");
        h.inner
            .apply_assignment(update_msg_sync(capacity_update(hash, miner), 40, true))
            .await
            .expect("resend");
        assert_parked_on_slot_one(&h, hash);
        assert_eq!(chunk_type(&h.module), Some(ChunkType::Data));
        assert!(!h.module.reset_incomplete() && !reset_marker(&h.module));
        assert!(h.receivers.packing.try_recv().is_err());
        assert_eq!(std::fs::read(&params_path).expect("file"), file_before);
        assert_eq!(
            h.inner.last_decisions.get(&0).map(|(v, _)| v.reason()),
            Some(format!(
                "recorded partition {hash} is newer than the epoch; it cannot leave its slot or change its packing"
            ))
        );

        // 3. Startup parked slot change at 2000 -> 1500 waits -> 3000 releases.
        let mut h = harness(Some(DataLedger::Submit.into()));
        write_span(&h.module, 1, 9, ChunkType::Entropy);
        let (hash, miner) = assigned_hash_and_miner(&h.module);
        assert!(h.module.park_assignment().is_some());

        apply_update(&mut h, publish_slot_update(hash, miner, 0), 2000).await;
        let rec = h.module.recorded_params();
        assert_eq!(
            (rec.ledger, rec.trusted_assigned_height()),
            (Some(DataLedger::Publish.into()), Some(2000))
        );
        assert_eq!(
            h.module.get_intervals(ChunkType::Entropy),
            vec![partition_chunk_offset_ii!(1, 9)]
        );

        let old_slot = Arc::new(vec![assignment(
            hash,
            miner,
            Some(DataLedger::Submit),
            Some(0),
        )]);
        apply_update(&mut h, old_slot, 1500).await;
        assert_eq!(
            h.inner.last_decisions.get(&0).map(|(v, _)| v.clone()),
            Some(DriveVerdict::Wait(WaitReason::RecordedNewerThanEpoch(hash)))
        );
        let rec = h.module.recorded_params();
        assert_eq!(
            (rec.ledger, rec.trusted_assigned_height()),
            (Some(DataLedger::Publish.into()), Some(2000))
        );

        apply_update(&mut h, explicit_unassign(), 3000).await;
        assert_eq!(
            h.inner.last_decisions.get(&0).map(|(v, _)| v.clone()),
            Some(DriveVerdict::Released)
        );
        assert!(
            h.module.partition_assignment().is_none()
                && h.module.recorded_params().partition_hash.is_none()
        );
    }

    /// `assignments_updated` captures snapshot epoch height/hash; v1 Ours drive stamps v2 only when `in_sync`.
    #[tokio::test]
    async fn in_sync_v2_stamping_and_assignments_updated_constructor() {
        let mut snapshot = EpochSnapshot {
            epoch_height: 7,
            ..Default::default()
        };
        snapshot.epoch_block.block_hash = H256::repeat_byte(0x5E);
        let StorageModuleServiceMessage::PartitionAssignmentsUpdated {
            epoch_height,
            epoch_block_hash,
            ..
        } = StorageModuleServiceMessage::assignments_updated(
            &snapshot,
            IrysAddress::default(),
            false,
        )
        else {
            panic!("expected PartitionAssignmentsUpdated");
        };
        assert_eq!(
            (epoch_height, epoch_block_hash),
            (7, H256::repeat_byte(0x5E))
        );

        let mut h = open_harness_with(Some(DataLedger::Publish.into()), |_| {}, false);
        write_synced_data(&h.module, 0x65);
        let (hash, miner) = assigned_hash_and_miner(&h.module);
        assert!(!file_params(&h.path).is_v2());

        apply_update(&mut h, publish_update(hash, miner), 7).await;
        assert!(!file_params(&h.path).is_v2(), "syncing must not stamp v2");

        h.inner
            .apply_assignment(update_msg_sync(publish_update(hash, miner), 7, true))
            .await
            .expect("in-sync");
        let params = file_params(&h.path);
        assert!(params.is_v2());
        assert_eq!(
            (
                params.assigned_height,
                params.genesis_hash,
                params.chain_id,
                params.partition_hash,
                params.slot
            ),
            (
                Some(7),
                Some(GENESIS),
                Some(h.inner.config.consensus.chain_id),
                Some(hash),
                Some(0)
            )
        );
        assert_eq!(chunk_type(&h.module), Some(ChunkType::Data));
        assert!(h.receivers.packing.try_recv().is_err());
    }

    /// CRC repair & failed-pack queueing: live disk-lane corruption, unassigned drop, single-range sends,
    /// full-channel retries (including over Entropy), capacity->ledger whole-send, and slot-exit retention.
    #[tokio::test]
    async fn crc_repair_disk_lane_unassigned_failed_pack_and_full_channel() {
        // 1. Live disk lane still enqueues CRC repair on tick after corrupted byte in chunks.dat.
        let mut h = open_harness(Some(DataLedger::Publish.into()), |nc| {
            nc.storage = StorageSyncConfig {
                num_writes_before_sync: 1,
                intervals_persist_secs: 0,
                min_durable_interval_ms: 0,
                ..StorageSyncConfig::default()
            };
        });
        assert!(h.module.write_chunk(
            PartitionChunkOffset::from(0),
            vec![0x31; 32],
            ChunkType::Entropy
        ));
        h.module.force_sync_pending_chunks().expect("sync");
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(h.path.join("chunks.dat"))
            .expect("chunks.dat");
        let mut byte = [0_u8; 1];
        file.read_exact_at(&mut byte, 0).unwrap();
        byte[0] ^= 0xff;
        file.write_all_at(&byte, 0).unwrap();
        drop(file);
        assert!(
            h.module
                .read_chunks(partition_chunk_offset_ie!(0, 1))
                .unwrap()
                .is_empty()
        );

        let handle = h.module.spawn_disk_lane().unwrap().expect("lane");
        struct Stop(Arc<StorageModule>, Option<JoinHandle<()>>);
        impl Drop for Stop {
            fn drop(&mut self) {
                self.0.stop_disk_lane();
                if let Some(j) = self.1.take() {
                    let _ = j.join();
                }
            }
        }
        let _stop = Stop(Arc::clone(&h.module), Some(handle));
        assert!(h.module.disk_lane_running());
        h.inner.tick().await;
        let req = h.receivers.packing.try_recv().expect("crc repair enqueued");
        assert_eq!(*req.chunk_range().0.start(), 0);
        assert!(h.module.take_crc_repair_ranges().is_empty());
        drop(_stop);

        // 2. Unassigned module drops both CRC repairs and failed packs across ticks.
        let mut h = harness(Some(DataLedger::Publish.into()));
        apply_update(&mut h, explicit_unassign(), 4).await;
        h.module.requeue_crc_repair_range(span_1_to_3().0);
        h.module.requeue_packing_range(span_1_to_3().0);
        h.inner.tick().await;
        assert!(h.receivers.packing.try_recv().is_err());
        assert!(
            h.module.take_crc_repair_ranges().is_empty()
                && h.module.take_packing_ranges().is_empty()
        );
        h.inner.tick().await;
        assert!(h.module.take_crc_repair_ranges().is_empty());

        // 3. Assigned module sends failed pack [0..=9] as one range (without crc_repair) and crc [1..=3] as one range.
        let mut h = harness(None);
        h.module
            .requeue_packing_range(partition_chunk_offset_ii!(0, 9));
        assert_eq!(h.module.crc_repair_len(), 0);
        h.inner.tick().await;
        assert_full_partition_span(&h.receivers.packing.try_recv().expect("failed pack"));
        assert!(
            h.receivers.packing.try_recv().is_err()
                && h.module.crc_repair_len() == 0
                && h.module.take_packing_ranges().is_empty()
        );

        h.module.requeue_crc_repair_range(span_1_to_3().0);
        h.inner.tick().await;
        let req = h.receivers.packing.try_recv().expect("crc repair");
        assert_eq!(
            (*req.chunk_range().0.start(), *req.chunk_range().0.end()),
            (1, 3)
        );
        assert!(
            h.module.take_crc_repair_ranges().is_empty() && h.receivers.packing.try_recv().is_err()
        );

        // 4. Full channel keeps CRC repair as one range (both Uninitialized and Entropy) and sends when a slot opens.
        for is_entropy in [false, true] {
            let mut h = harness(is_entropy.then_some(DataLedger::Publish.into()));
            if is_entropy {
                write_span(&h.module, 1, 3, ChunkType::Entropy);
            }
            fill_packing_channel(&h);
            h.module.requeue_crc_repair_range(span_1_to_3().0);
            h.inner.tick().await;
            assert!(h.module.take_crc_repair_ranges().is_empty());
            assert_single_slot_retry_sends_span(&mut h, 1, 3).await;
        }

        // 5. Capacity->ledger sends a deferred CRC repair over Entropy whole.
        let mut h = harness(None);
        write_span(&h.module, 1, 3, ChunkType::Entropy);
        fill_packing_channel(&h);
        h.module.requeue_crc_repair_range(span_1_to_3().0);
        h.inner.tick().await;
        let _ = drain_packing(&mut h);
        let (hash, miner) = assigned_hash_and_miner(&h.module);
        apply_update(&mut h, publish_update(hash, miner), 5).await;
        assert!(
            drain_packing(&mut h)
                .iter()
                .any(|r| (*r.chunk_range().0.start(), *r.chunk_range().0.end()) == (1, 3))
        );

        // 6. Slot exit keeps deferred checksum repair while dropping deferred repack of old slot.
        let mut h = harness(Some(DataLedger::Publish.into()));
        let (hash, miner) = assigned_hash_and_miner(&h.module);
        let repair = PartitionChunkRange(partition_chunk_offset_ii!(3, 4));
        let repack = PartitionChunkRange(partition_chunk_offset_ii!(6, 7));
        h.inner.pending_ranges.insert(
            0,
            vec![
                PendingSpan {
                    range: repair,
                    while_uninitialized: false,
                },
                PendingSpan {
                    range: repack,
                    while_uninitialized: true,
                },
            ],
        );
        apply_update(&mut h, capacity_update(hash, miner), 4).await;
        let kept: Vec<_> = h
            .inner
            .pending_ranges
            .get(&0)
            .map(|s| s.iter().map(|p| (p.range, p.while_uninitialized)).collect())
            .unwrap_or_default();
        assert!(kept.contains(&(repair, false)) && !kept.contains(&(repack, true)));
    }

    /// Recovery repack (`defer_uninitialized_repack`): full-channel retry, Data skip, and uninitialized suffix.
    #[tokio::test]
    async fn recovery_repack_full_channel_data_and_suffix_filtering() {
        // 1. Full channel keeps span [1..=3], then sends it once a slot opens.
        let mut h = harness(Some(DataLedger::Publish.into()));
        fill_packing_channel(&h);
        h.inner.defer_uninitialized_repack(0, span_1_to_3());
        let pending = h.inner.pending_ranges.get(&0).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(
            (*pending[0].range.0.start(), *pending[0].range.0.end()),
            (1, 3)
        );
        assert_single_slot_retry_sends_span(&mut h, 1, 3).await;
        assert!(!h.inner.pending_ranges.contains_key(&0));

        // 2. All-Data span is dropped without packing.
        let mut h = harness(Some(DataLedger::Publish.into()));
        fill_packing_channel(&h);
        h.inner.defer_uninitialized_repack(0, span_1_to_3());
        write_span(&h.module, 1, 3, ChunkType::Data);
        let _ = drain_packing(&mut h);
        h.inner.tick().await;
        assert!(
            h.receivers.packing.try_recv().is_err() && !h.inner.pending_ranges.contains_key(&0)
        );

        // 3. Prefix Data at offset 1 stays; only uninitialized suffix [2..=3] is sent.
        let mut h = harness(Some(DataLedger::Publish.into()));
        fill_packing_channel(&h);
        h.inner.defer_uninitialized_repack(0, span_1_to_3());
        assert!(h.module.write_chunk(
            PartitionChunkOffset::from(1),
            vec![0xD4; 32],
            ChunkType::Data
        ));
        h.module.force_sync_pending_chunks().unwrap();
        assert_single_slot_retry_sends_span(&mut h, 2, 3).await;
        assert_eq!(
            h.module.get_chunk_type(&PartitionChunkOffset::from(1)),
            Some(ChunkType::Data)
        );
    }

    /// Capacity->ledger handling of a deferred slot-exit span across all 5 states.
    #[rstest]
    #[case::full_channel_retries_on_tick(false, None, Some((0, 9)))]
    #[case::open_channel_sends_immediately(true, None, Some((0, 9)))]
    #[case::drops_when_entropy(false, Some((0, 9, ChunkType::Entropy)), None)]
    #[case::drops_when_data(false, Some((0, 9, ChunkType::Data)), None)]
    #[case::sends_only_uninitialized_suffix(false, Some((0, 4, ChunkType::Data)), Some((5, 9)))]
    #[tokio::test]
    async fn capacity_to_ledger_deferred_slot_exit_span_variants(
        #[case] drain_before_update: bool,
        #[case] prewrite: Option<(u32, u32, ChunkType)>,
        #[case] expected_pack: Option<(u32, u32)>,
    ) {
        let mut h = harness(Some(DataLedger::Publish.into()));
        defer_slot_exit_pack(&mut h).await;
        if let Some((from, to, kind)) = prewrite {
            write_span(&h.module, from, to, kind);
        }
        if drain_before_update {
            let _ = drain_packing(&mut h);
        }
        let (hash, miner) = assigned_hash_and_miner(&h.module);
        apply_update(&mut h, publish_update(hash, miner), 5).await;
        assert_eq!(
            h.module.partition_assignment().unwrap().ledger_id,
            Some(DataLedger::Publish.into())
        );

        if drain_before_update {
            let req = h.receivers.packing.try_recv().expect("sent during update");
            assert_eq!(
                Some((*req.chunk_range().0.start(), *req.chunk_range().0.end())),
                expected_pack
            );
            assert!(!h.inner.pending_ranges.contains_key(&0));
            return;
        }
        if expected_pack.is_none() {
            assert!(!h.inner.pending_ranges.contains_key(&0));
        }
        let _ = drain_packing(&mut h);
        h.inner.tick().await;
        match expected_pack {
            Some((s, e)) => {
                let req = h.receivers.packing.try_recv().expect("packed on tick");
                assert_eq!(
                    (*req.chunk_range().0.start(), *req.chunk_range().0.end()),
                    (s, e)
                );
                assert!(
                    !h.inner.pending_ranges.contains_key(&0)
                        && h.receivers.packing.try_recv().is_err()
                );
            }
            None => assert!(h.receivers.packing.try_recv().is_err()),
        }
        if let Some((from, _, kind)) = prewrite {
            assert_eq!(
                h.module.get_chunk_type(&PartitionChunkOffset::from(from)),
                Some(kind)
            );
        }
    }

    /// Full & closed packing channel retries across assignment transitions (ledger->capacity,
    /// ledger->ledger, fresh assignment, repeated same assignment, unassign drop, closed channel).
    #[tokio::test]
    async fn full_and_closed_packing_channel_assignment_retries() {
        // 1. Ledger->capacity, repeated same assignment keeps deferred span.
        let mut h = harness(Some(DataLedger::Publish.into()));
        let (hash, miner) = assigned_hash_and_miner(&h.module);
        fill_packing_channel(&h);
        apply_update(&mut h, capacity_update(hash, miner), 4).await;
        apply_update(&mut h, capacity_update(hash, miner), 5).await;
        assert_eq!(h.module.partition_assignment().unwrap().ledger_id, None);
        deferred_span_is_sent_on_tick(&mut h).await;

        // 2. Ledger->ledger retry.
        let mut h = harness(Some(DataLedger::Submit.into()));
        let (hash, miner) = assigned_hash_and_miner(&h.module);
        fill_packing_channel(&h);
        apply_update(&mut h, publish_slot_update(hash, miner, 1), 8).await;
        let pa = h.module.partition_assignment().unwrap();
        assert_eq!(
            (pa.ledger_id, pa.slot_index),
            (Some(DataLedger::Publish.into()), Some(1))
        );
        deferred_span_is_sent_on_tick(&mut h).await;

        // 3. Fresh assignment after unassign retry.
        let mut h = harness(None);
        let (hash, miner) = assigned_hash_and_miner(&h.module);
        fill_packing_channel(&h);
        apply_update(&mut h, explicit_unassign(), 4).await;
        assert!(h.module.partition_assignment().is_none());
        apply_update(&mut h, capacity_update(hash, miner), 5).await;
        assert!(h.module.partition_assignment().is_some());
        deferred_span_is_sent_on_tick(&mut h).await;

        // 4. Unassign drops a deferred slot-exit pack.
        let mut h = harness(Some(DataLedger::Publish.into()));
        let (hash, miner) = assigned_hash_and_miner(&h.module);
        fill_packing_channel(&h);
        apply_update(&mut h, capacity_update(hash, miner), 4).await;
        assert!(h.inner.pending_ranges.contains_key(&0));
        apply_update(&mut h, explicit_unassign(), 5).await;
        assert!(
            h.module.partition_assignment().is_none() && !h.inner.pending_ranges.contains_key(&0)
        );
        let _ = drain_packing(&mut h);
        h.inner.tick().await;
        assert!(h.receivers.packing.try_recv().is_err());

        // 5. Closed packing channel remembers the slot-exit span across ticks.
        let mut h = harness(Some(DataLedger::Publish.into()));
        let (hash, miner) = assigned_hash_and_miner(&h.module);
        let (_tx, rx) = tokio::sync::mpsc::channel(1);
        drop(std::mem::replace(&mut h.receivers.packing, rx));
        apply_update(&mut h, capacity_update(hash, miner), 4).await;
        for _ in 0..2 {
            let pending = h.inner.pending_ranges.get(&0).unwrap();
            assert_eq!(pending.len(), 1);
            assert_eq!(
                (*pending[0].range.0.start(), *pending[0].range.0.end()),
                (0, 9)
            );
            h.inner.tick().await;
        }
    }

    #[tokio::test]
    #[tracing_test::traced_test]
    async fn full_packing_channel_logs_the_kept_span_as_deferred() {
        let mut h = harness(None);
        h.module.requeue_crc_repair_range(span_1_to_3().0);
        h.inner.tick().await;
        let accepted = h.receivers.packing.try_recv().expect("accepted");
        assert_eq!(
            (
                *accepted.chunk_range().0.start(),
                *accepted.chunk_range().0.end()
            ),
            (1, 3)
        );
        assert!(h.receivers.packing.try_recv().is_err());
        assert!(!logs_contain(
            "Deferring packing request until the channel accepts it"
        ));
        assert!(!logs_contain("Dropping packing request"));

        fill_packing_channel(&h);
        h.module.requeue_crc_repair_range(span_1_to_3().0);
        h.inner.tick().await;
        assert_eq!(h.inner.pending_ranges.get(&0).map(Vec::len), Some(1));
        assert!(logs_contain(
            "Deferring packing request until the channel accepts it"
        ));
        assert!(!logs_contain("Dropping packing request"));

        assert!(h.receivers.packing.try_recv().is_ok());
        h.inner.tick().await;
        let repairs = drain_packing(&mut h)
            .into_iter()
            .filter(|r| (*r.chunk_range().0.start(), *r.chunk_range().0.end()) == (1, 3))
            .count();
        assert_eq!(repairs, 1);
        assert!(!h.inner.pending_ranges.contains_key(&0));
    }

    /// Deferred uninitialized overlap scan visits only the overlapping intervals (<= 2 visits)
    /// and skips pending Data; regrown partition suffix survives shrink-clip & full packing channel.
    #[tokio::test]
    async fn deferred_uninitialized_scan_and_regrown_suffix() -> eyre::Result<()> {
        let mut h = harness(None);
        let push_pending = |h: &mut Harness, s: u32, e: u32| {
            h.inner.pending_ranges.insert(
                0,
                vec![PendingSpan {
                    range: PartitionChunkRange(partition_chunk_offset_ii!(s, e)),
                    while_uninitialized: true,
                }],
            );
        };

        // 1. Fresh module packs full span; fragmented interval map visits <= 2 intervals for 1-offset query.
        push_pending(&mut h, 0, 9);
        h.inner.enqueue_deferred_uninitialized(&h.module);
        assert_full_partition_span(&h.receivers.packing.try_recv().unwrap());
        assert!(h.receivers.packing.try_recv().is_err());

        for offset in (0..10_u32).filter(|o| o % 2 == 0) {
            assert!(h.module.write_chunk(
                PartitionChunkOffset::from(offset),
                vec![0xE1; 32],
                ChunkType::Entropy
            ));
        }
        h.module.force_sync_pending_chunks()?;
        assert!(h.module.get_intervals(ChunkType::Entropy).len() >= 5);

        push_pending(&mut h, 1, 1);
        let before = h.module.interval_visit_count();
        h.inner.enqueue_deferred_uninitialized(&h.module);
        let visits = h.module.interval_visit_count() - before;
        let req = h.receivers.packing.try_recv().expect("offset 1");
        assert_eq!(
            (*req.chunk_range().0.start(), *req.chunk_range().0.end()),
            (1, 1)
        );
        assert!(visits <= 2, "one-offset query visited {visits} intervals");
        assert!(h.receivers.packing.try_recv().is_err());

        // Pending Data is skipped; uninitialized neighbor packs.
        assert!(h.module.write_chunk(
            PartitionChunkOffset::from(3),
            vec![0xD4; 32],
            ChunkType::Data
        ));
        push_pending(&mut h, 3, 3);
        h.inner.enqueue_deferred_uninitialized(&h.module);
        assert!(h.receivers.packing.try_recv().is_err());

        push_pending(&mut h, 5, 5);
        h.inner.enqueue_deferred_uninitialized(&h.module);
        let req = h.receivers.packing.try_recv().expect("offset 5");
        assert_eq!(
            (*req.chunk_range().0.start(), *req.chunk_range().0.end()),
            (5, 5)
        );

        // 2. Regrown suffix: shrink exposes nothing, grow+clip keeps [4..=5], full channel defers [4..=9].
        let mut h = harness(None);
        let module = Arc::clone(&h.module);
        module.set_partition_chunks(4)?;
        assert_eq!(module.take_regrown_suffix(), None);
        module.set_partition_chunks(10)?;
        module.set_partition_chunks(6)?;
        assert_eq!(
            module.take_regrown_suffix(),
            Some(partition_chunk_offset_ii!(4, 5))
        );
        assert_eq!(module.take_regrown_suffix(), None);

        module.set_partition_chunks(4)?;
        fill_packing_channel(&h);
        module.set_partition_chunks(10)?;
        h.inner.tick().await;
        let pending = h.inner.pending_ranges.get(&0).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(
            (*pending[0].range.0.start(), *pending[0].range.0.end()),
            (4, 9)
        );

        let _ = drain_packing(&mut h);
        h.inner.tick().await;
        let sent: Vec<_> = drain_packing(&mut h)
            .iter()
            .map(|r| (*r.chunk_range().0.start(), *r.chunk_range().0.end()))
            .collect();
        assert_eq!(sent, vec![(4, 9)]);
        assert!(!h.inner.pending_ranges.contains_key(&0));
        h.inner.tick().await;
        assert!(drain_packing(&mut h).is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn startup_update_acknowledges_applied_and_marks_retry_when_index_heal_skips_missing_block()
     {
        let mut h = open_harness(Some(DataLedger::Publish.into()), |config| {
            let ConsensusOptions::Custom(consensus) = &mut config.consensus else {
                panic!("custom consensus")
            };
            consensus.block_migration_depth = 0;
        });
        let mut genesis = new_mock_signed_header();
        genesis.height = 0;
        genesis.data_ledgers[DataLedger::Publish].total_chunks = 1;
        genesis.test_sign();
        *h.inner.block_tree.write() = BlockTree::new(&genesis, h.inner.config.consensus.clone());
        let idx = h.inner.block_index.read();
        idx.truncate_to_height(0).unwrap();
        idx.push_item(
            &irys_types::BlockIndexItem {
                block_hash: epoch_hash(0),
                num_ledgers: 1,
                ledgers: vec![LedgerIndexItem {
                    total_chunks: 1,
                    tx_root: H256::zero(),
                    ledger: DataLedger::Publish,
                }],
            },
            0,
        )
        .unwrap();

        let (applied, applied_rx) = tokio::sync::oneshot::channel();
        h.inner
            .handle_partition_assignments_update(
                UnindexedUpdate {
                    assignments: Arc::new(vec![h.module.partition_assignment().unwrap()]),
                    epoch_height: 0,
                    epoch_block_hash: epoch_hash(0),
                    in_sync: false,
                },
                Some(applied),
            )
            .await
            .expect("missing block soft-skipped");
        applied_rx.await.expect("startup ack");
        assert!(h.inner.index_heal_needs_retry);
    }

    /// Helper: sign a 2-chunk Submit tx and build a height-0 block carrying it.
    fn build_submit_tx_and_block(
        config: &Config,
        byte: u8,
    ) -> eyre::Result<(
        irys_types::DataTransaction,
        Arc<IrysBlockHeader>,
        H256,
        irys_types::DataCommitment,
    )> {
        let chunk_size = config.consensus.chunk_size;
        let signer = irys_types::irys::IrysSigner::random_signer(&config.consensus);
        let tx = signer.sign_transaction(
            signer.create_transaction(vec![byte; (chunk_size * 2) as usize], H256::zero())?,
        )?;
        let (tx_root, _) = irys_types::DataTransactionLedger::merklize_tx_root(
            DataLedger::Submit.get_id(),
            std::slice::from_ref(&tx.header),
            chunk_size,
        )?;
        let mut block = IrysBlockHeader::new_mock_header();
        block.height = 0;
        block.solution_hash = H256::random();
        let submit = &mut block.data_ledgers[DataLedger::Submit];
        submit.tx_root = tx_root;
        submit.total_chunks = 2;
        submit.tx_ids = irys_types::H256List(vec![tx.header.id]);
        block.test_sign();
        let commitment = tx.header.data_commitment(&config.data_tree_geometry());
        Ok((tx, Arc::new(block), tx_root, commitment))
    }

    #[tokio::test]
    async fn failed_block_migration_does_not_stop_later_blocks() -> eyre::Result<()> {
        let mut h = open_harness(Some(DataLedger::Submit.into()), |_| {});
        let (tx, block, tx_root, commitment) = build_submit_tx_and_block(&h.inner.config, 7)?;
        let idx = h.inner.block_index.read();
        idx.truncate_to_height(0)?;
        idx.push_item(
            &irys_types::BlockIndexItem {
                block_hash: block.block_hash,
                num_ledgers: 1,
                ledgers: vec![LedgerIndexItem {
                    total_chunks: 2,
                    tx_root,
                    ledger: DataLedger::Submit,
                }],
            },
            0,
        )?;
        let txs_map = Arc::new(HashMap::from([(DataLedger::Submit, vec![tx.header])]));

        let mut bad = (*block).clone();
        bad.data_ledgers[DataLedger::Submit].tx_root = H256::random();
        h.inner
            .on_message(StorageModuleServiceMessage::BlockMigrated(
                Arc::new(bad),
                Arc::clone(&txs_map),
            ))
            .await?;
        assert!(
            h.module
                .partition_offsets_for_commitment_chunk(
                    commitment,
                    irys_types::TxChunkOffset::from(0)
                )?
                .is_none()
        );

        h.inner
            .on_message(StorageModuleServiceMessage::BlockMigrated(block, txs_map))
            .await?;
        assert!(
            h.module
                .partition_offsets_for_commitment_chunk(
                    commitment,
                    irys_types::TxChunkOffset::from(0)
                )?
                .is_some()
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancelled_registration_schedules_index_heal() -> eyre::Result<()> {
        let mut h = open_harness(Some(DataLedger::Submit.into()), |_| {});
        let (tx, block, tx_root, commitment) = build_submit_tx_and_block(&h.inner.config, 9)?;

        h.inner.block_index.read().truncate_to_height(0)?;
        assert!(h.inner.index_heal_needs_retry);
        let first = h.inner.run_index_heal().await;
        assert!(!first.needs_retry && !h.inner.index_heal_needs_retry);
        assert!(
            h.module
                .partition_offsets_for_commitment_chunk(
                    commitment,
                    irys_types::TxChunkOffset::from(0)
                )?
                .is_none()
        );

        let mut counted = IrysBlockHeader::new_mock_header();
        counted.height = 0;
        counted.data_ledgers[DataLedger::Submit].total_chunks = 2;
        counted.solution_hash = H256::random();
        counted.test_sign();
        *h.inner.block_tree.write() = BlockTree::new(&counted, h.inner.config.consensus.clone());
        h.inner.db.update_eyre(|db_tx| {
            insert_block_header(db_tx, &block)?;
            insert_tx_header(db_tx, &tx.header)?;
            Ok(())
        })?;
        h.inner.block_index.read().push_item(
            &irys_types::BlockIndexItem {
                block_hash: block.block_hash,
                num_ledgers: 1,
                ledgers: vec![LedgerIndexItem {
                    total_chunks: 2,
                    tx_root,
                    ledger: DataLedger::Submit,
                }],
            },
            0,
        )?;
        let txs_map = Arc::new(HashMap::from([(DataLedger::Submit, vec![tx.header])]));
        let assignment = h.module.partition_assignment();

        h.module
            .pause_next_registration_at(RegistrationPausePoint::AfterRowsComputed);
        let module_for_bumper = Arc::clone(&h.module);
        let bumper = std::thread::spawn(move || -> eyre::Result<()> {
            struct Release<'a>(&'a StorageModule);
            impl Drop for Release<'_> {
                fn drop(&mut self) {
                    self.0.release_registration_pause();
                }
            }
            let _release = Release(&module_for_bumper);
            eyre::ensure!(module_for_bumper.wait_for_registration_pause(Duration::from_secs(5)));
            module_for_bumper.set_partition_chunks(8)?;
            Ok(())
        });

        h.inner
            .on_message(StorageModuleServiceMessage::BlockMigrated(block, txs_map))
            .await?;
        bumper
            .join()
            .map_err(|_| eyre::eyre!("bumper panicked"))??;

        assert!(
            h.module
                .partition_offsets_for_commitment_chunk(
                    commitment,
                    irys_types::TxChunkOffset::from(0)
                )?
                .is_none()
        );
        assert!(h.inner.index_heal_needs_retry);

        let healed = h.inner.run_index_heal().await;
        assert!(!healed.needs_retry && !h.inner.index_heal_needs_retry);
        assert!(
            h.module
                .partition_offsets_for_commitment_chunk(
                    commitment,
                    irys_types::TxChunkOffset::from(0)
                )?
                .is_some()
        );
        assert_eq!(h.module.partition_assignment(), assignment);
        Ok(())
    }

    async fn fast_ticks_between_heal_passes(hold: Duration) -> u64 {
        let probe = Arc::new(HealScheduleProbe {
            hold,
            passes: AtomicU64::new(0),
            ticks_since_pass: AtomicU64::new(0),
            ticks_between_passes: AtomicU64::new(0),
        });
        let mut h = harness(None);
        h.inner.storage_modules.write().unwrap().clear();
        h.inner.heal_probe = Some(Arc::clone(&probe));
        h.inner.index_heal_needs_retry = true;
        let Harness {
            _tmp,
            _shutdown_tx,
            receivers: _receivers,
            inner,
            ..
        } = h;
        let (shutdown_tx, shutdown_rx) = reth::tasks::shutdown::signal();
        let (msg_tx, msg_rx) = tokio::sync::mpsc::unbounded_channel();
        let service = StorageModuleService {
            shutdown: shutdown_rx,
            msg_rx,
            inner,
        };
        let handle = tokio::spawn(async move {
            service.start().await.expect("start");
        });
        for _ in 0..500 {
            if probe.passes.load(Ordering::Relaxed) >= 2 || handle.is_finished() {
                break;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        let passes = probe.passes.load(Ordering::Relaxed);
        let between = probe.ticks_between_passes.load(Ordering::Relaxed);
        shutdown_tx.fire();
        drop(msg_tx);
        let joined = handle.await;
        assert!(passes >= 2, "passes: {passes}, join: {joined:?}");
        drop(_tmp);
        drop(_shutdown_tx);
        drop(_receivers);
        between
    }

    /// Budget-length heal still runs the 1s arm between passes; a pass slightly under the period
    /// keeps the original deadline rather than doubling the interval.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn periodic_heal_scheduling_preserves_one_second_arm_and_deadline() {
        let full = fast_ticks_between_heal_passes(INDEX_HEAL_RETRY_INTERVAL).await;
        assert!(
            full > 0,
            "1s arm runs between budget-length heals, got {full}"
        );

        let short = fast_ticks_between_heal_passes(
            INDEX_HEAL_RETRY_INTERVAL.saturating_sub(Duration::from_secs(1)),
        )
        .await;
        assert!(
            short > 0 && short < 90,
            "short pass keeps retry period, got {short} 1s ticks"
        );
    }
}
