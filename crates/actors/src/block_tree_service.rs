use crate::{
    StorageModuleServiceMessage,
    block_migration_service::BlockMigrationService,
    block_validation::PreValidationError,
    chunk_ingress_service::ChunkIngressMessage,
    mempool_service::MempoolServiceMessage,
    metrics,
    mining_bus::BroadcastDifficultyUpdate,
    reth_service::{ForkChoiceUpdateMessage, RethServiceMessage},
    services::ServiceSenders,
    validation_service::ValidationServiceMessage,
};
use eyre::OptionExt as _;
use irys_database::DatabaseProvider;
use irys_database::db::IrysDatabaseExt as _;
use irys_domain::StorageModulesReadGuard;
use irys_domain::{
    BlockState, BlockTree, BlockTreeReadGuard, ChainState, EpochSnapshot, ReorgSplit, ReorgTips,
    block_index_guard::BlockIndexReadGuard, chain_sync_state::ChainSyncState,
    create_commitment_snapshot_for_block, create_epoch_snapshot_for_block,
    forkchoice_markers::ForkChoiceMarkers,
};
use irys_types::{
    BlockHash, Config, H256, IrysAddress, IrysBlockHeader, SealedBlock, SendTraced as _,
    SystemLedger, TokioServiceHandle, Traced, block_production::Seed,
};
use irys_vdf::{
    ReanchorRequest, reorg_crossed_divergent_boundary,
    state::{VdfStateReadonly, calc_capacity},
};
use lru::LruCache;
use reth::tasks::shutdown::Shutdown;
use std::{
    num::NonZeroUsize,
    sync::{Arc, RwLock},
    time::SystemTime,
};
use tokio::sync::{mpsc::UnboundedReceiver, oneshot};
use tracing::{Instrument as _, debug, error, info, warn};

#[cfg(any(test, feature = "test-utils"))]
pub mod test_utils;

// Messages that the CommitmentCache service supports
#[derive(Debug)]
pub enum BlockTreeServiceMessage {
    GetBlockTreeReadGuard {
        response: oneshot::Sender<BlockTreeReadGuard>,
    },
    BlockPreValidated {
        block: Arc<SealedBlock>,
        skip_vdf_validation: bool,
        response: oneshot::Sender<Result<(), PreValidationError>>,
    },
    BlockValidationFinished {
        block_hash: H256,
        validation_result: ValidationResult,
    },
    SetStorageModulesGuard(StorageModulesReadGuard),
    /// Send Reth a fork-choice update for the current block tree, and answer when Reth
    /// applied it. Other services ask for an update with this message and do not send
    /// one themselves: this service then sends every update, in tree order, so a stale
    /// update cannot reach Reth after a newer one. A dropped `response` means it failed.
    ForkChoiceUpdate {
        response: oneshot::Sender<()>,
    },
}

/// `BlockDiscoveryActor` listens for discovered blocks & validates them.
#[derive(Debug)]
pub struct BlockTreeService {
    shutdown: Shutdown,
    msg_rx: UnboundedReceiver<Traced<BlockTreeServiceMessage>>,
    inner: BlockTreeServiceInner,
}

/// Atomic lifecycle timestamps for the block-tree service.
///
/// Exposes two unix-ms timestamps tracking the last canonical advance and the
/// last reorg. Two consumers read these: the OTEL gauges
/// `irys.block_tree.last_block_at_ms` / `irys.block_tree.last_reorg_at_ms`
/// (for dashboards), and the `/v1/tip` HTTP route (in-process, so the
/// endpoint does not have to scrape itself). Update both via
/// [`Self::note_canonical_advance`] / [`Self::note_reorg`].
#[derive(Debug, Default)]
pub struct BlockTreeLifecycleTimestamps {
    last_block_at_ms: std::sync::atomic::AtomicI64,
    last_reorg_at_ms: std::sync::atomic::AtomicI64,
}

impl BlockTreeLifecycleTimestamps {
    pub fn last_block_at_ms(&self) -> i64 {
        self.last_block_at_ms
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn last_reorg_at_ms(&self) -> i64 {
        self.last_reorg_at_ms
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn note_canonical_advance(&self) {
        let now = Self::now_ms();
        self.last_block_at_ms
            .store(now, std::sync::atomic::Ordering::Relaxed);
        crate::metrics::record_block_tree_last_block_at_ms(now);
    }

    pub fn note_reorg(&self) {
        let now = Self::now_ms();
        self.last_reorg_at_ms
            .store(now, std::sync::atomic::Ordering::Relaxed);
        crate::metrics::record_block_tree_last_reorg_at_ms(now);
    }

    fn now_ms() -> i64 {
        SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
            .unwrap_or(0)
    }
}

#[derive(Debug)]
pub struct BlockTreeServiceInner {
    db: DatabaseProvider,
    /// Block tree internal state
    pub cache: Arc<RwLock<BlockTree>>,
    /// The wallet address of the local miner
    pub miner_address: IrysAddress,
    /// Read view of the `block_index`
    pub block_index_guard: BlockIndexReadGuard,
    /// Global storage config
    pub config: Config,
    /// Channels for communicating with the services
    pub service_senders: ServiceSenders,
    /// Block migration orchestration and DB persistence
    block_migration_service: BlockMigrationService,
    /// Chain sync state for diagnostics
    pub chain_sync_state: ChainSyncState,
    /// Bounded LRU of block_hashes recently discarded due to a soft-internal
    /// `InternalFailure` (eviction race, payload-cache miss, parent snapshot
    /// pruned). Value is the reason tag captured at discard time.
    ///
    /// Instrumentation only: lets us measure whether gossip-driven recovery
    /// actually works — if a later `Valid` arrives for a block_hash present
    /// here, we count it as a "recovered" discard via the
    /// `soft_internal_recovered_total` counter.
    ///
    /// PHASE-B: if the recovered/discard ratio stays below operational
    /// tolerance (TBD by team), implement explicit per-block-hash re-request
    /// with exponential backoff here.
    ///
    /// Capacity: 4096 entries (~256 KB worst-case). Sized to be safe under
    /// any plausible discard rate without becoming an unbounded memory sink.
    recent_soft_internal_discards: LruCache<BlockHash, &'static str>,
    /// Shared with `ApiState` so `/v1/tip` can expose the same in-process
    /// canonical-advance / reorg timestamps the OTEL gauges record.
    pub lifecycle_timestamps: Arc<BlockTreeLifecycleTimestamps>,
    /// Lock-free VDF view; the re-anchor gate uses the live step so free-run
    /// boundary crossings that tip headers have not yet reached are visible.
    vdf_state: VdfStateReadonly,
    /// Last `(generation, tip hash, live step)` published; keyed by generation
    /// so a new suspect episode with identical `(tip, live_step)` still fires.
    vdf_reanchor_watchdog_last_sent: Option<(u64, BlockHash, u64)>,
    /// Generation already handled by a direct publish or `wait_for_suspect`.
    handled_suspect_generation: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct ReorgEvent {
    pub old_fork: Arc<Vec<Arc<SealedBlock>>>,
    pub new_fork: Arc<Vec<Arc<SealedBlock>>>,
    pub fork_parent: Arc<IrysBlockHeader>,
    pub new_tip: BlockHash,
    pub timestamp: SystemTime,
    pub db: Option<DatabaseProvider>,
}

/// Event broadcast when a block's state changes in the block tree.
#[derive(Debug, Clone)]
pub struct BlockStateUpdated {
    pub block_hash: BlockHash,
    pub height: u64,
    /// Snapshot of the block's `ChainState` at broadcast time. Stale on the
    /// `discarded: true` paths — captured before the block is removed from
    /// the cache, so it reflects the *pre-removal* state. Read by a
    /// diagnostic `tracing::info!` in `chain-tests/.../vdf_validation_progress.rs`
    /// (which logs it alongside `discarded` so the staleness is recoverable
    /// by the reader). No control-flow consumer keys off this field today.
    /// See the `todo: restructure` at the soft-fail broadcast site.
    pub state: ChainState,
    pub discarded: bool,
    pub validation_result: ValidationResult,
}

/// Which failure flavour drove a discard. Keeps the per-arm log wording and
/// diagnostic-record templates distinct without bleaching them into one bland
/// message — see `BlockTreeService::discard_and_broadcast`.
#[derive(Clone, Copy)]
enum DiscardKind {
    /// Soft `InternalFailure` (non-node-fault): eviction race, payload-cache
    /// miss, etc. Block removed so canonical chain can't wedge; fresh gossip
    /// will re-deliver.
    SoftInternal,
    /// Consensus `Invalid`: block rejected on its merits.
    Invalid,
}

/// A tip move prepared by `BlockTreeServiceInner::prepare_tip_move` before the
/// fork-choice update is sent to Reth. `commit_and_publish_tip_move` applies the
/// FCU in Reth first, then commits `cache.mark_tip` and `cache.prune` so readers
/// never see `block_tree.tip` ahead of Reth's canonical head, and finally fans
/// out downstream events and migration.
struct TipMove {
    /// The new tip.
    new_tip: Arc<IrysBlockHeader>,
    /// The previous tip hash, for transition logging.
    old_tip_hash: BlockHash,
    /// The previous tip height, for transition logging.
    old_tip_height: u64,
    /// Retention depth to pass to `cache.prune` after `cache.mark_tip`.
    prune_depth: u64,
    /// True when `prepare_tip_move` already committed `recover_from_network_partition`,
    /// `cache.mark_tip`, and `cache.prune` before `emit_fcu` (index-rolling reorgs,
    /// where `block_index` must be truncated before Reth can overwrite old-fork disk
    /// blocks). False on normal extensions and shallow reorgs, where `mark_tip` and
    /// `prune` are deferred until after `emit_fcu` succeeds.
    tip_already_committed: bool,
    /// Fork-choice markers of the new canonical chain.
    fcu_markers: ForkChoiceMarkers,
    /// Set when the move abandons blocks of the old canonical chain.
    reorg_event: Option<ReorgEvent>,
    /// The epoch blocks among the new canonical blocks, oldest first.
    epoch_blocks: Vec<Arc<IrysBlockHeader>>,
    /// Set on a reorg whose old fork has an epoch block and whose new fork has
    /// none: the highest epoch height on the old fork. The new tip's canonical
    /// snapshot is sent again. A drive whose file records a higher height stays
    /// parked until the canonical chain reaches that height.
    orphaned_epoch_height: Option<u64>,
    /// The new canonical blocks after the fork point, oldest first.
    blocks_to_confirm: Vec<Arc<SealedBlock>>,
    /// The old tip's difficulty, which the difficulty broadcast compares against.
    old_tip_diff: irys_types::U256,
    /// The new tip's own epoch snapshot, which drives the storage-module geometry bound.
    new_tip_epoch_snapshot: Arc<irys_domain::EpochSnapshot>,
}

/// Capacity of [`BlockTreeServiceInner::recent_soft_internal_discards`].
/// 4096 entries × (32-byte hash + ~24 bytes overhead + tag pointer) is well
/// under 256 KB and far exceeds any plausible burst of soft-internal
/// discards in a single block window. See the field doc for full rationale.
const SOFT_INTERNAL_DISCARD_LRU_CAPACITY: usize = 4096;

/// Periodic backstop for suspect VDF re-anchor retries.
const VDF_REANCHOR_WATCHDOG_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

/// Emit the discard log line at the correct level for the given `DiscardKind`.
///
/// SoftInternal is a documented non-fault recovery path (eviction race,
/// payload-cache miss, parent snapshot pruned) — `warn!` keeps alert noise
/// tied to genuine peer rejections (the `Invalid` arm), which stay at
/// `error!`. The structured fields are identical between the two arms so
/// log-aggregation queries see the same shape.
///
/// Extracted from `discard_and_broadcast` so the level split is directly
/// testable via `tracing-test` (see `log_level_split_tests`). A regression
/// that flattens both arms to a single level would break those tests.
fn emit_discard_log(
    kind: DiscardKind,
    block_hash: H256,
    error_display: &str,
    error_log_msg: &'static str,
) {
    match kind {
        DiscardKind::SoftInternal => {
            warn!(block.hash = %block_hash, error = %error_display, "{}", error_log_msg);
        }
        DiscardKind::Invalid => {
            error!(block.hash = %block_hash, error = %error_display, "{}", error_log_msg);
        }
    }
}

impl BlockTreeService {
    /// Spawn a new BlockTree service
    #[tracing::instrument(level = "trace", skip_all, name = "spawn_service_block_tree")]
    pub fn spawn_service(
        rx: UnboundedReceiver<Traced<BlockTreeServiceMessage>>,
        db: DatabaseProvider,
        block_index_guard: BlockIndexReadGuard,
        config: &Config,
        service_senders: &ServiceSenders,
        chain_sync_state: ChainSyncState,
        block_migration_service: BlockMigrationService,
        cache: Arc<RwLock<BlockTree>>,
        lifecycle_timestamps: Arc<BlockTreeLifecycleTimestamps>,
        vdf_state: VdfStateReadonly,
        runtime_handle: tokio::runtime::Handle,
    ) -> TokioServiceHandle {
        info!("Spawning block tree service");

        let miner_address = config.node_config.miner_address();
        let service_senders = service_senders.clone();
        let config = config.clone();

        crate::services::spawn_service_task(
            "block_tree_service",
            &runtime_handle,
            |shutdown| async move {
                let block_tree_service = Self {
                    shutdown,
                    msg_rx: rx,
                    inner: BlockTreeServiceInner {
                        block_migration_service,
                        db,
                        cache,
                        miner_address,
                        block_index_guard,
                        config,
                        service_senders,
                        chain_sync_state,
                        recent_soft_internal_discards: LruCache::new(
                            NonZeroUsize::new(SOFT_INTERNAL_DISCARD_LRU_CAPACITY).unwrap(),
                        ),
                        lifecycle_timestamps,
                        vdf_state,
                        vdf_reanchor_watchdog_last_sent: None,
                        handled_suspect_generation: None,
                    },
                };
                if let Err(e) = block_tree_service.start().await {
                    error!(
                        error = ?e,
                        "BlockTree service exited with an error; lifecycle will treat \
                         this as ServiceExited and run the ordered-shutdown path"
                    );
                }
            },
        )
    }

    #[tracing::instrument(name = "block_tree_service_start", level = "trace", skip_all)]
    async fn start(mut self) -> eyre::Result<()> {
        tracing::info!("starting BlockTree service");

        // VDF re-anchor watchdog: the suspect buffer's message-driven retry
        // sources all need an inbound canonical block, so on a quiet network a
        // skipped heal would otherwise have no retry at all. Rationale, cure
        // scope, and the never-clears-suspect rule live on
        // `retry_vdf_reanchor_if_suspect`.
        let mut vdf_reanchor_watchdog = tokio::time::interval(VDF_REANCHOR_WATCHDOG_INTERVAL);
        vdf_reanchor_watchdog.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let reanchor_signals = self.inner.service_senders.vdf_reanchor_signals.clone();

        loop {
            tokio::select! {
                biased;

                // Check for shutdown signal
                _ = &mut self.shutdown => {
                    info!("Shutdown signal received for block tree service");
                    break;
                }
                // Wake immediately when `run_vdf` marks the buffer suspect.
                _ = reanchor_signals.wait_for_suspect(self.inner.handled_suspect_generation) => {
                    self.inner.retry_vdf_reanchor_if_suspect(false);
                }
                // At most one tick per interval, so despite the biased order
                // this cannot starve the message arm below.
                _ = vdf_reanchor_watchdog.tick() => {
                    self.inner.retry_vdf_reanchor_if_suspect(true);
                }
                // Handle messages
                traced = self.msg_rx.recv() => {
                    match traced {
                        Some(traced) => {
                            let (msg, parent_span) = traced.into_parts();
                            self.inner.handle_message(msg, parent_span).await?;
                        }
                        None => {
                            warn!("Message channel closed unexpectedly");
                            break;
                        }
                    }
                }
            }
        }

        tracing::debug!(custom.amount_of_messages = ?self.msg_rx.len(), "processing last in-bound messages before shutdown");
        while let Ok(traced) = self.msg_rx.try_recv() {
            let (msg, parent_span) = traced.into_parts();
            match msg {
                // Skip: talks to downstream services (reth FCU, migration) that
                // may already be stopped during shutdown.
                BlockTreeServiceMessage::BlockValidationFinished {
                    block_hash,
                    validation_result,
                } => {
                    // Exception: a node-fault `InternalFailure` must still
                    // panic during the drain so the supervisor restarts the
                    // node clean. Silently dropping it would lose the
                    // diagnostic and let a corrupted process exit normally.
                    // See `on_block_validation_finished` for the same rationale.
                    if let ValidationResult::InternalFailure(validation_error) = &validation_result
                        && validation_error.is_node_fault()
                    {
                        panic!(
                            "block validation hit a node fault during shutdown drain (block={}, error={}); aborting node — see ValidationError::is_node_fault for rationale",
                            block_hash, validation_error
                        );
                    }
                    debug!("Skipping BlockValidationFinished during shutdown drain");
                }
                // Skip: talks to Reth, which may already be stopped. Dropping the
                // response tells the requester that no update was sent.
                BlockTreeServiceMessage::ForkChoiceUpdate { .. } => {
                    debug!("Skipping ForkChoiceUpdate during shutdown drain");
                }
                msg @ (BlockTreeServiceMessage::GetBlockTreeReadGuard { .. }
                | BlockTreeServiceMessage::BlockPreValidated { .. }
                | BlockTreeServiceMessage::SetStorageModulesGuard(_)) => {
                    self.inner.handle_message(msg, parent_span).await?
                }
            }
        }

        tracing::info!("shutting down BlockTree service gracefully");
        Ok(())
    }
}

impl BlockTreeServiceInner {
    /// Dispatches received messages to appropriate handler methods and sends responses
    #[tracing::instrument(level = "trace", skip_all, err)]
    async fn handle_message(
        &mut self,
        msg: BlockTreeServiceMessage,
        parent_span: tracing::Span,
    ) -> eyre::Result<()> {
        match msg {
            BlockTreeServiceMessage::GetBlockTreeReadGuard { response } => {
                let guard = BlockTreeReadGuard::new(self.cache.clone());
                if let Err(_guard) = response.send(guard) {
                    tracing::warn!("Block tree guard response channel was closed by receiver");
                }
            }
            BlockTreeServiceMessage::BlockPreValidated {
                block,
                skip_vdf_validation: skip_vdf,
                response,
            } => {
                let block_hash = block.header().block_hash;
                let block_height = block.header().height;
                let _guard = tracing::info_span!(parent: &parent_span, "block_tree.pre_validate", block.hash = %block_hash, block.height = block_height).entered();
                let result = self.on_block_prevalidated(block, skip_vdf);
                if let Err(send_err) = response.send(result) {
                    tracing::warn!(
                        block.hash = ?block_hash,
                        block.height = block_height,
                        custom.send_error = ?send_err,
                        "Failed to send pre-validation result to caller - receiver dropped"
                    );
                }
            }
            BlockTreeServiceMessage::BlockValidationFinished {
                block_hash,
                validation_result,
            } => {
                self.on_block_validation_finished(block_hash, validation_result)
                    .instrument(tracing::info_span!(parent: &parent_span, "block_tree.validation_finished", block.hash = %block_hash))
                    .await?;
            }
            BlockTreeServiceMessage::SetStorageModulesGuard(guard) => {
                self.block_migration_service
                    .set_storage_modules_guard(guard);
            }
            BlockTreeServiceMessage::ForkChoiceUpdate { response } => {
                let markers = {
                    let cache = self
                        .cache
                        .read()
                        .map_err(|_| eyre::eyre!("block tree cache read lock poisoned"))?;
                    ForkChoiceMarkers::from_block_tree(
                        &cache,
                        self.block_index_guard.read(),
                        &self.db,
                        self.config.consensus.block_migration_depth as usize,
                        self.config.consensus.block_tree_depth as usize,
                    )?
                };
                markers.store_finalized_block(&self.db)?;
                self.emit_fcu(&markers).await?;
                if response.send(()).is_err() {
                    tracing::warn!("fork-choice update requester dropped the response channel");
                }
            }
        }
        Ok(())
    }

    /// Sends `markers` to Reth and waits for the ack. RethService acks when Reth applied
    /// the update and has `migration_block` on disk, so `migrate_block` after this call
    /// never puts a block into the block index that an unclean stop can take from Reth.
    #[tracing::instrument(level = "trace", skip_all, fields(fcu.head = %markers.head.block_hash, fcu.migration = %markers.migration_block.block_hash))]
    async fn emit_fcu(&self, markers: &ForkChoiceMarkers) -> eyre::Result<()> {
        let tip_block = &markers.head;
        debug!(
            fcu.head = %tip_block.block_hash,
            fcu.migration = %markers.migration_block.block_hash,
            fcu.prune = %markers.prune_block.block_hash,
            "broadcasting canonical chain update",
        );

        let (tx, rx) = oneshot::channel();

        self.service_senders
            .reth_service
            .send_traced(RethServiceMessage::ForkChoice {
                update: ForkChoiceUpdateMessage {
                    head_hash: markers.head.block_hash,
                    confirmed_hash: markers.migration_block.block_hash,
                    finalized_hash: markers.prune_block.block_hash,
                },
                response: tx,
            })
            .map_err(|e| eyre::eyre!("Reth service channel closed, cannot send FCU: {e}"))?;

        rx.await
            .map_err(|e| eyre::eyre!("Failed waiting for Reth FCU ack: {e}"))
    }

    /// Whether the durable block-stream producer is running (same gate as `/internal/*` routes).
    fn block_stream_enabled(&self) -> bool {
        self.config.node_config.http.expose_internal_api
    }

    /// Migrates finalized blocks into the block index and DB via `BlockMigrationService`.
    fn migrate_block(&mut self, block: &Arc<IrysBlockHeader>) -> eyre::Result<()> {
        let emit_stream = self.block_stream_enabled();
        let block_stream = self.service_senders.block_stream.clone();
        self.block_migration_service.migrate_blocks(
            block,
            emit_stream,
            |_sealed, stream_frame| {
                if let Some(frame) = stream_frame
                    && block_stream.send(Arc::new(frame)).is_err()
                {
                    tracing::debug!(
                        "block-stream producer gone; dropping durable finalized fanout"
                    );
                }
            },
        )?;
        Ok(())
    }

    fn fanout_durable_stream_frames(&self, frames: Vec<irys_types::block_stream::StreamFrame>) {
        if frames.is_empty() {
            return;
        }
        let block_stream = &self.service_senders.block_stream;
        for frame in frames {
            if block_stream.send(Arc::new(frame)).is_err() {
                debug!("block-stream producer gone; dropping durable stream fanout");
                break;
            }
        }
    }

    /// Handles pre-validated blocks received from the validation service.
    #[tracing::instrument(level = "trace", skip_all, fields(block.hash = %block.header().block_hash, block.height = block.header().height))]
    fn on_block_prevalidated(
        &mut self,
        block: Arc<SealedBlock>,
        skip_vdf: bool,
    ) -> eyre::Result<(), PreValidationError> {
        let block_header = block.header();
        let block_hash = &block_header.block_hash;
        let mut cache = self.cache.write().map_err(|_| {
            error!("block tree cache write lock poisoned in on_block_prevalidated");
            PreValidationError::CachePoisoned {
                at: "on_block_prevalidated",
            }
        })?;

        // Early return if block already exists
        if let Some(existing) = cache.get_block(block_hash) {
            debug!(
                "on_block_prevalidated: {} at height: {} already in block_tree",
                existing.block_hash, existing.height
            );
            return Ok(());
        }

        // The parent must be in the cache because pre-validation only fires
        // after the parent has been observed. Reorg-driven cache prunes can
        // still race this lookup; previously this panicked. Now surface as a
        // typed error so the caller (validation service) can re-queue or drop.
        let parent_block_entry = cache
            .blocks
            .get(&block_header.previous_block_hash)
            .ok_or_else(|| PreValidationError::ParentNotInCache {
                parent_hash: block_header.previous_block_hash,
                expected_height: block_header.height.saturating_sub(1),
            })?;

        // Get the parent block's commitment snapshot
        let prev_commitment_snapshot = parent_block_entry.commitment_snapshot.clone();

        // Create epoch snapshot for this block
        let arc_epoch_snapshot = create_epoch_snapshot_for_block(
            block_header,
            parent_block_entry,
            &self.config.consensus,
        )
        .map_err(|x| PreValidationError::InvalidEpochSnapshot {
            error: x.to_string(),
        })?;

        // Create commitment snapshot for this block
        let commitment_snapshot = create_commitment_snapshot_for_block(
            block_header,
            block
                .transactions()
                .get_ledger_system_txs(SystemLedger::Commitment),
            &prev_commitment_snapshot,
            arc_epoch_snapshot.clone(),
            &self.config.consensus,
        );

        // Create ema snapshot for this block
        let ema_snapshot = parent_block_entry
            .ema_snapshot
            .next_snapshot(
                block_header,
                parent_block_entry.block.header(),
                &self.config.consensus,
            )
            .map_err(|e| PreValidationError::EmaSnapshotError(e.to_string()))?;

        cache
            .add_block(
                &block,
                commitment_snapshot,
                arc_epoch_snapshot,
                ema_snapshot,
            )
            .map_err(|e| {
                error!(
                    block.hash = ?block_hash,
                    block.height = block_header.height,
                    ?e,
                    "Failed to add block to block tree"
                );
                PreValidationError::AddBlockFailed {
                    block_hash: *block_hash,
                    reason: e.to_string(),
                }
            })?;

        // Mark as scheduled and schedule validation
        if let Err(err) = cache.mark_block_as_validation_scheduled(block_hash) {
            error!(
                "Unable to mark block {} as ValidationScheduled: {:?}",
                block_hash, err
            );
            return Err(PreValidationError::UpdateCacheForScheduledValidationError(
                *block_hash,
            ));
        }

        // Record validation started for diagnostics
        self.chain_sync_state.record_validation_started(*block_hash);

        self.service_senders
            .validation_service
            .send_traced(ValidationServiceMessage::ValidateBlock {
                block: block.clone(),
                skip_vdf_validation: skip_vdf,
            })
            .map_err(|_| PreValidationError::ValidationServiceUnreachable)?;

        debug!(
            "scheduling block for validation: {} height: {}",
            block_hash, block_header.height
        );

        // Release the tree write lock before notifying chunk ingress: the
        // pending-proof drain takes a tree read lock to resolve anchors.
        drop(cache);

        if let Err(e) = self.service_senders.chunk_ingress.send_traced(
            ChunkIngressMessage::ProcessPendingIngressProofs(*block_hash),
        ) {
            debug!(
                block.hash = %block_hash,
                ?e,
                "Failed to send ProcessPendingIngressProofs after prevalidation"
            );
        }

        Ok(())
    }

    /// Handles the completion of full block validation.
    ///
    /// Successfully validated blocks update the canonical chain and may trigger a reorg.
    /// Cache locks are released before async operations to prevent deadlocks.
    #[tracing::instrument(level = "trace", skip_all, err, fields(block_hash, validation_result))]
    async fn on_block_validation_finished(
        &mut self,
        block_hash: H256,
        validation_result: ValidationResult,
    ) -> eyre::Result<()> {
        // Record validation finished for diagnostics (regardless of result)
        self.chain_sync_state
            .record_validation_finished(&block_hash);

        // Handle internal/runtime validation failures first. Block validity
        // is unknown locally — never mark it `Invalid` (which would
        // peer-attribute a local fault). Two sub-cases:
        //
        // 1. Node fault (`is_node_fault()` — panic, DB I/O, poisoned lock,
        //    local arithmetic bug, internal channel dead, OS clock failure):
        //    the fault is in this node, not the peer's block. Retrying will
        //    hit the same fault, so we abort. We panic instead of marking
        //    the block Invalid because of the never-mislabel rule: a node
        //    fault does not tell us whether the block is valid or invalid,
        //    and either misclassification forks us off the network.
        //    `setup_panic_hook` catches the panic, raises SIGINT for
        //    graceful shutdown, and arms a force-abort watchdog so the
        //    supervisor restarts the node clean. Same precedent as the VDF
        //    stall watchdog in `validation_service`.
        // 2. Soft internal (eviction race — parent snapshot pruned mid-
        //    validation, payload-cache eviction, etc.): remove the block
        //    (and recursively its children) from the tree so the canonical
        //    chain cannot wedge waiting on a stale entry. Recovery is via
        //    fresh gossip re-entering `process_block` once peers re-deliver.
        //    No automatic re-enqueue — that would tight-loop if the local
        //    race keeps re-occurring; gossip provides the natural rate-limit.
        if let ValidationResult::InternalFailure(validation_error) = &validation_result {
            if validation_error.is_node_fault() {
                let height = self
                    .cache
                    .read()
                    .ok()
                    .and_then(|c| c.get_block(&block_hash).map(|b| b.height))
                    .unwrap_or(0);
                panic!(
                    "block validation hit a node fault (block={}, height={}, error={}); aborting node — see ValidationError::is_node_fault for rationale",
                    block_hash, height, validation_error
                );
            }
            self.discard_and_broadcast(block_hash, validation_result, DiscardKind::SoftInternal)?;
            return self.move_tip_after_discard().await;
        }

        // Handle a failed validation
        if let ValidationResult::Invalid(validation_error) = &validation_result {
            // Symmetric counters: every ValidationError increments exactly
            // one — pre-validation failures go to
            // `irys.block.pre_validation_failed_total`, full-validation
            // failures (VDF / EL / shadow tx / commitment) go to
            // `irys.block.validation_failed_total`. Reason tags share the
            // same enum-driven `metric_reason()` taxonomy. `.err()` pulls
            // the inner `ValidationError` out of the sealed
            // `ConsensusRejectionError` wrapper.
            let inner = validation_error.err();
            let reason = inner.metric_reason();
            if inner.is_pre_validation() {
                crate::metrics::record_block_pre_validation_failed(reason);
            } else {
                crate::metrics::record_block_validation_failed(reason);
            }
            self.discard_and_broadcast(block_hash, validation_result, DiscardKind::Invalid)?;
            return self.move_tip_after_discard().await;
        }

        // From here, we are processing a fully validated block.
        //
        // Confirm cache presence BEFORE touching the soft-internal recovery
        // LRU. A spurious `Valid` arrival for a hash no longer in the cache
        // (eviction race with `remove_block`, duplicate gossip racing
        // classification, or a soft-internal-parked block whose entry was
        // just removed by another path) must not pop the LRU entry — doing
        // so would (a) lose the recovery marker that a legitimate fresh
        // re-delivery would have matched and (b) overcount this spurious
        // path as a recovery on the metric.
        let Some(height) = self
            .cache
            .read()
            .map_err(|_| eyre::eyre!("block tree cache read lock poisoned looking up height"))?
            .get_block(&block_hash)
            .map(|block| block.height)
        else {
            // most likely the block was stuck in the validation queue for a bit and it got pruned out of the block_tree
            tracing::warn!(
                "block validation returned a result for a block that's no longer in block cache"
            );
            // Emit BlockStateUpdated even on cache-miss Valid (symmetric with
            // the cache-miss discard path) so downstream waiters
            // (read_block_from_state, wait_for_parent_validation) don't hang
            // on a cache-miss Valid arrival. height = 0 and
            // state = NotOnchain(Unknown) are sentinel values; the block is
            // gone from the cache so we have no better information.
            self.broadcast_valid_block_state_updated(
                block_hash,
                0,
                ChainState::NotOnchain(BlockState::Unknown),
                "cache-miss Valid",
            );
            return Ok(());
        };

        // Soft-internal-recovery instrumentation: pop + metric are deferred to
        // the two confirmed-success boundaries below (after mark_block_as_valid
        // + second cache check) so that early-returns from either failure path do
        // not pop the LRU or increment the recovery counter spuriously.
        debug!(
            "On validation complete: result {} {:?} at height: {}",
            block_hash, validation_result, height
        );

        let (tip_move, state) = {
            let binding = self.cache.clone();
            let mut cache = binding.write().map_err(|_| {
                eyre::eyre!("block tree cache write lock poisoned in on_block_validation_finished")
            })?;

            // Get the current tip before any changes. The canonical chain follows
            // `cache.tip`, which only moves after full validation (in `mark_tip` below).
            let old_tip = cache.tip;
            let old_tip_block = cache
                .get_block(&old_tip)
                .ok_or_else(|| eyre::eyre!("old tip block {old_tip} not found in cache"))?
                .clone();

            // Mark block as validated in cache, this will update the canonical chain
            if let Err(err) = cache.mark_block_as_valid(&block_hash) {
                error!("Failed to mark block {} as valid: {}", block_hash, err);
                return Ok(());
            }

            let Some(_) = cache.get_earliest_not_onchain_in_longest_chain() else {
                if block_hash == old_tip {
                    debug!(
                        "Same Tip Marked current tip {} cdiff: {} height: {}",
                        block_hash, old_tip_block.cumulative_diff, old_tip_block.height
                    );
                } else {
                    debug!(
                        "No new tip found {}, current tip {} cdiff: {} height: {}",
                        block_hash,
                        old_tip_block.block_hash,
                        old_tip_block.cumulative_diff,
                        old_tip_block.height
                    );
                }

                // Even though the tip didn't change, broadcast the state update so that
                // child blocks waiting in wait_for_parent_validation can proceed.
                //
                // Invariant note: mark_block_as_valid succeeded above under this same
                // write lock, so the block must still be in the cache. We defensively
                // fall back to NotOnchain(Unknown) instead of panicking — if the
                // invariant is ever violated by a future refactor, the broadcast still
                // fires with a recognisable state and downstream waiters unstick.
                let state = cache
                    .get_block_and_status(&block_hash)
                    .map(|(_, s)| *s)
                    .unwrap_or_else(|| {
                        error!(
                            block.hash = %block_hash,
                            block.height = height,
                            "invariant violation: block missing from cache after \
                             mark_block_as_valid succeeded under the same write lock"
                        );
                        ChainState::NotOnchain(BlockState::Unknown)
                    });

                drop(cache);

                // Confirmed-success boundary 1 of 2: mark_block_as_valid
                // succeeded above; this is a confirmed valid arrival, so pop
                // the recovery LRU and record the metric now (not before the
                // write lock, where the result is still unknown).
                self.record_soft_internal_recovery_if_tracked(&block_hash);
                self.broadcast_valid_block_state_updated(block_hash, height, state, "no tip move");
                return Ok(());
            };

            // Get block info before mutable operations.
            // We just observed the block in cache when computing `height` above (under
            // the read lock), and mark_block_as_valid succeeded under this write lock.
            // A missing entry means a concurrent prune raced these two locks — drop
            // this stale validation result, mirroring the height-lookup `None` path
            // earlier in the function rather than tearing down the service.
            let Some(_) = cache.blocks.get(&block_hash) else {
                warn!(
                    block.hash = %block_hash,
                    block.height = height,
                    "Ignoring validation result for block already pruned from cache"
                );
                // Concurrent-prune race (symmetric with the cache-miss Valid
                // path above and the cache-miss discard path): a concurrent
                // prune raced the write lock, but mark_block_as_valid already
                // succeeded — emit BlockStateUpdated so downstream waiters
                // don't hang. height is known; state falls back to
                // NotOnchain(Unknown) because the entry is gone.
                //
                // NOTE: We do NOT pop the recovery LRU here. A concurrent prune is not
                // a confirmed gossip-driven recovery — the block never reached a stable
                // onchain state. Leaving the LRU entry intact means a later re-delivery
                // can still be counted correctly.
                //
                // DEFERRED TEST: directly reproducing this concurrent-prune race in a
                // unit test requires a test seam (e.g. a post-mark_block_as_valid hook
                // that removes the entry before the second get) that the current harness
                // doesn't support. The correct shape is verified by code review and the
                // cache-miss-Valid + discard-path tests that exercise the analogous
                // emit-before-return pattern.
                drop(cache);
                self.broadcast_valid_block_state_updated(
                    block_hash,
                    height,
                    ChainState::NotOnchain(BlockState::Unknown),
                    "concurrent-prune",
                );
                return Ok(());
            };
            let tip_move = self.prepare_tip_move(&mut cache, block_hash)?;

            let state = cache
                .get_block_and_status(&block_hash)
                .map(|(_, state)| *state)
                .unwrap_or(ChainState::NotOnchain(BlockState::Unknown));

            (tip_move, state)
        }; // RwLockWriteGuard is dropped here, before the await

        let state = match tip_move {
            Some(tip_move) => {
                self.commit_and_publish_tip_move(tip_move).await?;
                self.cache
                    .read()
                    .map_err(|_| {
                        eyre::eyre!(
                            "block tree cache read lock poisoned in on_block_validation_finished"
                        )
                    })?
                    .get_block_and_status(&block_hash)
                    .map(|(_, state)| *state)
                    .unwrap_or(ChainState::NotOnchain(BlockState::Unknown))
            }
            None => {
                // Metadata is persisted for every validated block, also when the tip
                // does not move: then there is no block to clear or confirm.
                use crate::block_migration_service::StreamEmission;
                let stream = if self.block_stream_enabled() {
                    StreamEmission::Observed
                } else {
                    StreamEmission::Disabled
                };
                self.block_migration_service
                    .persist_metadata(&[], &[], stream)?;
                state
            }
        };

        // Confirmed-success boundary 2 of 2: mark_block_as_valid succeeded
        // and the second cache check passed — this is a confirmed valid arrival
        // that reached a stable onchain state. Pop the recovery LRU here.
        self.record_soft_internal_recovery_if_tracked(&block_hash);
        self.broadcast_valid_block_state_updated(block_hash, height, state, "validated");

        Ok(())
    }

    fn record_soft_internal_recovery_if_tracked(&mut self, block_hash: &H256) {
        if let Some(reason) = self.recent_soft_internal_discards.pop(block_hash) {
            metrics::record_soft_internal_recovered(reason);
            info!(
                block.hash = %block_hash,
                reason,
                "block previously discarded as soft-internal reached Valid via gossip re-delivery"
            );
        }
    }

    fn broadcast_valid_block_state_updated(
        &self,
        block_hash: H256,
        height: u64,
        state: ChainState,
        context: &'static str,
    ) {
        let event = BlockStateUpdated {
            block_hash,
            height,
            state,
            discarded: false,
            validation_result: ValidationResult::Valid,
        };
        if let Err(e) = self.service_senders.block_state_events.send(event) {
            tracing::trace!(
                block.hash = ?block_hash,
                block.height = height,
                context,
                "Failed to broadcast block state update event: {}", e
            );
        }
    }

    /// After a discard, move the tip to the max cumulative difficulty block when it is
    /// heavier than the tip and every block from it back to its first `Onchain` ancestor
    /// is fully validated.
    ///
    /// A validated block that does not become the tip (for example, `mark_tip` refused a
    /// cumulative difficulty tie with the max block) waits for a later tip change. When
    /// the discard removes the max block, such a block can become the max block, and no
    /// validation result for it follows. Without this step the tip stays on a lighter
    /// block, the max block cannot be built upon, and block production waits.
    async fn move_tip_after_discard(&mut self) -> eyre::Result<()> {
        let tip_move = {
            let binding = self.cache.clone();
            let mut cache = binding.write().map_err(|_| {
                eyre::eyre!("block tree cache write lock poisoned in move_tip_after_discard")
            })?;

            // The gate that a validated block passes in `on_block_validation_finished`:
            // the max block is heavier than the tip and its fork attaches to the tree.
            if cache.get_earliest_not_onchain_in_longest_chain().is_none() {
                return Ok(());
            }
            // `mark_tip` sets the ancestry of the new tip `Onchain`, so every block of
            // that ancestry must be fully validated.
            let (_, max_hash) = cache.get_max_cumulative_difficulty_block();
            if cache.get_max_chain_validated_head() != Some(max_hash) {
                return Ok(());
            }
            self.prepare_tip_move(&mut cache, max_hash)?
        }; // RwLockWriteGuard is dropped here, before the await

        if let Some(tip_move) = tip_move {
            let (new_tip_hash, new_tip_height) =
                (tip_move.new_tip.block_hash, tip_move.new_tip.height);
            self.commit_and_publish_tip_move(tip_move).await?;

            // The discard event went out before the tip moved. Services that wait for a
            // block they can build on read the tree when an event arrives, so send one
            // more event now that the new tip is in place.
            self.broadcast_valid_block_state_updated(
                new_tip_hash,
                new_tip_height,
                ChainState::Onchain,
                "after discard",
            );
        }
        Ok(())
    }

    /// Prepare a tip move to `candidate`, a validated block, when it is heavier than
    /// the tip.
    ///
    /// - For normal extensions and shallow reorgs (`!needs_index_rollback`), this does
    ///   not mutate `cache.tip` or prune `cache`; `commit_and_publish_tip_move` awaits
    ///   `emit_fcu` in Reth first and then commits `mark_tip` + `prune` so
    ///   `block_tree.tip` never advances ahead of Reth's canonical head.
    /// - For index-rolling reorgs (`needs_index_rollback`), this keeps the crash-safe
    ///   ordering of running `recover_from_network_partition`, `cache.mark_tip`, and
    ///   `cache.prune` together under `cache.write()` before `emit_fcu`, so `block_index`
    ///   is already truncated to `fork_height` before Reth can overwrite old-fork blocks
    ///   on disk (avoiding an unrecoverable startup mismatch until journaled recovery
    ///   lands).
    fn prepare_tip_move(
        &self,
        cache: &mut BlockTree,
        candidate: BlockHash,
    ) -> eyre::Result<Option<TipMove>> {
        let (new_tip, new_tip_epoch_snapshot) = cache
            .blocks
            .get(&candidate)
            .map(|entry| {
                (
                    Arc::clone(entry.block.header()),
                    Arc::clone(&entry.epoch_snapshot),
                )
            })
            .ok_or_else(|| eyre::eyre!("tip candidate {candidate} not found in cache"))?;
        let old_tip_block = cache
            .get_block(&cache.tip)
            .ok_or_eyre("tip block must always be present")?;
        let old_tip_hash = old_tip_block.block_hash;
        let old_tip_height = old_tip_block.height;
        let old_tip_diff = old_tip_block.diff;

        // only mark the tip if the new tip has higher cumulative difficulty than the old one
        if old_tip_block.cumulative_diff >= new_tip.cumulative_diff {
            // this also means that the tip can point to a block in a chain that is not
            // the canonical one (aka which the self.max_cumulative_difficulty is pointing at).
            // That is valid because the blocks below self.max_cumulative_difficulty
            // could still be undergoing validation, which is not guaranteed to succeed
            debug!(
                block.hash = %candidate,
                block.height = new_tip.height,
                old_tip.hash = %old_tip_hash,
                old_tip.height = old_tip_height,
                "block_tree.transition: validated as Fork (kept current tip)"
            );
            return Ok(None);
        }

        // `mark_tip` keeps the tip when the candidate ties the max cumulative difficulty
        // block and is not that block. Check this first, so the cache-window check below
        // runs only for a tip that moves.
        let (max_diff, max_hash) = cache.get_max_cumulative_difficulty_block();
        if new_tip.cumulative_diff == max_diff && max_hash != candidate {
            debug!(
                block.hash = %candidate,
                block.height = new_tip.height,
                max_block.hash = %max_hash,
                "block_tree.transition: ties the max cumulative difficulty block (kept current tip)"
            );
            return Ok(None);
        }

        // Compute the reorg split BEFORE `mark_tip` and the prune, so the parent-walk
        // sees both lineages in `cache.blocks` and the cache-window check below can
        // abort before the tree changes. Independent of `ChainState` flags by
        // construction.
        //
        // The tip change is a reorg only when it abandons blocks of the old
        // canonical chain. Classify from the old tip -> new tip transition, not
        // from the max-difficulty chain: that chain can be a fork still waiting
        // for validation, unrelated to the block that just became the tip.
        let split: ReorgSplit = cache.find_reorg_split(ReorgTips {
            new_tip: candidate,
            old_tip: old_tip_hash,
        })?;
        let is_reorg = !split.old_divergent.is_empty();

        // A reorg whose fork point predates the post-prune cache window
        // cannot complete safely. `cache.prune()` below drops every block
        // below `new_tip.height - (block_tree_depth - 1)`; once the LCA is
        // in that range, `BlockTree::prune`'s recursive child removal
        // cascades the whole old fork (and the new-fork blocks below the
        // window) out of the cache, evicting their epoch and commitment
        // snapshots. Downstream reorg consumers re-read those by hash
        // (`send_epoch_events` -> `get_epoch_snapshot`,
        // `handle_confirmed_commitment_tx_reorg` -> `get_commitment_snapshot`)
        // and would fail mid-reorg, after the event was broadcast and
        // metadata persisted.
        //
        // Abort before `mark_tip` and the prune change the tree, so the failure is
        // pre-commit with an accurate diagnostic and readers never see a moved tip. Matches master, whose post-prune
        // `prune_chains_at_ancestor` errored whenever the LCA had been
        // evicted from the canonical chain. The trigger — a new fork at
        // least `block_tree_depth` long diverging inside the window — is
        // pathological (attack / severe partition); halting is correct.
        // Returning `Err` drives the controlled-shutdown path.
        //
        // A tip extension that spans the window fails the same way: prune
        // evicts its oldest new blocks before they are confirmed, and the
        // epoch snapshot and migration reads that follow fail by hash.
        let fork_height = split.lca.header().height;

        // Read the block index tip once before preflight and rollback. A read
        // error must not look like an empty index, which would skip the roll
        // back and narrow the prune window below.
        let indexed_height = self.block_index_guard.read().try_latest_height()?;
        let needs_index_rollback = indexed_height.is_some_and(|h| is_reorg && fork_height < h);
        // The index tip that will remain after any rollback below. `cache.prune`
        // keeps every block strictly above it so `migrate_block` can walk down
        // to the index tip; use the exact same retention window in preflight so
        // a tip jump spanning `block_tree_depth` while migration lags is allowed
        // whenever `cache.prune` will actually retain `fork_height`.
        let migrated_height = if needs_index_rollback {
            Some(fork_height)
        } else {
            indexed_height
        };
        // Subtract 1 to ensure we keep exactly `depth` blocks.
        // The cache.prune() implementation does not count `tip` into the depth
        // equation, so it's always tip + `depth` that's kept around.
        //
        // Never prune a block above the block index tip: `migrate_block` walks the tree
        // from the new migration block down to the index tip. A tip that moves more than
        // `block_tree_depth - migration_depth` blocks at once would otherwise evict blocks
        // that are not migrated yet. The tree then holds more than `block_tree_depth`
        // blocks until migration catches up.
        let tree_depth = self.config.consensus.block_tree_depth.saturating_sub(1);
        let prune_depth = match migrated_height {
            Some(migrated_height) => {
                tree_depth.max(new_tip.height.saturating_sub(migrated_height + 1))
            }
            None => tree_depth,
        };

        if let Err(e) = validate_reorg_within_cache_window(
            fork_height,
            new_tip.height,
            prune_depth.saturating_add(1),
        ) {
            error!(
                fork_height,
                is_reorg,
                new_tip = %candidate,
                new_tip_height = new_tip.height,
                new_block_count = split.new_divergent.len(),
                block_tree_depth = self.config.consensus.block_tree_depth,
                prune_depth,
                "tip change fork point is older than the post-prune block-tree cache window; aborting before prune evicts divergent blocks (and their epoch/commitment snapshots) that downstream consumers re-read, to trigger controlled shutdown",
            );
            return Err(e);
        }

        // A reorg orphans migrated blocks when its fork point is below the block index
        // tip. Compare heights, not the old fork length with `migration_depth`: the
        // index tip is `migration_depth` below the old tip only in steady state, and is
        // at the old tip after a restart.
        //
        // For index-rolling reorgs, roll back the block index, supply state, and
        // storage modules together with `cache.mark_tip` and `cache.prune` BEFORE
        // `emit_fcu`. Truncating `block_index` first guarantees that a crash while
        // Reth switches forks and writes new-fork blocks to disk never leaves
        // `block_index` pointing to an orphaned EVM block hash that Reth already
        // deleted (which would fail startup `unwind_to`). Keeping `mark_tip` in the
        // same write-lock critical section also prevents readers from seeing the
        // rolled-back index split from an old `block_tree.tip`.
        let (fcu_markers, tip_already_committed) = if let Some(indexed_height) = indexed_height
            && needs_index_rollback
        {
            let rollback_count = indexed_height - fork_height;
            // Reorging up to `migration_depth` blocks of the old chain is a normal
            // shallow reorg (which only rolls back migrated blocks when the index is
            // near head, as after a restart). More is a reorg deeper than steady-state
            // migration allows.
            if (split.old_divergent.len() as u64)
                <= u64::from(self.config.consensus.block_migration_depth)
            {
                warn!(
                    fork_height,
                    indexed_height,
                    old_fork_depth = split.old_divergent.len(),
                    new_fork_depth = split.new_divergent.len(),
                    current_height = new_tip.height,
                    "reorg rolling back {rollback_count} migrated blocks",
                );
            } else {
                error!(
                    fork_height,
                    indexed_height,
                    old_fork_depth = split.old_divergent.len(),
                    new_fork_depth = split.new_divergent.len(),
                    current_height = new_tip.height,
                    "NETWORK PARTITION RECOVERY: this node was isolated from the network \
                     and fell behind the canonical chain. Deep reorg rolling back {} \
                     migrated blocks. Investigate peer connectivity — check firewall \
                     rules, network routes, and gossip health between this node and \
                     its peers.",
                    rollback_count,
                );
            }
            self.block_migration_service
                .recover_from_network_partition(fork_height)?;

            let changed = cache.mark_tip(&candidate)?;
            debug!(
                block.hash = %candidate,
                block.height = new_tip.height,
                old_tip.hash = %old_tip_hash,
                old_tip.height = old_tip_height,
                tip_changed = changed,
                "block_tree.transition: mark_tip"
            );
            if !changed {
                return Ok(None);
            }

            let block_index_read = self.block_index_guard.read();
            let fcu_markers = ForkChoiceMarkers::from_block_tree(
                cache,
                block_index_read,
                &self.db,
                self.config.consensus.block_migration_depth as usize,
                self.config.consensus.block_tree_depth as usize,
            )?;
            cache.prune(prune_depth);
            (fcu_markers, true)
        } else {
            let block_index_read = self.block_index_guard.read();
            let fcu_markers = ForkChoiceMarkers::from_block_tree_at_tip(
                cache,
                &candidate,
                block_index_read,
                &self.db,
                self.config.consensus.block_migration_depth as usize,
                self.config.consensus.block_tree_depth as usize,
            )?;
            (fcu_markers, false)
        };

        let (epoch_blocks, orphaned_epoch_height, reorg_event, blocks_to_confirm) = if is_reorg {
            // Handle blockchain reorganization
            let fork_block: Arc<IrysBlockHeader> = split.lca.header().clone();
            let fork_hash: BlockHash = fork_block.block_hash;
            let fork_height: u64 = fork_block.height;
            let old_fork_blocks: Vec<Arc<SealedBlock>> = split.old_divergent;
            let new_fork_blocks: Vec<Arc<SealedBlock>> = split.new_divergent;
            let blocks_to_confirm = new_fork_blocks.clone();

            debug!("fork_height: {} fork_hash: {}", fork_height, fork_hash);

            debug!(
                "Reorg at block height {} with {}, old fork is {} blocks long, new one is {} blocks",
                new_tip.height,
                new_tip.block_hash,
                old_fork_blocks.len(),
                new_fork_blocks.len()
            );

            // Create reorg event with all necessary data for downstream processing
            let event = ReorgEvent {
                old_fork: Arc::new(old_fork_blocks),
                new_fork: Arc::new(new_fork_blocks),
                fork_parent: fork_block,
                new_tip: candidate,
                timestamp: SystemTime::now(),
                db: Some(self.db.clone()),
            };

            // Was there a new epoch block found in the reorg
            let new_epoch_blocks = self.epoch_blocks_in_tip_move(&event.new_fork);
            // A new fork epoch block sends its own events. Without one, an
            // orphaned epoch block's assignments must be replaced.
            let orphaned_epoch_height = if new_epoch_blocks.is_empty() {
                self.epoch_blocks_in_tip_move(&event.old_fork)
                    .iter()
                    .map(|header| header.height)
                    .max()
            } else {
                None
            };

            (
                new_epoch_blocks,
                orphaned_epoch_height,
                Some(event),
                blocks_to_confirm,
            )
        } else {
            // Handle normal chain extension
            debug!(
                "Extending longest chain to height {} with {} parent: {} height: {}",
                new_tip.height, new_tip.block_hash, old_tip_hash, old_tip_height
            );

            // The tip can move by more than one block: a validated block that
            // did not become the tip (for example, `mark_tip` refused a cumulative
            // difficulty tie) joins the canonical chain with its child. The new
            // side of the split holds each block after the old tip up to the new
            // tip, oldest first. Confirm each one and detect an epoch block among
            // them, as on a reorg.
            let blocks_to_confirm: Vec<Arc<SealedBlock>> = split.new_divergent;
            let new_epoch_blocks = self.epoch_blocks_in_tip_move(&blocks_to_confirm);

            (new_epoch_blocks, None, None, blocks_to_confirm)
        };

        Ok(Some(TipMove {
            new_tip,
            old_tip_hash,
            old_tip_height,
            prune_depth,
            tip_already_committed,
            fcu_markers,
            reorg_event,
            epoch_blocks,
            orphaned_epoch_height,
            blocks_to_confirm,
            old_tip_diff,
            new_tip_epoch_snapshot,
        }))
    }

    /// Apply a prepared tip move:
    /// 1. Persist the finalized block and apply the fork-choice update in Reth.
    /// 2. If not already committed (normal extensions and shallow reorgs), commit
    ///    `cache.mark_tip` and `cache.prune` under the block-tree write lock so
    ///    `block_tree.tip` never advances ahead of Reth's canonical head.
    /// 3. Fan out epoch events, metadata persistence, reorg events, durable stream
    ///    frames, mempool confirmations, block migration, and difficulty updates.
    async fn commit_and_publish_tip_move(&mut self, tip_move: TipMove) -> eyre::Result<()> {
        let TipMove {
            new_tip,
            old_tip_hash,
            old_tip_height,
            prune_depth,
            tip_already_committed,
            fcu_markers,
            reorg_event,
            epoch_blocks,
            orphaned_epoch_height,
            blocks_to_confirm,
            old_tip_diff,
            new_tip_epoch_snapshot,
        } = tip_move;

        // For index-rolling reorgs (`tip_already_committed == true`), the block index
        // was already truncated in `prepare_tip_move`. Persist the metadata cleanup
        // (clearing orphaned tx metadata and appending the durable `reorged` stream
        // frame) BEFORE awaiting `emit_fcu`, matching `master`, so a failed FCU ack
        // does not leave orphaned tx inclusion records stranded in Consensus MDBX.
        let mut stream_frames = if tip_already_committed {
            Some(self.persist_tip_move_metadata(reorg_event.as_ref(), &blocks_to_confirm)?)
        } else {
            None
        };

        // Store the finalized block before Reth hears of it. Migration below has not
        // run yet, so a stop before it leaves the block index tip lower than this
        // update assumes.
        fcu_markers.store_finalized_block(&self.db)?;

        // Update Reth before advancing `block_tree.tip` on non-rollback tip moves so
        // CL and EL stay in lockstep: once `block_tree.tip` moves, readers (including
        // `/v1/block/latest`) are guaranteed that Reth already holds the tip's
        // execution block.
        self.emit_fcu(&fcu_markers).await?;

        if !tip_already_committed {
            let candidate = new_tip.block_hash;
            let mut cache = self.cache.write().map_err(|_| {
                eyre::eyre!("block tree cache write lock poisoned in commit_and_publish_tip_move")
            })?;
            let changed = cache.mark_tip(&candidate)?;
            debug!(
                block.hash = %candidate,
                block.height = new_tip.height,
                old_tip.hash = %old_tip_hash,
                old_tip.height = old_tip_height,
                tip_changed = changed,
                "block_tree.transition: mark_tip"
            );
            eyre::ensure!(
                changed,
                "block_tree.mark_tip({candidate}) returned false after Reth already adopted \
                 the new head; halting to avoid CL/EL divergence"
            );
            // Prune the cache after `mark_tip`, using the retention depth
            // checked in preflight.
            cache.prune(prune_depth);
        }

        // Send epoch events which require a Read lock
        if !epoch_blocks.is_empty() {
            // Each epoch block's events, oldest first, as if the blocks had
            // arrived one at a time: services end on the newest epoch.
            for epoch_block in &epoch_blocks {
                self.send_epoch_events(epoch_block)?;
            }
        } else if let Some(orphaned_epoch_height) = orphaned_epoch_height {
            // Only the assignments: the canonical chain has no epoch block to
            // expire partitions or prune the cache for.
            debug!(
                orphaned_epoch.height = orphaned_epoch_height,
                epoch.height = new_tip_epoch_snapshot.epoch_height,
                "reorg orphaned the only epoch block; resending the new tip's assignments"
            );
            self.send_partition_assignments(&new_tip_epoch_snapshot)?;
        }

        // Persist metadata atomically for non-rollback tip moves (index-rolling reorgs
        // already persisted metadata before `emit_fcu` above).
        let stream_frames = match stream_frames.take() {
            Some(frames) => frames,
            None => self.persist_tip_move_metadata(reorg_event.as_ref(), &blocks_to_confirm)?,
        };

        // The storage-module bound follows the validated tip, the same block the
        // miner and block producer build on, not the longest-chain head, which
        // can run ahead of the tip while its blocks are still being validated.
        self.block_migration_service
            .update_partition_geometry(&new_tip_epoch_snapshot)?;

        // Broadcast reorg event if applicable
        let reorg_occurred = reorg_event.is_some();
        if let Some(reorg_event) = reorg_event {
            metrics::record_reorg();
            metrics::record_reorg_depth(u64::try_from(reorg_event.old_fork.len()).unwrap_or(0));
            self.lifecycle_timestamps.note_reorg();

            // Cross-boundary reorg may poison VDF seeds; re-anchor before reorg fans out.
            self.maybe_reanchor_vdf_after_reorg(&new_tip, &reorg_event);

            if let Err(e) = self.service_senders.reorg_events.send(reorg_event) {
                error!(
                    "Failed to broadcast reorg event - mempool state may be stale: {:?}",
                    e
                );
            }
        }

        // Per-block hot path: emit at debug to avoid flooding info-level
        // logs (~7k entries/day at 12s blocks). Operators monitoring tip
        // progress should consume the canonical_tip_height metric below
        // instead.
        debug!(
            block.height = new_tip.height,
            block.hash = ?new_tip.block_hash,
            block.timestamp_ms = new_tip.timestamp.as_millis(),
            "New canonical tip",
        );
        metrics::record_canonical_tip_height(new_tip.height);
        self.lifecycle_timestamps.note_canonical_advance();

        // Suspect buffer with no reorg on this tip: re-send and dedupe.
        if !reorg_occurred
            && self
                .service_senders
                .vdf_reanchor_signals
                .is_buffer_suspect()
        {
            let generation = self.service_senders.vdf_reanchor_signals.generation();
            let live_step = self.vdf_state.current_step();
            self.publish_reanchor_for_tip(&new_tip, generation, live_step);
        }

        // Live stream fan-out runs after FCU succeeded and frames were durably persisted.
        self.fanout_durable_stream_frames(stream_frames);

        // Mempool confirmations. The mempool may already be shutting down (its receiver
        // dropped); log and continue — block confirmation itself is still valid.
        // Stream `observed`/`reorged` frames were durable-appended inside `persist_metadata`;
        // migration appends `finalized` the same way.
        for sealed_block in &blocks_to_confirm {
            if let Err(e) =
                self.service_senders
                    .mempool
                    .send_traced(MempoolServiceMessage::BlockConfirmed(Arc::clone(
                        sealed_block,
                    )))
            {
                error!(
                    block.hash = %sealed_block.header().block_hash,
                    ?e,
                    "Failed to send BlockConfirmed to mempool — mempool service unreachable"
                );
            }
        }

        self.migrate_block(&fcu_markers.migration_block)?;

        // Broadcast difficulty update to miners if the tip's difficulty differs
        // from the previous tip's. Comparing against the parent instead misses a
        // reorg onto a branch whose new tip did not itself adjust, leaving miners
        // on the old target until the next adjustment.
        if old_tip_diff != new_tip.diff {
            self.service_senders
                .send_mining_difficulty(BroadcastDifficultyUpdate(new_tip.clone()));
        }

        Ok(())
    }

    /// Persist metadata atomically (same code path for both normal blocks and reorgs);
    /// durable observed/reorged stream frames land in this same RW txn.
    fn persist_tip_move_metadata(
        &self,
        reorg_event: Option<&ReorgEvent>,
        blocks_to_confirm: &[Arc<SealedBlock>],
    ) -> eyre::Result<Vec<irys_types::block_stream::StreamFrame>> {
        use crate::block_migration_service::{StreamEmission, StreamReorgAppend};
        let old_fork: &[Arc<SealedBlock>] =
            reorg_event.map_or(&[] as &[_], |e| e.old_fork.as_ref());
        let stream_reorg = reorg_event.map(|e| StreamReorgAppend {
            fork_parent: Arc::clone(&e.fork_parent),
            old_fork: Arc::clone(&e.old_fork),
            new_fork: Arc::clone(&e.new_fork),
        });
        let stream = if !self.block_stream_enabled() {
            StreamEmission::Disabled
        } else if let Some(reorg) = stream_reorg.as_ref() {
            StreamEmission::Reorged(reorg)
        } else {
            StreamEmission::Observed
        };
        self.block_migration_service
            .persist_metadata(old_fork, blocks_to_confirm, stream)
    }

    /// Queue a VDF seed-buffer re-anchor after any reorg that may have crossed a
    /// divergent reset boundary (see `design/docs/vdf-reset-seed-fork-handling.md`).
    fn maybe_reanchor_vdf_after_reorg(
        &mut self,
        canonical_tip: &IrysBlockHeader,
        reorg: &ReorgEvent,
    ) {
        let rf = u64::try_from(self.config.consensus.vdf.reset_frequency)
            .expect("VDF reset_frequency must fit in u64");
        if rf == 0 {
            return;
        }
        let c_step = canonical_tip.vdf_limiter_info.global_step_number;
        let lca = &reorg.fork_parent.vdf_limiter_info;
        let lca_step = lca.global_step_number;
        let old_tip_step = reorg
            .old_fork
            .last()
            .map_or(c_step, |b| b.header().vdf_limiter_info.global_step_number);
        let live_step = self.vdf_state.current_step();
        let crossing_step = c_step.max(old_tip_step).max(live_step);

        // Boundary LCA (`seed != next_seed`) diverges immediately at `lca_step + 1`
        // once either side reaches `lca_step + rf`.
        let boundary_lca_diverged = lca_step > 0
            && lca_step.is_multiple_of(rf)
            && lca.seed != lca.next_seed
            && crossing_step >= lca_step.saturating_add(rf);
        if !boundary_lca_diverged && !reorg_crossed_divergent_boundary(lca_step, crossing_step, rf)
        {
            return;
        }

        info!(
            c_step,
            lca_step,
            live_step,
            boundary_lca_diverged,
            "Reorg crossed divergent VDF reset boundary; queuing re-anchor"
        );
        // Sample generation and mark suspect BEFORE publishing so a fast heal
        // cannot bump generation before dedupe state is recorded.
        let generation = self.service_senders.vdf_reanchor_signals.generation();
        self.service_senders
            .vdf_reanchor_signals
            .mark_buffer_suspect();
        if !self.publish_reanchor_for_tip(canonical_tip, generation, live_step) {
            warn!(
                c_step,
                "VDF re-anchor not queued after marking suspect; will retry"
            );
        }
    }

    fn publish_reanchor_for_tip(
        &mut self,
        canonical_tip: &IrysBlockHeader,
        generation: u64,
        live_step: u64,
    ) -> bool {
        let sent = self.send_reanchor_request(canonical_tip);
        if sent {
            self.handled_suspect_generation = Some(generation);
            self.vdf_reanchor_watchdog_last_sent =
                Some((generation, canonical_tip.block_hash, live_step));
        }
        sent
    }

    /// Publish a [`ReanchorRequest`] for `canonical_tip`. Returns `true` if queued.
    fn send_reanchor_request(&self, canonical_tip: &IrysBlockHeader) -> bool {
        let c_step = canonical_tip.vdf_limiter_info.global_step_number;
        let capacity = u64::try_from(calc_capacity(&self.config)).expect("capacity fits in u64");
        let want_start = c_step.saturating_sub(capacity.saturating_sub(1)).max(1);
        let block_tree_guard = BlockTreeReadGuard::new(Arc::clone(&self.cache));
        let Some(window) = crate::block_validation::build_fork_local_step_window_arc(
            canonical_tip,
            want_start,
            &block_tree_guard,
            &self.db,
            None,
        ) else {
            warn!(
                c_step,
                want_start, "VDF re-anchor skipped: canonical seed window unavailable"
            );
            return false;
        };
        let request = ReanchorRequest {
            canonical_seeds: window.0.iter().copied().map(Seed).collect(),
            c_step,
            seed: canonical_tip.vdf_limiter_info.seed,
            next_seed: canonical_tip.vdf_limiter_info.next_seed,
        };
        if self.service_senders.vdf_reanchor.try_send(request) {
            info!(c_step, "Queued a VDF seed-buffer re-anchor request");
            true
        } else {
            warn!(
                c_step,
                "VDF re-anchor channel closed (VDF thread not running)"
            );
            false
        }
    }

    /// While suspect (and not actively recomputing), send a re-anchor if inputs changed.
    fn retry_vdf_reanchor_if_suspect(&mut self, is_watchdog: bool) {
        let signals = &self.service_senders.vdf_reanchor_signals;
        if !signals.is_buffer_suspect() {
            self.vdf_reanchor_watchdog_last_sent = None;
            self.handled_suspect_generation = None;
            return;
        }
        if signals.is_recompute_in_progress() {
            return;
        }
        let generation = signals.generation();
        // Mark this generation handled up front for the immediate `wait_for_suspect`
        // arm so no early-return path can leave `wait_for_suspect` busy-spinning.
        if !is_watchdog {
            self.handled_suspect_generation = Some(generation);
        }
        let canonical_tip = match self.cache.read() {
            Ok(cache) => cache.get_block(&cache.tip).cloned(),
            Err(_) => {
                error!("block tree cache read lock poisoned in VDF re-anchor watchdog");
                return;
            }
        };
        let Some(canonical_tip) = canonical_tip else {
            error!("canonical tip missing from cache in VDF re-anchor watchdog");
            return;
        };
        let live_step = self.vdf_state.current_step();
        let inputs = (generation, canonical_tip.block_hash, live_step);
        if self.vdf_reanchor_watchdog_last_sent == Some(inputs) {
            return;
        }
        if is_watchdog {
            warn!(
                c_step = canonical_tip.vdf_limiter_info.global_step_number,
                generation, live_step, "Watchdog re-firing VDF re-anchor"
            );
            metrics::record_vdf_reanchor_watchdog_retry();
        } else {
            info!(
                c_step = canonical_tip.vdf_limiter_info.global_step_number,
                generation, live_step, "Sending immediate VDF re-anchor"
            );
        }
        self.publish_reanchor_for_tip(&canonical_tip, generation, live_step);
    }

    /// Shared discard path for soft `InternalFailure` and `Invalid` results.
    /// Node-fault internal failures must `panic!` BEFORE calling this helper
    /// — see `on_block_validation_finished`.
    ///
    /// `remove_block` is recursive (see `BlockTree::remove_block`): any
    /// children currently parked waiting on this parent (in tree, but not
    /// yet validated) are swept along with it. Their in-flight validation
    /// tasks will complete and gracefully no-op against an absent cache
    /// entry. Late-arriving children (gossip in after this sweep) hit
    /// `ParentMissing` in the wait stage, which is now `is_internal() =
    /// true` → they too remove and wait for re-gossip.
    fn discard_and_broadcast(
        &mut self,
        block_hash: H256,
        validation_result: ValidationResult,
        kind: DiscardKind,
    ) -> eyre::Result<()> {
        // Render the inner error for the structured `error` field + diagnostic
        // record; the two arms previously logged via `error = %validation_error`.
        let error_display: String = match &validation_result {
            ValidationResult::Invalid(e) => e.to_string(),
            ValidationResult::InternalFailure(e) => e.to_string(),
            ValidationResult::Valid => String::new(),
        };
        // Per-arm wording for the user-facing error log and the diagnostic
        // record string; the rest of the discard mechanics (lock, remove,
        // broadcast) is identical between the two arms.
        let (error_log_msg, diagnostic_record) = match kind {
            DiscardKind::SoftInternal => (
                "block validation hit an internal failure (soft race); removing block from cache, fresh gossip can retry",
                format!("block={} internal_error={}", block_hash, error_display),
            ),
            DiscardKind::Invalid => (
                "block validation failed",
                format!("block={} error={}", block_hash, error_display),
            ),
        };

        // A soft result says only that this node could not decide the block's
        // validity. For an `Onchain` block an earlier `Valid` result decided it, so
        // keep the block and send no discard broadcast.
        if matches!(kind, DiscardKind::SoftInternal) {
            let cache = self.cache.read().map_err(|_| {
                eyre::eyre!("block tree cache read lock poisoned in discard_and_broadcast")
            })?;
            if cache
                .get_block_and_status(&block_hash)
                .is_some_and(|(_, state)| *state == ChainState::Onchain)
            {
                warn!(
                    block.hash = %block_hash,
                    custom.error = %error_display,
                    "soft validation result for an Onchain block; the block stays in the tree"
                );
                return Ok(());
            }
        }

        // SoftInternal is a documented non-fault recovery path — warn-level
        // keeps alerting tied to genuine peer rejections (Invalid arm).
        emit_discard_log(kind, block_hash, &error_display, error_log_msg);
        self.chain_sync_state
            .record_block_validation_error(diagnostic_record);

        // Soft-internal-recovery instrumentation: on a SoftInternal discard,
        // derive the reason tag from the wrapped `ValidationError`, increment
        // the discard counter, and remember (block_hash -> reason) in the
        // bounded LRU so a later Valid result can be counted as a recovery.
        //
        // PHASE-B: if the ratio of `soft_internal_recovered_total` to
        // `soft_internal_discard_total` stays below operational tolerance
        // (TBD by team), implement explicit per-block-hash re-request with
        // exponential backoff here.
        //
        // `ValidationCancelled` reaches the SoftInternal arm (every cancel
        // reason is `is_internal() = true`), but cancellations are NOT
        // gossip-recoverable failures — the block's validation outcome is
        // unknown ("we moved on"), not "failed and needing retry". Recording
        // them in the recovery LRU would inflate `soft_internal_discard_total`
        // with local "we moved on" events and the recovery counter would never
        // match (fresh gossip rarely re-triggers the same cancellation race
        // for the same hash).
        let mut cache = self.cache.write().map_err(|_| {
            eyre::eyre!("block tree cache write lock poisoned in discard_and_broadcast")
        })?;

        let maybe_height = cache.get_block(&block_hash).map(|x| x.height);
        let height = maybe_height.unwrap_or(0);
        let state = cache
            .get_block_and_status(&block_hash)
            .map(|(_, state)| *state)
            .unwrap_or(ChainState::NotOnchain(BlockState::Unknown));

        // Track whether we actually performed a cache write. Three call
        // shapes reach this helper:
        //   1. Normal flow (block came through block_tree): cache hit,
        //      `remove_block` succeeds → cache_write_succeeded = true.
        //   2. Cache-miss: recursive sweep / eviction race / duplicate
        //      dispatch already removed it, OR the block was submitted
        //      directly to `validation_service` (e.g.
        //      `send_block_to_block_validation` in chain-tests) and was
        //      never in block_tree at all → cache_write_succeeded = false.
        //   3. Cache-hit but `remove_block` Err: cache invariant
        //      corruption → cache_write_succeeded = false.
        //   4. Cache-hit on an `Onchain` block with an `Invalid` result:
        //      `remove_block` refuses it and this helper returns the error
        //      (see the match arm). A soft result returned earlier.
        //
        // Side effects split on this flag:
        //   - `BlockStateUpdated` broadcast: ALWAYS emitted. Downstream
        //     test infrastructure and `block_validation_tracker` treat
        //     the event as a validation-finalization signal independent
        //     of cache state, so suppressing it on a direct-submission
        //     path would break tests like
        //     `block_commitment_and_metadata_validation_rejections` (case 11)
        //     that exercise the validation pipeline without going through
        //     block_tree.
        //   - Soft-internal-recovery metric + LRU put: ONLY when
        //     cache_write_succeeded. A spurious LRU entry for a hash we
        //     didn't actually remove would be popped by a later cache-hit
        //     Valid arrival, spuriously ticking
        //     `soft_internal_recovered_total`. The metric must mirror the
        //     LRU since both live in the same gate.
        let cache_write_succeeded = if maybe_height.is_some() {
            match cache.remove_block(&block_hash, irys_domain::RemovalReason::ValidationInvalid) {
                Ok(()) => true,
                // An `Onchain` block is the tip or an ancestor of it. The tip only moves
                // to a validated block, so this node already accepted this block, and an
                // `Invalid` result contradicts that. Removing the block would
                // empty the canonical chain; keeping it and continuing would hide a node
                // fault. Return the error: the service stops on the controlled-shutdown
                // path, with the tree unchanged and no broadcast.
                Err(err) if state == ChainState::Onchain => {
                    error!(
                        block.hash = %block_hash,
                        block.height = height,
                        ?err,
                        "validation result that is not Valid for an Onchain block; the block stays in the tree and the service stops"
                    );
                    return Err(
                        err.wrap_err(format!("discard of Onchain block {block_hash} refused"))
                    );
                }
                Err(err) => {
                    tracing::error!(block.hash = %block_hash, ?err, "Failed to remove block from cache");
                    false
                }
            }
        } else {
            tracing::debug!(block.hash = %block_hash, "Block already removed from cache (or never inserted; e.g. direct validation_service submission)");
            false
        };
        drop(cache);

        // Record the soft-internal LRU entry *after* the cache write
        // completes, AND only if it actually succeeded. If the lock is
        // poisoned, the block was never in the cache, or the removal
        // returned Err, no LRU entry is left dangling — otherwise a
        // later Valid for the same hash would spuriously tick
        // `soft_internal_recovered_total`.
        if cache_write_succeeded
            && matches!(kind, DiscardKind::SoftInternal)
            && let ValidationResult::InternalFailure(inner) = &validation_result
            && !matches!(
                inner.err(),
                crate::block_validation::ValidationError::ValidationCancelled { .. }
            )
        {
            // Consensus rejections go to Invalid and node faults panic in
            // on_block_validation_finished. Keep this invariant explicit while
            // sharing the exhaustive metric labels with validation failures.
            assert_eq!(
                inner.err().classify(),
                crate::block_validation::ErrorClass::SoftInternal
            );
            let reason = inner.err().metric_reason();
            metrics::record_soft_internal_discard(reason);
            // Note: the LRU + metric are set only for `block_hash`, not for
            // children that `remove_block` sweeps recursively. Children were
            // never independently classified as SoftInternal — they're
            // co-discarded with the parent — so a later Valid arrival for a
            // child counts as fresh delivery rather than recovery. Intentional.
            self.recent_soft_internal_discards.put(block_hash, reason);
        }

        // todo: restructure the event so that `height` and `state` is not part of it
        let event = BlockStateUpdated {
            block_hash,
            height,
            state,
            discarded: true,
            validation_result,
        };
        if let Err(e) = self.service_senders.block_state_events.send(event) {
            tracing::trace!(
                block.hash = ?block_hash,
                block.height = height,
                "Failed to broadcast block state update event: {}", e
            );
        }

        Ok(())
    }

    fn is_epoch_block(&self, block_header: &Arc<IrysBlockHeader>) -> bool {
        block_header
            .height()
            .is_multiple_of(self.config.consensus.epoch.num_blocks_in_epoch)
    }

    /// The epoch blocks among the blocks a tip move adds, oldest first.
    ///
    /// On a real network a move holds at most one: it adds at most
    /// `block_tree_depth` blocks (the tree holds no more, and a reorg whose
    /// fork point would be pruned is refused, `validate_reorg_within_cache_window`),
    /// and `Config::validate` requires `num_blocks_in_epoch > block_tree_depth`.
    /// Test run modes skip that check and use short epochs, so a move there can
    /// cross several boundaries; every epoch block is returned so each one's
    /// events are sent.
    fn epoch_blocks_in_tip_move(&self, added: &[Arc<SealedBlock>]) -> Vec<Arc<IrysBlockHeader>> {
        added
            .iter()
            .map(|sb| sb.header())
            .filter(|header| self.is_epoch_block(header))
            .map(Arc::clone)
            .collect()
    }

    #[tracing::instrument(level = "trace", skip_all, fields(block.hash = %epoch_block.block_hash(), block.height = epoch_block.height()))]
    fn send_epoch_events(&self, epoch_block: &Arc<IrysBlockHeader>) -> eyre::Result<()> {
        // Get the epoch snapshot
        let block_hash = epoch_block.block_hash();
        let epoch_snapshot = self
            .cache
            .read()
            .map_err(|_| eyre::eyre!("block tree cache read lock poisoned in send_epoch_events"))?
            .get_epoch_snapshot(&block_hash)
            .ok_or_else(|| {
                eyre::eyre!(
                    "epoch block should have a snapshot in cache {:?}",
                    block_hash
                )
            })?;

        // Expired partitions need no separate notice: this epoch's
        // assignment update (sent below) moves them to capacity.

        // Prune the data-commitment cache on every epoch block, not only when partitions expire: the
        // prune height moves as Submit slots expire, and a run that hit the per-run eviction cap
        // continues.
        if let Err(e) = self.service_senders.chunk_cache.send_traced(
            crate::cache_service::CacheServiceAction::OnEpochProcessed(
                epoch_snapshot.clone(),
                None,
            ),
        ) {
            error!(
                "Failed to send EpochProcessed event to CacheService for block {} (height {}): {}",
                block_hash,
                epoch_block.height(),
                e
            );
        }

        self.send_partition_assignments(&epoch_snapshot)
    }

    /// Send this miner's assignments from `epoch_snapshot` to the storage
    /// module service, which decides what each drive holds, judged on the
    /// snapshot's epoch height.
    fn send_partition_assignments(&self, epoch_snapshot: &EpochSnapshot) -> eyre::Result<()> {
        self.service_senders.storage_modules.send_traced(
            StorageModuleServiceMessage::assignments_updated(
                epoch_snapshot,
                self.config.node_config.miner_address(),
                !self.chain_sync_state.is_syncing(),
            ),
        )?;
        Ok(())
    }
}

/// Reject reorgs whose fork point would be evicted by the cache prune that runs
/// immediately after split computation.
///
/// `BlockTree::prune` keeps blocks at or above
/// `new_tip_height - (block_tree_depth - 1)`. Once the fork point (LCA) drops
/// below that, prune's recursive child removal cascades the divergent blocks —
/// and the epoch/commitment snapshots keyed by their hashes — out of the cache,
/// leaving downstream reorg consumers re-reading evicted blocks. Aborting here
/// keeps that failure pre-commit (before the reorg event is broadcast and
/// metadata persisted).
///
/// Fires only when the new fork is at least `block_tree_depth` blocks long yet
/// diverges inside the cache window — attack / severe-partition territory, the
/// same class master halted on when the LCA fell outside the post-prune
/// canonical chain.
pub fn validate_reorg_within_cache_window(
    fork_height: u64,
    new_tip_height: u64,
    block_tree_depth: u64,
) -> eyre::Result<()> {
    let min_keep_height = new_tip_height.saturating_sub(block_tree_depth.saturating_sub(1));
    if fork_height < min_keep_height {
        return Err(eyre::eyre!(
            "reorg deeper than cache window: fork point at height {fork_height} \
             is below the post-prune minimum keep height {min_keep_height} \
             (new tip height {new_tip_height}, block_tree_depth {block_tree_depth})"
        ));
    }
    Ok(())
}

/// Wrapper that guarantees the inner `ValidationError` is classified as a
/// local/runtime failure (per `ValidationError::is_internal_failure`).
///
/// SAFETY-CRITICAL: this type is the structural enforcement of the rule that
/// `ValidationResult::InternalFailure` must never carry a consensus-rejection
/// variant. The only construction path is `From<ValidationError> for
/// ValidationResult`, which checks the classifier before wrapping. Direct
/// construction outside this module is impossible because the inner field is
/// private. Consumers read the underlying error via `err()`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InternalFailureError(crate::block_validation::ValidationError);

impl InternalFailureError {
    /// Borrow the wrapped `ValidationError` for inspection / logging /
    /// pattern-matching. Use this in `if let ValidationResult::InternalFailure(e) = ...`
    /// to look at sub-variants for finer-grained handling.
    pub fn err(&self) -> &crate::block_validation::ValidationError {
        &self.0
    }

    /// Convenience accessor: returns true when the wrapped error is a node
    /// fault (see [`crate::block_validation::ValidationError::is_node_fault`]).
    /// Callers use this to distinguish genuine faults (panic, DB I/O, local
    /// arithmetic bug, poisoned lock) from soft eviction races.
    pub fn is_node_fault(&self) -> bool {
        self.0.is_node_fault()
    }
}

impl std::fmt::Display for InternalFailureError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// Wrapper that guarantees the inner `ValidationError` is classified as a
/// consensus rejection (per `!ValidationError::is_internal_failure`).
///
/// SAFETY-CRITICAL: this type is the structural seal that prevents callers
/// outside `block_tree_service` from constructing
/// `ValidationResult::Invalid(...)` carrying a node-fault variant (e.g.
/// `TaskPanicked`, `ParentBlockMissing`). Misclassification in that direction
/// would peer-attribute a local fault. The only construction path is
/// `From<ValidationError> for ValidationResult`, which checks the classifier
/// before wrapping; the inner field is private so direct construction outside
/// this module is impossible. Consumers read the underlying error via `err()`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsensusRejectionError(crate::block_validation::ValidationError);

impl ConsensusRejectionError {
    /// Borrow the wrapped `ValidationError` for inspection / logging /
    /// pattern-matching. Use this in `if let ValidationResult::Invalid(e) = ...`
    /// to look at sub-variants for finer-grained handling.
    pub fn err(&self) -> &crate::block_validation::ValidationError {
        &self.0
    }
}

impl std::fmt::Display for ConsensusRejectionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// Result of block validation.
///
/// SAFETY-CRITICAL: only `Invalid` should mark a block as consensus-rejected.
/// `InternalFailure` represents a local/runtime issue (verifier panic,
/// block-tree eviction race, transient I/O) where the block's validity is
/// unknown and must not be peer-attributed or discarded. The `From` impls
/// below dispatch to the correct variant based on the underlying error's
/// `is_internal_failure()` classifier — prefer `.into()` over constructing
/// these variants directly at call sites. Both payloads are sealed wrappers
/// (`InternalFailureError`, `ConsensusRejectionError`) so that constructing
/// either with a misclassified variant is structurally impossible outside
/// this module.
#[derive(Debug, Clone)]
pub enum ValidationResult {
    Valid,
    Invalid(ConsensusRejectionError),
    InternalFailure(InternalFailureError),
}

impl ValidationResult {
    /// Coarse label used for the overall validation-result metric.
    /// Distinguishes consensus rejections ("invalid") from local/runtime
    /// failures ("internal_error") so the rejection-rate counter isn't
    /// inflated by transient issues.
    ///
    /// Prefer [`Self::granular_metric_label`] for per-stage call sites so
    /// `node_fault` / `cancelled` / `panicked` are surfaced separately
    /// instead of being collapsed into `"invalid"` or `"internal_error"`.
    pub fn metric_label(&self) -> &'static str {
        match self {
            Self::Valid => "valid",
            Self::Invalid(_) => "invalid",
            Self::InternalFailure(_) => "internal_error",
        }
    }

    /// Granular per-stage metric label. Surfaces `node_fault` (local-state
    /// corruption / EL transport failure) and `cancelled` / `panicked`
    /// separately so dashboards can isolate local-fault rates from
    /// peer-attributable rejections on each concurrent validation stage.
    ///
    /// Delegates to [`crate::block_validation::ValidationError::metric_label`]
    /// for the failing-variant cases; `Valid` returns `"valid"` to mirror
    /// [`Self::metric_label`].
    pub fn granular_metric_label(&self) -> &'static str {
        match self {
            Self::Valid => "valid",
            Self::Invalid(c) => c.err().metric_label(),
            Self::InternalFailure(i) => i.err().metric_label(),
        }
    }
}

impl From<crate::block_validation::ValidationError> for ValidationResult {
    fn from(e: crate::block_validation::ValidationError) -> Self {
        if e.is_internal_failure() {
            Self::InternalFailure(InternalFailureError(e))
        } else {
            Self::Invalid(ConsensusRejectionError(e))
        }
    }
}

impl From<crate::block_validation::PreValidationError> for ValidationResult {
    fn from(e: crate::block_validation::PreValidationError) -> Self {
        crate::block_validation::ValidationError::PreValidation(e).into()
    }
}

/// Look up a block header from the in-memory block tree, falling back to the database.
/// Set `include_chunk` to false to strip the PoA chunk field.
pub fn get_block_header(
    block_tree: &BlockTreeReadGuard,
    db: &DatabaseProvider,
    block_hash: H256,
    include_chunk: bool,
) -> eyre::Result<Option<IrysBlockHeader>> {
    // Try block tree first (in-memory, fast)
    let guard = block_tree.read();
    if let Some(block) = guard.get_block(&block_hash) {
        let mut block = block.clone();
        let missing_required_chunk = match &block {
            IrysBlockHeader::V1(_) => false,
            IrysBlockHeader::V2(_) => block.poa_chunk_required() && block.poa.chunk.is_none(),
        };
        if include_chunk && missing_required_chunk {
            eyre::bail!(
                "poa chunk not present when reading the header {}",
                block_hash
            );
        }
        if !include_chunk {
            block.poa.chunk = None;
        }
        return Ok(Some(block));
    }
    drop(guard);

    // Fall back to database
    db.view_eyre(|tx| irys_database::block_header_by_hash(tx, &block_hash, include_chunk))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block_validation::{
        ErrorClass, PreValidationError, ValidationCancelReason, ValidationError,
    };
    use irys_database::DatabaseProviderTestExt as _;
    use irys_domain::{
        BlockIndex, CommitmentSnapshot, EmaSnapshot, EpochSnapshot,
        forkchoice_markers::{restore_cache_floor, stored_finalized_height},
    };
    use irys_testing_utils::{IrysBlockHeaderTestExt as _, utils::TempDirBuilder};
    use irys_types::{BlockTransactions, H256List, NodeConfig, U256};
    use rstest::rstest;
    use std::{
        collections::HashSet,
        sync::{
            Mutex,
            atomic::{AtomicBool, Ordering},
        },
        time::{SystemTime, UNIX_EPOCH},
    };

    /// `/block/{tag}/full` reads with the chunk. A version 2 data header whose
    /// chunk row is gone is an error in memory and in the open database.
    /// The next open refuses that database. A stripped read, a capacity read,
    /// and a version 1 read stay valid on the open database.
    #[test]
    fn full_v2_data_read_errors_when_the_chunk_is_absent() -> eyre::Result<()> {
        use irys_database::db::IrysDatabaseExt as _;
        use irys_database::insert_block_header;
        use irys_domain::{BlockTree, BlockTreeReadGuard};
        use irys_testing_utils::{IrysBlockHeaderTestExt as _, utils::TempDirBuilder};
        use irys_types::{Base64, ConsensusConfig, DataLedger, IrysBlockHeaderV1};
        use std::sync::{Arc, RwLock};

        let tmp = TempDirBuilder::new().build();
        let open = || {
            DatabaseProvider::for_testing(tmp.path(), &tmp.path().join("cache"))
                .expect("open temp database")
        };

        let mut in_memory = IrysBlockHeader::V2(IrysBlockHeaderV1::new_mock_header());
        in_memory.poa.chunk = None;
        in_memory.poa.ledger_id = Some(DataLedger::Publish.into());
        in_memory.poa.tx_path = Some(Base64(vec![1; 16]));
        in_memory.poa.data_path = Some(Base64(vec![2; 16]));
        in_memory.height = 0;
        in_memory.test_sign();
        let in_memory_hash = in_memory.block_hash;
        let tree = BlockTreeReadGuard::new(Arc::new(RwLock::new(BlockTree::new(
            &in_memory,
            ConsensusConfig::testing(),
        ))));

        let mut stored = IrysBlockHeader::V2(IrysBlockHeaderV1::new_mock_header());
        stored.poa.chunk = None;
        stored.poa.ledger_id = Some(DataLedger::Publish.into());
        stored.poa.tx_path = Some(Base64(vec![3; 16]));
        stored.poa.data_path = Some(Base64(vec![4; 16]));
        stored.block_hash = H256::repeat_byte(9);
        stored.height = 4;
        for dl in &mut stored.data_ledgers {
            dl.block_chunks = Some(0);
        }
        let mut capacity = IrysBlockHeader::V2(IrysBlockHeaderV1::new_mock_header());
        capacity.poa.chunk = None;
        capacity.poa.tx_path = None;
        capacity.poa.data_path = None;
        capacity.poa.ledger_id = None;
        capacity.block_hash = H256::repeat_byte(8);
        capacity.height = 3;
        for dl in &mut capacity.data_ledgers {
            dl.block_chunks = Some(0);
        }
        let mut v1 = IrysBlockHeader::new_mock_header();
        v1.poa.chunk = None;
        v1.block_hash = H256::repeat_byte(7);
        v1.height = 2;

        let db = open();
        db.update_eyre(|tx| {
            insert_block_header(tx, &stored)?;
            insert_block_header(tx, &capacity)?;
            insert_block_header(tx, &v1)?;
            Ok(())
        })?;

        let full_memory = get_block_header(&tree, &db, in_memory_hash, true);
        assert!(
            full_memory.is_err(),
            "the full route must not return an in-memory data header with no chunk: {full_memory:?}"
        );
        let stripped = get_block_header(&tree, &db, in_memory_hash, false)?.expect("stripped");
        assert!(stripped.poa.chunk.is_none());

        let full_stored = get_block_header(&tree, &db, stored.block_hash, true);
        assert!(
            full_stored.is_err(),
            "the full route must not return a stored data header with no chunk row: {full_stored:?}"
        );
        let stored_stripped =
            get_block_header(&tree, &db, stored.block_hash, false)?.expect("stored stripped");
        assert!(stored_stripped.poa.chunk.is_none());

        let capacity_read =
            get_block_header(&tree, &db, capacity.block_hash, true)?.expect("capacity");
        assert!(capacity_read.poa.chunk.is_none());
        let v1_read = get_block_header(&tree, &db, v1.block_hash, true)?.expect("version 1");
        assert!(v1_read.poa.chunk.is_none());
        Ok(())
    }

    /// Pins `From<ValidationError|PreValidationError> for ValidationResult`, coarse/granular
    /// metric labels, `InternalFailureError::{err, is_node_fault}`, and real seed-data verification.
    #[test]
    fn validation_result_classification_labels_and_accessors() {
        let invalid_pre: ValidationResult = PreValidationError::BlockSignatureInvalid.into();
        assert!(matches!(invalid_pre, ValidationResult::Invalid(_)));
        assert_eq!(invalid_pre.metric_label(), "invalid");

        let invalid_val: ValidationResult =
            ValidationError::ShadowTransactionInvalid("bad".into()).into();
        assert!(matches!(invalid_val, ValidationResult::Invalid(_)));

        // Drive a real `is_seed_data_valid` failure so SeedDataInvalid -> Invalid ("invalid").
        let mut parent = IrysBlockHeader::new_mock_header();
        parent.block_hash = BlockHash::from_slice(&[4; 32]);
        parent.vdf_limiter_info.seed = BlockHash::from_slice(&[2; 32]);
        parent.vdf_limiter_info.next_seed = BlockHash::from_slice(&[3; 32]);
        let mut block = IrysBlockHeader::new_mock_header();
        block.vdf_limiter_info.global_step_number = 3;
        block.vdf_limiter_info.steps = H256List(vec![H256::zero(); 2]);
        block.vdf_limiter_info.set_seeds(2, &parent);
        block.vdf_limiter_info.seed = BlockHash::from_slice(&[5; 32]);
        block.vdf_limiter_info.next_seed = BlockHash::from_slice(&[6; 32]);
        let err = irys_vdf::verify::is_seed_data_valid(&block, &parent, 2)
            .expect_err("corrupted seeds must fail verification");
        let seed_res: ValidationResult = ValidationError::SeedDataInvalid(err.to_string()).into();
        assert!(matches!(seed_res, ValidationResult::Invalid(_)));
        assert_eq!(seed_res.granular_metric_label(), "invalid");

        // Local/runtime errors route to InternalFailure and preserve `is_node_fault()`.
        let int_pre: ValidationResult = PreValidationError::InternalTaskJoin("panic".into()).into();
        assert!(matches!(int_pre, ValidationResult::InternalFailure(_)));
        assert_eq!(int_pre.metric_label(), "internal_error");

        let panic_res: ValidationResult = ValidationError::TaskPanicked {
            task: "poa".into(),
            details: "boom".into(),
        }
        .into();
        let ValidationResult::InternalFailure(panic_inner) = panic_res else {
            panic!("expected InternalFailure");
        };
        assert_eq!(
            ValidationResult::InternalFailure(panic_inner.clone()).metric_label(),
            "internal_error"
        );
        assert!(matches!(
            panic_inner.err(),
            ValidationError::TaskPanicked { .. }
        ));
        assert!(panic_inner.is_node_fault());

        let missing_res: ValidationResult = ValidationError::ParentBlockMissing {
            block_hash: H256::zero(),
        }
        .into();
        let ValidationResult::InternalFailure(missing_inner) = missing_res else {
            panic!("expected InternalFailure");
        };
        assert!(!missing_inner.is_node_fault());

        // Every ValidationCancelReason routes to soft InternalFailure.
        for reason in [
            ValidationCancelReason::HeightDifference,
            ValidationCancelReason::ChannelClosed,
            ValidationCancelReason::ParentMissing,
            ValidationCancelReason::RepeatedCancellation,
            ValidationCancelReason::PoAAborted,
            ValidationCancelReason::BlockMissing,
        ] {
            let res: ValidationResult = ValidationError::ValidationCancelled { reason }.into();
            let ValidationResult::InternalFailure(inner) = &res else {
                panic!("reason {reason:?} should dispatch to InternalFailure");
            };
            assert!(!inner.is_node_fault());
            assert_eq!(res.metric_label(), "internal_error");
        }
    }

    /// Every SoftInternal variant maps to a stable, non-legacy, distinct (for non-cancelled) tag.
    #[test]
    fn soft_internal_reason_tags_are_stable_classified_and_unique() {
        let distinct_cases: &[(ValidationError, &'static str)] = &[
            (
                ValidationError::ExecutionPayloadCacheEvicted {
                    evm_block_hash: irys_types::EvmBlockHash::ZERO,
                },
                "execution_payload_cache_evicted",
            ),
            (
                ValidationError::RecallRangeStepsUnavailable("steps unavailable".into()),
                "recall_range_steps_unavailable",
            ),
            (
                ValidationError::ParentBlockMissing {
                    block_hash: H256::zero(),
                },
                "parent_block_missing",
            ),
            (
                ValidationError::ParentCommitmentSnapshotMissing {
                    block_hash: H256::zero(),
                },
                "parent_commitment_snapshot_missing",
            ),
            (
                ValidationError::ParentEpochSnapshotMissing {
                    block_hash: H256::zero(),
                },
                "parent_epoch_snapshot_missing",
            ),
            (
                ValidationError::ParentEmaSnapshotMissing {
                    block_hash: H256::zero(),
                },
                "parent_ema_snapshot_missing",
            ),
            (
                ValidationError::PreValidation(PreValidationError::ParentNotInCache {
                    parent_hash: H256::zero(),
                    expected_height: 0,
                }),
                "parent_not_in_cache",
            ),
        ];

        let mut seen = HashSet::with_capacity(distinct_cases.len());
        for (err, expected) in distinct_cases {
            let tag = err.metric_reason();
            assert_eq!(tag, *expected);
            assert_eq!(err.classify(), ErrorClass::SoftInternal);
            assert_ne!(tag, "internal_error_other");
            assert!(!tag.is_empty());
            assert!(seen.insert(tag), "duplicate tag {tag:?} for {err:?}");
        }

        for reason in [
            ValidationCancelReason::ParentMissing,
            ValidationCancelReason::HeightDifference,
            ValidationCancelReason::ChannelClosed,
            ValidationCancelReason::RepeatedCancellation,
        ] {
            let err = ValidationError::ValidationCancelled { reason };
            assert_eq!(err.metric_reason(), "validation_cancelled");
            assert_ne!(err.metric_reason(), "internal_error_other");
        }
    }

    #[rstest]
    #[case::fork_at_window_boundary(51, 100, 50, true)]
    #[case::fork_just_below_tip(99, 100, 50, true)]
    #[case::fork_at_tip(100, 100, 50, true)]
    #[case::small_depth_boundary(98, 100, 3, true)]
    #[case::window_covers_genesis(0, 5, 50, true)]
    #[case::fork_one_below_window(50, 100, 50, false)]
    #[case::deep_fork_small_window(10, 100, 50, false)]
    #[case::small_depth_just_over(97, 100, 3, false)]
    #[case::small_depth_well_over(80, 100, 3, false)]
    fn validate_reorg_within_cache_window_boundaries(
        #[case] fork_height: u64,
        #[case] new_tip_height: u64,
        #[case] block_tree_depth: u64,
        #[case] expect_ok: bool,
    ) {
        let res = validate_reorg_within_cache_window(fork_height, new_tip_height, block_tree_depth);
        if expect_ok {
            res.expect("fork point inside post-prune window must pass");
        } else {
            let msg = res
                .expect_err("fork point below post-prune window must fail")
                .to_string();
            assert!(msg.contains("reorg deeper than cache window"), "{msg}");
            assert!(
                msg.contains(&format!("fork point at height {fork_height}")),
                "{msg}"
            );
        }
    }

    /// Real `BlockTreeServiceInner` test harness (temp MDBX + BlockIndex + BlockTree + channels).
    struct DiscardHarness {
        inner: BlockTreeServiceInner,
        block_state_rx: tokio::sync::broadcast::Receiver<BlockStateUpdated>,
        vdf_reanchor_rx: irys_vdf::ReanchorReceiver,
        reorg_rx: tokio::sync::broadcast::Receiver<ReorgEvent>,
        reth_service_rx: Option<UnboundedReceiver<Traced<RethServiceMessage>>>,
        mempool_rx: UnboundedReceiver<Traced<MempoolServiceMessage>>,
        storage_modules_rx: UnboundedReceiver<Traced<StorageModuleServiceMessage>>,
        /// Real supply state wired into `BlockMigrationService` so rollback tests can
        /// observe reward checkpoint updates alongside the block index and tip.
        supply_state: Arc<irys_domain::SupplyState>,
        genesis_hash: H256,
        _tempdir: irys_testing_utils::tempfile::TempDir,
    }

    impl DiscardHarness {
        fn new() -> Self {
            Self::new_with_config_and_live_step(|_| {}, 0)
        }

        fn new_with_config(configure: impl FnOnce(&mut NodeConfig)) -> Self {
            Self::new_with_config_and_live_step(configure, 0)
        }

        fn new_with_config_and_live_step(
            configure: impl FnOnce(&mut NodeConfig),
            live_step: u64,
        ) -> Self {
            let tmp = TempDirBuilder::new().build();
            let db = DatabaseProvider::for_testing(tmp.path(), &tmp.path().join("cache"))
                .expect("open temp MDBX env");
            let block_index_guard =
                BlockIndexReadGuard::new(BlockIndex::new_for_testing(db.clone()));

            let mut node_config = NodeConfig::testing();
            node_config.base_directory = tmp.path().to_path_buf();
            configure(&mut node_config);
            let miner_address = node_config.miner_address();
            let supply_state = Arc::new(
                irys_domain::SupplyState::new(&node_config).expect("init test supply state"),
            );
            let config = Config::new_with_random_peer_id(node_config);

            let mut genesis = IrysBlockHeader::new_mock_header();
            genesis.height = 0;
            genesis.test_sign();
            let genesis_hash = genesis.block_hash;
            let cache = Arc::new(RwLock::new(BlockTree::new(
                &genesis,
                config.consensus.clone(),
            )));

            let (service_senders, service_rx) = crate::test_helpers::build_test_service_senders();
            let block_state_rx = service_senders.subscribe_block_state_updates();
            let reorg_rx = service_senders.subscribe_reorgs();
            let chain_sync_state = ChainSyncState::new(false, false);

            let block_migration_service = BlockMigrationService::new(
                db.clone(),
                block_index_guard.clone(),
                Some(supply_state.clone()),
                Arc::new(crate::block_reward::reward_curve_from_config(
                    &config.consensus,
                )),
                config.consensus.difficulty_adjustment.block_time,
                config.data_tree_geometry(),
                config.consensus.epoch.num_blocks_in_epoch,
                config.consensus.block_tree_depth,
                config.consensus.block_migration_depth as u64,
                cache.clone(),
                service_senders.packing_sender(),
                service_senders.storage_modules.clone(),
                false,
            );
            let vdf_state = VdfStateReadonly::new(Arc::new(RwLock::new(
                irys_vdf::state::VdfState::new(64, live_step, Arc::new(AtomicBool::new(false))),
            )));

            let inner = BlockTreeServiceInner {
                db,
                cache,
                miner_address,
                block_index_guard,
                config,
                service_senders,
                block_migration_service,
                chain_sync_state,
                recent_soft_internal_discards: LruCache::new(
                    NonZeroUsize::new(SOFT_INTERNAL_DISCARD_LRU_CAPACITY).unwrap(),
                ),
                lifecycle_timestamps: Arc::new(BlockTreeLifecycleTimestamps::default()),
                vdf_state,
                vdf_reanchor_watchdog_last_sent: None,
                handled_suspect_generation: None,
            };

            Self {
                inner,
                block_state_rx,
                vdf_reanchor_rx: service_rx.vdf_reanchor,
                reorg_rx,
                reth_service_rx: Some(service_rx.reth_service),
                mempool_rx: service_rx.mempool,
                storage_modules_rx: service_rx.storage_modules,
                supply_state,
                genesis_hash,
                _tempdir: tmp,
            }
        }

        fn with_depths(migration_depth: u32, tree_depth: u64) -> Self {
            Self::new_with_config(move |c| {
                let cc = c.consensus.get_mut();
                cc.block_migration_depth = migration_depth;
                cc.block_tree_depth = tree_depth;
            })
        }

        fn set_empty_storage_modules(&mut self) {
            self.inner
                .block_migration_service
                .set_storage_modules_guard(StorageModulesReadGuard::new(Arc::new(RwLock::new(
                    vec![],
                ))));
        }

        fn add_header_to_cache(&mut self, header: &IrysBlockHeader, schedule_validation: bool) {
            let sealed = Arc::new(SealedBlock::new_unchecked(
                Arc::new(header.clone()),
                BlockTransactions::default(),
            ));
            let ema = EmaSnapshot::genesis(sealed.header());
            let mut cache = self.inner.cache.write().expect("cache lock");
            cache
                .add_block(
                    &sealed,
                    Arc::new(CommitmentSnapshot::default()),
                    Arc::new(EpochSnapshot::default()),
                    ema,
                )
                .expect("add block to cache");
            if schedule_validation {
                cache
                    .mark_block_as_validation_scheduled(&header.block_hash)
                    .expect("mark ValidationScheduled");
            }
        }

        fn insert_block_in_cache(&mut self, block_hash: H256, height: u64) {
            let mut header = IrysBlockHeader::new_mock_header();
            header.height = height;
            header.previous_block_hash = self.genesis_hash;
            header.test_sign();
            header.block_hash = block_hash;
            self.add_header_to_cache(&header, true);
        }

        fn add_child_block(
            &mut self,
            parent: &IrysBlockHeader,
            cumulative_diff: u64,
            schedule_validation: bool,
        ) -> IrysBlockHeader {
            let mut header = IrysBlockHeader::new_mock_header();
            header.height = parent.height + 1;
            header.previous_block_hash = parent.block_hash;
            header.cumulative_diff = U256::from(cumulative_diff);
            header.test_sign();
            self.add_header_to_cache(&header, schedule_validation);
            header
        }

        fn make_cache_tip(
            &mut self,
            mut tip: IrysBlockHeader,
            cumulative_diff: u64,
        ) -> IrysBlockHeader {
            tip.previous_block_hash = self.genesis_hash;
            tip.height = 1;
            tip.cumulative_diff = U256::from(cumulative_diff);
            tip.test_sign();
            self.add_header_to_cache(&tip, true);
            let mut cache = self.inner.cache.write().expect("cache lock");
            cache.mark_block_as_valid(&tip.block_hash).expect("valid");
            assert!(cache.mark_tip(&tip.block_hash).expect("mark_tip"));
            tip
        }

        fn set_epoch_snapshot_of(
            &mut self,
            block_hash: BlockHash,
            epoch_height: u64,
            epoch_block_hash: BlockHash,
        ) {
            let mut epoch_block = IrysBlockHeader::new_mock_header();
            epoch_block.block_hash = epoch_block_hash;
            self.inner
                .cache
                .write()
                .expect("cache lock")
                .blocks
                .get_mut(&block_hash)
                .expect("block in cache")
                .epoch_snapshot = Arc::new(EpochSnapshot {
                epoch_height,
                epoch_block,
                ..Default::default()
            });
        }

        fn set_epoch_snapshot(&mut self, block_hash: BlockHash, epoch_height: u64) {
            self.set_epoch_snapshot_of(block_hash, epoch_height, block_hash);
        }

        fn index_block(&self, block_hash: BlockHash, height: u64) {
            self.inner
                .block_index_guard
                .read()
                .push_item(
                    &irys_types::BlockIndexItem {
                        block_hash,
                        num_ledgers: 0,
                        ledgers: vec![],
                    },
                    height,
                )
                .expect("index block");
        }

        fn index_genesis(&self) {
            self.index_block(self.genesis_hash, 0);
        }

        fn genesis(&self) -> IrysBlockHeader {
            self.inner
                .cache
                .read()
                .expect("cache lock")
                .get_block(&self.genesis_hash)
                .expect("genesis")
                .clone()
        }

        fn tip(&self) -> BlockHash {
            self.inner.cache.read().expect("cache lock").tip
        }

        async fn validate_valid(&mut self, block_hash: BlockHash) -> eyre::Result<()> {
            self.inner
                .on_block_validation_finished(block_hash, ValidationResult::Valid)
                .await
        }

        async fn validate_invalid(&mut self, block_hash: BlockHash) -> eyre::Result<()> {
            let res: ValidationResult =
                ValidationError::ShadowTransactionInvalid("bad".into()).into();
            self.inner
                .on_block_validation_finished(block_hash, res)
                .await
        }

        async fn add_validated_chain(
            &mut self,
            parent: &IrysBlockHeader,
            cumulative_diffs: &[u64],
        ) -> Vec<IrysBlockHeader> {
            let mut chain = Vec::with_capacity(cumulative_diffs.len());
            for &diff in cumulative_diffs {
                let block = self.add_child_block(chain.last().unwrap_or(parent), diff, true);
                self.validate_valid(block.block_hash)
                    .await
                    .expect("validation result handled");
                chain.push(block);
            }
            chain
        }

        fn collect_broadcasts(&mut self) -> Vec<BlockStateUpdated> {
            std::iter::from_fn(|| self.block_state_rx.try_recv().ok()).collect()
        }

        fn take_confirmed_blocks(&mut self) -> Vec<BlockHash> {
            let mut confirmed = vec![];
            while let Ok(msg) = self.mempool_rx.try_recv() {
                if let (MempoolServiceMessage::BlockConfirmed(block), _) = msg.into_parts() {
                    confirmed.push(block.header().block_hash);
                }
            }
            confirmed
        }

        fn drain_assignment_epochs(&mut self) -> Vec<(u64, BlockHash)> {
            let mut epochs = vec![];
            while let Ok(msg) = self.storage_modules_rx.try_recv() {
                match msg.into_parts().0 {
                    StorageModuleServiceMessage::PartitionAssignmentsUpdated {
                        epoch_height,
                        epoch_block_hash,
                        ..
                    } => epochs.push((epoch_height, epoch_block_hash)),
                    StorageModuleServiceMessage::BlockMigrated(..) => {}
                    other => panic!("unexpected storage module message: {other:?}"),
                }
            }
            epochs
        }

        fn drain_assignment_epoch_heights(&mut self) -> Vec<u64> {
            self.drain_assignment_epochs()
                .into_iter()
                .map(|(h, _)| h)
                .collect()
        }

        fn indexed_block_hashes(&self) -> Vec<BlockHash> {
            let idx = self.inner.block_index_guard.read();
            (0..idx.num_blocks())
                .map(|h| idx.get_item(h).expect("item").block_hash)
                .collect()
        }

        fn answer_fork_choice_updates(&mut self) -> Arc<Mutex<Vec<ForkChoiceUpdateMessage>>> {
            self.answer_fork_choice_updates_until_stopped().0
        }

        fn answer_fork_choice_updates_until_stopped(
            &mut self,
        ) -> (Arc<Mutex<Vec<ForkChoiceUpdateMessage>>>, Arc<AtomicBool>) {
            let mut rx = self.reth_service_rx.take().expect("reth rx");
            let updates = Arc::new(Mutex::new(Vec::new()));
            let stop_before_ack = Arc::new(AtomicBool::new(false));
            let (rec, stop) = (Arc::clone(&updates), Arc::clone(&stop_before_ack));
            tokio::spawn(async move {
                while let Some(msg) = rx.recv().await {
                    if let (RethServiceMessage::ForkChoice { update, response }, _) =
                        msg.into_parts()
                    {
                        rec.lock().expect("recorder").push(update);
                        if !stop.load(Ordering::SeqCst) {
                            let _ = response.send(());
                        }
                    }
                }
            });
            (updates, stop_before_ack)
        }

        fn assert_last_fork_choice_follows_tip(
            &self,
            updates: &Arc<Mutex<Vec<ForkChoiceUpdateMessage>>>,
        ) {
            let updates = updates.lock().expect("recorder");
            let last = updates.last().expect("at least one FCU");
            let cache = self.inner.cache.read().expect("cache lock");
            assert_eq!(last.head_hash, cache.tip);
            let mut ancestry = vec![cache.tip];
            let mut cur = cache.tip;
            while let Some(b) = cache.get_block(&cur)
                && b.height > 0
            {
                cur = b.previous_block_hash;
                ancestry.push(cur);
            }
            assert!(ancestry.contains(&last.confirmed_hash));
            assert!(ancestry.contains(&last.finalized_hash));
        }
    }

    fn block_hashes(blocks: &[Arc<SealedBlock>]) -> Vec<BlockHash> {
        blocks.iter().map(|b| b.header().block_hash).collect()
    }

    fn canonical_tip(c_step: u64, next_seed: H256) -> (IrysBlockHeader, Vec<H256>) {
        let steps: Vec<H256> = (1..=c_step).map(H256::from_low_u64_be).collect();
        let mut tip = IrysBlockHeader::new_mock_header();
        tip.vdf_limiter_info.global_step_number = c_step;
        tip.vdf_limiter_info.steps = H256List(steps.clone());
        tip.vdf_limiter_info.next_seed = next_seed;
        (tip, steps)
    }

    fn reorg_from(lca_step: u64, old_fork_len: usize, new_tip: H256) -> ReorgEvent {
        let old_fork = (0..old_fork_len)
            .map(|i| {
                let mut hdr = IrysBlockHeader::new_mock_header();
                hdr.height = i as u64 + 1;
                Arc::new(SealedBlock::new_unchecked(
                    Arc::new(hdr),
                    BlockTransactions::default(),
                ))
            })
            .collect();
        let mut fork_parent = IrysBlockHeader::new_mock_header();
        fork_parent.vdf_limiter_info.global_step_number = lca_step;
        ReorgEvent {
            old_fork: Arc::new(old_fork),
            new_fork: Arc::new(vec![]),
            fork_parent: Arc::new(fork_parent),
            new_tip,
            timestamp: UNIX_EPOCH,
            db: None,
        }
    }

    fn reanchor_harness(
        migration_depth: u32,
        reset_frequency: usize,
        live_step: u64,
    ) -> DiscardHarness {
        DiscardHarness::new_with_config_and_live_step(
            move |c| {
                let cc = c.consensus.get_mut();
                cc.block_migration_depth = migration_depth;
                cc.vdf.reset_frequency = reset_frequency;
            },
            live_step,
        )
    }

    #[test]
    fn reorg_reanchor_gating_and_window_clamping_scenarios() {
        let next_seed = H256::repeat_byte(0x99);
        let seeds = |req: &ReanchorRequest| -> Vec<H256> {
            req.canonical_seeds.iter().map(|s| s.0).collect()
        };
        let is_suspect = |h: &DiscardHarness| {
            h.inner
                .service_senders
                .vdf_reanchor_signals
                .is_buffer_suspect()
        };

        // 1. Deep cross-boundary reorg (lca=5, rf=4 -> boundary 12, c_step=20): queues + suspect.
        let mut h = reanchor_harness(1, 4, 0);
        let (tip, steps) = canonical_tip(20, next_seed);
        h.inner
            .maybe_reanchor_vdf_after_reorg(&tip, &reorg_from(5, 2, tip.block_hash));
        let req = h
            .vdf_reanchor_rx
            .borrow_and_update()
            .clone()
            .expect("queued");
        assert_eq!(
            (req.c_step, req.seed, req.next_seed),
            (20, tip.vdf_limiter_info.seed, next_seed)
        );
        assert_eq!(seeds(&req), steps);
        assert!(is_suspect(&h));

        // 2. Shallow cross-boundary reorg (old_fork_len == migration_depth = 1): queues + dedupe armed.
        let mut h = reanchor_harness(1, 4, 0);
        let (tip, _) = canonical_tip(20, next_seed);
        h.inner
            .maybe_reanchor_vdf_after_reorg(&tip, &reorg_from(5, 1, tip.block_hash));
        assert!(h.vdf_reanchor_rx.borrow_and_update().is_some() && is_suspect(&h));
        assert_eq!(h.inner.handled_suspect_generation, Some(0));
        assert!(h.inner.vdf_reanchor_watchdog_last_sent.is_some());

        // 3. Boundary-ending LCA (step 10, rf=10, seed != next_seed) spanning B + rf: queues.
        let mut h = reanchor_harness(4, 10, 0);
        let (tip, _) = canonical_tip(20, H256::repeat_byte(0xAA));
        let mut reorg = reorg_from(10, 1, tip.block_hash);
        let mut lca = (*reorg.fork_parent).clone();
        lca.vdf_limiter_info.seed = H256::repeat_byte(0x11);
        lca.vdf_limiter_info.next_seed = H256::repeat_byte(0x22);
        reorg.fork_parent = Arc::new(lca);
        h.inner.maybe_reanchor_vdf_after_reorg(&tip, &reorg);
        assert!(h.vdf_reanchor_rx.borrow_and_update().is_some() && is_suspect(&h));

        // 4. Below divergent boundary (lca=5, rf=100 -> 200) with live=0 or live=150: stays quiet.
        for live in [0, 150] {
            let mut h = reanchor_harness(1, 100, live);
            let (tip, _) = canonical_tip(20, next_seed);
            h.inner
                .maybe_reanchor_vdf_after_reorg(&tip, &reorg_from(5, 5, tip.block_hash));
            assert!(h.vdf_reanchor_rx.borrow_and_update().is_none() && !is_suspect(&h));
        }

        // 5. Crossed ONLY by live VDF step (live=250 >= 200, tip=20): queues anchored at 20.
        let mut h = reanchor_harness(1, 100, 250);
        let (tip, steps) = canonical_tip(20, next_seed);
        h.inner
            .maybe_reanchor_vdf_after_reorg(&tip, &reorg_from(5, 5, tip.block_hash));
        let req = h
            .vdf_reanchor_rx
            .borrow_and_update()
            .clone()
            .expect("queued");
        assert_eq!(req.c_step, 20);
        assert_eq!(seeds(&req), steps);
        assert!(is_suspect(&h));

        // 6. Direct `send_reanchor_request`: freshest wins, and window clamps to calc_capacity (=8).
        let mut h = reanchor_harness(1, 4, 0);
        let (older, _) = canonical_tip(20, next_seed);
        let (fresh, fresh_steps) = canonical_tip(21, H256::repeat_byte(0x98));
        h.inner.send_reanchor_request(&older);
        h.inner.send_reanchor_request(&fresh);
        let req = h.vdf_reanchor_rx.borrow_and_update().clone().expect("sent");
        assert_eq!(req.c_step, 21);
        assert_eq!(seeds(&req), fresh_steps);

        let mut h = DiscardHarness::new_with_config(|c| {
            let cc = c.consensus.get_mut();
            cc.vdf.max_allowed_vdf_fork_steps = 8;
            cc.num_chunks_in_partition = 8;
            cc.num_chunks_in_recall_range = 1;
        });
        let (tip, _) = canonical_tip(20, next_seed);
        h.inner.send_reanchor_request(&tip);
        let req = h
            .vdf_reanchor_rx
            .borrow_and_update()
            .clone()
            .expect("clamped");
        assert_eq!(
            seeds(&req),
            (13..=20).map(H256::from_low_u64_be).collect::<Vec<_>>()
        );
    }

    #[test]
    fn watchdog_retry_and_suspect_dedupe_scenarios() {
        // 1. Not-suspect tick is a no-op; failed publish (genesis has no steps) does not arm dedupe.
        let mut h = reanchor_harness(1, 4, 0);
        h.inner.retry_vdf_reanchor_if_suspect(true);
        assert!(h.vdf_reanchor_rx.borrow_and_update().is_none());
        assert!(h.inner.vdf_reanchor_watchdog_last_sent.is_none());

        let mut failed_h = DiscardHarness::new();
        failed_h
            .inner
            .service_senders
            .vdf_reanchor_signals
            .mark_buffer_suspect();
        failed_h.inner.retry_vdf_reanchor_if_suspect(true);
        failed_h.inner.retry_vdf_reanchor_if_suspect(true);
        assert!(failed_h.vdf_reanchor_rx.borrow_and_update().is_none());
        assert!(failed_h.inner.vdf_reanchor_watchdog_last_sent.is_none());

        // 2. Suspect dedupe keyed by (generation, tip, live_step), new tip re-fires, heal disarms.
        let (tip1_hdr, tip1_steps) = canonical_tip(20, H256::repeat_byte(0x99));
        let tip1 = h.make_cache_tip(tip1_hdr, 6000);
        let live_step = h.inner.vdf_state.current_step();
        let signals = h.inner.service_senders.vdf_reanchor_signals.clone();
        signals.mark_buffer_suspect();

        h.inner.retry_vdf_reanchor_if_suspect(false);
        assert_eq!(h.inner.handled_suspect_generation, Some(0));
        assert_eq!(
            h.inner.vdf_reanchor_watchdog_last_sent,
            Some((0, tip1.block_hash, live_step))
        );
        let req = h
            .vdf_reanchor_rx
            .borrow_and_update()
            .clone()
            .expect("published");
        assert_eq!(req.c_step, 20);
        assert_eq!(
            req.canonical_seeds.iter().map(|s| s.0).collect::<Vec<_>>(),
            tip1_steps
        );

        // Duplicate direct and watchdog retries are suppressed.
        h.inner.retry_vdf_reanchor_if_suspect(false);
        assert!(!h.vdf_reanchor_rx.has_changed().unwrap());
        h.inner.retry_vdf_reanchor_if_suspect(true);
        assert!(!h.vdf_reanchor_rx.has_changed().unwrap());

        // Heal bumps generation -> new suspect episode with identical (tip1, live_step) fires.
        signals.test_record_heal_applied();
        signals.mark_buffer_suspect();
        h.inner.retry_vdf_reanchor_if_suspect(false);
        assert_eq!(h.inner.handled_suspect_generation, Some(1));
        assert!(h.vdf_reanchor_rx.has_changed().unwrap());
        let _ = h.vdf_reanchor_rx.borrow_and_update();
        assert_eq!(
            h.inner.vdf_reanchor_watchdog_last_sent,
            Some((1, tip1.block_hash, live_step))
        );

        // Newer canonical tip re-fires watchdog.
        h.make_cache_tip(canonical_tip(21, H256::repeat_byte(0x98)).0, 7000);
        h.inner.retry_vdf_reanchor_if_suspect(true);
        assert_eq!(
            h.vdf_reanchor_rx
                .borrow_and_update()
                .clone()
                .unwrap()
                .c_step,
            21
        );

        // Heal + not-suspect tick disarms; next suspect re-fires even on identical inputs.
        signals.test_record_heal_applied();
        h.inner.retry_vdf_reanchor_if_suspect(true);
        assert!(!h.vdf_reanchor_rx.has_changed().unwrap());
        assert!(h.inner.vdf_reanchor_watchdog_last_sent.is_none());
        signals.mark_buffer_suspect();
        h.inner.retry_vdf_reanchor_if_suspect(true);
        assert_eq!(
            h.vdf_reanchor_rx
                .borrow_and_update()
                .clone()
                .unwrap()
                .c_step,
            21
        );
    }

    #[test]
    fn discard_and_broadcast_lru_cancel_and_onchain_gates() {
        let mut h = DiscardHarness::new();

        // 1. Cache-hit SoftInternal records (hash, reason) in LRU and broadcasts discard.
        let soft_hash = H256([0xAB; 32]);
        h.insert_block_in_cache(soft_hash, 1);
        let soft_res: ValidationResult = ValidationError::ParentBlockMissing {
            block_hash: soft_hash,
        }
        .into();
        h.inner
            .discard_and_broadcast(soft_hash, soft_res, DiscardKind::SoftInternal)
            .expect("soft discard");
        assert_eq!(
            h.inner.recent_soft_internal_discards.get(&soft_hash),
            Some(&"parent_block_missing")
        );
        let evs = h.collect_broadcasts();
        assert_eq!(evs.len(), 1);
        assert!(evs[0].discarded && evs[0].block_hash == soft_hash);
        assert!(matches!(
            evs[0].validation_result,
            ValidationResult::InternalFailure(_)
        ));

        // 2. Cache-miss SoftInternal skips LRU but still emits finalization broadcast.
        let miss_hash = H256([0x77; 32]);
        let miss_res: ValidationResult = ValidationError::ParentBlockMissing {
            block_hash: miss_hash,
        }
        .into();
        h.inner
            .discard_and_broadcast(miss_hash, miss_res, DiscardKind::SoftInternal)
            .expect("cache-miss discard");
        assert!(
            h.inner
                .recent_soft_internal_discards
                .get(&miss_hash)
                .is_none()
        );
        let evs = h.collect_broadcasts();
        assert_eq!(evs.len(), 1);
        assert!(evs[0].discarded && evs[0].block_hash == miss_hash);
        assert!(matches!(
            evs[0].validation_result,
            ValidationResult::InternalFailure(_)
        ));

        // 3. Consensus Invalid leaves LRU untouched and still broadcasts discard.
        let inv_hash = H256([0x01; 32]);
        h.insert_block_in_cache(inv_hash, 1);
        let inv_res: ValidationResult =
            ValidationError::ShadowTransactionInvalid("bad".into()).into();
        h.inner
            .discard_and_broadcast(inv_hash, inv_res, DiscardKind::Invalid)
            .expect("invalid discard");
        assert!(
            h.inner
                .recent_soft_internal_discards
                .get(&inv_hash)
                .is_none()
        );
        assert!(
            h.collect_broadcasts()
                .iter()
                .any(|e| e.block_hash == inv_hash && e.discarded)
        );

        // 4. Every ValidationCancelReason skips LRU while still broadcasting discard.
        for (i, reason) in [
            ValidationCancelReason::HeightDifference,
            ValidationCancelReason::ChannelClosed,
            ValidationCancelReason::ParentMissing,
            ValidationCancelReason::RepeatedCancellation,
            ValidationCancelReason::PoAAborted,
            ValidationCancelReason::BlockMissing,
        ]
        .into_iter()
        .enumerate()
        {
            let hash = H256([0xE0 + i as u8; 32]);
            h.insert_block_in_cache(hash, 1);
            let res: ValidationResult = ValidationError::ValidationCancelled { reason }.into();
            h.inner
                .discard_and_broadcast(hash, res, DiscardKind::SoftInternal)
                .expect("cancel discard");
            assert!(h.inner.recent_soft_internal_discards.get(&hash).is_none());
            assert!(
                h.collect_broadcasts()
                    .iter()
                    .any(|e| e.block_hash == hash && e.discarded)
            );
        }

        // 5. Onchain block: Invalid errors and preserves tree; SoftInternal keeps block silently.
        let tip = h.make_cache_tip(IrysBlockHeader::new_mock_header(), 5_100);
        let inv_res: ValidationResult =
            ValidationError::ShadowTransactionInvalid("bad".into()).into();
        let err = h
            .inner
            .discard_and_broadcast(tip.block_hash, inv_res, DiscardKind::Invalid)
            .expect_err("Invalid on Onchain tip must error");
        assert!(format!("{err:#}").contains("Onchain"), "{err:#}");
        assert_eq!(h.tip(), tip.block_hash);
        assert_eq!(
            h.inner
                .cache
                .read()
                .unwrap()
                .get_latest_canonical_entry()
                .block_hash(),
            tip.block_hash
        );

        let soft_cancel: ValidationResult = ValidationError::ValidationCancelled {
            reason: ValidationCancelReason::HeightDifference,
        }
        .into();
        h.inner
            .discard_and_broadcast(tip.block_hash, soft_cancel, DiscardKind::SoftInternal)
            .expect("soft result on Onchain tip is non-fatal");
        assert_eq!(h.tip(), tip.block_hash);
        assert!(h.collect_broadcasts().is_empty());
        assert!(
            h.inner
                .cache
                .read()
                .unwrap()
                .get_block(&tip.block_hash)
                .is_some()
        );

        // 6. Bounded LRU evicts oldest entries cleanly beyond capacity.
        let mut lru: LruCache<BlockHash, &'static str> =
            LruCache::new(NonZeroUsize::new(4).unwrap());
        let hashes: Vec<H256> = (0_u8..6).map(|i| H256([i; 32])).collect();
        for hash in &hashes {
            lru.put(*hash, "execution_payload_cache_evicted");
        }
        assert_eq!(lru.len(), 4);
        assert!(lru.get(&hashes[0]).is_none() && lru.get(&hashes[1]).is_none());
        assert!(hashes[2..].iter().all(|hash| lru.get(hash).is_some()));
    }

    /// Cache-miss Valid preserves the recovery LRU and emits a sentinel broadcast;
    /// subsequent cache-hit Valid pops the LRU once; duplicate Valid stays a no-op.
    #[tokio::test]
    async fn valid_cache_miss_preserves_lru_then_cache_hit_pops_once() {
        let mut h = DiscardHarness::new();
        let hash = H256([0xCD; 32]);
        h.inner
            .recent_soft_internal_discards
            .put(hash, "execution_payload_cache_evicted");

        // Spurious cache-miss Valid: LRU preserved + sentinel broadcast emitted.
        h.validate_valid(hash).await.expect("cache-miss Valid");
        assert_eq!(
            h.inner.recent_soft_internal_discards.get(&hash).copied(),
            Some("execution_payload_cache_evicted")
        );
        let evs = h.collect_broadcasts();
        assert_eq!(evs.len(), 1);
        assert_eq!(
            (evs[0].block_hash, evs[0].height, evs[0].discarded),
            (hash, 0, false)
        );
        assert!(matches!(evs[0].validation_result, ValidationResult::Valid));

        // Legitimate cache-hit Valid: pops LRU; duplicate Valid stays a no-op.
        h.insert_block_in_cache(hash, 1);
        h.validate_valid(hash).await.expect("cache-hit Valid");
        assert!(h.inner.recent_soft_internal_discards.get(&hash).is_none());
        h.validate_valid(hash)
            .await
            .expect("idempotent second Valid");
        assert!(h.inner.recent_soft_internal_discards.get(&hash).is_none());
    }

    /// Reorg classification with pending forks + multi-block tip extension confirming each block.
    #[tokio::test]
    async fn tip_move_reorg_classification_and_multi_block_extension() {
        // 1. Tip extension while a heavier fork waits for validation: NOT a reorg.
        let mut h = DiscardHarness::new();
        let fcus = h.answer_fork_choice_updates();
        h.index_genesis();
        let genesis = h.genesis();
        let old_tip = h.make_cache_tip(IrysBlockHeader::new_mock_header(), 5_100);
        let pending_start = h.add_child_block(&genesis, 5_050, true);
        let _pending_max = h.add_child_block(&pending_start, 5_300, false);
        let new_tip = h.add_child_block(&old_tip, 5_200, true);
        h.validate_valid(new_tip.block_hash).await.expect("valid");
        assert_eq!(h.tip(), new_tip.block_hash);
        assert!(h.reorg_rx.try_recv().is_err());
        h.assert_last_fork_choice_follows_tip(&fcus);

        // 2. Tip move to sibling fork below a pending max on old_tip: IS a reorg.
        let mut h = DiscardHarness::new();
        let fcus = h.answer_fork_choice_updates();
        h.index_genesis();
        let genesis = h.genesis();
        let old_tip = h.make_cache_tip(IrysBlockHeader::new_mock_header(), 5_100);
        let pending_start = h.add_child_block(&old_tip, 5_200, true);
        let _pending_max = h.add_child_block(&pending_start, 5_400, false);
        let new_tip = h.add_child_block(&genesis, 5_150, true);
        h.validate_valid(new_tip.block_hash).await.expect("valid");
        assert_eq!(h.tip(), new_tip.block_hash);
        let ev = h.reorg_rx.try_recv().expect("reorg broadcast");
        assert_eq!(block_hashes(&ev.old_fork), vec![old_tip.block_hash]);
        assert_eq!(block_hashes(&ev.new_fork), vec![new_tip.block_hash]);
        assert_eq!(
            (ev.fork_parent.block_hash, ev.new_tip),
            (genesis.block_hash, new_tip.block_hash)
        );
        h.assert_last_fork_choice_follows_tip(&fcus);

        // 3. Two-block tip extension after tie: no reorg, both blocks confirmed, epoch detected.
        let mut h = DiscardHarness::new_with_config(|c| {
            c.consensus.get_mut().epoch.num_blocks_in_epoch = 2;
        });
        let fcus = h.answer_fork_choice_updates();
        h.index_genesis();
        let genesis = h.genesis();
        let old_tip = h.make_cache_tip(IrysBlockHeader::new_mock_header(), 5_100);
        let pending_start = h.add_child_block(&genesis, 5_200, true);
        let first_new = h.add_child_block(&old_tip, 5_200, true);
        h.set_epoch_snapshot(first_new.block_hash, first_new.height);
        h.validate_valid(first_new.block_hash).await.expect("valid");
        assert_eq!(h.tip(), old_tip.block_hash, "tie keeps old tip");

        let _pending_max = h.add_child_block(&pending_start, 5_400, false);
        let new_tip = h.add_child_block(&first_new, 5_300, true);
        h.validate_valid(new_tip.block_hash).await.expect("valid");
        assert_eq!(h.tip(), new_tip.block_hash);
        assert!(h.reorg_rx.try_recv().is_err());
        assert_eq!(
            h.take_confirmed_blocks(),
            vec![first_new.block_hash, new_tip.block_hash]
        );
        assert_eq!(h.drain_assignment_epoch_heights(), vec![first_new.height]);
        h.assert_last_fork_choice_follows_tip(&fcus);
    }

    /// Epoch assignment delivery across: (1) reorg orphaning the only epoch block,
    /// (2) reorg crossing two epoch boundaries, and (3) extension crossing two epoch boundaries.
    #[tokio::test]
    async fn epoch_assignments_on_reorg_orphan_and_multi_epoch_moves() {
        let epoch2_harness = || {
            let mut h = DiscardHarness::new_with_config(|c| {
                c.consensus.get_mut().epoch.num_blocks_in_epoch = 2;
            });
            h.answer_fork_choice_updates();
            h.index_genesis();
            h
        };

        // 1. Reorg orphans the only epoch block -> resends new tip's canonical snapshot once.
        let mut h = epoch2_harness();
        let genesis = h.genesis();
        let old_tip = h.make_cache_tip(IrysBlockHeader::new_mock_header(), 5_100);
        let old_epoch = h.add_child_block(&old_tip, 5_200, true);
        h.set_epoch_snapshot(old_epoch.block_hash, old_epoch.height);
        h.validate_valid(old_epoch.block_hash).await.expect("valid");
        assert_eq!(
            h.drain_assignment_epochs(),
            vec![(old_epoch.height, old_epoch.block_hash)]
        );

        let new_tip = h.add_child_block(&genesis, 5_300, true);
        h.set_epoch_snapshot_of(new_tip.block_hash, 0, genesis.block_hash);
        h.validate_valid(new_tip.block_hash).await.expect("valid");
        assert_eq!(h.tip(), new_tip.block_hash);
        let ev = h.reorg_rx.try_recv().expect("reorg");
        assert_eq!(
            block_hashes(&ev.old_fork),
            vec![old_tip.block_hash, old_epoch.block_hash]
        );
        assert_eq!(h.drain_assignment_epochs(), vec![(0, genesis.block_hash)]);

        // 2. Reorg crossing two epoch boundaries -> sends each epoch oldest first.
        let mut h = epoch2_harness();
        let genesis = h.genesis();
        let old_tip = h.make_cache_tip(IrysBlockHeader::new_mock_header(), 5_100);
        let a = h.add_child_block(&genesis, 5_010, true);
        let ep1 = h.add_child_block(&a, 5_020, true);
        let c = h.add_child_block(&ep1, 5_030, true);
        let ep2 = h.add_child_block(&c, 5_300, true);
        h.set_epoch_snapshot(ep1.block_hash, ep1.height);
        h.set_epoch_snapshot(ep2.block_hash, ep2.height);
        for blk in [&a, &ep1, &c] {
            h.validate_valid(blk.block_hash).await.expect("valid");
        }
        assert_eq!(h.tip(), old_tip.block_hash);
        assert!(h.drain_assignment_epoch_heights().is_empty());

        h.validate_valid(ep2.block_hash).await.expect("valid");
        assert_eq!(h.tip(), ep2.block_hash);
        assert_eq!(
            block_hashes(&h.reorg_rx.try_recv().expect("reorg").old_fork),
            vec![old_tip.block_hash]
        );
        assert_eq!(
            h.drain_assignment_epoch_heights(),
            vec![ep1.height, ep2.height]
        );

        // 3. Plain extension crossing two epoch boundaries -> sends each epoch oldest first.
        let mut h = epoch2_harness();
        let tip = h.make_cache_tip(IrysBlockHeader::new_mock_header(), 5_100);
        let ep1 = h.add_child_block(&tip, 5_100, true);
        let b = h.add_child_block(&ep1, 5_100, true);
        let ep2 = h.add_child_block(&b, 5_300, true);
        h.set_epoch_snapshot(ep1.block_hash, ep1.height);
        h.set_epoch_snapshot(ep2.block_hash, ep2.height);
        for blk in [&ep1, &b] {
            h.validate_valid(blk.block_hash).await.expect("valid");
        }
        assert_eq!(h.tip(), tip.block_hash);
        assert!(h.drain_assignment_epoch_heights().is_empty());

        h.validate_valid(ep2.block_hash).await.expect("valid");
        assert_eq!(h.tip(), ep2.block_hash);
        assert!(h.reorg_rx.try_recv().is_err());
        assert_eq!(
            h.drain_assignment_epoch_heights(),
            vec![ep1.height, ep2.height]
        );
    }

    /// Discard after a refused cumulative-difficulty tie:
    /// (1) another pending tie remains max -> tip stays, no FCU/confirm/reorg;
    /// (2) validated sibling becomes max -> tip advances, confirmed, broadcast wakes builders,
    ///     and a subsequent child extends cleanly.
    #[tokio::test]
    async fn discard_after_refused_tie_tip_movement_scenarios() {
        // 1. Third pending tie blocks tip move after invalid max discard.
        let mut h = DiscardHarness::new();
        let fcus = h.answer_fork_choice_updates();
        h.index_genesis();
        let old_tip = h.make_cache_tip(IrysBlockHeader::new_mock_header(), 5_100);
        let invalid_max = h.add_child_block(&old_tip, 5_200, true);
        let pending_tie = h.add_child_block(&old_tip, 5_200, true);
        let valid_sib = h.add_child_block(&old_tip, 5_200, true);
        h.validate_valid(valid_sib.block_hash).await.expect("valid");
        h.validate_invalid(invalid_max.block_hash)
            .await
            .expect("invalid");
        {
            let cache = h.inner.cache.read().unwrap();
            assert_eq!(
                cache.get_max_cumulative_difficulty_block().1,
                pending_tie.block_hash
            );
            assert_eq!(cache.tip, old_tip.block_hash);
        }
        assert!(fcus.lock().unwrap().is_empty());
        assert!(h.take_confirmed_blocks().is_empty());
        assert!(h.reorg_rx.try_recv().is_err());

        // 2. No other tie: discarding invalid_max promotes valid_sib; child then extends cleanly.
        let mut h = DiscardHarness::new();
        h.answer_fork_choice_updates();
        h.index_genesis();
        let old_tip = h.make_cache_tip(IrysBlockHeader::new_mock_header(), 5_100);
        let invalid_max = h.add_child_block(&old_tip, 5_200, true);
        let valid_sib = h.add_child_block(&old_tip, 5_200, true);
        h.validate_valid(valid_sib.block_hash).await.expect("valid");
        assert_eq!(h.tip(), old_tip.block_hash);

        h.validate_invalid(invalid_max.block_hash)
            .await
            .expect("invalid");
        {
            let cache = h.inner.cache.read().unwrap();
            assert!(cache.get_block(&invalid_max.block_hash).is_none());
            assert_eq!(
                cache.get_max_cumulative_difficulty_block().1,
                valid_sib.block_hash
            );
            assert_eq!(cache.tip, valid_sib.block_hash);
            assert!(cache.can_be_built_upon(&valid_sib.block_hash));
        }
        let last_ev = h.collect_broadcasts().pop().expect("wake event");
        assert_eq!(
            (last_ev.block_hash, last_ev.discarded, last_ev.state),
            (valid_sib.block_hash, false, ChainState::Onchain)
        );

        let new_tip = h.add_validated_chain(&valid_sib, &[5_300]).await.remove(0);
        assert_eq!(h.tip(), new_tip.block_hash);
        assert!(
            h.inner
                .cache
                .read()
                .unwrap()
                .can_be_built_upon(&new_tip.block_hash)
        );
        assert!(h.reorg_rx.try_recv().is_err());
        assert_eq!(
            h.take_confirmed_blocks(),
            vec![valid_sib.block_hash, new_tip.block_hash]
        );
    }

    #[rstest]
    #[case::reorg_at_window_start(2, true)]
    #[case::reorg_one_below_window(3, false)]
    #[tokio::test]
    async fn reorg_fork_point_at_cache_window_boundary(
        #[case] new_fork_len: usize,
        #[case] reorg_completes: bool,
    ) {
        let mut h = DiscardHarness::with_depths(1, 3);
        h.answer_fork_choice_updates();
        h.index_genesis();
        let genesis = h.genesis();
        let old_chain = h.add_validated_chain(&genesis, &[5_100, 5_200]).await;
        let (fork_point, old_tip) = (&old_chain[0], &old_chain[1]);
        h.take_confirmed_blocks();

        let mut new_fork = h
            .add_validated_chain(fork_point, &vec![5_150; new_fork_len - 1])
            .await;
        new_fork.push(h.add_child_block(new_fork.last().unwrap(), 5_300, true));
        let new_tip = new_fork.last().unwrap().clone();
        let new_hashes: Vec<_> = new_fork.iter().map(|b| b.block_hash).collect();
        let result = h.validate_valid(new_tip.block_hash).await;

        if reorg_completes {
            result.expect("fork point at window start must succeed");
            assert_eq!(h.tip(), new_tip.block_hash);
            let ev = h.reorg_rx.try_recv().expect("reorg");
            assert_eq!(block_hashes(&ev.old_fork), vec![old_tip.block_hash]);
            assert_eq!(block_hashes(&ev.new_fork), new_hashes);
            assert_eq!(ev.fork_parent.block_hash, fork_point.block_hash);
            assert_eq!(h.take_confirmed_blocks(), new_hashes);
        } else {
            let err = result.expect_err("fork point below cache window must abort");
            assert!(
                err.to_string().contains("deeper than cache window"),
                "{err}"
            );
            let cache = h.inner.cache.read().unwrap();
            for b in new_fork.iter().chain(&old_chain) {
                assert!(cache.get_block(&b.block_hash).is_some());
            }
            assert_eq!(cache.tip, old_tip.block_hash);
            drop(cache);
            assert!(h.reorg_rx.try_recv().is_err());
            assert!(h.take_confirmed_blocks().is_empty());
        }
    }

    #[tokio::test]
    async fn tip_extension_past_cache_window_aborts_before_prune() {
        let mut h = DiscardHarness::with_depths(1, 2);
        h.answer_fork_choice_updates();
        h.index_genesis();
        let genesis = h.genesis();
        let old_tip = h.make_cache_tip(IrysBlockHeader::new_mock_header(), 5_100);
        h.index_block(old_tip.block_hash, old_tip.height);
        let _pending_fork = h.add_child_block(&genesis, 5_200, true);
        let first_new = h.add_child_block(&old_tip, 5_200, true);
        h.validate_valid(first_new.block_hash).await.expect("valid");
        assert_eq!(h.tip(), old_tip.block_hash);

        let new_tip = h.add_child_block(&first_new, 5_300, true);
        let err = h
            .validate_valid(new_tip.block_hash)
            .await
            .expect_err("extension past cache window must abort");
        assert!(
            err.to_string().contains("deeper than cache window"),
            "{err}"
        );
        let cache = h.inner.cache.read().unwrap();
        assert!(cache.get_block(&first_new.block_hash).is_some());
        assert_eq!(cache.tip, old_tip.block_hash);
        drop(cache);
        assert!(h.take_confirmed_blocks().is_empty());
        assert!(h.reorg_rx.try_recv().is_err());
    }

    #[rstest]
    #[case::depth_equals_migration_depth(2)]
    #[case::depth_one_past_migration_depth(3)]
    #[tokio::test]
    async fn reorg_around_migration_depth_keeps_block_index_canonical(#[case] reorg_depth: usize) {
        const MIGRATION_DEPTH: usize = 2;
        let mut h = DiscardHarness::with_depths(MIGRATION_DEPTH as u32, 10);
        h.set_empty_storage_modules();
        h.answer_fork_choice_updates();
        h.index_genesis();
        let genesis = h.genesis();

        let old_chain = h
            .add_validated_chain(&genesis, &[5_100, 5_200, 5_300, 5_400])
            .await;
        h.take_confirmed_blocks();
        let mut canonical: Vec<_> = std::iter::once(&genesis)
            .chain(&old_chain)
            .map(|b| b.block_hash)
            .collect();
        assert_eq!(
            h.indexed_block_hashes(),
            canonical[..=old_chain.len() - MIGRATION_DEPTH]
        );

        let fork_height = old_chain.len() - reorg_depth;
        let fork_point = if fork_height == 0 {
            &genesis
        } else {
            &old_chain[fork_height - 1]
        };
        let mut new_fork = h
            .add_validated_chain(fork_point, &vec![5_150; reorg_depth])
            .await;
        new_fork.push(h.add_child_block(new_fork.last().unwrap(), 5_500, true));
        let new_tip = new_fork.last().unwrap().clone();
        h.validate_valid(new_tip.block_hash)
            .await
            .expect("reorg completes");

        let ev = h.reorg_rx.try_recv().expect("reorg");
        assert_eq!(block_hashes(&ev.old_fork), canonical[fork_height + 1..]);
        canonical.truncate(fork_height + 1);
        canonical.extend(new_fork.iter().map(|b| b.block_hash));
        assert_eq!(block_hashes(&ev.new_fork), canonical[fork_height + 1..]);
        assert_eq!(
            h.indexed_block_hashes(),
            canonical[..=(new_tip.height as usize - MIGRATION_DEPTH)]
        );
    }

    /// Large tip jumps when `migration_depth = 2, block_tree_depth = 4`:
    /// (1) stop before FCU ack on 3-block jump keeps finalized block migrated for restart;
    /// (2) normal ack on 3-block jump migrates all blocks up to `new_tip - migration_depth`;
    /// (3) 4-block (`block_tree_depth`) jump succeeds while migration lags at height 6.
    #[tokio::test]
    async fn large_tip_jump_migration_and_stop_before_ack() {
        const MIG: u64 = 2;
        const TREE: u64 = 4;
        let diffs_8 = [5_100, 5_200, 5_300, 5_400, 5_500, 5_600, 5_700, 5_800];

        // Cases 1 & 2 share the 8-block chain + 2 stalled ties -> 3-block jump to height 11.
        for stop_before_ack_flag in [true, false] {
            let mut h = DiscardHarness::with_depths(MIG as u32, TREE);
            let (accepted_updates, stop_before_ack) = h.answer_fork_choice_updates_until_stopped();
            h.index_genesis();
            let genesis = h.genesis();
            let old_chain = h.add_validated_chain(&genesis, &diffs_8).await;
            let old_tip = old_chain.last().unwrap().clone();
            assert_eq!(h.inner.block_index_guard.read().latest_height(), 6);

            let pending_first = h.add_child_block(&old_chain[6], 5_900, false);
            let tie_first = h.add_child_block(&old_tip, 5_900, true);
            h.validate_valid(tie_first.block_hash).await.expect("valid");
            let _pending_second = h.add_child_block(&pending_first, 6_000, false);
            let tie_second = h.add_child_block(&tie_first, 6_000, true);
            h.validate_valid(tie_second.block_hash)
                .await
                .expect("valid");
            assert_eq!(h.tip(), old_tip.block_hash);

            let new_tip = h.add_child_block(&tie_second, 6_100, true);
            if stop_before_ack_flag {
                stop_before_ack.store(true, Ordering::SeqCst);
                let err = h
                    .validate_valid(new_tip.block_hash)
                    .await
                    .expect_err("no ack");
                assert!(err.to_string().contains("FCU ack"), "{err}");
                assert_eq!(
                    h.tip(),
                    old_tip.block_hash,
                    "the tip must not advance before the fork-choice ack"
                );
                assert_eq!(h.inner.block_index_guard.read().latest_height(), 6);
                let accepted_fin = accepted_updates
                    .lock()
                    .unwrap()
                    .last()
                    .unwrap()
                    .finalized_hash;
                let restart = ForkChoiceMarkers::from_index(
                    h.inner.block_index_guard.read(),
                    &h.inner.db,
                    MIG as usize,
                    TREE as usize,
                )
                .expect("restart markers");
                assert_eq!(restart.prune_block.block_hash, accepted_fin);
            } else {
                h.validate_valid(new_tip.block_hash)
                    .await
                    .expect("migrates all");
                assert_eq!(h.tip(), new_tip.block_hash);
                assert_eq!(
                    h.inner.block_index_guard.read().latest_height(),
                    new_tip.height - MIG
                );
            }
        }

        // Case 3: 4-block (`block_tree_depth`) jump while migration lags at height 6.
        let mut h = DiscardHarness::with_depths(MIG as u32, TREE);
        let _updates = h.answer_fork_choice_updates();
        h.index_genesis();
        let genesis = h.genesis();
        let chain = h.add_validated_chain(&genesis, &diffs_8).await;
        assert_eq!(h.inner.block_index_guard.read().latest_height(), 6);
        let stalled = h
            .add_validated_chain(chain.last().unwrap(), &[5_800, 5_800, 5_800])
            .await;
        assert_eq!(h.tip(), chain.last().unwrap().block_hash);
        let jump_tip = h.add_child_block(stalled.last().unwrap(), 5_900, true);
        h.validate_valid(jump_tip.block_hash)
            .await
            .expect("widened prune_depth retains fork_height and unmigrated blocks");
        assert_eq!(h.tip(), jump_tip.block_hash);
        assert_eq!(h.inner.block_index_guard.read().latest_height(), 10);
    }

    /// Partition recovery onto a shorter heavier fork + shallow reorgs after recovery or migrated tip.
    #[tokio::test]
    async fn recovery_onto_shorter_fork_and_migrated_tip_reorg() {
        const MIG: u64 = 1;
        const TREE: u64 = 5;
        async fn chain_of_10() -> (
            DiscardHarness,
            Arc<Mutex<Vec<ForkChoiceUpdateMessage>>>,
            Vec<IrysBlockHeader>,
        ) {
            let mut h = DiscardHarness::with_depths(MIG as u32, TREE);
            h.set_empty_storage_modules();
            let fcus = h.answer_fork_choice_updates();
            h.index_genesis();
            let genesis = h.genesis();
            let chain = h
                .add_validated_chain(
                    &genesis,
                    &[
                        5_100, 5_200, 5_300, 5_400, 5_500, 5_600, 5_700, 5_800, 5_900, 6_000,
                    ],
                )
                .await;
            (h, fcus, chain)
        }

        // 1. Recovery onto shorter heavier fork keeps finalized block final across FCUs & restart.
        let (mut h, fcus, old_chain) = chain_of_10().await;
        let finalized_before = &old_chain[4];
        let last_fin = || fcus.lock().unwrap().last().unwrap().finalized_hash;
        assert_eq!(last_fin(), finalized_before.block_hash);

        let recovery_tip = h.add_child_block(&old_chain[5], 6_100, true);
        h.validate_valid(recovery_tip.block_hash)
            .await
            .expect("reorg");
        assert_eq!(h.tip(), recovery_tip.block_hash);
        assert_eq!(
            h.inner.block_index_guard.read().latest_height(),
            recovery_tip.height - MIG
        );

        let next_tip = h.add_validated_chain(&recovery_tip, &[6_200]).await;
        assert_eq!(h.tip(), next_tip[0].block_hash);
        assert_eq!(last_fin(), finalized_before.block_hash);

        let idx = h.inner.block_index_guard.read();
        let restart = ForkChoiceMarkers::from_index(idx, &h.inner.db, MIG as usize, TREE as usize)
            .expect("restart markers");
        assert_eq!(restart.prune_block.block_hash, finalized_before.block_hash);
        let floor = restore_cache_floor(
            idx.latest_height(),
            TREE,
            MIG,
            stored_finalized_height(&h.inner.db).expect("stored finalized"),
        );
        assert!(floor >= finalized_before.height);

        // 2. Shallow reorg of the recovery tip migrates the new sibling chain.
        let (mut h, _fcus, old_chain) = chain_of_10().await;
        let fork_point = &old_chain[5];
        let recovery_tip = h.add_child_block(fork_point, 6_100, true);
        h.validate_valid(recovery_tip.block_hash)
            .await
            .expect("recovery");
        let sibling = h.add_child_block(fork_point, 6_150, true);
        h.validate_valid(sibling.block_hash)
            .await
            .expect("one-block reorg");
        assert_eq!(h.tip(), sibling.block_hash);
        let next_tip = h.add_validated_chain(&sibling, &[6_250]).await;
        assert_eq!(h.tip(), next_tip[0].block_hash);
        let indexed = h.indexed_block_hashes();
        assert_eq!(indexed.last(), Some(&sibling.block_hash));
        assert_eq!(indexed[fork_point.height as usize], fork_point.block_hash);

        // 3. Shallow reorg when block index tip equals tree tip (as after restart) rolls back index.
        let (mut h, _fcus, old_chain) = chain_of_10().await;
        let old_tip = &old_chain[9];
        h.inner
            .migrate_block(&Arc::new(old_tip.clone()))
            .expect("migrate tip");
        assert_eq!(
            h.inner.block_index_guard.read().latest_height(),
            old_tip.height
        );

        let fork_point = &old_chain[8];
        let sibling = h.add_child_block(fork_point, 6_100, true);
        h.validate_valid(sibling.block_hash).await.expect("reorg");
        assert_eq!(h.tip(), sibling.block_hash);
        assert_eq!(
            h.indexed_block_hashes().last(),
            Some(&fork_point.block_hash)
        );
        let next_tip = h.add_validated_chain(&sibling, &[6_200]).await;
        assert_eq!(h.tip(), next_tip[0].block_hash);
        assert_eq!(h.indexed_block_hashes().last(), Some(&sibling.block_hash));
    }

    #[tokio::test]
    async fn fork_choice_update_request_sends_the_current_tree_markers() {
        let mut h = DiscardHarness::new();
        let fcus = h.answer_fork_choice_updates();
        h.index_genesis();
        let genesis = h.genesis();
        h.add_validated_chain(&genesis, &[5_100, 5_200, 5_300, 5_400, 5_500])
            .await;
        let before = fcus.lock().unwrap().len();

        let (response, applied) = oneshot::channel();
        h.inner
            .handle_message(
                BlockTreeServiceMessage::ForkChoiceUpdate { response },
                tracing::Span::current(),
            )
            .await
            .expect("FCU request handled");
        applied.await.expect("FCU ack");

        let updates = fcus.lock().unwrap().clone();
        assert_eq!(updates.len(), before + 1);
        let stored_fin = h
            .inner
            .db
            .view_eyre(irys_database::finalized_block)
            .expect("read finalized")
            .expect("finalized record");
        assert_eq!(
            stored_fin.block_hash,
            updates.last().unwrap().finalized_hash
        );
        h.assert_last_fork_choice_follows_tip(&fcus);
    }

    /// Stop after Reth accepts FCU and before migration: across restart, finalized block
    /// stays non-replaceable (its parent is below the restored tree floor) and finalized
    /// height never recedes.
    #[rstest]
    #[case::tip_jump_one(1)]
    #[case::tip_jump_two(2)]
    #[tokio::test]
    async fn finalized_block_stays_final_after_stop_between_fcu_and_migration(
        #[case] tip_jump: u64,
    ) {
        const MIG: u64 = 1;
        const TREE: u64 = 4;
        let mut h = DiscardHarness::with_depths(MIG as u32, TREE);
        let (accepted_updates, stop_before_ack) = h.answer_fork_choice_updates_until_stopped();
        h.index_genesis();
        let genesis = h.genesis();
        let old_chain = h
            .add_validated_chain(
                &genesis,
                &[5_100, 5_200, 5_300, 5_400, 5_500, 5_600, 5_700, 5_800],
            )
            .await;
        let indexed_before_stop = h.inner.block_index_guard.read().latest_height();
        assert_eq!(indexed_before_stop, 7);

        let fork = h
            .add_validated_chain(&old_chain[6], &vec![5_750; tip_jump as usize])
            .await;
        let new_tip = h.add_child_block(fork.last().unwrap(), 5_900, true);
        stop_before_ack.store(true, Ordering::SeqCst);
        let err = h
            .validate_valid(new_tip.block_hash)
            .await
            .expect_err("no ack");
        assert!(err.to_string().contains("FCU ack"), "{err}");
        assert_eq!(
            h.tip(),
            old_chain.last().expect("old tip").block_hash,
            "the tip must not advance before the fork-choice ack"
        );
        assert_eq!(
            h.inner.block_index_guard.read().latest_height(),
            indexed_before_stop
        );

        let accepted_fin_hash = accepted_updates
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .finalized_hash;
        let header_from_db = |hash: BlockHash| {
            h.inner
                .db
                .view_eyre(|tx| irys_database::block_header_by_hash(tx, &hash, true))
                .expect("DB read")
                .expect("header in DB")
        };
        let accepted_fin = header_from_db(accepted_fin_hash);

        let restart = ForkChoiceMarkers::from_index(
            h.inner.block_index_guard.read(),
            &h.inner.db,
            MIG as usize,
            TREE as usize,
        )
        .expect("restart markers");
        let floor = restore_cache_floor(
            indexed_before_stop,
            TREE,
            MIG,
            stored_finalized_height(&h.inner.db).expect("stored finalized"),
        );
        let indexed_header = |height: u64| {
            let hash = h
                .inner
                .block_index_guard
                .read()
                .get_item(height)
                .unwrap()
                .block_hash;
            header_from_db(hash)
        };
        let mut restored_tree =
            BlockTree::new(&indexed_header(floor), h.inner.config.consensus.clone());
        let add_to_restored = |tree: &mut BlockTree, header: &IrysBlockHeader| {
            let sealed = Arc::new(SealedBlock::new_unchecked(
                Arc::new(header.clone()),
                BlockTransactions::default(),
            ));
            tree.add_block(
                &sealed,
                Arc::new(CommitmentSnapshot::default()),
                Arc::new(EpochSnapshot::default()),
                EmaSnapshot::genesis(sealed.header()),
            )
        };
        for height in floor + 1..=indexed_before_stop {
            add_to_restored(&mut restored_tree, &indexed_header(height)).expect("restore");
        }

        let mut finalized_sibling = IrysBlockHeader::new_mock_header();
        finalized_sibling.height = accepted_fin.height;
        finalized_sibling.previous_block_hash = accepted_fin.previous_block_hash;
        finalized_sibling.cumulative_diff = U256::from(10_000);
        finalized_sibling.test_sign();
        assert!(add_to_restored(&mut restored_tree, &finalized_sibling).is_err());
        assert!(restart.prune_block.height >= accepted_fin.height);
    }

    #[test]
    fn lifecycle_timestamps_update_on_advance_and_reorg() {
        let ts = Arc::new(BlockTreeLifecycleTimestamps::default());
        assert_eq!((ts.last_block_at_ms(), ts.last_reorg_at_ms()), (0, 0));
        ts.note_canonical_advance();
        ts.note_reorg();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        assert!(ts.last_block_at_ms() > 0 && (now - ts.last_block_at_ms()).abs() < 5_000);
        assert!(ts.last_reorg_at_ms() > 0);
    }

    /// Lockstep invariant: while Reth's fork-choice update is still in flight
    /// (received by RethService but not yet acknowledged), `block_tree.tip` must
    /// remain on the previous tip so concurrent readers (such as
    /// `GET /v1/block/latest`) never observe a tip whose execution block Reth
    /// has not yet made canonical. Once Reth acknowledges the FCU, `tip` moves
    /// to the new block.
    #[tokio::test]
    async fn tip_does_not_advance_until_reth_fcu_is_acknowledged() {
        let mut h = DiscardHarness::new();
        let mut reth_service_rx = h
            .reth_service_rx
            .take()
            .expect("DiscardHarness retains reth_service_rx");
        h.index_genesis();
        let genesis = h.genesis();
        let next_block = h.add_child_block(&genesis, 5_100, true);
        let next_block_hash = next_block.block_hash;
        let cache = h.inner.cache.clone();

        let (fcu_received_tx, fcu_received_rx) = oneshot::channel();
        let (ack_fcu_tx, ack_fcu_rx) = oneshot::channel();

        let reth_task = tokio::spawn(async move {
            let traced = reth_service_rx
                .recv()
                .await
                .expect("expected ForkChoice message");
            let (msg, _) = traced.into_parts();
            let RethServiceMessage::ForkChoice { update, response } = msg else {
                panic!("expected ForkChoice message, got {msg:?}");
            };
            let tip_while_fcu_in_flight = cache.read().expect("cache read lock").tip;
            fcu_received_tx
                .send((update.head_hash, tip_while_fcu_in_flight))
                .expect("send fcu observation");
            ack_fcu_rx.await.expect("wait for test release");
            response.send(()).expect("ack FCU");
        });

        let validation_task = tokio::spawn(async move {
            h.inner
                .on_block_validation_finished(next_block_hash, ValidationResult::Valid)
                .await
                .expect("validation result handled");
            h.tip()
        });

        let (fcu_head_hash, tip_while_fcu_in_flight) =
            fcu_received_rx.await.expect("receive fcu observation");
        assert_eq!(fcu_head_hash, next_block_hash);
        assert_eq!(
            tip_while_fcu_in_flight, genesis.block_hash,
            "block_tree.tip must stay on the previous tip while Reth FCU is in flight"
        );

        ack_fcu_tx.send(()).expect("release FCU ack");
        reth_task.await.expect("reth task");
        let final_tip = validation_task.await.expect("validation task");
        assert_eq!(
            final_tip, next_block_hash,
            "block_tree.tip must advance once Reth acknowledges the FCU"
        );
    }

    /// Crash-safety invariant on an index-rolling reorg: `recover_from_network_partition`
    /// and `cache.mark_tip` must run together BEFORE Reth receives the fork-choice update,
    /// so `block_index` is already truncated to `fork_height` before Reth can overwrite
    /// old-fork blocks on disk (and `tip`, `block_index`, and `supply_state` stay consistent
    /// with each other during the FCU ack).
    #[tokio::test]
    async fn index_rolling_reorg_truncates_index_before_reth_fcu_for_crash_safety() {
        const MIGRATION_DEPTH: u64 = 1;
        const BLOCK_TREE_DEPTH: u64 = 5;
        let mut h = DiscardHarness::new_with_config(|c| {
            let consensus = c.consensus.get_mut();
            consensus.block_migration_depth = MIGRATION_DEPTH as u32;
            consensus.block_tree_depth = BLOCK_TREE_DEPTH;
        });
        h.inner
            .block_migration_service
            .set_storage_modules_guard(StorageModulesReadGuard::new(Arc::new(RwLock::new(vec![]))));
        h.supply_state
            .add_historical_sum_and_mark_ready(irys_types::U256::zero())
            .expect("seed supply state");
        let mut reth_service_rx = h
            .reth_service_rx
            .take()
            .expect("DiscardHarness retains reth_service_rx");
        h.index_genesis();
        let genesis = h.genesis();

        // Helper flag so the test can freeze ONLY the reorg FCU ack.
        let freeze_next = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let freeze_next_task = freeze_next.clone();
        let (reorg_fcu_arrived_tx, reorg_fcu_arrived_rx) = oneshot::channel();
        let (release_reorg_fcu_tx, release_reorg_fcu_rx) = oneshot::channel();
        let reth_task = tokio::spawn(async move {
            let mut arrived_tx = Some(reorg_fcu_arrived_tx);
            let mut release_rx = Some(release_reorg_fcu_rx);
            while let Some(traced) = reth_service_rx.recv().await {
                let (msg, _) = traced.into_parts();
                if let RethServiceMessage::ForkChoice { update, response } = msg {
                    if freeze_next_task.load(std::sync::atomic::Ordering::SeqCst) {
                        if let Some(tx) = arrived_tx.take() {
                            let _ = tx.send(update);
                        }
                        if let Some(rx) = release_rx.take() {
                            let _ = rx.await;
                        }
                    }
                    let _ = response.send(());
                }
            }
        });

        // Build old fork: genesis -> 1 -> 2 -> 3 -> 4 (canonical tip).
        // With migration_depth = 1, the block index holds 0..=3 (heights 1, 2, 3 migrated).
        let old_chain = h
            .add_validated_chain(&genesis, &[5_100, 5_200, 5_300, 5_400])
            .await;
        let fork_parent = &old_chain[0]; // height 1
        assert_eq!(h.inner.block_index_guard.read().latest_height(), 3);
        let supply_before_reorg = h.supply_state.cumulative_emitted();
        assert_eq!(h.supply_state.height(), 3);
        assert!(
            supply_before_reorg > irys_types::U256::zero(),
            "migrated blocks must have accrued supply rewards"
        );

        // Build heavier fork branching from height 1: 1 -> f2 -> f3 -> f4 (tip),
        // which requires rolling the block index back from 3 to 1 (fork_height < index tip).
        let f2 = h.add_child_block(fork_parent, 5_150, true);
        h.inner
            .on_block_validation_finished(f2.block_hash, ValidationResult::Valid)
            .await
            .expect("f2 validated");
        let f3 = h.add_child_block(&f2, 5_250, true);
        h.inner
            .on_block_validation_finished(f3.block_hash, ValidationResult::Valid)
            .await
            .expect("f3 validated");
        let f4 = h.add_child_block(&f3, 5_500, true);
        let f4_hash = f4.block_hash;

        // Freeze the FCU ack for the index-rolling reorg to f4.
        freeze_next.store(true, std::sync::atomic::Ordering::SeqCst);
        let cache = h.inner.cache.clone();
        let block_index_guard = h.inner.block_index_guard.clone();
        let supply_state = h.supply_state.clone();

        let reorg_task = tokio::spawn(async move {
            h.inner
                .on_block_validation_finished(f4_hash, ValidationResult::Valid)
                .await
                .expect("reorg handled");
            h
        });

        let reorg_fcu = reorg_fcu_arrived_rx.await.expect("reorg FCU sent");
        assert_eq!(reorg_fcu.head_hash, f4_hash);
        // Before Reth processes the FCU, block_index, supply_state, and tip have
        // already transitioned together so a crash during FCU restarts cleanly at height 1.
        assert_eq!(
            cache.read().expect("cache read").tip,
            f4_hash,
            "tip must move together with rollback before FCU"
        );
        assert_eq!(
            block_index_guard.read().latest_height(),
            1,
            "block index must be truncated to fork_height before FCU"
        );
        assert_eq!(
            supply_state.height(),
            1,
            "supply state height must be rewound to fork_height before FCU"
        );
        assert!(
            supply_state.cumulative_emitted() < supply_before_reorg,
            "supply state emissions must be rewound before FCU"
        );

        // Release the FCU ack: migration completes for new fork heights 2 and 3.
        release_reorg_fcu_tx.send(()).expect("release FCU ack");
        let h = reorg_task.await.expect("reorg task");
        drop(h.inner.service_senders);
        reth_task.await.expect("reth task");

        assert_eq!(
            block_index_guard.read().latest_height(),
            3,
            "new fork heights 2 and 3 migrated after FCU ack"
        );
        assert_eq!(
            block_index_guard
                .read()
                .get_item(3)
                .expect("height 3 item")
                .block_hash,
            f3.block_hash,
            "block index height 3 must point to the new fork"
        );
    }

    /// Pin that `ForkChoiceMarkers::from_block_tree_at_tip` (computed before
    /// `mark_tip`) produces the exact same markers as `ForkChoiceMarkers::from_block_tree`
    /// (computed after `mark_tip`), including across the configured `block_tree_depth`
    /// retention boundary.
    #[tokio::test]
    async fn from_block_tree_at_tip_matches_from_block_tree_after_mark_tip() {
        const MIGRATION_DEPTH: usize = 2;
        const BLOCK_TREE_DEPTH: usize = 5;
        let mut h = DiscardHarness::new_with_config(|c| {
            let consensus = c.consensus.get_mut();
            consensus.block_migration_depth = MIGRATION_DEPTH as u32;
            consensus.block_tree_depth = BLOCK_TREE_DEPTH as u64;
        });
        h.answer_fork_choice_updates();
        h.index_genesis();
        let genesis = h.genesis();

        // Advance past `BLOCK_TREE_DEPTH` (5) so `canonical_chain_from_tip` exercises
        // the depth-truncation boundary and falls back to `block_index` for older heights.
        let chain = h
            .add_validated_chain(&genesis, &[5_100, 5_200, 5_300, 5_400, 5_500, 5_600])
            .await;
        let candidate = h.add_child_block(chain.last().expect("tip"), 5_700, true);

        let (before_markers, after_markers) = {
            let mut cache = h.inner.cache.write().expect("cache write");
            let block_index = h.inner.block_index_guard.read();
            let before = ForkChoiceMarkers::from_block_tree_at_tip(
                &cache,
                &candidate.block_hash,
                block_index,
                &h.inner.db,
                MIGRATION_DEPTH,
                BLOCK_TREE_DEPTH,
            )
            .expect("prospective markers before mark_tip");

            assert!(
                cache.mark_tip(&candidate.block_hash).expect("mark_tip"),
                "mark_tip should advance to candidate"
            );

            let after = ForkChoiceMarkers::from_block_tree(
                &cache,
                block_index,
                &h.inner.db,
                MIGRATION_DEPTH,
                BLOCK_TREE_DEPTH,
            )
            .expect("markers after mark_tip");
            (before, after)
        };

        assert_eq!(
            before_markers.head.block_hash,
            after_markers.head.block_hash
        );
        assert_eq!(
            before_markers.migration_block.block_hash,
            after_markers.migration_block.block_hash
        );
        assert_eq!(
            before_markers.prune_block.block_hash,
            after_markers.prune_block.block_hash
        );
    }

    /// Regression coverage for the warn/error split in `emit_discard_log`.
    mod log_level_split_tests {
        use super::*;

        #[tracing_test::traced_test]
        #[test]
        fn soft_internal_discard_logs_at_warn() {
            emit_discard_log(
                DiscardKind::SoftInternal,
                H256([0x11; 32]),
                "execution payload cache evicted",
                "block validation hit an internal failure (soft race); removing block from cache, fresh gossip can retry",
            );
            assert!(logs_contain("WARN"));
            assert!(!logs_contain("ERROR"));
        }

        #[tracing_test::traced_test]
        #[test]
        fn invalid_discard_logs_at_error() {
            emit_discard_log(
                DiscardKind::Invalid,
                H256([0x22; 32]),
                "shadow transaction invalid",
                "block validation failed",
            );
            assert!(logs_contain("ERROR"));
            assert!(!logs_contain("WARN"));
        }
    }
}
