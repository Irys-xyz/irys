use crate::chunk_ingress_service::ingress_proofs::{
    IngressProofGenerationError, IngressProofGenerationLease, IngressProofGenerationState,
    gossip_ingress_proof, latest_migrated_anchor, live_tip_height,
    reanchor_and_store_held_ingress_proof, reject_if_stored_anchor_misses_live_signing_floor,
    select_migrated_anchor,
};
use crate::ingress_proof_coverage::{
    assigned_slot_ranges_to_prove, live_submit_module_intervals, live_submit_modules,
};
use crate::metrics::record_ingress_proof_sweep;
use irys_database::db::DatabaseProviderCacheExt as _;
use irys_database::db_cache::CachedIngressChunkRootKey;
use irys_database::metadata::MetadataKey;
use irys_database::tables::{
    CacheMetadata, CachedChunks, CachedChunksIndex, CachedDataRoots, CachedIngressChunkRoots,
};
use irys_database::{DatabaseProvider, StoreOutcome, get_cache_size, ingress_proofs_by_tx_signer};
use irys_domain::{
    BlockIndexReadGuard, BlockTreeReadGuard, EpochSnapshot, StorageModule, StorageModulesReadGuard,
};
use irys_types::ingress::generate_ingress_proof_from_root;
use irys_types::v2::GossipBroadcastMessageV2;
use irys_types::{
    Config, DataCommitment, H256, IngressProof, PartitionChunkOffset, TokioServiceHandle, Traced,
    TxChunkOffset, generate_signer_chunk_root,
};
use nodit::interval::ii;
use reth_db::cursor::{DbCursorRO as _, DbDupCursorRO as _};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::UnboundedSender;
use tracing::{debug, info, warn};

const INGRESS_PROOF_SWEEP_INTERVAL: Duration = Duration::from_secs(5);
const MAX_INGRESS_PROOF_SWEEP_CHECKS_PER_TICK: usize = 256;
const MAX_INGRESS_PROOF_SWEEP_TXIDS_PER_TICK: usize = 512;
const MAX_INGRESS_PROOF_SWEEP_REANCHORS_PER_TICK: usize = 4;
const MAX_INGRESS_PROOF_SWEEP_NEW_BUILDS_PER_TICK: usize = 4;
const MAX_INGRESS_PROOF_SWEEP_BODY_CHUNKS_PER_TICK: u32 = 256;
const MAX_INGRESS_PROOF_SWEEP_LEAF_HASHES_PER_TICK: u32 = 16_384;
#[cfg(not(test))]
const LARGE_BUILD_LEAF_BATCH: u32 = 65_536;
#[cfg(test)]
const LARGE_BUILD_LEAF_BATCH: u32 = 8;

#[derive(Default)]
struct SweepStats {
    checked: u64,
    commitments_paged: u64,
    wraps: u64,
    stored: u64,
    reanchored: u64,
    skipped: u64,
    lease_deferred: u64,
    duplicate: u64,
    over_limit: u64,
    failed: u64,
    body_chunks: u64,
    large_started: u64,
    large_completed: u64,
    large_aborted: u64,
}

impl SweepStats {
    fn record(&self, cached_commitments: u64, remaining: u64, age: Duration) {
        record_ingress_proof_sweep(
            self.checked,
            self.commitments_paged,
            self.wraps,
            &[
                ("stored", self.stored),
                ("reanchored", self.reanchored),
                ("skipped", self.skipped),
                ("lease_deferred", self.lease_deferred),
                ("duplicate", self.duplicate),
                ("over_limit", self.over_limit),
                ("failed", self.failed),
            ],
            self.body_chunks,
            &[
                ("started", self.large_started),
                ("completed", self.large_completed),
                ("aborted", self.large_aborted),
            ],
            cached_commitments,
            remaining,
            age.as_secs(),
        );
    }
}

struct ActiveBuild {
    tx_id: H256,
    data_commitment: DataCommitment,
    chunk_start: u32,
    chunk_end: u32,
    next_large_candidate: Option<((DataCommitment, H256), (u32, u32))>,
    remaining: Arc<AtomicU64>,
    handle: tokio::task::JoinHandle<eyre::Result<BuildResult>>,
}

struct BuildResult {
    disposition: BuildDisposition,
    body_chunks: u64,
}

enum BuildDisposition {
    Stored(StoreOutcome),
    SkippedFresh,
    /// The block index lags the tip, so the migrated anchor is below the signing floor.
    SkippedAnchorLag,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TickBudget {
    reanchors_left: usize,
    new_builds_left: usize,
    body_chunks_left: u32,
    leaf_hashes_left: u32,
}

impl TickBudget {
    fn new() -> Self {
        Self {
            reanchors_left: MAX_INGRESS_PROOF_SWEEP_REANCHORS_PER_TICK,
            new_builds_left: MAX_INGRESS_PROOF_SWEEP_NEW_BUILDS_PER_TICK,
            body_chunks_left: MAX_INGRESS_PROOF_SWEEP_BODY_CHUNKS_PER_TICK,
            leaf_hashes_left: MAX_INGRESS_PROOF_SWEEP_LEAF_HASHES_PER_TICK,
        }
    }

    fn can_run_any_new_build(&self, active_build_running: bool) -> bool {
        self.new_builds_left > 0 && (self.leaf_hashes_left > 0 || !active_build_running)
    }

    fn can_run_new_build_for_tx(&self, chunk_count: u32, active_build_running: bool) -> bool {
        if self.new_builds_left == 0 {
            return false;
        }
        if self.leaf_hashes_left > 0 {
            return true;
        }
        // With zero leaf-hash budget, only a large build can start (and only when no
        // large build is active). A tx can have a large run only if its total chunk
        // count exceeds the smaller large-build threshold.
        !active_build_running
            && chunk_count
                > MAX_INGRESS_PROOF_SWEEP_BODY_CHUNKS_PER_TICK
                    .min(MAX_INGRESS_PROOF_SWEEP_LEAF_HASHES_PER_TICK)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct TxDeferral {
    new_builds_deferred: bool,
    large_builds_deferred: bool,
    preferred_run: Option<(u32, u32)>,
    preferred_large_run: Option<(u32, u32)>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ProcessResult {
    stop_tick: bool,
    build_budget_skipped: bool,
    build_stalled: bool,
    post_stall_skipped_run: Option<(u32, u32)>,
}

/// Maintains usable local ingress proofs for cached live Submit placements.
pub struct IngressProofSweepService {
    db: DatabaseProvider,
    block_tree: BlockTreeReadGuard,
    block_index: BlockIndexReadGuard,
    config: Config,
    gossip: UnboundedSender<Traced<GossipBroadcastMessageV2>>,
    modules: StorageModulesReadGuard,
    generation_state: IngressProofGenerationState,
    runtime: tokio::runtime::Handle,
    shutdown: Arc<AtomicBool>,
    cursor: Option<(DataCommitment, H256)>,
    cursor_dirty: bool,
    deferred_build_cursor: Option<(DataCommitment, H256)>,
    deferred_build_run: Option<(u32, u32)>,
    deferred_large_build_cursor: Option<(DataCommitment, H256)>,
    deferred_large_build_run: Option<(u32, u32)>,
    last_scanned_pair: Option<(DataCommitment, H256)>,
    active_build: Option<ActiveBuild>,
    last_tick: Instant,
    #[cfg(test)]
    build_batch_observer: Option<Arc<dyn Fn(u32, u32) + Send + Sync>>,
    /// Counts `build_range` entries. Tests use it to see which txs the tick reached.
    #[cfg(test)]
    build_range_calls: Arc<AtomicU64>,
}

impl IngressProofSweepService {
    pub fn spawn_service(
        db: DatabaseProvider,
        block_tree: BlockTreeReadGuard,
        block_index: BlockIndexReadGuard,
        config: Config,
        gossip: UnboundedSender<Traced<GossipBroadcastMessageV2>>,
        modules: StorageModulesReadGuard,
        generation_state: IngressProofGenerationState,
        runtime: tokio::runtime::Handle,
    ) -> TokioServiceHandle {
        let (shutdown_tx, mut shutdown_rx) = reth::tasks::shutdown::signal();
        let shutdown = Arc::new(AtomicBool::new(false));
        let task_shutdown = Arc::clone(&shutdown);
        let watcher_shutdown = Arc::clone(&shutdown);
        let (shutdown_watch_tx, mut shutdown_watch_rx) = tokio::sync::watch::channel(false);
        let task_runtime = runtime.clone();
        let handle = runtime.spawn(async move {
            let shutdown_watcher = task_runtime.spawn(async move {
                let _ = (&mut shutdown_rx).await;
                watcher_shutdown.store(true, Ordering::Release);
                let _ = shutdown_watch_tx.send(true);
            });
            let cursor_db = db.clone();
            let cursor = task_runtime
                .spawn_blocking(move || read_cursor(&cursor_db))
                .await
                .unwrap_or_else(|error| Err(error.into()))
                .unwrap_or_else(|error| {
                    warn!(?error, "Failed to read ingress-proof sweep cursor");
                    None
                });
            let mut service = Self {
                db,
                block_tree,
                block_index,
                config,
                gossip,
                modules,
                generation_state,
                runtime: task_runtime,
                shutdown: task_shutdown,
                cursor,
                cursor_dirty: false,
                deferred_build_cursor: None,
                deferred_build_run: None,
                deferred_large_build_cursor: None,
                deferred_large_build_run: None,
                last_scanned_pair: None,
                active_build: None,
                last_tick: Instant::now(),
                #[cfg(test)]
                build_batch_observer: None,
                #[cfg(test)]
                build_range_calls: Arc::new(AtomicU64::new(0)),
            };
            let mut interval = tokio::time::interval(INGRESS_PROOF_SWEEP_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            if shutdown_requested(&service.shutdown, &shutdown_watch_rx) {
                service.finish_shutdown().await;
                shutdown_watcher.abort();
                return;
            }
            loop {
                tokio::select! {
                    changed = shutdown_watch_rx.changed() => {
                        if changed.is_err() || *shutdown_watch_rx.borrow() {
                            service.shutdown.store(true, Ordering::Release);
                        }
                    }
                    _ = interval.tick() => service.tick().await,
                }
                if service.shutdown.load(Ordering::Acquire) {
                    service.finish_shutdown().await;
                    break;
                }
            }
            shutdown_watcher.abort();
        });
        TokioServiceHandle {
            name: "ingress_proof_sweep_service".to_string(),
            handle,
            shutdown_signal: shutdown_tx,
        }
    }

    async fn finish_shutdown(&mut self) {
        if let Some(active) = self.active_build.take() {
            match active.handle.await {
                Ok(Ok(_)) => {}
                Ok(Err(error)) => {
                    debug!(
                        proof.tx_id = ?active.tx_id,
                        proof.data_commitment = ?active.data_commitment,
                        ?error,
                        "Active large ingress-proof build stopped during shutdown"
                    );
                }
                Err(error) => {
                    warn!(
                        proof.tx_id = ?active.tx_id,
                        proof.data_commitment = ?active.data_commitment,
                        ?error,
                        "Active large ingress-proof worker failed during shutdown"
                    );
                }
            }
        }
        self.persist_cursor().await;
    }

    async fn reap_finished_active_build(&mut self, stats: Option<&mut SweepStats>) {
        if !self
            .active_build
            .as_ref()
            .is_some_and(|active| active.handle.is_finished())
        {
            return;
        }
        let active = self.active_build.take().expect("active build exists");
        let mut active_stalled = false;
        match active.handle.await {
            Ok(Ok(result)) => {
                if matches!(
                    result.disposition,
                    BuildDisposition::Stored(
                        StoreOutcome::RejectedOverLimit | StoreOutcome::DroppedAsDuplicate
                    )
                ) {
                    active_stalled = true;
                }
                if let Some(stats) = stats {
                    stats.large_completed = 1;
                    stats.body_chunks += result.body_chunks;
                    classify_build_disposition(result.disposition, stats);
                }
            }
            Ok(Err(error)) => {
                if self.shutdown.load(Ordering::Acquire) {
                    if let Some(stats) = stats {
                        stats.large_aborted = 1;
                    }
                } else {
                    active_stalled = true;
                    if let Some(stats) = stats {
                        stats.failed = 1;
                        warn!(
                            proof.tx_id = ?active.tx_id,
                            proof.data_commitment = ?active.data_commitment,
                            ?error,
                            "Large ingress-proof build failed"
                        );
                    } else {
                        debug!(
                            proof.tx_id = ?active.tx_id,
                            proof.data_commitment = ?active.data_commitment,
                            ?error,
                            "Large ingress-proof build ended while unstaked"
                        );
                    }
                }
            }
            Err(error) => {
                if self.shutdown.load(Ordering::Acquire) {
                    if let Some(stats) = stats {
                        stats.large_aborted = 1;
                    }
                } else {
                    active_stalled = true;
                    if let Some(stats) = stats {
                        stats.failed = 1;
                        warn!(
                            proof.tx_id = ?active.tx_id,
                            proof.data_commitment = ?active.data_commitment,
                            ?error,
                            "Large ingress-proof worker stopped"
                        );
                    } else {
                        warn!(
                            proof.tx_id = ?active.tx_id,
                            proof.data_commitment = ?active.data_commitment,
                            ?error,
                            "Large ingress-proof worker stopped while unstaked"
                        );
                    }
                }
            }
        }
        if active_stalled
            && let Some((candidate_pair, candidate_run)) = active.next_large_candidate
            && self.deferred_large_build_cursor.is_none()
        {
            self.deferred_large_build_cursor = Some(candidate_pair);
            self.deferred_large_build_run = Some(candidate_run);
        }
    }

    async fn tick(&mut self) {
        let started = Instant::now();
        let local_address = self.config.irys_signer().address();
        let staked = self
            .block_tree
            .read()
            .canonical_epoch_snapshot()
            .is_staked(local_address);
        if !staked {
            self.reap_finished_active_build(None).await;
            return;
        }

        let mut stats = SweepStats::default();
        self.reap_finished_active_build(Some(&mut stats)).await;

        if self.shutdown.load(Ordering::Acquire) {
            self.finish_tick(stats, 0, started).await;
            return;
        }

        let (latest_hash, latest_height, latest_timestamp, snapshot) = {
            let tree = self.block_tree.read();
            let latest = tree.get_latest_canonical_entry();
            (
                latest.block_hash(),
                latest.height(),
                latest.header().timestamp.to_secs(),
                tree.canonical_epoch_snapshot(),
            )
        };
        let db = self.db.clone();
        let chunk_size = self.config.consensus.chunk_size;
        let max_cache_size_bytes = self.config.node_config.cache.max_cache_size_bytes;
        let (cached_commitments, at_capacity) = match self
            .runtime
            .spawn_blocking(move || {
                db.view_cache_eyre(|tx| {
                    let (_, bytes) = get_cache_size::<CachedChunks, _>(tx.inner(), chunk_size)?;
                    Ok((
                        u64::try_from(tx.entries::<CachedDataRoots>()?)?,
                        bytes >= max_cache_size_bytes,
                    ))
                })
            })
            .await
        {
            Ok(Ok(value)) => value,
            Ok(Err(error)) => {
                stats.failed += 1;
                warn!(?error, "Ingress-proof sweep could not read cache size");
                stats.record(0, self.active_remaining(), self.last_tick.elapsed());
                return;
            }
            Err(error) => {
                stats.failed += 1;
                warn!(?error, "Cache-size worker stopped");
                stats.record(0, self.active_remaining(), self.last_tick.elapsed());
                return;
            }
        };

        let mut budget = TickBudget::new();
        let db = self.db.clone();
        let cursor = self.cursor;
        let page = match self
            .runtime
            .spawn_blocking(move || {
                page_sweep_work(
                    &db,
                    cursor,
                    MAX_INGRESS_PROOF_SWEEP_CHECKS_PER_TICK,
                    MAX_INGRESS_PROOF_SWEEP_TXIDS_PER_TICK,
                )
            })
            .await
        {
            Ok(Ok(page)) => page,
            Ok(Err(error)) => {
                stats.failed += 1;
                warn!(?error, "Ingress-proof sweep paging failed");
                self.finish_tick(stats, cached_commitments, started).await;
                return;
            }
            Err(error) => {
                stats.failed += 1;
                warn!(?error, "Ingress-proof paging worker stopped");
                self.finish_tick(stats, cached_commitments, started).await;
                return;
            }
        };
        stats.commitments_paged = page.commitments_paged;
        let placements = match self
            .resolve_tick_placements(
                &page.units,
                latest_hash,
                latest_height,
                Arc::clone(&snapshot),
            )
            .await
        {
            Ok(placements) => placements,
            Err(error) => {
                stats.failed += 1;
                warn!(?error, "Ingress-proof placement resolution failed");
                self.finish_tick(stats, cached_commitments, started).await;
                return;
            }
        };
        let mut tick_build_stalled = false;
        for (index, unit) in page.units.iter().enumerate() {
            if self.shutdown.load(Ordering::Acquire)
                || (budget.reanchors_left == 0 && budget.new_builds_left == 0)
            {
                break;
            }
            let pair = (unit.data_commitment, unit.tx_id);
            let mut preferred_run = None;
            if let Some(target) = self.deferred_build_cursor
                && cyclic_step_reaches(self.last_scanned_pair, pair, target)
            {
                self.deferred_build_cursor = None;
                let saved_run = self.deferred_build_run.take();
                if pair == target {
                    preferred_run = saved_run;
                }
            }
            let mut preferred_large_run = None;
            if let Some(target) = self.deferred_large_build_cursor
                && cyclic_step_reaches(self.last_scanned_pair, pair, target)
            {
                if pair != target {
                    self.deferred_large_build_cursor = None;
                    self.deferred_large_build_run = None;
                } else if budget.new_builds_left > 0 && self.active_build.is_none() {
                    self.deferred_large_build_cursor = None;
                    preferred_large_run = self.deferred_large_build_run.take();
                }
            }
            let deferral = TxDeferral {
                new_builds_deferred: self.deferred_build_cursor.is_some(),
                large_builds_deferred: self.deferred_large_build_cursor.is_some(),
                preferred_run,
                preferred_large_run,
            };
            stats.checked += 1;
            let tx_placements = placements.get(&unit.tx_id).map_or(&[][..], Vec::as_slice);
            let result = self
                .process_tx(
                    unit.tx_id,
                    unit.data_commitment,
                    &unit.cached,
                    tx_placements,
                    latest_hash,
                    latest_height,
                    latest_timestamp,
                    &snapshot,
                    at_capacity,
                    &mut budget,
                    deferral,
                    &mut stats,
                )
                .await;
            if result.stop_tick {
                self.advance_cursor(pair);
                break;
            }
            if tick_build_stalled && result.build_budget_skipped {
                if self.deferred_build_cursor.is_none() {
                    self.deferred_build_cursor = Some(pair);
                    self.deferred_build_run = None;
                }
            } else if result.build_stalled
                && let Some(run) = result.post_stall_skipped_run
                && self.deferred_build_cursor.is_none()
            {
                self.deferred_build_cursor = Some(pair);
                self.deferred_build_run = Some(run);
            }
            if result.build_stalled {
                tick_build_stalled = true;
            }
            self.last_scanned_pair = Some(pair);
            let next = page
                .units
                .get(index + 1)
                .map(|next| (next.data_commitment, next.tx_id))
                .or(page.after_last);
            if next.is_some_and(|next| next <= pair) {
                stats.wraps += 1;
            }
            self.set_cursor(next);
        }
        if page.units.is_empty() {
            if page.commitments_paged == 0 {
                self.deferred_build_cursor = None;
                self.deferred_build_run = None;
                self.deferred_large_build_cursor = None;
                self.deferred_large_build_run = None;
                self.last_scanned_pair = None;
            }
            self.set_cursor(page.after_last);
        }
        self.finish_tick(stats, cached_commitments, started).await;
    }

    async fn resolve_tick_placements(
        &self,
        units: &[SweepWorkUnit],
        latest_hash: H256,
        latest_height: u64,
        snapshot: Arc<EpochSnapshot>,
    ) -> eyre::Result<BTreeMap<H256, Vec<(u64, u32)>>> {
        let tx_sizes = units
            .iter()
            .map(|unit| (unit.tx_id, unit.cached.data_size))
            .collect::<BTreeMap<_, _>>();
        let txids = tx_sizes.keys().copied().collect::<Vec<_>>();
        let config = self.config.clone();
        let block_tree = self.block_tree.clone();
        let db = self.db.clone();
        self.runtime
            .spawn_blocking(move || {
                let promoted =
                    crate::block_producer::ledger_expiry::resolve_promotion_heights_on_branch(
                        &txids,
                        latest_hash,
                        latest_height.saturating_add(1),
                        &config,
                        &block_tree,
                        &db,
                    )?;
                let starts = crate::tx_inclusion::submit_start_offsets_on_branch(
                    &txids,
                    latest_hash,
                    &[],
                    &block_tree,
                    &db,
                    &config,
                )?;
                let mut placements = BTreeMap::new();
                for tx_id in txids {
                    if promoted.contains_key(&tx_id) {
                        continue;
                    }
                    let (Some(&submit_start), Some(&data_size)) =
                        (starts.get(&tx_id), tx_sizes.get(&tx_id))
                    else {
                        continue;
                    };
                    let chunk_count = config.data_tree_geometry().chunk_count(data_size)?;
                    let all_slots_live = crate::ingress_proof_coverage::touched_slot_ranges(
                        submit_start,
                        chunk_count,
                        snapshot.partition_chunks(),
                    )
                    .into_iter()
                    .all(|slot_range| {
                        usize::try_from(slot_range.slot_index)
                            .ok()
                            .and_then(|index| {
                                snapshot.ledgers[irys_types::DataLedger::Submit]
                                    .get_slots()
                                    .get(index)
                            })
                            .is_none_or(|slot| !slot.is_expired)
                    });
                    if all_slots_live {
                        placements.insert(tx_id, vec![(submit_start, chunk_count)]);
                    }
                }
                Ok(placements)
            })
            .await?
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the sweep passes one bounded tick context into each commitment"
    )]
    async fn process_tx(
        &mut self,
        tx_id: H256,
        data_commitment: DataCommitment,
        cached: &irys_database::db_cache::CachedDataRoot,
        placements: &[(u64, u32)],
        latest_hash: H256,
        latest_height: u64,
        latest_timestamp: irys_types::UnixTimestamp,
        snapshot: &EpochSnapshot,
        at_capacity: bool,
        budget: &mut TickBudget,
        deferral: TxDeferral,
        stats: &mut SweepStats,
    ) -> ProcessResult {
        if placements.is_empty() {
            stats.skipped += 1;
            return ProcessResult::default();
        }
        let local_address = self.config.irys_signer().address();
        let chunk_count = match self
            .config
            .data_tree_geometry()
            .chunk_count(cached.data_size)
        {
            Ok(count) => count,
            Err(error) => {
                stats.failed += 1;
                warn!(
                    ?data_commitment,
                    ?error,
                    "Invalid cached ingress-proof geometry"
                );
                return ProcessResult::default();
            }
        };
        let expiry = u64::from(
            self.config
                .consensus
                .mempool
                .ingress_proof_anchor_expiry_depth,
        );
        let margin = expiry / 2;
        let minimum = crate::tx_selector::helpers::min_ingress_proof_anchor_height(
            latest_height.saturating_add(1),
            &self.config,
        );
        let db = self.db.clone();
        let block_tree = self.block_tree.clone();
        let block_index = self.block_index.clone();
        let own = match self
            .runtime
            .spawn_blocking(move || {
                classify_own_proofs(
                    &db,
                    &block_tree,
                    &block_index,
                    tx_id,
                    local_address,
                    minimum,
                    latest_height,
                    margin,
                )
            })
            .await
        {
            Ok(Ok(proofs)) => proofs,
            Ok(Err(error)) => {
                stats.failed += 1;
                warn!(
                    ?data_commitment,
                    ?error,
                    "Failed to load local ingress proofs"
                );
                return ProcessResult::default();
            }
            Err(error) => {
                stats.failed += 1;
                warn!(?data_commitment, ?error, "Local proof worker stopped");
                return ProcessResult::default();
            }
        };
        if own
            .fresh
            .iter()
            .any(|proof| proof.chunk_start == 0 && proof.chunk_end >= chunk_count)
        {
            stats.skipped += 1;
            return ProcessResult::default();
        }

        let can_reanchor =
            budget.reanchors_left > 0 && (!own.live_stale.is_empty() || !own.dead.is_empty());
        let build_budget_allows =
            budget.can_run_new_build_for_tx(chunk_count, self.active_build.is_some());
        let can_preferred_large = deferral.preferred_large_run.is_some()
            && self.active_build.is_none()
            && budget.new_builds_left > 0;
        let can_new_build = can_preferred_large
            || (!deferral.new_builds_deferred
                && budget.can_run_new_build_for_tx(
                    chunk_count,
                    self.active_build.is_some() || deferral.large_builds_deferred,
                ));
        if !can_reanchor && !can_new_build {
            if !deferral.new_builds_deferred
                && !deferral.large_builds_deferred
                && budget.reanchors_left == 0
                && !budget.can_run_any_new_build(self.active_build.is_some())
            {
                return ProcessResult {
                    stop_tick: true,
                    ..ProcessResult::default()
                };
            }
            stats.skipped += 1;
            return ProcessResult {
                build_budget_skipped: !deferral.new_builds_deferred && !build_budget_allows,
                ..ProcessResult::default()
            };
        }

        let modules = live_submit_modules(&self.modules, snapshot);
        let scan_modules = modules.clone();
        let scan_placements = placements.to_vec();
        let scan_shutdown = Arc::clone(&self.shutdown);
        let mut intervals = match self
            .runtime
            .spawn_blocking(move || {
                live_submit_module_intervals(
                    &scan_modules,
                    data_commitment,
                    &scan_placements,
                    0,
                    chunk_count,
                    Some(&scan_shutdown),
                )
            })
            .await
        {
            Ok(Ok(intervals)) => intervals,
            Ok(Err(error)) => {
                if !self.shutdown.load(Ordering::Acquire) {
                    stats.failed += 1;
                    warn!(
                        ?data_commitment,
                        ?error,
                        "Failed to read persisted ingress-proof ranges"
                    );
                }
                return ProcessResult {
                    stop_tick: self.shutdown.load(Ordering::Acquire),
                    ..ProcessResult::default()
                };
            }
            Err(error) => {
                stats.failed += 1;
                warn!(?data_commitment, ?error, "Persisted-range worker stopped");
                return ProcessResult::default();
            }
        };
        let include_cache = if !at_capacity {
            true
        } else {
            let db = self.db.clone();
            let modules = self.modules.clone();
            let shutdown = Arc::clone(&self.shutdown);
            match self
                .runtime
                .spawn_blocking(move || {
                    cached_body_still_unpersisted(&db, &modules, data_commitment, &shutdown)
                })
                .await
            {
                Ok(Ok(value)) => value,
                Ok(Err(error)) => {
                    if self.shutdown.load(Ordering::Acquire) {
                        return ProcessResult {
                            stop_tick: true,
                            ..ProcessResult::default()
                        };
                    }
                    stats.failed += 1;
                    warn!(
                        ?data_commitment,
                        ?error,
                        "Failed to classify cached proof bodies"
                    );
                    return ProcessResult::default();
                }
                Err(error) => {
                    if self.shutdown.load(Ordering::Acquire) {
                        return ProcessResult {
                            stop_tick: true,
                            ..ProcessResult::default()
                        };
                    }
                    stats.failed += 1;
                    warn!(?data_commitment, ?error, "Cached-body worker stopped");
                    return ProcessResult::default();
                }
            }
        };
        let cache_runs = if include_cache {
            let db = self.db.clone();
            let shutdown = Arc::clone(&self.shutdown);
            match self
                .runtime
                .spawn_blocking(move || {
                    cached_leaf_runs(&db, data_commitment, local_address, chunk_count, &shutdown)
                })
                .await
            {
                Ok(Ok(runs)) => {
                    intervals.extend(runs.iter().copied());
                    runs
                }
                Ok(Err(error)) => {
                    if self.shutdown.load(Ordering::Acquire) {
                        return ProcessResult {
                            stop_tick: true,
                            ..ProcessResult::default()
                        };
                    }
                    stats.failed += 1;
                    warn!(
                        ?data_commitment,
                        ?error,
                        "Failed to read cached ingress chunk roots"
                    );
                    return ProcessResult::default();
                }
                Err(error) => {
                    stats.failed += 1;
                    warn!(?data_commitment, ?error, "Cached-leaf worker stopped");
                    return ProcessResult::default();
                }
            }
        } else {
            Vec::new()
        };
        let mut runs = merge_half_open(intervals);
        let assigned = assigned_slot_ranges_to_prove(
            &self.config,
            latest_timestamp,
            snapshot,
            local_address,
            placements,
        );
        runs.sort_by_key(|&(start, end)| {
            let contains_assigned = assigned
                .iter()
                .any(|range| start <= range.chunk_start && end >= range.chunk_end);
            (
                std::cmp::Reverse(contains_assigned),
                std::cmp::Reverse(end - start),
                start,
            )
        });
        runs.truncate(usize::from(
            irys_types::MAX_STORED_INGRESS_PROOFS_PER_SIGNER,
        ));
        let preferred_run_idx = deferral
            .preferred_run
            .and_then(|target| runs.iter().position(|&run| run == target));
        let mut active_large_run_idx = self
            .active_build
            .as_ref()
            .filter(|active| (active.data_commitment, active.tx_id) == (data_commitment, tx_id))
            .and_then(|active| {
                runs.iter()
                    .position(|&run| run == (active.chunk_start, active.chunk_end))
            });
        let mut indexed_runs: Vec<(usize, (u32, u32))> = runs.into_iter().enumerate().collect();
        if let Some(target) = deferral.preferred_run.or(deferral.preferred_large_run)
            && let Some(pos) = indexed_runs.iter().position(|&(_, run)| run == target)
        {
            indexed_runs.rotate_left(pos);
        }
        if let Some(target) = deferral.preferred_large_run
            && let Some(pos) = indexed_runs.iter().position(|&(_, run)| run == target)
            && pos > 0
        {
            let item = indexed_runs.remove(pos);
            indexed_runs.insert(0, item);
        }

        let mut build_budget_skipped = false;
        let mut build_stalled = false;
        let mut post_stall_skipped_run = None;
        for (base_idx, (start, end)) in indexed_runs {
            if self.shutdown.load(Ordering::Acquire) {
                return ProcessResult {
                    stop_tick: true,
                    build_budget_skipped,
                    build_stalled,
                    post_stall_skipped_run,
                };
            }
            if budget.reanchors_left == 0 && budget.new_builds_left == 0 {
                return ProcessResult {
                    stop_tick: true,
                    build_budget_skipped,
                    build_stalled,
                    post_stall_skipped_run,
                };
            }
            if own
                .fresh
                .iter()
                .any(|proof| proof.chunk_start <= start && proof.chunk_end >= end)
            {
                stats.skipped += 1;
                continue;
            }
            if own.fresh.iter().chain(&own.live_stale).any(|proof| {
                proof.chunk_start < end
                    && start < proof.chunk_end
                    && !(start <= proof.chunk_start && end >= proof.chunk_end)
            }) {
                stats.duplicate += 1;
                continue;
            }
            if let Some(proof) = own
                .live_stale
                .iter()
                .chain(&own.dead)
                .find(|proof| proof.chunk_start == start && proof.chunk_end == end)
            {
                if budget.reanchors_left == 0 {
                    stats.skipped += 1;
                    continue;
                }
                let block_tree = self.block_tree.clone();
                let block_index = self.block_index.clone();
                let db = self.db.clone();
                let config = self.config.clone();
                let proof = proof.clone();
                let gossip = self.gossip.clone();
                let generation_state = self.generation_state.clone();
                let storage_modules = self.modules.clone();
                match self
                    .runtime
                    .spawn_blocking(move || {
                        reanchor_and_store_held_ingress_proof(
                            &block_tree,
                            &block_index,
                            &db,
                            &config,
                            &storage_modules,
                            &proof,
                            &gossip,
                            &generation_state,
                        )
                    })
                    .await
                {
                    Ok(Ok(Some((proof, outcome)))) => {
                        budget.reanchors_left -= 1;
                        match outcome {
                            StoreOutcome::Stored | StoreOutcome::Replaced => {
                                stats.reanchored += 1;
                            }
                            StoreOutcome::DroppedAsDuplicate => stats.duplicate += 1,
                            StoreOutcome::RejectedOverLimit => stats.over_limit += 1,
                        }
                        if matches!(outcome, StoreOutcome::Stored | StoreOutcome::Replaced) {
                            info!(
                                ?data_commitment,
                                proof.chunk_start, proof.chunk_end, "Reanchored held ingress proof"
                            );
                        }
                    }
                    Ok(Ok(None)) => stats.skipped += 1,
                    Ok(Err(IngressProofGenerationError::MigratedAnchorTooOld { .. })) => {
                        // The same index lag applies to every later tx in this tick.
                        stats.skipped += 1;
                        return ProcessResult {
                            stop_tick: true,
                            build_budget_skipped,
                            build_stalled,
                            post_stall_skipped_run,
                        };
                    }
                    Ok(Err(IngressProofGenerationError::NodeNotStaked)) => {
                        stats.skipped += 1;
                    }
                    Ok(Err(error)) if error.is_benign() => stats.lease_deferred += 1,
                    Ok(Err(error)) => {
                        stats.failed += 1;
                        warn!(
                            ?data_commitment,
                            ?error,
                            "Failed to reanchor held ingress proof"
                        );
                    }
                    Err(error) => {
                        stats.failed += 1;
                        warn!(?data_commitment, ?error, "Reanchor worker stopped");
                    }
                }
                continue;
            }
            let is_preferred_large_run = deferral.preferred_large_run == Some((start, end));
            if deferral.new_builds_deferred && !is_preferred_large_run {
                stats.skipped += 1;
                continue;
            }
            let body_chunks = (end - start).saturating_sub(covered_len(start, end, &cache_runs));
            let large = end - start > MAX_INGRESS_PROOF_SWEEP_LEAF_HASHES_PER_TICK
                || body_chunks > MAX_INGRESS_PROOF_SWEEP_BODY_CHUNKS_PER_TICK;
            if deferral.new_builds_deferred && !large {
                stats.skipped += 1;
                continue;
            }
            if budget.new_builds_left == 0 {
                build_budget_skipped = true;
                if build_stalled && preferred_run_idx.is_none_or(|idx| base_idx > idx) {
                    post_stall_skipped_run.get_or_insert((start, end));
                }
                stats.skipped += 1;
                continue;
            }
            if !large
                && (end - start > budget.leaf_hashes_left || body_chunks > budget.body_chunks_left)
            {
                if budget.reanchors_left == 0 && end - start > budget.leaf_hashes_left {
                    return ProcessResult {
                        stop_tick: true,
                        build_budget_skipped: true,
                        build_stalled,
                        post_stall_skipped_run,
                    };
                }
                build_budget_skipped = true;
                if build_stalled && preferred_run_idx.is_none_or(|idx| base_idx > idx) {
                    post_stall_skipped_run.get_or_insert((start, end));
                }
                stats.skipped += 1;
                continue;
            }
            if large {
                if let Some(active) = self.active_build.as_mut() {
                    let same_tx =
                        (active.data_commitment, active.tx_id) == (data_commitment, tx_id);
                    let same_range =
                        same_tx && (active.chunk_start, active.chunk_end) == (start, end);
                    let eligible_candidate = !same_range
                        && (!same_tx || active_large_run_idx.is_none_or(|idx| base_idx > idx));
                    if eligible_candidate {
                        active
                            .next_large_candidate
                            .get_or_insert(((data_commitment, tx_id), (start, end)));
                    }
                    stats.skipped += 1;
                    continue;
                }
                if deferral.large_builds_deferred {
                    stats.skipped += 1;
                    continue;
                }
            }
            let Some(lease) = self
                .generation_state
                .try_acquire(tx_id, data_commitment, start, end)
            else {
                stats.lease_deferred += 1;
                continue;
            };
            let build = BuildRequest {
                db: self.db.clone(),
                block_tree: self.block_tree.clone(),
                block_index: self.block_index.clone(),
                config: self.config.clone(),
                gossip: self.gossip.clone(),
                modules: modules.clone(),
                module_guard: self.modules.clone(),
                placements: placements.to_vec(),
                resolved_tip_hash: latest_hash,
                resolved_tip_height: latest_height,
                tx_id,
                data_commitment,
                data_root: cached.data_root,
                data_size: cached.data_size,
                chunk_start: start,
                chunk_end: end,
                shutdown: Arc::clone(&self.shutdown),
                remaining: Arc::new(AtomicU64::new(u64::from(end - start))),
                lease: Some(lease),
                #[cfg(test)]
                batch_observer: self.build_batch_observer.clone(),
                #[cfg(test)]
                build_range_calls: Arc::clone(&self.build_range_calls),
            };
            let build = match self
                .runtime
                .spawn_blocking(move || {
                    let fresh = fresh_covering_proof(&build)?;
                    Ok::<_, eyre::Report>((build, fresh))
                })
                .await
            {
                Ok(Ok((build, false))) => build,
                Ok(Ok((_build, true))) => {
                    stats.skipped += 1;
                    continue;
                }
                Ok(Err(error)) => {
                    stats.failed += 1;
                    warn!(?data_commitment, ?error, "Fresh-proof recheck failed");
                    continue;
                }
                Err(error) => {
                    stats.failed += 1;
                    warn!(?data_commitment, ?error, "Fresh-proof worker stopped");
                    continue;
                }
            };
            if large {
                let remaining = Arc::clone(&build.remaining);
                let handle = self.runtime.spawn_blocking(move || build_range(build));
                self.active_build = Some(ActiveBuild {
                    tx_id,
                    data_commitment,
                    chunk_start: start,
                    chunk_end: end,
                    next_large_candidate: None,
                    remaining,
                    handle,
                });
                active_large_run_idx = Some(base_idx);
                budget.new_builds_left -= 1;
                stats.large_started += 1;
                continue;
            }
            match self
                .runtime
                .spawn_blocking(move || build_range(build))
                .await
            {
                Ok(Ok(result)) => match result.disposition {
                    BuildDisposition::SkippedFresh => {
                        stats.skipped += 1;
                    }
                    BuildDisposition::SkippedAnchorLag => {
                        // The same index lag applies to every later tx in this tick.
                        stats.skipped += 1;
                        return ProcessResult {
                            stop_tick: true,
                            build_budget_skipped,
                            build_stalled,
                            post_stall_skipped_run,
                        };
                    }
                    BuildDisposition::Stored(outcome) => {
                        budget.new_builds_left -= 1;
                        budget.leaf_hashes_left -= end - start;
                        budget.body_chunks_left = budget
                            .body_chunks_left
                            .saturating_sub(u32::try_from(result.body_chunks).unwrap_or(u32::MAX));
                        stats.body_chunks += result.body_chunks;
                        if matches!(
                            outcome,
                            StoreOutcome::RejectedOverLimit | StoreOutcome::DroppedAsDuplicate
                        ) {
                            build_stalled = true;
                        }
                        classify_store_outcome(outcome, stats);
                    }
                },
                Ok(Err(error)) => {
                    if self.shutdown.load(Ordering::Acquire) {
                        return ProcessResult {
                            stop_tick: true,
                            build_budget_skipped,
                            build_stalled,
                            post_stall_skipped_run,
                        };
                    }
                    budget.new_builds_left = budget.new_builds_left.saturating_sub(1);
                    budget.leaf_hashes_left = budget.leaf_hashes_left.saturating_sub(end - start);
                    budget.body_chunks_left = budget.body_chunks_left.saturating_sub(body_chunks);
                    build_stalled = true;
                    stats.failed += 1;
                    warn!(?data_commitment, ?error, "Ingress-proof build failed");
                }
                Err(error) => {
                    if self.shutdown.load(Ordering::Acquire) {
                        return ProcessResult {
                            stop_tick: true,
                            build_budget_skipped,
                            build_stalled,
                            post_stall_skipped_run,
                        };
                    }
                    budget.new_builds_left = budget.new_builds_left.saturating_sub(1);
                    budget.leaf_hashes_left = budget.leaf_hashes_left.saturating_sub(end - start);
                    budget.body_chunks_left = budget.body_chunks_left.saturating_sub(body_chunks);
                    build_stalled = true;
                    stats.failed += 1;
                    warn!(
                        ?data_commitment,
                        ?error,
                        "Ingress-proof build worker stopped"
                    );
                }
            }
        }
        ProcessResult {
            stop_tick: false,
            build_budget_skipped,
            build_stalled,
            post_stall_skipped_run,
        }
    }

    #[cfg(test)]
    #[expect(clippy::too_many_arguments)]
    async fn process_commitment(
        &mut self,
        data_commitment: DataCommitment,
        cached: &irys_database::db_cache::CachedDataRoot,
        placements: &[(u64, u32)],
        latest_height: u64,
        latest_timestamp: irys_types::UnixTimestamp,
        snapshot: &EpochSnapshot,
        at_capacity: bool,
        budget: &mut TickBudget,
        stats: &mut SweepStats,
    ) -> ProcessResult {
        let tx_id = cached
            .txid_set
            .iter()
            .copied()
            .min()
            .unwrap_or(data_commitment.0);
        let latest_hash = self
            .block_tree
            .read()
            .get_latest_canonical_entry()
            .block_hash();
        self.process_tx(
            tx_id,
            data_commitment,
            cached,
            placements,
            latest_hash,
            latest_height,
            latest_timestamp,
            snapshot,
            at_capacity,
            budget,
            TxDeferral::default(),
            stats,
        )
        .await
    }

    fn advance_cursor(&mut self, pair: (DataCommitment, H256)) {
        self.set_cursor(Some(pair));
    }

    fn set_cursor(&mut self, cursor: Option<(DataCommitment, H256)>) {
        if self.cursor == cursor {
            return;
        }
        self.cursor = cursor;
        self.cursor_dirty = true;
    }

    fn active_remaining(&self) -> u64 {
        self.active_build
            .as_ref()
            .map_or(0, |active| active.remaining.load(Ordering::Acquire))
    }

    async fn finish_tick(&mut self, stats: SweepStats, cached: u64, started: Instant) {
        let elapsed = started.elapsed();
        self.persist_cursor().await;
        stats.record(cached, self.active_remaining(), self.last_tick.elapsed());
        self.last_tick = Instant::now();
        if stats.stored + stats.reanchored + stats.failed > 0 {
            info!(
                sweep.checked = stats.checked,
                sweep.stored = stats.stored,
                sweep.reanchored = stats.reanchored,
                sweep.failed = stats.failed,
                ?elapsed,
                "Ingress-proof sweep tick complete"
            );
        } else {
            debug!(
                sweep.checked = stats.checked,
                ?elapsed,
                "Ingress-proof sweep tick idle"
            );
        }
    }

    async fn persist_cursor(&mut self) {
        if !self.cursor_dirty {
            return;
        }
        let db = self.db.clone();
        let cursor = self.cursor;
        let result = self
            .runtime
            .spawn_blocking(move || {
                db.update_cache_eyre(|tx| {
                    if let Some(cursor) = cursor {
                        let mut bytes = Vec::with_capacity(64);
                        bytes.extend_from_slice(cursor.0.0.0.as_slice());
                        bytes.extend_from_slice(cursor.1.0.as_slice());
                        tx.put::<CacheMetadata>(MetadataKey::IngressProofSweepCursor, bytes)?;
                    } else {
                        tx.delete::<CacheMetadata>(MetadataKey::IngressProofSweepCursor, None)?;
                    }
                    Ok(())
                })
            })
            .await;
        match result {
            Ok(Ok(())) => self.cursor_dirty = false,
            Ok(Err(error)) => warn!(?error, "Failed to persist ingress-proof sweep cursor"),
            Err(error) => warn!(?error, "Ingress-proof cursor worker stopped"),
        }
    }
}

impl Drop for IngressProofSweepService {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
    }
}

struct SweepWorkUnit {
    data_commitment: DataCommitment,
    tx_id: H256,
    cached: irys_database::db_cache::CachedDataRoot,
}

struct SweepWorkPage {
    units: Vec<SweepWorkUnit>,
    after_last: Option<(DataCommitment, H256)>,
    commitments_paged: u64,
}

#[derive(Default)]
struct OwnProofs {
    fresh: Vec<IngressProof>,
    live_stale: Vec<IngressProof>,
    dead: Vec<IngressProof>,
}

/// Height a same-range re-anchor would sign.
/// The canonical tip when the block index is empty or unreadable.
fn reanchor_signing_height(block_index: &BlockIndexReadGuard, tip_height: u64) -> u64 {
    match block_index.read().try_latest_item() {
        Ok(Some((height, _item))) => height,
        Ok(None) | Err(_) => tip_height,
    }
}

fn classify_own_proofs(
    db: &DatabaseProvider,
    block_tree: &BlockTreeReadGuard,
    block_index: &BlockIndexReadGuard,
    tx_id: H256,
    local_address: irys_types::IrysAddress,
    minimum: u64,
    tip_height: u64,
    margin: u64,
) -> eyre::Result<OwnProofs> {
    let proofs = db.view_cache_eyre(|tx| ingress_proofs_by_tx_signer(tx, tx_id, local_address))?;
    // `minimum` is the canonical expiry floor. Freshness uses the signing height.
    let signing_height = reanchor_signing_height(block_index, tip_height);
    let mut classified = OwnProofs::default();
    for compact in proofs {
        match crate::anchor_validation::get_anchor_height(
            block_tree,
            db,
            compact.proof.anchor,
            true,
        )? {
            Some(height)
                if height >= minimum && signing_height <= height.saturating_add(margin) =>
            {
                classified.fresh.push(compact.proof.clone());
            }
            Some(height) if height >= minimum => {
                classified.live_stale.push(compact.proof.clone());
            }
            Some(_) | None => classified.dead.push(compact.proof.clone()),
        }
    }
    Ok(classified)
}

fn read_cursor(db: &DatabaseProvider) -> eyre::Result<Option<(DataCommitment, H256)>> {
    db.view_cache_eyre(|tx| {
        let Some(bytes) = tx.get::<CacheMetadata>(MetadataKey::IngressProofSweepCursor)? else {
            return Ok(None);
        };
        let Ok(bytes) = <[u8; 64]>::try_from(bytes.as_slice()) else {
            return Ok(None);
        };
        Ok(Some((
            DataCommitment(H256::from_slice(&bytes[..32])),
            H256::from_slice(&bytes[32..]),
        )))
    })
}

fn shutdown_requested(
    shutdown: &AtomicBool,
    shutdown_watch: &tokio::sync::watch::Receiver<bool>,
) -> bool {
    shutdown.load(Ordering::Acquire) || *shutdown_watch.borrow()
}

fn cyclic_step_reaches(
    prev: Option<(DataCommitment, H256)>,
    pair: (DataCommitment, H256),
    target: (DataCommitment, H256),
) -> bool {
    if pair == target {
        return true;
    }
    let Some(prev) = prev else {
        return false;
    };
    if prev < pair {
        prev < target && target <= pair
    } else {
        // Wrap crossing (pair < prev) or single-entry wrap (pair == prev).
        target > prev || target <= pair
    }
}

fn page_sweep_work(
    db: &DatabaseProvider,
    next: Option<(DataCommitment, H256)>,
    commitment_limit: usize,
    tx_limit: usize,
) -> eyre::Result<SweepWorkPage> {
    db.view_cache_eyre(|tx| {
        let mut cursor = tx.cursor_read::<CachedDataRoots>()?;
        let mut walker = cursor.walk(next.map(|pair| pair.0))?;
        let mut units = Vec::new();
        let mut commitments_paged = 0_usize;
        let mut wrapped = false;
        let mut after_limit = None;
        let mut last_scanned = None;
        let mut wrap_next_tick = false;
        'scan: loop {
            while let Some((key, value)) = walker.next().transpose()? {
                if commitments_paged >= commitment_limit {
                    let mut tx_ids = value.txid_set;
                    tx_ids.sort_unstable();
                    tx_ids.dedup();
                    let empty = tx_ids.is_empty();
                    after_limit = tx_ids.into_iter().find_map(|tx_id| {
                        let pair = (key, tx_id);
                        (!next.is_some_and(|next| {
                            (!wrapped && pair < next) || (wrapped && pair >= next)
                        }))
                        .then_some(pair)
                    });
                    if after_limit.is_none()
                        && empty
                        && !next.is_some_and(|start| wrapped && key >= start.0)
                    {
                        after_limit = Some((key, H256::repeat_byte(0xff)));
                    }
                    break 'scan;
                }
                commitments_paged += 1;
                last_scanned = Some(key);
                let mut tx_ids = value.txid_set.clone();
                tx_ids.sort_unstable();
                tx_ids.dedup();
                for tx_id in tx_ids {
                    let pair = (key, tx_id);
                    if next
                        .is_some_and(|next| (!wrapped && pair < next) || (wrapped && pair >= next))
                    {
                        continue;
                    }
                    units.push(SweepWorkUnit {
                        data_commitment: key,
                        tx_id,
                        cached: value.clone(),
                    });
                    if units.len() > tx_limit {
                        break;
                    }
                }
                if units.len() > tx_limit {
                    break;
                }
            }
            if units.len() > tx_limit
                || commitments_paged >= commitment_limit
                || wrapped
                || next.is_none()
            {
                wrap_next_tick = !wrapped
                    && next.is_some()
                    && commitments_paged >= commitment_limit
                    && after_limit.is_none()
                    && units.len() <= tx_limit;
                break;
            }
            wrapped = true;
            walker = cursor.walk(None)?;
        }
        let after_last = if units.len() > tx_limit {
            let extra = units.pop().expect("work page has one lookahead");
            Some((extra.data_commitment, extra.tx_id))
        } else if wrap_next_tick {
            None
        } else {
            after_limit
                .or_else(|| {
                    units
                        .first()
                        .map(|first| (first.data_commitment, first.tx_id))
                })
                .or_else(|| last_scanned.map(|key| (key, H256::repeat_byte(0xff))))
        };
        Ok(SweepWorkPage {
            units,
            after_last,
            commitments_paged: u64::try_from(commitments_paged)?,
        })
    })
}

fn cached_leaf_runs(
    db: &DatabaseProvider,
    data_commitment: DataCommitment,
    address: irys_types::IrysAddress,
    chunk_count: u32,
    shutdown: &AtomicBool,
) -> eyre::Result<Vec<(u32, u32)>> {
    db.view_cache_eyre(|tx| {
        let key = CachedIngressChunkRootKey {
            data_commitment,
            address,
        };
        let mut cursor = tx.cursor_dup_read::<CachedIngressChunkRoots>()?;
        let mut walker = cursor.walk_dup(Some(key), None)?;
        let mut offsets = Vec::new();
        while let Some((walked, leaf)) = walker.next().transpose()? {
            if shutdown.load(Ordering::Acquire) {
                eyre::bail!("ingress-proof scan interrupted by shutdown");
            }
            if walked != key || u32::from(leaf.tx_offset) >= chunk_count {
                break;
            }
            offsets.push(u32::from(leaf.tx_offset));
        }
        let mut index_cursor = tx.cursor_dup_read::<CachedChunksIndex>()?;
        let mut index_walker = index_cursor.walk_dup(Some(data_commitment), Some(0))?;
        let mut held = BTreeSet::new();
        while let Some((walked, entry)) = index_walker.next().transpose()? {
            if shutdown.load(Ordering::Acquire) {
                eyre::bail!("ingress-proof scan interrupted by shutdown");
            }
            if walked != data_commitment || u32::from(entry.index) >= chunk_count {
                break;
            }
            held.insert(u32::from(entry.index));
        }
        Ok(offsets_to_runs(
            offsets.into_iter().filter(|offset| held.contains(offset)),
        ))
    })
}

fn cached_index_runs(
    db: &DatabaseProvider,
    data_commitment: DataCommitment,
    chunk_start: u32,
    chunk_end: u32,
    shutdown: &AtomicBool,
) -> eyre::Result<Vec<(u32, u32)>> {
    db.view_cache_eyre(|tx| {
        let mut cursor = tx.cursor_dup_read::<CachedChunksIndex>()?;
        let mut walker = cursor.walk_dup(Some(data_commitment), Some(chunk_start))?;
        let mut offsets = Vec::new();
        while let Some((walked, entry)) = walker.next().transpose()? {
            if shutdown.load(Ordering::Acquire) {
                eyre::bail!("ingress-proof scan interrupted by shutdown");
            }
            if walked != data_commitment {
                break;
            }
            let offset = u32::from(entry.index);
            if offset >= chunk_end {
                break;
            }
            offsets.push(offset);
        }
        Ok(offsets_to_runs(offsets))
    })
}

fn offsets_to_runs(offsets: impl IntoIterator<Item = u32>) -> Vec<(u32, u32)> {
    let mut runs = Vec::new();
    let mut start = None;
    let mut previous = None;
    for offset in offsets {
        if previous.is_some_and(|previous| offset != previous + 1) {
            runs.push((
                start.take().expect("run has a start"),
                previous.expect("run has an end") + 1,
            ));
        }
        start.get_or_insert(offset);
        previous = Some(offset);
    }
    if let (Some(start), Some(end)) = (start, previous) {
        runs.push((start, end + 1));
    }
    runs
}

fn merge_half_open(mut intervals: Vec<(u32, u32)>) -> Vec<(u32, u32)> {
    intervals.sort_unstable();
    let mut merged: Vec<(u32, u32)> = Vec::new();
    for (start, end) in intervals {
        if start >= end {
            continue;
        }
        if let Some(last) = merged.last_mut()
            && start <= last.1
        {
            last.1 = last.1.max(end);
        } else {
            merged.push((start, end));
        }
    }
    merged
}

fn cached_body_still_unpersisted(
    db: &DatabaseProvider,
    modules: &StorageModulesReadGuard,
    data_commitment: DataCommitment,
    shutdown: &AtomicBool,
) -> eyre::Result<bool> {
    let offsets = db.view_cache_eyre(|tx| {
        let mut cursor = tx.cursor_dup_read::<CachedChunksIndex>()?;
        let mut walker = cursor.walk_dup(Some(data_commitment), None)?;
        let mut offsets = BTreeSet::new();
        while let Some((key, entry)) = walker.next().transpose()? {
            if shutdown.load(Ordering::Acquire) {
                eyre::bail!("ingress-proof scan interrupted by shutdown");
            }
            if key != data_commitment {
                break;
            }
            offsets.insert(entry.index);
        }
        Ok(offsets)
    })?;
    if offsets.is_empty() {
        return Ok(false);
    }
    let modules = modules.read().clone();
    let mut placed = BTreeSet::new();
    let mut unpersisted = BTreeSet::new();
    for module in modules.iter() {
        if shutdown.load(Ordering::Acquire) {
            eyre::bail!("ingress-proof scan interrupted by shutdown");
        }
        let status = module.chunk_placement_status(data_commitment, &offsets)?;
        placed.extend(status.placed);
        unpersisted.extend(status.unpersisted);
    }
    Ok(!unpersisted.is_empty() || offsets.iter().any(|offset| !placed.contains(offset)))
}

struct BuildRequest {
    db: DatabaseProvider,
    block_tree: BlockTreeReadGuard,
    block_index: BlockIndexReadGuard,
    config: Config,
    gossip: UnboundedSender<Traced<GossipBroadcastMessageV2>>,
    modules: Vec<Arc<StorageModule>>,
    module_guard: StorageModulesReadGuard,
    placements: Vec<(u64, u32)>,
    resolved_tip_hash: H256,
    resolved_tip_height: u64,
    tx_id: H256,
    data_commitment: DataCommitment,
    data_root: irys_types::DataRoot,
    data_size: u64,
    chunk_start: u32,
    chunk_end: u32,
    shutdown: Arc<AtomicBool>,
    remaining: Arc<AtomicU64>,
    lease: Option<IngressProofGenerationLease>,
    #[cfg(test)]
    batch_observer: Option<Arc<dyn Fn(u32, u32) + Send + Sync>>,
    #[cfg(test)]
    build_range_calls: Arc<AtomicU64>,
}

fn build_range(mut request: BuildRequest) -> eyre::Result<BuildResult> {
    let lease = request
        .lease
        .take()
        .expect("build owns its generation lease");
    let generation_state = lease.generation_state().clone();
    #[cfg(test)]
    request.build_range_calls.fetch_add(1, Ordering::Relaxed);
    if fresh_covering_proof(&request)? {
        return Ok(BuildResult {
            disposition: BuildDisposition::SkippedFresh,
            body_chunks: 0,
        });
    }
    // Index lag before the fold reads no leaves. The sign step reads the index again.
    match latest_migrated_anchor(&request.block_tree, &request.block_index, &request.config) {
        Ok(_anchor) => {}
        Err(IngressProofGenerationError::MigratedAnchorTooOld { .. }) => {
            return Ok(BuildResult {
                disposition: BuildDisposition::SkippedAnchorLag,
                body_chunks: 0,
            });
        }
        Err(error) => return Err(error.into()),
    };
    let geometry = request.config.data_tree_geometry();
    let mut body_chunks = 0_u64;
    let root = if let Some(root) = reusable_ingress_root(&request, &generation_state)? {
        request.remaining.store(0, Ordering::Release);
        root
    } else {
        let mut builder = irys_data_tree::IngressTreeBuilder::new(
            geometry,
            request.data_commitment.into(),
            request.data_size,
            request.config.irys_signer().address().0.0,
            request.chunk_start,
            request.chunk_end,
        )?;
        let shutdown = Arc::clone(&request.shutdown);
        for_leaf_batches(
            request.chunk_start,
            request.chunk_end,
            &shutdown,
            |batch_start, batch_end| {
                #[cfg(test)]
                if let Some(observer) = &request.batch_observer {
                    observer(batch_start, batch_end);
                }
                if request.shutdown.load(Ordering::Acquire) {
                    eyre::bail!("ingress-proof build interrupted by shutdown");
                }
                let mut roots = load_cached_chunk_root_batch(&request, batch_start, batch_end)?;
                fill_module_leaf_batch(
                    &request,
                    batch_start,
                    batch_end,
                    &mut roots,
                    &mut body_chunks,
                )?;
                for offset in batch_start..batch_end {
                    let root = roots.remove(&offset).ok_or_else(|| {
                        eyre::eyre!("missing held ingress chunk root at offset {offset}")
                    })?;
                    builder.push_signer_chunk_root(
                        root.0.into(),
                        geometry.chunk_len(request.data_size, offset)?,
                    )?;
                }
                request
                    .remaining
                    .store(u64::from(request.chunk_end - batch_end), Ordering::Release);
                Ok(())
            },
        )?;
        builder.finish()?.into()
    };
    if request.shutdown.load(Ordering::Acquire) {
        eyre::bail!("ingress-proof build interrupted by shutdown");
    }
    let readiness = revalidate_build_request(&mut request)?;
    if readiness.fresh {
        return Ok(BuildResult {
            disposition: BuildDisposition::SkippedFresh,
            body_chunks,
        });
    }
    let signer = request.config.irys_signer();
    // The ingress root does not include the anchor. Sign with the index anchor from this read.
    let (anchor_height, anchor) =
        match latest_migrated_anchor(&request.block_tree, &request.block_index, &request.config) {
            Ok(anchor) => anchor,
            Err(IngressProofGenerationError::MigratedAnchorTooOld { .. }) => {
                generation_state.remember_finished_ingress_root(
                    request.tx_id,
                    request.data_commitment,
                    request.data_root,
                    request.data_size,
                    request.chunk_start,
                    request.chunk_end,
                    root,
                );
                return Ok(BuildResult {
                    disposition: BuildDisposition::SkippedAnchorLag,
                    body_chunks,
                });
            }
            Err(error) => return Err(error.into()),
        };
    let proof = generate_ingress_proof_from_root(
        &signer,
        request.tx_id,
        request.data_root,
        request.data_size,
        request.chunk_start,
        request.chunk_end,
        root,
        request.config.consensus.chain_id,
        anchor,
    )?;
    let expiry = u64::from(
        request
            .config
            .consensus
            .mempool
            .ingress_proof_anchor_expiry_depth,
    );
    let tip_height = request
        .block_tree
        .latest_canonical_block_height()
        .unwrap_or(readiness.tip_height)
        .max(readiness.tip_height);
    let store_tip_height = std::cell::Cell::new(None);
    let outcome = match crate::chunk_ingress_service::chunks::store_ingress_proof_with_pre_write(
        &request.db,
        request.tx_id,
        signer.address(),
        proof.anchor,
        Some(anchor_height),
        |anchor| {
            crate::anchor_validation::get_anchor_height(
                &request.block_tree,
                &request.db,
                anchor,
                true,
            )
        },
        || {
            // Sample the tip before the cache write. The check below is arithmetic.
            #[cfg(test)]
            crate::chunk_ingress_service::ingress_proofs::invoke_store_tip_sample_hook();
            store_tip_height.set(Some(live_tip_height(&request.block_tree)?));
            Ok(())
        },
        |tx, anchor_heights| {
            let sampled_tip = store_tip_height
                .get()
                .expect("signing tip is sampled before the cache write");
            select_migrated_anchor(sampled_tip, anchor_height, proof.anchor, &request.config)
                .map_err(eyre::Report::new)?;
            let minimum = crate::tx_selector::helpers::min_ingress_proof_anchor_height(
                sampled_tip.max(tip_height).saturating_add(1),
                &request.config,
            );
            irys_database::store_ingress_proof_checked(
                tx,
                &proof,
                &signer,
                &request.config.data_tree_geometry(),
                Some(anchor_height),
                minimum,
                expiry / 2,
                |stored_anchor| Ok(anchor_heights.get(&stored_anchor).copied().flatten()),
            )
        },
    ) {
        Ok(outcome) => {
            generation_state.forget_finished_ingress_root(
                request.tx_id,
                request.chunk_start,
                request.chunk_end,
            );
            outcome
        }
        Err(error) if is_migrated_anchor_lag(&error) => {
            generation_state.remember_finished_ingress_root(
                request.tx_id,
                request.data_commitment,
                request.data_root,
                request.data_size,
                request.chunk_start,
                request.chunk_end,
                proof.ingress_root,
            );
            return Ok(BuildResult {
                disposition: BuildDisposition::SkippedAnchorLag,
                body_chunks,
            });
        }
        Err(error) => return Err(error),
    };
    if matches!(outcome, StoreOutcome::Stored | StoreOutcome::Replaced) {
        if let Err(error) = reject_if_stored_anchor_misses_live_signing_floor(
            &request.block_tree,
            &request.config,
            anchor_height,
            proof.anchor,
        ) {
            if matches!(
                error,
                IngressProofGenerationError::MigratedAnchorTooOld { .. }
            ) {
                return Ok(BuildResult {
                    disposition: BuildDisposition::SkippedAnchorLag,
                    body_chunks,
                });
            }
            return Err(error.into());
        }
        gossip_ingress_proof(
            &request.gossip,
            &proof,
            &request.block_tree,
            &request.db,
            &request.config,
        );
        info!(proof.data_commitment = ?request.data_commitment, proof.chunk_start, proof.chunk_end, "Stored swept ingress proof");
    }
    Ok(BuildResult {
        disposition: BuildDisposition::Stored(outcome),
        body_chunks,
    })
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

fn for_leaf_batches(
    mut start: u32,
    end: u32,
    shutdown: &AtomicBool,
    mut process: impl FnMut(u32, u32) -> eyre::Result<()>,
) -> eyre::Result<()> {
    while start < end {
        if shutdown.load(Ordering::Acquire) {
            eyre::bail!("ingress-proof build interrupted by shutdown");
        }
        let batch_end = start.saturating_add(LARGE_BUILD_LEAF_BATCH).min(end);
        process(start, batch_end)?;
        start = batch_end;
    }
    Ok(())
}

fn fresh_covering_proof(request: &BuildRequest) -> eyre::Result<bool> {
    let latest = request
        .block_tree
        .read()
        .get_latest_canonical_entry()
        .height();
    fresh_covering_proof_at_height(request, latest)
}

fn fresh_covering_proof_at_height(request: &BuildRequest, latest: u64) -> eyre::Result<bool> {
    let signer = request.config.irys_signer();
    let proofs = request
        .db
        .view_cache_eyre(|tx| ingress_proofs_by_tx_signer(tx, request.tx_id, signer.address()))?;
    let expiry = u64::from(
        request
            .config
            .consensus
            .mempool
            .ingress_proof_anchor_expiry_depth,
    );
    // The next block includes an anchor at or above this height. The margin uses the signing height.
    let signing_height = reanchor_signing_height(&request.block_index, latest);
    let floor = crate::tx_selector::helpers::min_ingress_proof_anchor_height(
        latest.saturating_add(1),
        &request.config,
    );
    for compact in proofs {
        if compact.proof.chunk_start <= request.chunk_start
            && compact.proof.chunk_end >= request.chunk_end
        {
            let height = crate::anchor_validation::get_anchor_height(
                &request.block_tree,
                &request.db,
                compact.proof.anchor,
                true,
            )?;
            if height.is_some_and(|height| {
                height >= floor && signing_height <= height.saturating_add(expiry / 2)
            }) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn reusable_ingress_root(
    request: &BuildRequest,
    generation_state: &IngressProofGenerationState,
) -> eyre::Result<Option<irys_types::IngressRoot>> {
    if let Some(root) = generation_state.finished_ingress_root(
        request.tx_id,
        request.data_commitment,
        request.data_root,
        request.data_size,
        request.chunk_start,
        request.chunk_end,
    ) {
        return Ok(Some(root));
    }
    let signer = request.config.irys_signer().address();
    request.db.view_cache_eyre(|tx| {
        let Some(cached) = tx.get::<CachedDataRoots>(request.data_commitment)? else {
            return Ok(None);
        };
        if cached.data_root != request.data_root
            || cached.data_size != request.data_size
            || !cached.txid_set.contains(&request.tx_id)
        {
            return Ok(None);
        }
        let mut tx_ids = cached.txid_set;
        tx_ids.sort_unstable();
        tx_ids.dedup();
        for tx_id in tx_ids {
            if tx_id == request.tx_id {
                continue;
            }
            for compact in ingress_proofs_by_tx_signer(tx, tx_id, signer)? {
                let proof = compact.proof.clone();
                if proof.data_root == request.data_root
                    && proof.data_size == request.data_size
                    && proof.chunk_start == request.chunk_start
                    && proof.chunk_end == request.chunk_end
                {
                    return Ok(Some(proof.ingress_root));
                }
            }
        }
        Ok(None)
    })
}

struct BuildReadiness {
    /// Canonical tip height. Placement and the store expiry floor use this height.
    tip_height: u64,
    fresh: bool,
}

fn revalidate_build_request(request: &mut BuildRequest) -> eyre::Result<BuildReadiness> {
    let cached = request
        .db
        .view_cache_eyre(|tx| Ok(tx.get::<CachedDataRoots>(request.data_commitment)?))?
        .ok_or_else(|| eyre::eyre!("cached data root was removed"))?;
    eyre::ensure!(
        cached.txid_set.contains(&request.tx_id)
            && cached.data_root == request.data_root
            && cached.data_size == request.data_size,
        "cached data root no longer matches the transaction"
    );
    let (latest_hash, latest_height, snapshot) = {
        let tree = request.block_tree.read();
        let latest = tree.get_latest_canonical_entry();
        (
            latest.block_hash(),
            latest.height(),
            tree.canonical_epoch_snapshot(),
        )
    };
    eyre::ensure!(
        snapshot.is_staked(request.config.irys_signer().address()),
        "local signer is no longer staked"
    );
    let placements = if (latest_hash, latest_height)
        == (request.resolved_tip_hash, request.resolved_tip_height)
    {
        request.placements.clone()
    } else {
        crate::ingress_proof_coverage::resolve_live_canonical_submit_placements(
            &[request.tx_id],
            request.data_size,
            latest_hash,
            latest_height,
            &request.config,
            &request.block_tree,
            &request.db,
            &snapshot,
        )?
    };
    eyre::ensure!(
        !placements.is_empty(),
        "transaction has no live Submit placement"
    );
    let modules = live_submit_modules(&request.module_guard, &snapshot);
    let mut intervals = live_submit_module_intervals(
        &modules,
        request.data_commitment,
        &placements,
        request.chunk_start,
        request.chunk_end,
        Some(&request.shutdown),
    )?;
    intervals.extend(cached_index_runs(
        &request.db,
        request.data_commitment,
        request.chunk_start,
        request.chunk_end,
        &request.shutdown,
    )?);
    let intervals = merge_half_open(intervals);
    eyre::ensure!(
        intervals
            .iter()
            .any(|&(start, end)| { start <= request.chunk_start && end >= request.chunk_end }),
        "ingress proof range is no longer held"
    );
    Ok(BuildReadiness {
        tip_height: latest_height,
        fresh: fresh_covering_proof_at_height(request, latest_height)?,
    })
}

fn load_cached_chunk_root_batch(
    request: &BuildRequest,
    start: u32,
    end: u32,
) -> eyre::Result<BTreeMap<u32, H256>> {
    request.db.view_cache_eyre(|tx| {
        let key = CachedIngressChunkRootKey {
            data_commitment: request.data_commitment,
            address: request.config.irys_signer().address(),
        };
        let mut cursor = tx.cursor_dup_read::<CachedIngressChunkRoots>()?;
        let mut walker = cursor.walk_dup(Some(key), Some(start))?;
        let mut roots = BTreeMap::new();
        while let Some((walked, cached)) = walker.next().transpose()? {
            let offset = u32::from(cached.tx_offset);
            if walked != key || offset >= end {
                break;
            }
            roots.insert(offset, cached.signer_chunk_root);
        }
        Ok(roots)
    })
}

fn fill_module_leaf_batch(
    request: &BuildRequest,
    start: u32,
    end: u32,
    roots: &mut BTreeMap<u32, H256>,
    body_chunks: &mut u64,
) -> eyre::Result<()> {
    for module in &request.modules {
        let Some(assignment) = module.partition_assignment() else {
            continue;
        };
        let Some(slot) = assignment
            .slot_index
            .and_then(|slot| u64::try_from(slot).ok())
        else {
            continue;
        };
        let width = module.partition_chunks();
        let slot_start = slot
            .checked_mul(width)
            .ok_or_else(|| eyre::eyre!("slot offset overflow"))?;
        let slot_end = slot_start
            .checked_add(width)
            .ok_or_else(|| eyre::eyre!("slot end overflow"))?;
        let read_limit = u32::try_from(
            (module.config.node_config.storage.entropy_sweep_max_bytes
                / module.config.consensus.chunk_size.max(1))
            .max(1)
            .min(u64::from(MAX_INGRESS_PROOF_SWEEP_BODY_CHUNKS_PER_TICK)),
        )?;
        for &(submit_start, placement_chunks) in &request.placements {
            if end > placement_chunks {
                continue;
            }
            let placement_start = submit_start
                .checked_add(u64::from(start))
                .ok_or_else(|| eyre::eyre!("Submit placement start overflow"))?;
            let placement_end = submit_start
                .checked_add(u64::from(end))
                .ok_or_else(|| eyre::eyre!("Submit placement end overflow"))?;
            let global_start = placement_start.max(slot_start);
            let global_end = placement_end.min(slot_end);
            if global_start >= global_end {
                continue;
            }
            let partition_start = u32::try_from(global_start - slot_start)?;
            let partition_end = u32::try_from(global_end - slot_start - 1)?;
            for persisted in module.persisted_owned_ranges(
                request.data_commitment,
                irys_types::partition_chunk_offset_ii!(partition_start, partition_end),
            )? {
                let mut read_start = persisted.start().0;
                while read_start <= persisted.end().0 {
                    if request.shutdown.load(Ordering::Acquire) {
                        eyre::bail!("ingress-proof build interrupted by shutdown");
                    }
                    while read_start <= persisted.end().0 {
                        let tx_offset =
                            u32::try_from(slot_start + u64::from(read_start) - submit_start)?;
                        if !roots.contains_key(&tx_offset) {
                            break;
                        }
                        if read_start == u32::MAX {
                            break;
                        }
                        read_start += 1;
                    }
                    if read_start > persisted.end().0 {
                        break;
                    }
                    let mut read_end = read_start;
                    while read_end < persisted.end().0 && read_end - read_start + 1 < read_limit {
                        let next = read_end + 1;
                        let tx_offset = u32::try_from(slot_start + u64::from(next) - submit_start)?;
                        if roots.contains_key(&tx_offset) {
                            break;
                        }
                        read_end = next;
                    }
                    let loaded = module.read_durable_bodies(
                        PartitionChunkOffset::from(read_start),
                        PartitionChunkOffset::from(read_end),
                    )?;
                    for (index, body) in loaded.into_iter().enumerate() {
                        let partition_offset = read_start + u32::try_from(index)?;
                        let tx_offset =
                            u32::try_from(slot_start + u64::from(partition_offset) - submit_start)?;
                        let Some(body) = body else {
                            continue;
                        };
                        if body.data_commitment(&request.config.data_tree_geometry())
                            != request.data_commitment
                            || body.tx_offset != TxChunkOffset::from(tx_offset)
                        {
                            continue;
                        }
                        if let Err(error) =
                            crate::chunk_ingress_service::chunks::verify_anchored_chunk(
                                &request.config.data_tree_geometry(),
                                request.data_commitment,
                                request.data_size,
                                &body,
                            )
                        {
                            warn!(
                                ?error,
                                ?request.data_commitment,
                                tx_offset,
                                partition_offset,
                                "Skipping invalid durable body during ingress-proof sweep"
                            );
                            continue;
                        }
                        roots.insert(
                            tx_offset,
                            generate_signer_chunk_root(
                                &request.config.data_tree_geometry(),
                                &body.bytes.0,
                                request.config.irys_signer().address(),
                            )?,
                        );
                        *body_chunks += 1;
                    }
                    if read_end == u32::MAX {
                        break;
                    }
                    read_start = read_end + 1;
                }
            }
        }
    }
    Ok(())
}

fn classify_store_outcome(outcome: StoreOutcome, stats: &mut SweepStats) {
    match outcome {
        StoreOutcome::Stored | StoreOutcome::Replaced => stats.stored += 1,
        StoreOutcome::DroppedAsDuplicate => stats.duplicate += 1,
        StoreOutcome::RejectedOverLimit => stats.over_limit += 1,
    }
}

fn classify_build_disposition(disposition: BuildDisposition, stats: &mut SweepStats) {
    match disposition {
        BuildDisposition::Stored(outcome) => classify_store_outcome(outcome, stats),
        BuildDisposition::SkippedFresh | BuildDisposition::SkippedAnchorLag => {
            stats.skipped += 1;
        }
    }
}

fn covered_len(start: u32, end: u32, merged: &[(u32, u32)]) -> u32 {
    merged
        .iter()
        .map(|&(covered_start, covered_end)| {
            end.min(covered_end)
                .saturating_sub(start.max(covered_start))
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use irys_database::DatabaseProviderTestExt as _;
    use irys_database::db_cache::CachedChunkIndexEntry;
    use irys_domain::{
        BlockTree, ChainState, CommitmentSnapshot, StakeEntry, StorageModuleInfo,
        dummy_ema_snapshot,
    };
    use irys_testing_utils::{IrysBlockHeaderTestExt as _, TempDirBuilder, new_mock_signed_header};
    use irys_types::{
        Base64, BlockTransactions, CommitmentStatus, DataLedger, DataRoot, DataTransactionHeader,
        DataTransactionHeaderV1, DataTransactionHeaderV1WithMetadata, DataTransactionLedger,
        DataTransactionMetadata, H256List, LedgerChunkOffset, LedgerChunkRange, NodeConfig,
        SealedBlock, U256, UnixTimestamp, UnpackedChunk, partition::PartitionAssignment,
        partition_chunk_offset_ie,
    };
    use std::sync::RwLock;

    struct SweepFixture {
        service: IngressProofSweepService,
        snapshot: Arc<EpochSnapshot>,
        anchor: H256,
        _temp: irys_testing_utils::utils::tempfile::TempDir,
    }

    impl SweepFixture {
        fn new() -> eyre::Result<Self> {
            Self::new_with_partition_chunks(10)
        }

        fn new_with_partition_chunks(partition_chunks: u64) -> eyre::Result<Self> {
            Self::new_with_anchor_window(partition_chunks, 8, None)
        }

        fn new_with_anchor_window(
            partition_chunks: u64,
            ingress_proof_anchor_expiry_depth: u16,
            block_migration_depth: Option<u32>,
        ) -> eyre::Result<Self> {
            let temp = TempDirBuilder::new().prefix("proof-sweep-service").build();
            let mut node_config = NodeConfig::testing();
            node_config.base_directory = temp.path().to_path_buf();
            node_config.consensus.get_mut().chunk_size = 32;
            node_config.consensus.get_mut().num_chunks_in_partition = partition_chunks;
            node_config.consensus.get_mut().num_chunks_in_recall_range = 2;
            node_config
                .consensus
                .get_mut()
                .mempool
                .ingress_proof_anchor_expiry_depth = ingress_proof_anchor_expiry_depth;
            if let Some(depth) = block_migration_depth {
                node_config.consensus.get_mut().block_migration_depth = depth;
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
            let db = DatabaseProvider::for_testing(temp.path(), &temp.path().join("cache"))?;
            let mut genesis = new_mock_signed_header();
            genesis.height = 0;
            genesis.test_sign();
            let anchor = genesis.block_hash;
            let block_index = irys_domain::BlockIndex::new_for_testing(db.clone());
            block_index.push_item(
                &irys_types::BlockIndexItem {
                    block_hash: anchor,
                    num_ledgers: 0,
                    ledgers: Vec::new(),
                },
                0,
            )?;
            let block_index = irys_domain::BlockIndexReadGuard::new(block_index);
            let local_address = config.irys_signer().address();
            let mut snapshot = EpochSnapshot::default();
            snapshot.commitment_state.stake_commitments.insert(
                local_address,
                StakeEntry {
                    id: H256::random(),
                    commitment_status: CommitmentStatus::Active,
                    signer: local_address,
                    amount: irys_types::U256::from(10_000_u64),
                    reward_address: local_address,
                },
            );
            snapshot.ledgers[irys_types::DataLedger::Submit].allocate_slots(2, 0);
            let snapshot = Arc::new(snapshot);
            let mut tree = BlockTree::new(&genesis, config.consensus.clone());
            tree.blocks
                .get_mut(&anchor)
                .expect("genesis entry")
                .epoch_snapshot = Arc::clone(&snapshot);
            let block_tree = BlockTreeReadGuard::new(Arc::new(RwLock::new(tree)));
            let modules = StorageModulesReadGuard::new(Arc::new(RwLock::new(Vec::new())));
            let (gossip, _rx) = tokio::sync::mpsc::unbounded_channel();
            let service = IngressProofSweepService {
                db,
                block_tree,
                block_index,
                config,
                gossip,
                modules,
                generation_state: IngressProofGenerationState::default(),
                runtime: tokio::runtime::Handle::current(),
                shutdown: Arc::new(AtomicBool::new(false)),
                cursor: None,
                cursor_dirty: false,
                deferred_build_cursor: None,
                deferred_build_run: None,
                deferred_large_build_cursor: None,
                deferred_large_build_run: None,
                last_scanned_pair: None,
                active_build: None,
                last_tick: Instant::now(),
                build_batch_observer: None,
                build_range_calls: Arc::new(AtomicU64::new(0)),
            };
            Ok(Self {
                service,
                snapshot,
                anchor,
                _temp: temp,
            })
        }

        fn seed_cached_run(
            &self,
            chunk_count: u32,
            start: u32,
            end: u32,
        ) -> eyre::Result<(DataCommitment, irys_database::db_cache::CachedDataRoot)> {
            let data_size = u64::from(chunk_count) * self.service.config.consensus.chunk_size;
            let data_root = DataRoot(H256::random());
            let data_commitment = irys_types::data_tree::data_commitment(
                &self.service.config.data_tree_geometry(),
                data_root,
                data_size,
            );
            let cached = irys_database::db_cache::CachedDataRoot {
                data_size,
                txid_set: vec![data_commitment.0],
                block_set: vec![self.anchor],
                expiry_height: None,
                cached_at: UnixTimestamp::now()?,
                data_root,
            };
            let address = self.service.config.irys_signer().address();
            self.service.db.update_cache_eyre(|tx| {
                tx.put::<CachedDataRoots>(data_commitment, cached.clone())?;
                for offset in start..end {
                    irys_database::cache_chunk(
                        tx,
                        &UnpackedChunk {
                            data_root,
                            data_size,
                            data_path: Base64::default(),
                            bytes: Base64(vec![u8::try_from(offset).unwrap_or(0); 32]),
                            tx_offset: TxChunkOffset::from(offset),
                        },
                        &self.service.config.data_tree_geometry(),
                    )?;
                    irys_database::store_signer_chunk_root(
                        tx,
                        data_commitment,
                        address,
                        TxChunkOffset::from(offset),
                        generate_signer_chunk_root(
                            &self.service.config.data_tree_geometry(),
                            &[u8::try_from(offset).unwrap_or(0); 32],
                            address,
                        )?,
                    )?;
                }
                Ok(())
            })?;
            Ok((data_commitment, cached))
        }

        fn seed_cached_offsets(
            &self,
            chunk_count: u32,
            offsets: &[u32],
        ) -> eyre::Result<(DataCommitment, irys_database::db_cache::CachedDataRoot)> {
            let (data_commitment, cached) = self.seed_cached_run(chunk_count, 0, 0)?;
            let address = self.service.config.irys_signer().address();
            self.service.db.update_cache_eyre(|tx| {
                for &offset in offsets {
                    irys_database::cache_chunk(
                        tx,
                        &UnpackedChunk {
                            data_root: cached.data_root,
                            data_size: cached.data_size,
                            data_path: Base64::default(),
                            bytes: Base64(vec![u8::try_from(offset).unwrap_or(0); 32]),
                            tx_offset: TxChunkOffset::from(offset),
                        },
                        &self.service.config.data_tree_geometry(),
                    )?;
                    irys_database::store_signer_chunk_root(
                        tx,
                        data_commitment,
                        address,
                        TxChunkOffset::from(offset),
                        generate_signer_chunk_root(
                            &self.service.config.data_tree_geometry(),
                            &[u8::try_from(offset).unwrap_or(0); 32],
                            address,
                        )?,
                    )?;
                }
                Ok(())
            })?;
            Ok((data_commitment, cached))
        }

        fn store_local_proof(
            &self,
            cached: &irys_database::db_cache::CachedDataRoot,
            chunk_start: u32,
            chunk_end: u32,
            anchor: H256,
        ) -> eyre::Result<IngressProof> {
            let mut proof = IngressProof::default();
            proof.tx_id = cached.txid_set[0];
            proof.data_root = cached.data_root;
            proof.data_size = cached.data_size;
            proof.chunk_start = chunk_start;
            proof.chunk_end = chunk_end;
            proof.ingress_root = irys_types::IngressRoot(H256::random());
            proof.anchor = anchor;
            let address = self.service.config.irys_signer().address();
            self.service.db.update_cache_eyre(|tx| {
                irys_database::store_external_ingress_proof_checked(
                    tx,
                    &proof,
                    address,
                    &self.service.config.data_tree_geometry(),
                    Some(u64::MAX),
                    0,
                    0,
                    |_| Ok(Some(0)),
                )?;
                Ok(())
            })?;
            Ok(proof)
        }

        fn build_request(
            &self,
            data_commitment: DataCommitment,
            cached: &irys_database::db_cache::CachedDataRoot,
            chunk_start: u32,
            chunk_end: u32,
        ) -> BuildRequest {
            let (resolved_tip_hash, resolved_tip_height) = {
                let tree = self.service.block_tree.read();
                let latest = tree.get_latest_canonical_entry();
                (latest.block_hash(), latest.height())
            };
            BuildRequest {
                db: self.service.db.clone(),
                block_tree: self.service.block_tree.clone(),
                block_index: self.service.block_index.clone(),
                config: self.service.config.clone(),
                gossip: self.service.gossip.clone(),
                modules: Vec::new(),
                module_guard: self.service.modules.clone(),
                placements: vec![(
                    0,
                    self.service
                        .config
                        .data_tree_geometry()
                        .chunk_count(cached.data_size)
                        .expect("valid fixture size"),
                )],
                resolved_tip_hash,
                resolved_tip_height,
                tx_id: cached.txid_set[0],
                data_commitment,
                data_root: cached.data_root,
                data_size: cached.data_size,
                chunk_start,
                chunk_end,
                shutdown: Arc::clone(&self.service.shutdown),
                remaining: Arc::new(AtomicU64::new(u64::from(chunk_end - chunk_start))),
                lease: self.service.generation_state.try_acquire(
                    cached.txid_set[0],
                    data_commitment,
                    chunk_start,
                    chunk_end,
                ),
                batch_observer: None,
                build_range_calls: Arc::clone(&self.service.build_range_calls),
            }
        }

        fn stored_local_anchors(&self, tx_id: H256) -> eyre::Result<Vec<H256>> {
            let address = self.service.config.irys_signer().address();
            self.service.db.view_cache_eyre(|tx| {
                Ok(ingress_proofs_by_tx_signer(tx, tx_id, address)?
                    .into_iter()
                    .map(|compact| compact.proof.anchor)
                    .collect())
            })
        }

        fn index_block(&self, hash: H256, height: u64) {
            self.service
                .block_index
                .read()
                .push_item(
                    &irys_types::BlockIndexItem {
                        block_hash: hash,
                        num_ledgers: 0,
                        ledgers: Vec::new(),
                    },
                    height,
                )
                .expect("index block");
        }

        /// Adds one canonical child. `tx_id` is recorded on that child only.
        fn push_child(&self, tx_id: Option<H256>, chunk_count: u32) -> H256 {
            match tx_id {
                Some(tx_id) => self.push_child_with_txs(&[(tx_id, chunk_count)]),
                None => self.push_child_with_txs(&[]),
            }
        }

        fn push_child_with_txs(&self, txs: &[(H256, u32)]) -> H256 {
            let mut tree = self.service.block_tree.write();
            let parent = tree.get_latest_canonical_entry().header().clone();
            let mut child = new_mock_signed_header();
            child.height = parent.height + 1;
            child.previous_block_hash = parent.block_hash;
            child.cumulative_diff = parent.cumulative_diff + U256::from(1);
            let mut transactions = BlockTransactions::default();
            if !txs.is_empty() {
                let added_chunks: u64 = txs.iter().map(|&(_, chunks)| u64::from(chunks)).sum();
                child.data_ledgers[DataLedger::Submit].tx_ids =
                    H256List(txs.iter().map(|&(tx_id, _)| tx_id).collect());
                child.data_ledgers[DataLedger::Submit].total_chunks =
                    parent.data_ledgers[DataLedger::Submit].total_chunks + added_chunks;
                let headers = txs
                    .iter()
                    .map(|&(tx_id, chunk_count)| {
                        let mut submit_tx = DataTransactionHeader::default();
                        submit_tx.id = tx_id;
                        submit_tx.data_size =
                            u64::from(chunk_count) * self.service.config.consensus.chunk_size;
                        submit_tx
                    })
                    .collect();
                transactions.data_txs.insert(DataLedger::Submit, headers);
            } else {
                child.data_ledgers[DataLedger::Submit].total_chunks =
                    parent.data_ledgers[DataLedger::Submit].total_chunks;
            }
            child.test_sign();
            let sealed = Arc::new(SealedBlock::new_unchecked(
                Arc::new(child.clone()),
                transactions,
            ));
            tree.add_common(
                child.block_hash,
                &sealed,
                Arc::new(CommitmentSnapshot::default()),
                Arc::clone(&self.snapshot),
                dummy_ema_snapshot(),
                ChainState::Onchain,
            )
            .expect("add canonical child");
            tree.mark_tip(&child.block_hash)
                .expect("mark canonical child");
            child.block_hash
        }

        /// Indexes through height 5 and leaves the tx on the tip.
        ///
        /// Height 5 is past the re-anchor margin of a proof anchored at genesis,
        /// so the store replaces that proof instead of dropping the new one.
        fn migrated_parent_under_tip(&self, tx_id: H256, chunk_count: u32) -> (H256, u64, H256) {
            let mut indexed = self.anchor;
            let mut indexed_height = 0_u64;
            for height in 1..=5 {
                let hash = self.push_child(None, 0);
                self.index_block(hash, height);
                indexed = hash;
                indexed_height = height;
            }
            let tip = self.push_child(Some(tx_id), chunk_count);
            (indexed, indexed_height, tip)
        }

        fn replace_tip_with_sibling(&self) -> H256 {
            let mut tree = self.service.block_tree.write();
            let tip = tree.get_latest_canonical_entry().header().clone();
            let mut sibling = new_mock_signed_header();
            sibling.height = tip.height;
            sibling.previous_block_hash = tip.previous_block_hash;
            sibling.cumulative_diff = tip.cumulative_diff + U256::from(1);
            sibling.test_sign();
            let sealed = Arc::new(SealedBlock::new_unchecked(
                Arc::new(sibling.clone()),
                BlockTransactions::default(),
            ));
            tree.add_common(
                sibling.block_hash,
                &sealed,
                Arc::new(CommitmentSnapshot::default()),
                Arc::clone(&self.snapshot),
                dummy_ema_snapshot(),
                ChainState::Onchain,
            )
            .expect("add sibling tip");
            tree.mark_tip(&sibling.block_hash)
                .expect("sibling becomes the tip");
            sibling.block_hash
        }

        fn tip_advance_hook(
            &self,
            tx_id: H256,
            chunk_count: u32,
            promote: bool,
        ) -> Arc<dyn Fn(u32, u32) + Send + Sync> {
            let block_tree = self.service.block_tree.clone();
            let snapshot = Arc::clone(&self.snapshot);
            let chunk_size = self.service.config.consensus.chunk_size;
            let advanced = Arc::new(AtomicBool::new(false));
            Arc::new(move |_, _| {
                if advanced.swap(true, Ordering::AcqRel) {
                    return;
                }
                let mut tree = block_tree.write();
                let parent = tree.get_latest_canonical_entry().header().clone();
                let mut child = new_mock_signed_header();
                child.height = parent.height + 1;
                child.previous_block_hash = parent.block_hash;
                child.cumulative_diff = parent.cumulative_diff + U256::from(1);
                child.data_ledgers[DataLedger::Submit].tx_ids = H256List(vec![tx_id]);
                child.data_ledgers[DataLedger::Submit].total_chunks =
                    parent.data_ledgers[DataLedger::Submit].total_chunks + u64::from(chunk_count);
                if promote {
                    child.data_ledgers[DataLedger::Publish].tx_ids = H256List(vec![tx_id]);
                    child.data_ledgers[DataLedger::Publish].total_chunks = u64::from(chunk_count);
                }
                child.test_sign();
                let mut submit_tx = DataTransactionHeader::default();
                submit_tx.id = tx_id;
                submit_tx.data_size = u64::from(chunk_count) * chunk_size;
                let mut transactions = BlockTransactions::default();
                transactions
                    .data_txs
                    .insert(DataLedger::Submit, vec![submit_tx.clone()]);
                if promote {
                    transactions
                        .data_txs
                        .insert(DataLedger::Publish, vec![submit_tx]);
                }
                let sealed = Arc::new(SealedBlock::new_unchecked(
                    Arc::new(child.clone()),
                    transactions,
                ));
                tree.add_common(
                    child.block_hash,
                    &sealed,
                    Arc::new(CommitmentSnapshot::default()),
                    Arc::clone(&snapshot),
                    dummy_ema_snapshot(),
                    ChainState::Onchain,
                )
                .expect("add advanced tip");
                tree.mark_tip(&child.block_hash).expect("mark advanced tip");
            })
        }

        fn seed_straddling_module_copy(
            &mut self,
            submit_start: u64,
            persist_data: bool,
        ) -> eyre::Result<(
            DataCommitment,
            irys_database::db_cache::CachedDataRoot,
            Vec<Arc<StorageModule>>,
            Vec<Vec<u8>>,
        )> {
            let data_size = 63;
            let chunks = vec![vec![9_u8; 32], vec![9_u8; 31]];
            let tree = irys_data_tree::DataTree::from_bytes(
                self.service.config.data_tree_geometry(),
                &chunks.concat(),
            )?;
            let data_root = DataRoot(H256(*tree.data_root().as_bytes()));
            let data_paths = (0..tree.chunk_count())
                .map(|chunk_index| tree.chunk_proof(chunk_index))
                .collect::<Result<Vec<_>, _>>()?;
            let tx_header = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
                tx: DataTransactionHeaderV1 {
                    data_root,
                    data_size,
                    ..Default::default()
                },
                metadata: DataTransactionMetadata::new(),
            });
            let data_commitment =
                tx_header.data_commitment(&self.service.config.data_tree_geometry());
            let (_, tx_paths) = DataTransactionLedger::merklize_tx_root(
                DataLedger::Submit.get_id(),
                std::slice::from_ref(&tx_header),
                self.service.config.consensus.chunk_size,
            )?;
            let local_address = self.service.config.irys_signer().address();
            let partition_chunks = self.service.config.consensus.num_chunks_in_partition;
            let mut modules = Vec::new();
            for id in 0_usize..2 {
                let global_offset = submit_start + u64::try_from(id)?;
                let slot_index = usize::try_from(global_offset / partition_chunks)?;
                let persisted_offset = u32::try_from(global_offset % partition_chunks)?;
                let module = Arc::new(StorageModule::new(
                    &StorageModuleInfo {
                        id,
                        partition_assignment: Some(PartitionAssignment {
                            partition_hash: H256::random(),
                            miner_address: local_address,
                            ledger_id: Some(irys_types::DataLedger::Submit.into()),
                            slot_index: Some(slot_index),
                            packing: irys_types::partition_packing::PartitionPacking::legacy(
                                &self.service.config.consensus,
                            ),
                        }),
                        submodules: vec![(
                            partition_chunk_offset_ie!(0, u32::try_from(partition_chunks)?),
                            format!("slot_{slot_index}/chunks").into(),
                        )],
                    },
                    &self.service.config,
                )?);
                module.index_transaction_data(
                    &tx_header,
                    &tx_paths[0].proof,
                    LedgerChunkRange(irys_types::ledger_chunk_offset_ii!(
                        submit_start,
                        submit_start + 1
                    )),
                    0,
                    irys_types::DataLedger::Submit,
                )?;
                let mut entropy = Vec::with_capacity(32);
                irys_packing::capacity_single::compute_entropy_chunk(
                    local_address,
                    u64::from(persisted_offset),
                    module.partition_hash().expect("assigned module").0,
                    self.service.config.consensus.entropy_packing_iterations,
                    32,
                    &mut entropy,
                    self.service.config.consensus.chain_id,
                );
                assert!(module.write_chunk(
                    PartitionChunkOffset::from(persisted_offset),
                    entropy,
                    irys_domain::ChunkType::Entropy,
                ));
                module.force_sync_pending_chunks()?;
                module.write_data_chunk(&UnpackedChunk {
                    data_root,
                    data_size,
                    data_path: Base64(data_paths[id].clone().into_bytes()),
                    bytes: Base64(chunks[id].clone()),
                    tx_offset: TxChunkOffset::from(u32::try_from(id)?),
                })?;
                if persist_data {
                    module.force_sync_pending_chunks()?;
                }
                modules.push(module);
            }
            let cached = irys_database::db_cache::CachedDataRoot {
                data_size,
                txid_set: vec![data_commitment.0],
                block_set: vec![self.anchor],
                expiry_height: None,
                cached_at: UnixTimestamp::now()?,
                data_root,
            };
            self.service.db.update_cache_eyre(|tx| {
                tx.put::<CachedDataRoots>(data_commitment, cached.clone())?;
                Ok(())
            })?;
            self.service.modules =
                StorageModulesReadGuard::new(Arc::new(RwLock::new(modules.clone())));
            Ok((data_commitment, cached, modules, chunks))
        }

        /// Builds a valid 2-chunk payload whose `DataCommitment` satisfies `predicate`.
        fn build_payload_matching(
            &self,
            chunk_count: u32,
            mut predicate: impl FnMut(DataCommitment) -> bool,
        ) -> eyre::Result<(DataCommitment, DataRoot, Vec<Vec<u8>>, Vec<Vec<u8>>)> {
            let geometry = self.service.config.data_tree_geometry();
            let chunk_size = usize::try_from(self.service.config.consensus.chunk_size)?;
            let data_size = u64::from(chunk_count) * self.service.config.consensus.chunk_size;
            for salt in 0_u64..100_000 {
                let mut chunks = Vec::with_capacity(usize::try_from(chunk_count)?);
                for index in 0..chunk_count {
                    let mut chunk = vec![u8::try_from((index % 250) + 1)?; chunk_size];
                    if index == 0 {
                        // Never 0xA5 in byte 0 so corrupting chunk 0 with [0xA5; 32] always fails verification.
                        chunk[0] = 0x01;
                        chunk[1..9].copy_from_slice(&salt.to_le_bytes());
                    }
                    chunks.push(chunk);
                }
                let tree = irys_data_tree::DataTree::from_bytes(geometry, &chunks.concat())?;
                let data_root = DataRoot(H256(*tree.data_root().as_bytes()));
                let commitment =
                    irys_types::data_tree::data_commitment(&geometry, data_root, data_size);
                if predicate(commitment) {
                    let data_paths = (0..tree.chunk_count())
                        .map(|chunk_index| tree.chunk_proof(chunk_index))
                        .collect::<Result<Vec<_>, _>>()?;
                    return Ok((commitment, data_root, chunks, data_paths));
                }
            }
            eyre::bail!("could not find payload matching commitment predicate")
        }

        /// Persists multiple transactions sequentially inside one slot-0 Submit `StorageModule`
        /// with no cached leaves, optionally corrupting chunk 0 of selected transactions so their
        /// small builds fail and charge `body_chunks_left`.
        fn seed_module_txs_in_single_slot(
            &mut self,
            specs: &[(DataCommitment, DataRoot, Vec<Vec<u8>>, Vec<Vec<u8>>, bool)],
        ) -> eyre::Result<Vec<(DataCommitment, irys_database::db_cache::CachedDataRoot, u32)>>
        {
            let local_address = self.service.config.irys_signer().address();
            let partition_chunks = self.service.config.consensus.num_chunks_in_partition;
            let module = Arc::new(StorageModule::new(
                &StorageModuleInfo {
                    id: 0,
                    partition_assignment: Some(PartitionAssignment {
                        partition_hash: H256::random(),
                        miner_address: local_address,
                        ledger_id: Some(irys_types::DataLedger::Submit.into()),
                        slot_index: Some(0),
                        packing: irys_types::partition_packing::PartitionPacking::legacy(
                            &self.service.config.consensus,
                        ),
                    }),
                    submodules: vec![(
                        partition_chunk_offset_ie!(0, u32::try_from(partition_chunks)?),
                        "slot_0/chunks".into(),
                    )],
                },
                &self.service.config,
            )?);
            let mut submit_start = 0_u64;
            let mut seeded = Vec::with_capacity(specs.len());
            for (commitment, data_tree_root, chunks, data_paths, corrupt_first) in specs {
                let chunk_count = u32::try_from(chunks.len())?;
                let data_size = u64::from(chunk_count) * self.service.config.consensus.chunk_size;
                let tx_header = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
                    tx: DataTransactionHeaderV1 {
                        id: commitment.0,
                        data_root: *data_tree_root,
                        data_size,
                        ..Default::default()
                    },
                    metadata: DataTransactionMetadata::new(),
                });
                let (_, tx_paths) =
                    DataTransactionLedger::merklize_tx_root(std::slice::from_ref(&tx_header));
                module.index_transaction_data(
                    &tx_header,
                    &tx_paths[0].proof,
                    LedgerChunkRange(irys_types::ledger_chunk_offset_ii!(
                        submit_start,
                        submit_start + u64::from(chunk_count) - 1
                    )),
                    0,
                )?;
                let partition_hash = module.partition_hash().expect("assigned module").0;
                for offset in 0..chunk_count {
                    let partition_offset = u32::try_from(submit_start)? + offset;
                    let mut entropy = Vec::with_capacity(32);
                    irys_packing::capacity_single::compute_entropy_chunk(
                        local_address,
                        u64::from(partition_offset),
                        partition_hash,
                        self.service.config.consensus.entropy_packing_iterations,
                        32,
                        &mut entropy,
                        self.service.config.consensus.chain_id,
                    );
                    assert!(module.write_chunk(
                        PartitionChunkOffset::from(partition_offset),
                        entropy,
                        irys_domain::ChunkType::Entropy,
                    ));
                }
                module.force_sync_pending_chunks()?;
                for (offset, (bytes, path)) in chunks.iter().zip(data_paths).enumerate() {
                    module.write_data_chunk(&UnpackedChunk {
                        data_root: *data_tree_root,
                        data_size,
                        data_path: Base64(path.clone()),
                        bytes: Base64(bytes.clone()),
                        tx_offset: TxChunkOffset::from(u32::try_from(offset)?),
                    })?;
                }
                module.force_sync_pending_chunks()?;
                if *corrupt_first {
                    assert!(module.write_chunk(
                        PartitionChunkOffset::from(u32::try_from(submit_start)?),
                        vec![0xA5; 32],
                        irys_domain::ChunkType::Data,
                    ));
                    module.force_sync_pending_chunks()?;
                }
                let cached = irys_database::db_cache::CachedDataRoot {
                    data_size,
                    txid_set: vec![commitment.0],
                    block_set: vec![self.anchor],
                    expiry_height: None,
                    cached_at: UnixTimestamp::now()?,
                    data_root: *data_tree_root,
                };
                self.service.db.update_cache_eyre(|tx| {
                    tx.put::<CachedDataRoots>(*commitment, cached.clone())?;
                    Ok(())
                })?;
                seeded.push((*commitment, cached, chunk_count));
                submit_start += u64::from(chunk_count);
            }
            self.service.modules =
                StorageModulesReadGuard::new(Arc::new(RwLock::new(vec![module])));
            Ok(seeded)
        }
    }

    /// Adds `steps` canonical children on the first leaf batch.
    /// The last child carries `tx_id`. `index` writes each child into the block index.
    /// The closure records the new hashes and counts every batch, including later ones.
    fn advance_tip_once_during_batch(
        fixture: &SweepFixture,
        tx_id: H256,
        chunk_count: u32,
        steps: u64,
        index: bool,
        batches: Arc<AtomicU64>,
        hashes: Arc<std::sync::Mutex<Vec<H256>>>,
    ) -> Arc<dyn Fn(u32, u32) + Send + Sync> {
        let block_tree = fixture.service.block_tree.clone();
        let block_index = fixture.service.block_index.clone();
        let snapshot = Arc::clone(&fixture.snapshot);
        let chunk_size = fixture.service.config.consensus.chunk_size;
        let advanced = Arc::new(AtomicBool::new(false));
        Arc::new(move |_, _| {
            batches.fetch_add(1, Ordering::Relaxed);
            if advanced.swap(true, Ordering::AcqRel) {
                return;
            }
            let mut recorded = Vec::new();
            for step in 0..steps {
                let mut tree = block_tree.write();
                let parent = tree.get_latest_canonical_entry().header().clone();
                let mut child = new_mock_signed_header();
                child.height = parent.height + 1;
                child.previous_block_hash = parent.block_hash;
                child.cumulative_diff = parent.cumulative_diff + U256::from(1);
                let carries_tx = step + 1 == steps;
                if carries_tx {
                    child.data_ledgers[DataLedger::Submit].tx_ids = H256List(vec![tx_id]);
                    child.data_ledgers[DataLedger::Submit].total_chunks =
                        parent.data_ledgers[DataLedger::Submit].total_chunks
                            + u64::from(chunk_count);
                } else {
                    child.data_ledgers[DataLedger::Submit].total_chunks =
                        parent.data_ledgers[DataLedger::Submit].total_chunks;
                }
                child.test_sign();
                let mut transactions = BlockTransactions::default();
                if carries_tx {
                    let mut submit_tx = DataTransactionHeader::default();
                    submit_tx.id = tx_id;
                    submit_tx.data_size = u64::from(chunk_count) * chunk_size;
                    transactions
                        .data_txs
                        .insert(DataLedger::Submit, vec![submit_tx]);
                }
                let sealed = Arc::new(SealedBlock::new_unchecked(
                    Arc::new(child.clone()),
                    transactions,
                ));
                tree.add_common(
                    child.block_hash,
                    &sealed,
                    Arc::new(CommitmentSnapshot::default()),
                    Arc::clone(&snapshot),
                    dummy_ema_snapshot(),
                    ChainState::Onchain,
                )
                .expect("add child during the fold");
                tree.mark_tip(&child.block_hash)
                    .expect("mark child during the fold");
                let hash = child.block_hash;
                let height = child.height;
                drop(tree);
                if index {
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
                }
                recorded.push(hash);
            }
            *hashes.lock().expect("advanced hashes") = recorded;
        })
    }

    /// Adds `steps` empty canonical children. The post-store hook uses this
    /// after the proof store commits.
    fn advance_canonical_tip(block_tree: &BlockTreeReadGuard, steps: u64) {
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
                BlockTransactions::default(),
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

    fn test_db() -> (
        DatabaseProvider,
        irys_testing_utils::utils::tempfile::TempDir,
    ) {
        let temp = TempDirBuilder::new().prefix("proof-sweep-cursor").build();
        let db = DatabaseProvider::for_testing(temp.path(), &temp.path().join("cache"))
            .expect("open test database");
        (db, temp)
    }

    fn seed_roots(db: &DatabaseProvider, keys: &[DataCommitment]) {
        db.update_cache_eyre(|tx| {
            for key in keys {
                tx.put::<CachedDataRoots>(
                    *key,
                    irys_database::db_cache::CachedDataRoot {
                        data_size: 32,
                        txid_set: vec![key.0],
                        ..Default::default()
                    },
                )?;
            }
            Ok(())
        })
        .expect("seed cached roots");
    }

    #[tokio::test]
    async fn budget_split_new_builds_do_not_starve_reanchors() -> eyre::Result<()> {
        let mut fixture = SweepFixture::new_with_partition_chunks(64)?;
        let mut seeded = (0..5)
            .map(|_| fixture.seed_cached_run(2, 0, 2))
            .collect::<eyre::Result<Vec<_>>>()?;
        seeded.sort_by_key(|(commitment, _)| *commitment);
        let mut indexed_hash = fixture.anchor;
        for height in 1..=5 {
            let hash = fixture.push_child(None, 0);
            fixture.index_block(hash, height);
            indexed_hash = hash;
        }
        let tx_entries = seeded
            .iter()
            .map(|(_, cached)| (cached.txid_set[0], 2_u32))
            .collect::<Vec<_>>();
        fixture.push_child_with_txs(&tx_entries);
        // The 5th tx already holds a stale proof anchored at genesis.
        fixture.store_local_proof(&seeded[4].1, 0, 2, fixture.anchor)?;

        fixture.service.tick().await;

        for (_, cached) in &seeded[..4] {
            assert_eq!(
                fixture.stored_local_anchors(cached.txid_set[0])?,
                vec![indexed_hash],
                "each of the 4 new builds stores a proof"
            );
        }
        assert_eq!(
            fixture.stored_local_anchors(seeded[4].1.txid_set[0])?,
            vec![indexed_hash],
            "exhausting new_builds_left must not starve re-anchoring on the same tick"
        );
        Ok(())
    }

    #[tokio::test]
    async fn tick_with_no_cached_commitments_does_not_dirty_the_cursor() -> eyre::Result<()> {
        let mut fixture = SweepFixture::new()?;
        fixture.service.tick().await;
        assert_eq!(fixture.service.cursor, None);
        assert!(!fixture.service.cursor_dirty);
        Ok(())
    }

    #[tokio::test]
    async fn tick_pages_at_the_check_budget_and_wraps_on_the_next_tick() -> eyre::Result<()> {
        let mut fixture = SweepFixture::new()?;
        let keys = (1_u64..=300)
            .map(|value| DataCommitment(H256::from_low_u64_be(value)))
            .collect::<Vec<_>>();
        seed_roots(&fixture.service.db, &keys);
        fixture.service.tick().await;
        assert_eq!(fixture.service.cursor, Some((keys[256], keys[256].0)));
        fixture.service.tick().await;
        assert_eq!(fixture.service.cursor, Some((keys[212], keys[212].0)));
        assert_eq!(
            read_cursor(&fixture.service.db)?,
            Some((keys[212], keys[212].0))
        );
        Ok(())
    }

    #[tokio::test]
    async fn tick_slices_more_than_512_txids_without_advancing_early() -> eyre::Result<()> {
        let mut fixture = SweepFixture::new()?;
        let commitment = DataCommitment(H256::repeat_byte(3));
        let cached = irys_database::db_cache::CachedDataRoot {
            data_size: 32,
            txid_set: (0_u64..513).map(H256::from_low_u64_be).collect(),
            block_set: vec![fixture.anchor],
            expiry_height: None,
            cached_at: UnixTimestamp::now()?,
            data_root: DataRoot(H256::random()),
        };
        fixture.service.db.update_cache_eyre(|tx| {
            tx.put::<CachedDataRoots>(commitment, cached)?;
            Ok(())
        })?;
        assert_eq!(fixture.service.cursor, None);
        fixture.service.tick().await;
        assert_eq!(
            fixture.service.cursor,
            Some((commitment, H256::from_low_u64_be(512)))
        );
        fixture.service.tick().await;
        assert_eq!(
            fixture.service.cursor,
            Some((commitment, H256::from_low_u64_be(511)))
        );
        Ok(())
    }

    #[tokio::test]
    async fn process_commitment_replaces_a_partially_overlapping_dead_proof() -> eyre::Result<()> {
        let mut fixture = SweepFixture::new()?;
        let (commitment, cached) = fixture.seed_cached_run(8, 2, 8)?;
        fixture.store_local_proof(&cached, 0, 6, H256::random())?;
        let mut budget = TickBudget::new();
        let mut stats = SweepStats::default();

        let result = fixture
            .service
            .process_commitment(
                commitment,
                &cached,
                &[(0, 8)],
                0,
                UnixTimestamp::from_secs(0),
                &fixture.snapshot,
                false,
                &mut budget,
                &mut stats,
            )
            .await;

        assert!(!result.stop_tick);
        assert_eq!(stats.stored, 1);
        assert_eq!(budget.new_builds_left, 3);
        assert_eq!(budget.reanchors_left, 4);
        let ranges = fixture.service.db.view_cache_eyre(|tx| {
            Ok(ingress_proofs_by_tx_signer(
                tx,
                commitment.0,
                fixture.service.config.irys_signer().address(),
            )?
            .into_iter()
            .map(|compact| (compact.proof.chunk_start, compact.proof.chunk_end))
            .collect::<Vec<_>>())
        })?;
        assert_eq!(ranges, vec![(2, 8)]);
        Ok(())
    }

    #[tokio::test]
    async fn normal_range_over_remaining_budget_holds_the_commitment() -> eyre::Result<()> {
        let mut fixture = SweepFixture::new()?;
        let (commitment, cached) = fixture.seed_cached_run(8, 0, 8)?;

        let mut no_reanchor_budget = TickBudget {
            reanchors_left: 0,
            leaf_hashes_left: 7,
            ..TickBudget::new()
        };
        let mut stats = SweepStats::default();
        let result = fixture
            .service
            .process_commitment(
                commitment,
                &cached,
                &[(0, 8)],
                0,
                UnixTimestamp::from_secs(0),
                &fixture.snapshot,
                false,
                &mut no_reanchor_budget,
                &mut stats,
            )
            .await;

        assert!(result.stop_tick);
        assert!(result.build_budget_skipped);
        assert!(fixture.service.active_build.is_none());
        assert_eq!(no_reanchor_budget.new_builds_left, 4);
        assert_eq!(stats.large_started, 0);

        let mut renewal_budget = TickBudget {
            leaf_hashes_left: 7,
            ..TickBudget::new()
        };
        let mut renewal_stats = SweepStats::default();
        let renewal_result = fixture
            .service
            .process_commitment(
                commitment,
                &cached,
                &[(0, 8)],
                0,
                UnixTimestamp::from_secs(0),
                &fixture.snapshot,
                false,
                &mut renewal_budget,
                &mut renewal_stats,
            )
            .await;
        assert!(!renewal_result.stop_tick);
        assert!(renewal_result.build_budget_skipped);
        assert_eq!(renewal_budget.new_builds_left, 4);
        assert_eq!(renewal_stats.skipped, 1);
        Ok(())
    }

    #[tokio::test]
    async fn active_large_build_skips_another_large_run_without_holding_the_cursor()
    -> eyre::Result<()> {
        let mut fixture = SweepFixture::new_with_partition_chunks(20_000)?;
        let chunk_count = MAX_INGRESS_PROOF_SWEEP_LEAF_HASHES_PER_TICK + 1;
        let (commitment, cached) = fixture.seed_cached_run(chunk_count, 0, chunk_count)?;
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        fixture.service.active_build = Some(ActiveBuild {
            tx_id: H256::repeat_byte(0xbb),
            data_commitment: DataCommitment(H256::repeat_byte(0xaa)),
            chunk_start: 0,
            chunk_end: 1,
            next_large_candidate: None,
            remaining: Arc::new(AtomicU64::new(1)),
            handle: tokio::task::spawn_blocking(move || {
                release_rx.recv().expect("test releases active build");
                Ok(BuildResult {
                    disposition: BuildDisposition::SkippedFresh,
                    body_chunks: 0,
                })
            }),
        });
        let mut budget = TickBudget::new();
        let mut stats = SweepStats::default();

        let result = fixture
            .service
            .process_commitment(
                commitment,
                &cached,
                &[(0, chunk_count)],
                0,
                UnixTimestamp::from_secs(0),
                &fixture.snapshot,
                false,
                &mut budget,
                &mut stats,
            )
            .await;

        assert!(!result.stop_tick);
        assert_eq!(stats.skipped, 1);
        assert_eq!(budget.new_builds_left, 4);
        let active = fixture.service.active_build.take().expect("active build");
        release_tx.send(()).expect("active build remains alive");
        active.handle.await??;
        Ok(())
    }

    #[tokio::test]
    async fn active_build_tick_keeps_paging_reanchoring_and_skips_second_large_build()
    -> eyre::Result<()> {
        let mut fixture = SweepFixture::new_with_partition_chunks(20_000)?;
        let large_chunks = MAX_INGRESS_PROOF_SWEEP_LEAF_HASHES_PER_TICK + 1;
        let (stale_commitment, stale_cached) = fixture.seed_cached_run(2, 0, 2)?;
        let (large_commitment, large_cached) =
            fixture.seed_cached_run(large_chunks, 0, large_chunks)?;
        let mut indexed_hash = fixture.anchor;
        for height in 1..=5 {
            let hash = fixture.push_child(None, 0);
            fixture.index_block(hash, height);
            indexed_hash = hash;
        }
        fixture.push_child_with_txs(&[
            (stale_cached.txid_set[0], 2),
            (large_cached.txid_set[0], large_chunks),
        ]);
        fixture.store_local_proof(&stale_cached, 0, 2, fixture.anchor)?;

        let active_tx = H256::repeat_byte(0xaa);
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        fixture.service.active_build = Some(ActiveBuild {
            tx_id: active_tx,
            data_commitment: DataCommitment(H256::repeat_byte(0xbb)),
            chunk_start: 0,
            chunk_end: 1,
            next_large_candidate: None,
            remaining: Arc::new(AtomicU64::new(1)),
            handle: tokio::task::spawn_blocking(move || {
                release_rx.recv().expect("test releases active build");
                Ok(BuildResult {
                    disposition: BuildDisposition::SkippedFresh,
                    body_chunks: 0,
                })
            }),
        });
        let start_cursor = if stale_commitment < large_commitment {
            (stale_commitment, stale_cached.txid_set[0])
        } else {
            (large_commitment, large_cached.txid_set[0])
        };
        fixture.service.cursor = Some(start_cursor);

        fixture.service.tick().await;

        assert_eq!(
            fixture.stored_local_anchors(stale_cached.txid_set[0])?,
            vec![indexed_hash],
            "stale proof must re-anchor while a large build is active"
        );
        assert!(
            fixture
                .stored_local_anchors(large_cached.txid_set[0])?
                .is_empty(),
            "second large build must not store while an active build runs"
        );
        let active = fixture
            .service
            .active_build
            .take()
            .expect("original active build remains running");
        assert_eq!(active.tx_id, active_tx);
        release_tx.send(()).expect("release active build");
        active.handle.await??;
        Ok(())
    }

    #[tokio::test]
    async fn active_build_still_builds_small_tx_after_reanchors_exhausted() -> eyre::Result<()> {
        let mut fixture = SweepFixture::new_with_partition_chunks(64)?;
        let mut seeded = (0..5)
            .map(|_| fixture.seed_cached_run(2, 0, 2))
            .collect::<eyre::Result<Vec<_>>>()?;
        seeded.sort_by_key(|(commitment, _)| *commitment);
        let mut indexed_hash = fixture.anchor;
        for height in 1..=5 {
            let hash = fixture.push_child(None, 0);
            fixture.index_block(hash, height);
            indexed_hash = hash;
        }
        let tx_entries = seeded
            .iter()
            .map(|(_, cached)| (cached.txid_set[0], 2_u32))
            .collect::<Vec<_>>();
        fixture.push_child_with_txs(&tx_entries);
        // First 4 txs exhaust reanchors_left; 5th tx needs a small new build.
        for (_, cached) in &seeded[..4] {
            fixture.store_local_proof(cached, 0, 2, fixture.anchor)?;
        }

        let (release_tx, release_rx) = std::sync::mpsc::channel();
        fixture.service.active_build = Some(ActiveBuild {
            tx_id: H256::repeat_byte(0xcc),
            data_commitment: DataCommitment(H256::repeat_byte(0xdd)),
            chunk_start: 0,
            chunk_end: 1,
            next_large_candidate: None,
            remaining: Arc::new(AtomicU64::new(1)),
            handle: tokio::task::spawn_blocking(move || {
                release_rx.recv().expect("test releases active build");
                Ok(BuildResult {
                    disposition: BuildDisposition::SkippedFresh,
                    body_chunks: 0,
                })
            }),
        });

        fixture.service.tick().await;

        for (_, cached) in &seeded[..4] {
            assert_eq!(
                fixture.stored_local_anchors(cached.txid_set[0])?,
                vec![indexed_hash],
                "stale proof must re-anchor during active build"
            );
        }
        assert_eq!(
            fixture.stored_local_anchors(seeded[4].1.txid_set[0])?,
            vec![indexed_hash],
            "small tx later in the page must build in the same tick after reanchors_left hits 0"
        );
        let active = fixture.service.active_build.take().expect("active build");
        release_tx.send(()).expect("release active build");
        active.handle.await??;
        Ok(())
    }

    #[tokio::test]
    async fn active_build_completion_does_not_rewind_wrapped_cursor() -> eyre::Result<()> {
        let run_case = |result_kind: u8| async move {
            let mut fixture = SweepFixture::new_with_partition_chunks(20_000)?;
            let large_chunks = MAX_INGRESS_PROOF_SWEEP_LEAF_HASHES_PER_TICK + 1;
            let (tx2_commitment, tx2_cached) =
                fixture.seed_cached_run(large_chunks, 0, large_chunks)?;
            let tx2_id = tx2_cached.txid_set[0];
            let tx0_commitment = DataCommitment(H256::from_low_u64_be(1));
            // Find a real DataRoot for tx1 whose commitment satisfies tx0 < tx1 < tx2.
            let tx1_data_size = 2 * fixture.service.config.consensus.chunk_size;
            let (tx1_tree_root, tx1_commitment) = loop {
                let root = DataRoot(H256::random());
                let commitment = irys_types::data_tree::data_commitment(
                    &fixture.service.config.data_tree_geometry(),
                    root,
                    tx1_data_size,
                );
                if tx0_commitment < commitment && commitment < tx2_commitment {
                    break (root, commitment);
                }
            };
            let tx1_id = tx1_commitment.0;
            let tx1_cached = irys_database::db_cache::CachedDataRoot {
                data_size: tx1_data_size,
                txid_set: vec![tx1_id],
                block_set: vec![fixture.anchor],
                expiry_height: None,
                cached_at: UnixTimestamp::now()?,
                data_root: tx1_tree_root,
            };
            let address = fixture.service.config.irys_signer().address();
            fixture.service.db.update_cache_eyre(|tx| {
                tx.put::<CachedDataRoots>(tx1_commitment, tx1_cached.clone())?;
                for offset in 0_u32..2 {
                    irys_database::cache_chunk(
                        tx,
                        &UnpackedChunk {
                            data_root: tx1_tree_root,
                            data_size: tx1_data_size,
                            data_path: Base64::default(),
                            bytes: Base64(vec![u8::try_from(offset).unwrap_or(0); 32]),
                            tx_offset: TxChunkOffset::from(offset),
                        },
                        &fixture.service.config.data_tree_geometry(),
                    )?;
                    irys_database::store_signer_chunk_root(
                        tx,
                        tx1_commitment,
                        address,
                        TxChunkOffset::from(offset),
                        generate_signer_chunk_root(
                            &fixture.service.config.data_tree_geometry(),
                            &[u8::try_from(offset).unwrap_or(0); 32],
                            address,
                        )?,
                    )?;
                }
                Ok(())
            })?;

            // Seed 255 dummy keys (tx0 + 254 keys > tx2) so total = 257 commitments.
            // Starting at tx2 (index 2) pages 256 commitments [tx2, high_1..254, tx0]
            // and wraps cursor exactly onto tx1 (index 1) with tx1 < tx2.
            let mut dummies = Vec::with_capacity(255);
            dummies.push(tx0_commitment);
            for idx in 1_u64..=254 {
                let mut bytes = [0xff_u8; 32];
                bytes[24..].copy_from_slice(&(u64::MAX - 255 + idx).to_be_bytes());
                let key = DataCommitment(H256(bytes));
                assert!(key > tx2_commitment);
                dummies.push(key);
            }
            seed_roots(&fixture.service.db, &dummies);
            fixture.push_child_with_txs(&[(tx2_id, large_chunks)]);

            let (started_tx, started_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let started_once = Arc::new(AtomicBool::new(false));
            let release_timed_out = Arc::new(AtomicBool::new(false));
            let observer_timed_out = Arc::clone(&release_timed_out);
            let release_rx = Arc::new(std::sync::Mutex::new(release_rx));
            fixture.service.build_batch_observer = Some(Arc::new(move |_, _| {
                if !started_once.swap(true, Ordering::AcqRel) {
                    let _ = started_tx.send(());
                    if matches!(
                        release_rx
                            .lock()
                            .expect("release lock")
                            .recv_timeout(Duration::from_secs(5)),
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                    ) {
                        observer_timed_out.store(true, Ordering::Release);
                    }
                }
            }));
            fixture.service.cursor = Some((tx2_commitment, tx2_id));

            // Tick 1 starts the large build on tx2 and wraps cursor onto tx1 < tx2.
            fixture.service.tick().await;
            assert!(
                !release_timed_out.load(Ordering::Acquire),
                "observer timed out waiting for release; tick() may have awaited the large worker"
            );
            started_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("large build did not enter first batch before timeout");
            let wrapped_cursor = (tx1_commitment, tx1_id);
            assert_eq!(fixture.service.cursor, Some(wrapped_cursor));
            assert!(fixture.service.active_build.is_some());

            match result_kind {
                0 => {
                    // Fail the running build by evicting its chunks before releasing it.
                    fixture.service.db.update_cache_eyre(|tx| {
                        tx.delete::<CachedChunksIndex>(tx2_commitment, None)?;
                        Ok(())
                    })?;
                    release_tx.send(()).expect("release active build");
                    while !fixture
                        .service
                        .active_build
                        .as_ref()
                        .expect("active build")
                        .handle
                        .is_finished()
                    {
                        tokio::task::yield_now().await;
                    }
                    // Place tx1 on a tip past the signing floor so tick() stops at tx1 if cursor stayed on tx1.
                    for _ in 0..4 {
                        fixture.push_child(None, 0);
                    }
                    fixture.push_child(Some(tx1_id), 2);
                    fixture.service.tick().await;
                    assert_eq!(
                        fixture.service.cursor,
                        Some(wrapped_cursor),
                        "failed large build must not rewind wrapped cursor back to tx2"
                    );
                }
                1 => {
                    // RejectedOverLimit completion with shutdown=true inspects post-reap cursor directly.
                    release_tx.send(()).expect("release real build");
                    let old = fixture.service.active_build.take().expect("active build");
                    let _ = old.handle.await;
                    fixture.service.active_build = Some(ActiveBuild {
                        tx_id: tx2_id,
                        data_commitment: tx2_commitment,
                        chunk_start: 0,
                        chunk_end: large_chunks,
                        next_large_candidate: None,
                        remaining: Arc::new(AtomicU64::new(0)),
                        handle: tokio::task::spawn_blocking(|| {
                            Ok(BuildResult {
                                disposition: BuildDisposition::Stored(
                                    StoreOutcome::RejectedOverLimit,
                                ),
                                body_chunks: 0,
                            })
                        }),
                    });
                    while !fixture
                        .service
                        .active_build
                        .as_ref()
                        .expect("active build")
                        .handle
                        .is_finished()
                    {
                        tokio::task::yield_now().await;
                    }
                    fixture.service.shutdown.store(true, Ordering::Release);
                    fixture.service.tick().await;
                    assert_eq!(
                        fixture.service.cursor,
                        Some(wrapped_cursor),
                        "RejectedOverLimit must not rewind wrapped cursor"
                    );
                    assert_eq!(read_cursor(&fixture.service.db)?, Some(wrapped_cursor));
                }
                2 => {
                    // Shutdown-abort during tick().
                    fixture.service.shutdown.store(true, Ordering::Release);
                    release_tx.send(()).expect("release active build");
                    while !fixture
                        .service
                        .active_build
                        .as_ref()
                        .expect("active build")
                        .handle
                        .is_finished()
                    {
                        tokio::task::yield_now().await;
                    }
                    fixture.service.tick().await;
                    assert_eq!(
                        fixture.service.cursor,
                        Some(wrapped_cursor),
                        "shutdown-aborted active build in tick() must not rewind wrapped cursor"
                    );
                    assert_eq!(read_cursor(&fixture.service.db)?, Some(wrapped_cursor));
                }
                _ => {
                    // Shutdown-abort during finish_shutdown().
                    fixture.service.shutdown.store(true, Ordering::Release);
                    release_tx.send(()).expect("release active build");
                    fixture.service.finish_shutdown().await;
                    assert_eq!(
                        fixture.service.cursor,
                        Some(wrapped_cursor),
                        "finish_shutdown() must not rewind wrapped cursor"
                    );
                    assert_eq!(read_cursor(&fixture.service.db)?, Some(wrapped_cursor));
                }
            }
            Ok::<_, eyre::Report>(())
        };

        for kind in 0_u8..4 {
            run_case(kind).await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn failed_large_build_advances_to_the_later_work_unit() -> eyre::Result<()> {
        let mut fixture = SweepFixture::new_with_partition_chunks(20_000)?;
        let chunk_count = MAX_INGRESS_PROOF_SWEEP_LEAF_HASHES_PER_TICK + 1;
        let (commitment, mut cached) = fixture.seed_cached_run(chunk_count, 0, chunk_count)?;
        let first_tx = H256::from_low_u64_be(1);
        let later_tx = H256::from_low_u64_be(2);
        cached.txid_set = vec![first_tx, later_tx];
        fixture.service.db.update_cache_eyre(|tx| {
            tx.put::<CachedDataRoots>(commitment, cached.clone())?;
            Ok(())
        })?;

        {
            let mut tree = fixture.service.block_tree.write();
            let parent = tree.get_latest_canonical_entry().header().clone();
            let mut child = new_mock_signed_header();
            child.height = parent.height + 1;
            child.previous_block_hash = parent.block_hash;
            child.cumulative_diff = parent.cumulative_diff + U256::from(1);
            child.data_ledgers[DataLedger::Submit].tx_ids = H256List(vec![first_tx, later_tx]);
            child.data_ledgers[DataLedger::Submit].total_chunks = u64::from(chunk_count) * 2;
            child.test_sign();
            let headers = [first_tx, later_tx]
                .into_iter()
                .map(|tx_id| {
                    let mut tx = DataTransactionHeader::default();
                    tx.id = tx_id;
                    tx.data_size = cached.data_size;
                    tx
                })
                .collect();
            let mut transactions = BlockTransactions::default();
            transactions.data_txs.insert(DataLedger::Submit, headers);
            let sealed = Arc::new(SealedBlock::new_unchecked(
                Arc::new(child.clone()),
                transactions,
            ));
            tree.add_common(
                child.block_hash,
                &sealed,
                Arc::new(CommitmentSnapshot::default()),
                Arc::clone(&fixture.snapshot),
                dummy_ema_snapshot(),
                ChainState::Onchain,
            )?;
            tree.mark_tip(&child.block_hash)?;
        }

        let later_pair = (commitment, later_tx);
        // Cursor already advanced onto later_tx when first_tx started; reaping first_tx's
        // failure preserves cursor on later_tx so later_tx starts immediately.
        fixture.service.cursor = Some(later_pair);
        fixture.service.active_build = Some(ActiveBuild {
            tx_id: first_tx,
            data_commitment: commitment,
            chunk_start: 0,
            chunk_end: chunk_count,
            next_large_candidate: None,
            remaining: Arc::new(AtomicU64::new(1)),
            handle: tokio::task::spawn_blocking(|| eyre::bail!("terminal build failure")),
        });
        while !fixture
            .service
            .active_build
            .as_ref()
            .expect("active build")
            .handle
            .is_finished()
        {
            tokio::task::yield_now().await;
        }

        fixture.service.tick().await;

        let active = fixture
            .service
            .active_build
            .take()
            .expect("later build starts");
        assert_eq!(active.tx_id, later_tx);
        // Page loop scanned both later_tx and first_tx and wrapped back to later_tx.
        assert_eq!(fixture.service.cursor, Some(later_pair));
        fixture.service.shutdown.store(true, Ordering::Release);
        let _ = active.handle.await;
        Ok(())
    }

    #[tokio::test]
    async fn starting_a_large_build_continues_with_later_runs() -> eyre::Result<()> {
        let mut fixture = SweepFixture::new_with_partition_chunks(20_000)?;
        let previous = DataCommitment(H256::repeat_byte(0x01));
        fixture.service.cursor = Some((previous, H256::zero()));
        let large_end = MAX_INGRESS_PROOF_SWEEP_LEAF_HASHES_PER_TICK + 1;
        let small_start = large_end + 1;
        let chunk_count = small_start + 1;
        let mut offsets = (0..large_end).collect::<Vec<_>>();
        offsets.push(small_start);
        let (commitment, cached) = fixture.seed_cached_offsets(chunk_count, &offsets)?;
        let mut budget = TickBudget::new();
        let mut stats = SweepStats::default();

        let result = fixture
            .service
            .process_commitment(
                commitment,
                &cached,
                &[(0, chunk_count)],
                0,
                UnixTimestamp::from_secs(0),
                &fixture.snapshot,
                false,
                &mut budget,
                &mut stats,
            )
            .await;

        assert!(!result.stop_tick);
        assert_eq!(budget.new_builds_left, 2);
        assert_eq!(budget.reanchors_left, 4);
        fixture
            .service
            .advance_cursor((commitment, cached.txid_set[0]));
        assert_eq!(
            fixture.service.cursor,
            Some((commitment, cached.txid_set[0]))
        );
        assert_eq!(stats.large_started, 1);
        let ranges = fixture.service.db.view_cache_eyre(|tx| {
            Ok(ingress_proofs_by_tx_signer(
                tx,
                commitment.0,
                fixture.service.config.irys_signer().address(),
            )?
            .into_iter()
            .map(|compact| (compact.proof.chunk_start, compact.proof.chunk_end))
            .collect::<Vec<_>>())
        })?;
        assert!(ranges.contains(&(small_start, chunk_count)));
        let active = fixture.service.active_build.take().expect("large build");
        active.handle.await??;
        Ok(())
    }

    #[tokio::test]
    async fn capacity_excludes_a_leaf_only_range() -> eyre::Result<()> {
        let mut fixture = SweepFixture::new()?;
        let (commitment, cached) = fixture.seed_cached_run(2, 0, 2)?;
        fixture.service.db.update_cache_eyre(|tx| {
            tx.clear::<CachedChunksIndex>()?;
            tx.clear::<CachedChunks>()?;
            Ok(())
        })?;
        let mut budget = TickBudget::new();
        let mut stats = SweepStats::default();

        let result = fixture
            .service
            .process_commitment(
                commitment,
                &cached,
                &[(0, 2)],
                0,
                UnixTimestamp::from_secs(0),
                &fixture.snapshot,
                true,
                &mut budget,
                &mut stats,
            )
            .await;

        assert!(!result.stop_tick);
        assert_eq!(budget.new_builds_left, 4);
        assert_eq!(stats.stored + stats.reanchored, 0);
        assert!(fixture.service.db.view_cache_eyre(|tx| {
            Ok(ingress_proofs_by_tx_signer(
                tx,
                commitment.0,
                fixture.service.config.irys_signer().address(),
            )?
            .is_empty())
        })?);
        Ok(())
    }

    #[tokio::test]
    async fn process_tx_fast_skips_when_new_builds_exhausted_without_scanning_bodies()
    -> eyre::Result<()> {
        // Case A: new_builds_left == 0, no own proofs, shutdown set so any module/MDBX scan bails.
        let mut fixture = SweepFixture::new()?;
        let (commitment, cached) = fixture.seed_cached_run(2, 0, 2)?;
        fixture.service.shutdown.store(true, Ordering::Release);
        let mut budget = TickBudget {
            new_builds_left: 0,
            reanchors_left: 4,
            ..TickBudget::new()
        };
        let mut stats = SweepStats::default();
        let result = fixture
            .service
            .process_commitment(
                commitment,
                &cached,
                &[(0, 2)],
                0,
                UnixTimestamp::from_secs(0),
                &fixture.snapshot,
                true,
                &mut budget,
                &mut stats,
            )
            .await;
        assert!(!result.stop_tick);
        assert!(result.build_budget_skipped);
        assert_eq!(stats.skipped, 1);
        assert_eq!(stats.body_chunks, 0);
        assert_eq!(stats.failed, 0);
        assert_eq!(fixture.service.build_range_calls.load(Ordering::SeqCst), 0);

        // Case B: partial fresh proof only (no live_stale/dead) also fast-skips.
        fixture.store_local_proof(&cached, 0, 1, fixture.anchor)?;
        let mut stats = SweepStats::default();
        let result = fixture
            .service
            .process_commitment(
                commitment,
                &cached,
                &[(0, 2)],
                0,
                UnixTimestamp::from_secs(0),
                &fixture.snapshot,
                true,
                &mut budget,
                &mut stats,
            )
            .await;
        assert!(!result.stop_tick);
        assert!(result.build_budget_skipped);
        assert_eq!(stats.skipped, 1);
        assert_eq!(stats.body_chunks, 0);
        assert_eq!(stats.failed, 0);

        // Case C: leaf_hashes_left == 0 while active_build is running (no small or large build can run).
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        fixture.service.active_build = Some(ActiveBuild {
            tx_id: H256::repeat_byte(0xee),
            data_commitment: DataCommitment(H256::repeat_byte(0xef)),
            chunk_start: 0,
            chunk_end: 1,
            next_large_candidate: None,
            remaining: Arc::new(AtomicU64::new(1)),
            handle: tokio::task::spawn_blocking(move || {
                let _ = release_rx.recv();
                Ok(BuildResult {
                    disposition: BuildDisposition::SkippedFresh,
                    body_chunks: 0,
                })
            }),
        });
        let mut exhausted_budget = TickBudget {
            new_builds_left: 4,
            reanchors_left: 4,
            leaf_hashes_left: 0,
            body_chunks_left: 0,
        };
        let mut stats = SweepStats::default();
        let result = fixture
            .service
            .process_commitment(
                commitment,
                &cached,
                &[(0, 2)],
                0,
                UnixTimestamp::from_secs(0),
                &fixture.snapshot,
                true,
                &mut exhausted_budget,
                &mut stats,
            )
            .await;
        assert!(!result.stop_tick);
        assert!(result.build_budget_skipped);
        assert_eq!(stats.skipped, 1);
        assert_eq!(stats.body_chunks, 0);
        assert_eq!(stats.failed, 0);
        let active = fixture.service.active_build.take().expect("active build");
        release_tx.send(()).expect("release active build");
        active.handle.await??;
        Ok(())
    }

    #[tokio::test]
    async fn process_tx_still_reanchors_stale_proof_when_new_builds_exhausted() -> eyre::Result<()>
    {
        let mut fixture = SweepFixture::new()?;
        let (commitment, cached) = fixture.seed_cached_run(4, 0, 4)?;
        let (indexed_hash, indexed_height, latest_hash) =
            fixture.migrated_parent_under_tip(cached.txid_set[0], 4);
        fixture.store_local_proof(&cached, 0, 4, fixture.anchor)?;
        let mut budget = TickBudget {
            new_builds_left: 0,
            reanchors_left: 4,
            ..TickBudget::new()
        };
        let mut stats = SweepStats::default();

        let result = fixture
            .service
            .process_tx(
                cached.txid_set[0],
                commitment,
                &cached,
                &[(0, 4)],
                latest_hash,
                indexed_height + 1,
                UnixTimestamp::from_secs(0),
                &fixture.snapshot,
                false,
                &mut budget,
                TxDeferral::default(),
                &mut stats,
            )
            .await;

        assert!(!result.stop_tick);
        assert_eq!(stats.reanchored, 1);
        assert_eq!(budget.reanchors_left, 3);
        assert_eq!(
            fixture.stored_local_anchors(cached.txid_set[0])?,
            vec![indexed_hash]
        );
        Ok(())
    }

    #[tokio::test]
    async fn fresh_full_proof_skips_range_scans() -> eyre::Result<()> {
        let mut fixture = SweepFixture::new()?;
        let (commitment, cached) = fixture.seed_cached_run(2, 0, 2)?;
        fixture.store_local_proof(&cached, 0, 2, fixture.anchor)?;
        fixture.service.shutdown.store(true, Ordering::Release);
        let mut budget = TickBudget::new();
        let mut stats = SweepStats::default();

        let result = fixture
            .service
            .process_commitment(
                commitment,
                &cached,
                &[(0, 2)],
                0,
                UnixTimestamp::from_secs(0),
                &fixture.snapshot,
                false,
                &mut budget,
                &mut stats,
            )
            .await;

        assert!(!result.stop_tick);
        assert_eq!(stats.skipped, 1);
        assert_eq!(budget.new_builds_left, 4);
        Ok(())
    }

    #[tokio::test]
    async fn lease_contention_does_not_pin_the_commitment() -> eyre::Result<()> {
        let mut fixture = SweepFixture::new()?;
        let (commitment, cached) = fixture.seed_cached_run(2, 0, 2)?;
        let lease = fixture
            .service
            .generation_state
            .try_acquire(cached.txid_set[0], commitment, 0, 2)
            .expect("test owns the range");
        let mut budget = TickBudget::new();
        let mut stats = SweepStats::default();

        let result = fixture
            .service
            .process_commitment(
                commitment,
                &cached,
                &[(0, 2)],
                0,
                UnixTimestamp::from_secs(0),
                &fixture.snapshot,
                false,
                &mut budget,
                &mut stats,
            )
            .await;

        assert!(!result.stop_tick);
        assert_eq!(stats.lease_deferred, 1);
        assert_eq!(budget.new_builds_left, 4);
        drop(lease);
        Ok(())
    }

    #[tokio::test]
    async fn wider_held_run_replaces_a_dead_narrow_proof() -> eyre::Result<()> {
        let mut fixture = SweepFixture::new()?;
        let (commitment, cached) = fixture.seed_cached_run(2, 0, 2)?;
        fixture.store_local_proof(&cached, 0, 1, H256::random())?;
        let mut budget = TickBudget::new();
        let mut stats = SweepStats::default();

        let result = fixture
            .service
            .process_commitment(
                commitment,
                &cached,
                &[(0, 2)],
                0,
                UnixTimestamp::from_secs(0),
                &fixture.snapshot,
                false,
                &mut budget,
                &mut stats,
            )
            .await;

        assert!(!result.stop_tick);
        assert_eq!(stats.stored, 1);
        let ranges = fixture.service.db.view_cache_eyre(|tx| {
            Ok(ingress_proofs_by_tx_signer(
                tx,
                commitment.0,
                fixture.service.config.irys_signer().address(),
            )?
            .into_iter()
            .map(|compact| (compact.proof.chunk_start, compact.proof.chunk_end))
            .collect::<Vec<_>>())
        })?;
        assert_eq!(ranges, vec![(0, 2)]);
        Ok(())
    }

    #[tokio::test]
    async fn narrower_held_run_inside_live_stale_proof_skips_build() -> eyre::Result<()> {
        let mut fixture = SweepFixture::new()?;
        let (commitment, cached) = fixture.seed_cached_run(4, 1, 3)?;
        fixture.tip_advance_hook(cached.txid_set[0], 4, false)(0, 4);
        {
            let mut tree = fixture.service.block_tree.write();
            let tip = tree.tip;
            let metadata = tree.blocks.get_mut(&tip).expect("advanced tip");
            let mut header = (**metadata.block.header()).clone();
            header.height = 5;
            metadata.block = Arc::new(SealedBlock::new_unchecked(
                Arc::new(header),
                (**metadata.block.transactions()).clone(),
            ));
            tree.mark_tip(&tip)?;
        }
        fixture.store_local_proof(&cached, 0, 4, fixture.anchor)?;
        for height in 1_u64..=5 {
            fixture.index_block(H256::from_low_u64_be(height), height);
        }
        let build_batches = Arc::new(AtomicU64::new(0));
        let observed_batches = Arc::clone(&build_batches);
        fixture.service.build_batch_observer = Some(Arc::new(move |_, _| {
            observed_batches.fetch_add(1, Ordering::SeqCst);
        }));
        let mut budget = TickBudget::new();
        let mut stats = SweepStats::default();

        let result = fixture
            .service
            .process_commitment(
                commitment,
                &cached,
                &[(0, 4)],
                5,
                UnixTimestamp::from_secs(0),
                &fixture.snapshot,
                false,
                &mut budget,
                &mut stats,
            )
            .await;

        assert!(!result.stop_tick);
        assert_eq!(budget.new_builds_left, 4);
        assert_eq!(budget.reanchors_left, 4);
        assert_eq!(build_batches.load(Ordering::SeqCst), 0);
        assert_eq!(stats.duplicate, 1);
        Ok(())
    }

    #[tokio::test]
    async fn exact_live_stale_held_run_reanchors() -> eyre::Result<()> {
        let mut fixture = SweepFixture::new()?;
        let (commitment, cached) = fixture.seed_cached_run(4, 0, 4)?;
        let (indexed_hash, indexed_height, latest_hash) =
            fixture.migrated_parent_under_tip(cached.txid_set[0], 4);
        fixture.store_local_proof(&cached, 0, 4, fixture.anchor)?;
        let mut budget = TickBudget::new();
        let mut stats = SweepStats::default();

        let result = fixture
            .service
            .process_tx(
                cached.txid_set[0],
                commitment,
                &cached,
                &[(0, 4)],
                latest_hash,
                indexed_height + 1,
                UnixTimestamp::from_secs(0),
                &fixture.snapshot,
                false,
                &mut budget,
                TxDeferral::default(),
                &mut stats,
            )
            .await;

        assert!(!result.stop_tick);
        assert_eq!(budget.reanchors_left, 3);
        assert_eq!(budget.new_builds_left, 4);
        assert_eq!(stats.reanchored, 1);
        let anchors = fixture.service.db.view_cache_eyre(|tx| {
            Ok(ingress_proofs_by_tx_signer(
                tx,
                cached.txid_set[0],
                fixture.service.config.irys_signer().address(),
            )?
            .into_iter()
            .map(|compact| compact.proof.anchor)
            .collect::<Vec<_>>())
        })?;
        assert_eq!(anchors, vec![indexed_hash]);
        assert_ne!(indexed_hash, latest_hash);
        Ok(())
    }

    #[tokio::test]
    async fn final_run_exhausting_signature_budget_does_not_hold_cursor() -> eyre::Result<()> {
        let mut fixture = SweepFixture::new()?;
        let (commitment, cached) = fixture.seed_cached_run(2, 0, 2)?;
        let mut budget = TickBudget {
            reanchors_left: 0,
            new_builds_left: 1,
            ..TickBudget::new()
        };
        let mut stats = SweepStats::default();
        let result = fixture
            .service
            .process_commitment(
                commitment,
                &cached,
                &[(0, 2)],
                0,
                UnixTimestamp::from_secs(0),
                &fixture.snapshot,
                false,
                &mut budget,
                &mut stats,
            )
            .await;
        assert_eq!(budget.new_builds_left, 0);
        assert!(!result.stop_tick);
        Ok(())
    }

    #[tokio::test]
    async fn assigned_run_precedes_a_wider_unassigned_run_at_the_signature_limit()
    -> eyre::Result<()> {
        let mut fixture = SweepFixture::new()?;
        let local_address = fixture.service.config.irys_signer().address();
        Arc::make_mut(&mut fixture.snapshot)
            .partition_assignments
            .data_partitions
            .insert(
                H256::repeat_byte(0x44),
                PartitionAssignment {
                    partition_hash: H256::repeat_byte(0x44),
                    miner_address: local_address,
                    ledger_id: Some(irys_types::DataLedger::Submit.into()),
                    slot_index: Some(0),
                    packing: irys_types::partition_packing::PartitionPacking::legacy(
                        &fixture.service.config.consensus,
                    ),
                },
            );
        let offsets = [0, 1, 3, 4, 5, 6, 7, 8, 9];
        let (commitment, cached) = fixture.seed_cached_offsets(10, &offsets)?;
        assert_eq!(
            assigned_slot_ranges_to_prove(
                &fixture.service.config,
                UnixTimestamp::from_secs(0),
                &fixture.snapshot,
                local_address,
                &[(8, 10)],
            )
            .into_iter()
            .map(|range| (range.chunk_start, range.chunk_end))
            .collect::<Vec<_>>(),
            vec![(0, 2)]
        );
        let mut budget = TickBudget {
            reanchors_left: 0,
            new_builds_left: 1,
            ..TickBudget::new()
        };
        let mut stats = SweepStats::default();

        let result = fixture
            .service
            .process_commitment(
                commitment,
                &cached,
                &[(8, 10)],
                0,
                UnixTimestamp::from_secs(0),
                &fixture.snapshot,
                false,
                &mut budget,
                &mut stats,
            )
            .await;

        assert!(result.stop_tick);
        let ranges = fixture.service.db.view_cache_eyre(|tx| {
            Ok(
                ingress_proofs_by_tx_signer(tx, commitment.0, local_address)?
                    .into_iter()
                    .map(|compact| (compact.proof.chunk_start, compact.proof.chunk_end))
                    .collect::<Vec<_>>(),
            )
        })?;
        assert_eq!(ranges, vec![(0, 2)]);
        Ok(())
    }

    #[tokio::test]
    async fn module_rebuild_unions_placements_and_verifies_the_proof() -> eyre::Result<()> {
        let mut fixture = SweepFixture::new()?;
        let (commitment, cached, modules, chunks) = fixture.seed_straddling_module_copy(9, true)?;
        assert!(
            crate::ingress_proof_coverage::live_submit_modules_hold_proof_range(
                &modules,
                commitment,
                cached.data_size,
                &[(9, 2)],
                0,
                2,
            )?
        );
        assert!(
            !crate::ingress_proof_coverage::live_submit_modules_hold_proof_range(
                &modules[..1],
                commitment,
                cached.data_size,
                &[(9, 2)],
                0,
                2,
            )?
        );
        let mut budget = TickBudget::new();
        let mut stats = SweepStats::default();
        let result = fixture
            .service
            .process_commitment(
                commitment,
                &cached,
                &[(9, 2)],
                0,
                UnixTimestamp::from_secs(0),
                &fixture.snapshot,
                true,
                &mut budget,
                &mut stats,
            )
            .await;
        assert!(!result.stop_tick);
        assert_eq!(stats.stored, 1);
        assert_eq!(stats.body_chunks, 2);
        let proof = fixture.service.db.view_cache_eyre(|tx| {
            Ok(ingress_proofs_by_tx_signer(
                tx,
                commitment.0,
                fixture.service.config.irys_signer().address(),
            )?
            .into_iter()
            .next()
            .expect("module rebuild stores a proof")
            .proof
            .clone())
        })?;
        assert_eq!(
            irys_types::ingress::verify_ingress_proof_range(
                &proof,
                &chunks,
                fixture.service.config.consensus.chain_id,
                &fixture.service.config.data_tree_geometry(),
                fixture.service.config.irys_signer().address(),
            )?,
            fixture.service.config.irys_signer().address(),
        );
        Ok(())
    }

    #[tokio::test]
    async fn module_rebuild_skips_corrupt_durable_body() -> eyre::Result<()> {
        let mut fixture = SweepFixture::new()?;
        let (commitment, cached, modules, _) = fixture.seed_straddling_module_copy(9, true)?;
        assert!(modules[0].write_chunk(
            PartitionChunkOffset::from(9),
            vec![0xA5; 32],
            irys_domain::ChunkType::Data,
        ));
        modules[0].force_sync_pending_chunks()?;

        let mut request = fixture.build_request(commitment, &cached, 0, 2);
        request.modules = modules;
        request.placements = vec![(9, 2)];
        let mut roots = BTreeMap::new();
        let mut body_chunks = 0;
        fill_module_leaf_batch(&request, 0, 2, &mut roots, &mut body_chunks)?;
        assert!(!roots.contains_key(&0));
        assert!(roots.contains_key(&1));
        assert_eq!(body_chunks, 1);
        drop(request);

        let mut budget = TickBudget::new();
        let mut stats = SweepStats::default();
        let result = fixture
            .service
            .process_commitment(
                commitment,
                &cached,
                &[(9, 2)],
                0,
                UnixTimestamp::from_secs(0),
                &fixture.snapshot,
                true,
                &mut budget,
                &mut stats,
            )
            .await;
        assert!(!result.stop_tick);
        assert!(result.build_stalled);
        assert_eq!(stats.failed, 1);
        fixture.service.db.view_cache_eyre(|tx| {
            assert_eq!(tx.entries::<CachedIngressChunkRoots>()?, 0);
            assert!(
                ingress_proofs_by_tx_signer(
                    tx,
                    commitment.0,
                    fixture.service.config.irys_signer().address(),
                )?
                .is_empty()
            );
            Ok(())
        })?;
        Ok(())
    }

    #[tokio::test]
    async fn module_union_handles_zero_anchor_lag_holes_and_overflow() -> eyre::Result<()> {
        let mut zero = SweepFixture::new_with_partition_chunks(1)?;
        let (commitment, cached, modules, _) = zero.seed_straddling_module_copy(0, true)?;
        assert!(
            crate::ingress_proof_coverage::live_submit_modules_hold_proof_range(
                &modules,
                commitment,
                cached.data_size,
                &[(0, 2)],
                0,
                2,
            )?
        );
        assert!(
            !crate::ingress_proof_coverage::live_submit_modules_hold_proof_range(
                &modules[..1],
                commitment,
                cached.data_size,
                &[(0, 2)],
                0,
                2,
            )?
        );

        let mut lagged = SweepFixture::new()?;
        let (commitment, cached, modules, _) = lagged.seed_straddling_module_copy(9, false)?;
        assert!(
            !crate::ingress_proof_coverage::live_submit_modules_hold_proof_range(
                &modules,
                commitment,
                cached.data_size,
                &[(9, 2)],
                0,
                2,
            )?
        );
        assert!(
            crate::ingress_proof_coverage::live_submit_modules_hold_proof_range(
                &modules,
                commitment,
                cached.data_size,
                &[(u64::MAX, 2)],
                0,
                2,
            )
            .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn disjoint_runs_converge_to_a_stable_limit_of_eight() -> eyre::Result<()> {
        let mut fixture = SweepFixture::new()?;
        let offsets = (0_u32..10).map(|index| index * 2).collect::<Vec<_>>();
        let (commitment, cached) = fixture.seed_cached_offsets(20, &offsets)?;
        for expected_total in [4_u64, 8, 8] {
            let mut budget = TickBudget::new();
            let mut stats = SweepStats::default();
            fixture
                .service
                .process_commitment(
                    commitment,
                    &cached,
                    &[(0, 20)],
                    0,
                    UnixTimestamp::from_secs(0),
                    &fixture.snapshot,
                    false,
                    &mut budget,
                    &mut stats,
                )
                .await;
            let count = fixture.service.db.view_cache_eyre(|tx| {
                Ok(ingress_proofs_by_tx_signer(
                    tx,
                    commitment.0,
                    fixture.service.config.irys_signer().address(),
                )?
                .len())
            })?;
            assert_eq!(u64::try_from(count)?, expected_total);
        }
        let ranges = fixture.service.db.view_cache_eyre(|tx| {
            Ok(ingress_proofs_by_tx_signer(
                tx,
                commitment.0,
                fixture.service.config.irys_signer().address(),
            )?
            .into_iter()
            .map(|compact| (compact.proof.chunk_start, compact.proof.chunk_end))
            .collect::<Vec<_>>())
        })?;
        assert_eq!(
            ranges,
            offsets[..8]
                .iter()
                .map(|offset| (*offset, *offset + 1))
                .collect::<Vec<_>>()
        );
        Ok(())
    }

    #[tokio::test]
    async fn one_proof_is_reused_across_two_placements_and_a_moved_submit_offset()
    -> eyre::Result<()> {
        let mut fixture = SweepFixture::new()?;
        let (commitment, cached) = fixture.seed_cached_run(2, 0, 2)?;
        for placements in [vec![(0, 2), (10, 2)], vec![(20, 2)]] {
            let mut budget = TickBudget::new();
            let mut stats = SweepStats::default();
            fixture
                .service
                .process_commitment(
                    commitment,
                    &cached,
                    &placements,
                    0,
                    UnixTimestamp::from_secs(0),
                    &fixture.snapshot,
                    false,
                    &mut budget,
                    &mut stats,
                )
                .await;
        }
        let proofs = fixture.service.db.view_cache_eyre(|tx| {
            ingress_proofs_by_tx_signer(
                tx,
                commitment.0,
                fixture.service.config.irys_signer().address(),
            )
        })?;
        assert_eq!(proofs.len(), 1);
        assert_eq!(
            (proofs[0].proof.chunk_start, proofs[0].proof.chunk_end),
            (0, 2)
        );
        Ok(())
    }

    #[test]
    fn build_range_skips_a_fresh_covering_proof_without_hashing() -> eyre::Result<()> {
        let fixture = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async { SweepFixture::new() })?;
        let (commitment, cached) = fixture.seed_cached_run(2, 0, 2)?;
        fixture.store_local_proof(&cached, 0, 2, fixture.anchor)?;
        let remaining = Arc::new(AtomicU64::new(2));
        let mut request = fixture.build_request(commitment, &cached, 0, 2);
        request.remaining = Arc::clone(&remaining);
        let result = build_range(request)?;
        assert!(matches!(result.disposition, BuildDisposition::SkippedFresh));
        assert_eq!(result.body_chunks, 0);
        assert_eq!(remaining.load(Ordering::Acquire), 2);
        Ok(())
    }

    #[tokio::test]
    async fn exact_root_copy_discovery_reads_no_bodies_and_folds_no_leaves() -> eyre::Result<()> {
        let mut fixture = SweepFixture::new()?;
        let (commitment, mut cached) = fixture.seed_cached_run(2, 0, 2)?;
        let source_tx = cached.txid_set[0];
        let target_tx = H256::repeat_byte(0x73);
        cached.txid_set.push(target_tx);
        fixture.service.db.update_cache_eyre(|tx| {
            tx.put::<CachedDataRoots>(commitment, cached.clone())?;
            Ok(())
        })?;
        let source = fixture.store_local_proof(&cached, 0, 2, fixture.anchor)?;
        assert_eq!(source.tx_id, source_tx);

        fixture.service.db.update_cache_eyre(|tx| {
            tx.clear::<CachedChunks>()?;
            Ok(())
        })?;

        let batches = Arc::new(AtomicU64::new(0));
        let observed = Arc::clone(&batches);
        fixture.service.build_batch_observer = Some(Arc::new(move |_, _| {
            observed.fetch_add(1, Ordering::Relaxed);
        }));
        let (latest_hash, latest_height) = {
            let tree = fixture.service.block_tree.read();
            let latest = tree.get_latest_canonical_entry();
            (latest.block_hash(), latest.height())
        };
        let mut budget = TickBudget {
            new_builds_left: 1,
            ..TickBudget::new()
        };
        let mut stats = SweepStats::default();
        fixture
            .service
            .process_tx(
                target_tx,
                commitment,
                &cached,
                &[(0, 2)],
                latest_hash,
                latest_height,
                UnixTimestamp::from_secs(0),
                &fixture.snapshot,
                false,
                &mut budget,
                TxDeferral::default(),
                &mut stats,
            )
            .await;
        assert_eq!(stats.body_chunks, 0);
        assert_eq!(batches.load(Ordering::Relaxed), 0);
        let copied = fixture.service.db.view_cache_eyre(|tx| {
            ingress_proofs_by_tx_signer(
                tx,
                target_tx,
                fixture.service.config.irys_signer().address(),
            )
        })?;
        assert_eq!(copied.len(), 1);
        assert_eq!(copied[0].proof.ingress_root, source.ingress_root);
        Ok(())
    }

    #[test]
    fn exact_root_copy_is_refused_when_the_range_is_not_held() -> eyre::Result<()> {
        let fixture = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async { SweepFixture::new() })?;
        let (commitment, mut cached) = fixture.seed_cached_run(2, 0, 0)?;
        let target_tx = H256::repeat_byte(0x74);
        cached.txid_set.push(target_tx);
        fixture.service.db.update_cache_eyre(|tx| {
            tx.put::<CachedDataRoots>(commitment, cached.clone())?;
            Ok(())
        })?;
        fixture.store_local_proof(&cached, 0, 2, fixture.anchor)?;

        let mut request = fixture.build_request(commitment, &cached, 0, 2);
        request.tx_id = target_tx;
        request.lease = fixture.service.generation_state.try_acquire(
            target_tx,
            commitment,
            request.chunk_start,
            request.chunk_end,
        );
        let error = match build_range(request) {
            Ok(_) => panic!("unheld bytes cannot authorize a root copy"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("no longer held"));
        let copied = fixture.service.db.view_cache_eyre(|tx| {
            ingress_proofs_by_tx_signer(
                tx,
                target_tx,
                fixture.service.config.irys_signer().address(),
            )
        })?;
        assert!(copied.is_empty());
        Ok(())
    }

    #[test]
    fn build_range_revalidates_eviction_before_signing() -> eyre::Result<()> {
        let fixture = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async { SweepFixture::new() })?;
        let (commitment, cached) = fixture.seed_cached_run(2, 0, 2)?;
        let db = fixture.service.db.clone();
        let evicted = Arc::new(AtomicBool::new(false));
        let hook_state = Arc::clone(&evicted);
        let mut request = fixture.build_request(commitment, &cached, 0, 2);
        request.batch_observer = Some(Arc::new(move |_, _| {
            if hook_state.swap(true, Ordering::AcqRel) {
                return;
            }
            db.update_cache_eyre(|tx| {
                tx.delete::<CachedChunksIndex>(commitment, None)?;
                Ok(())
            })
            .expect("evict range before final revalidation");
        }));
        let error = match build_range(request) {
            Ok(_) => panic!("evicted bytes cannot be signed"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("no longer held"));
        assert!(evicted.load(Ordering::Acquire));
        let proofs = fixture.service.db.view_cache_eyre(|tx| {
            ingress_proofs_by_tx_signer(
                tx,
                cached.txid_set[0],
                fixture.service.config.irys_signer().address(),
            )
        })?;
        assert!(proofs.is_empty());
        Ok(())
    }

    #[test]
    fn harmless_tip_advance_keeps_the_finished_root() -> eyre::Result<()> {
        let fixture = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async { SweepFixture::new() })?;
        let (commitment, cached) = fixture.seed_cached_run(2, 0, 2)?;
        let mut request = fixture.build_request(commitment, &cached, 0, 2);
        request.batch_observer = Some(fixture.tip_advance_hook(cached.txid_set[0], 2, false));
        let result = build_range(request)?;
        assert!(matches!(result.disposition, BuildDisposition::Stored(_)));
        let tip = fixture
            .service
            .block_tree
            .read()
            .get_latest_canonical_entry()
            .block_hash();
        let proofs = fixture.service.db.view_cache_eyre(|tx| {
            ingress_proofs_by_tx_signer(
                tx,
                cached.txid_set[0],
                fixture.service.config.irys_signer().address(),
            )
        })?;
        assert_eq!(proofs.len(), 1);
        assert_eq!(proofs[0].proof.anchor, fixture.anchor);
        assert_ne!(proofs[0].proof.anchor, tip);
        Ok(())
    }

    #[test]
    fn tip_that_promotes_the_transaction_rejects_the_finished_root() -> eyre::Result<()> {
        let fixture = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async { SweepFixture::new() })?;
        let (commitment, cached) = fixture.seed_cached_run(2, 0, 2)?;
        let mut request = fixture.build_request(commitment, &cached, 0, 2);
        request.batch_observer = Some(fixture.tip_advance_hook(cached.txid_set[0], 2, true));
        let error = match build_range(request) {
            Ok(_) => panic!("promoted transaction must not be signed"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("no live Submit placement"));
        let proofs = fixture.service.db.view_cache_eyre(|tx| {
            ingress_proofs_by_tx_signer(
                tx,
                cached.txid_set[0],
                fixture.service.config.irys_signer().address(),
            )
        })?;
        assert!(proofs.is_empty());
        Ok(())
    }

    #[test]
    fn build_range_stops_on_shutdown_and_releases_the_lease() -> eyre::Result<()> {
        let fixture = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async { SweepFixture::new() })?;
        let (commitment, cached) = fixture.seed_cached_run(2, 0, 2)?;
        fixture.service.shutdown.store(true, Ordering::Release);
        assert!(build_range(fixture.build_request(commitment, &cached, 0, 2)).is_err());
        assert!(
            !fixture
                .service
                .generation_state
                .is_generating(cached.txid_set[0], 0, 2)
        );
        Ok(())
    }

    #[test]
    fn dropping_the_service_sets_the_worker_shutdown_flag() -> eyre::Result<()> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let fixture = runtime.block_on(async { SweepFixture::new() })?;
        let shutdown = Arc::clone(&fixture.service.shutdown);
        drop(fixture);
        assert!(shutdown.load(Ordering::Acquire));
        Ok(())
    }

    #[tokio::test]
    async fn shutdown_preserves_cursor_for_completed_and_interrupted_active_builds()
    -> eyre::Result<()> {
        let mut completed = SweepFixture::new()?;
        let current = DataCommitment(H256::repeat_byte(2));
        let tx_id = H256::repeat_byte(3);
        completed.service.cursor = Some((current, tx_id));
        completed.service.active_build = Some(ActiveBuild {
            tx_id,
            data_commitment: current,
            chunk_start: 0,
            chunk_end: 1,
            next_large_candidate: None,
            remaining: Arc::new(AtomicU64::new(0)),
            handle: tokio::task::spawn_blocking(|| {
                Ok(BuildResult {
                    disposition: BuildDisposition::SkippedFresh,
                    body_chunks: 0,
                })
            }),
        });
        completed.service.finish_shutdown().await;
        assert_eq!(completed.service.cursor, Some((current, tx_id)));

        let mut interrupted = SweepFixture::new()?;
        interrupted.service.cursor = Some((current, tx_id));
        interrupted.service.cursor_dirty = true;
        interrupted.service.active_build = Some(ActiveBuild {
            tx_id,
            data_commitment: current,
            chunk_start: 0,
            chunk_end: 1,
            next_large_candidate: None,
            remaining: Arc::new(AtomicU64::new(1)),
            handle: tokio::task::spawn_blocking(|| eyre::bail!("interrupted")),
        });
        interrupted.service.finish_shutdown().await;
        assert_eq!(interrupted.service.cursor, Some((current, tx_id)));
        assert_eq!(
            read_cursor(&interrupted.service.db)?,
            Some((current, tx_id))
        );
        Ok(())
    }

    #[test]
    fn shutdown_watch_retains_a_signal_before_the_service_waits() {
        let shutdown = AtomicBool::new(false);
        let (sender, receiver) = tokio::sync::watch::channel(false);
        sender.send(true).expect("service receiver remains open");
        assert!(shutdown_requested(&shutdown, &receiver));
    }

    #[tokio::test]
    async fn tick_preserves_cursor_on_shutdown_aborted_active_build() -> eyre::Result<()> {
        let mut fixture = SweepFixture::new()?;
        let current = DataCommitment(H256::repeat_byte(2));
        let tx_id = H256::repeat_byte(3);
        fixture.service.set_cursor(Some((current, tx_id)));
        fixture.service.active_build = Some(ActiveBuild {
            tx_id,
            data_commitment: current,
            chunk_start: 0,
            chunk_end: 1,
            next_large_candidate: None,
            remaining: Arc::new(AtomicU64::new(1)),
            handle: tokio::task::spawn_blocking(|| eyre::bail!("shutdown")),
        });
        while !fixture
            .service
            .active_build
            .as_ref()
            .expect("active build")
            .handle
            .is_finished()
        {
            tokio::task::yield_now().await;
        }
        fixture.service.shutdown.store(true, Ordering::Release);

        fixture.service.tick().await;

        assert!(fixture.service.active_build.is_none());
        assert_eq!(fixture.service.cursor, Some((current, tx_id)));
        assert_eq!(read_cursor(&fixture.service.db)?, Some((current, tx_id)));
        Ok(())
    }

    #[tokio::test]
    async fn cached_body_shutdown_error_holds_the_commitment() -> eyre::Result<()> {
        let mut fixture = SweepFixture::new()?;
        let (commitment, cached) = fixture.seed_cached_run(1, 0, 1)?;
        fixture.service.db.update_cache_eyre(|tx| {
            tx.put::<CachedChunksIndex>(
                commitment,
                CachedChunkIndexEntry {
                    index: TxChunkOffset::from(0),
                    ..Default::default()
                },
            )?;
            Ok(())
        })?;
        fixture.service.shutdown.store(true, Ordering::Release);
        let mut budget = TickBudget::new();
        let mut stats = SweepStats::default();

        let result = fixture
            .service
            .process_commitment(
                commitment,
                &cached,
                &[(0, 1)],
                0,
                UnixTimestamp::from_secs(0),
                &fixture.snapshot,
                true,
                &mut budget,
                &mut stats,
            )
            .await;

        assert!(result.stop_tick);
        assert_eq!(stats.failed, 0);
        Ok(())
    }

    #[tokio::test]
    async fn inline_build_shutdown_error_holds_the_commitment() -> eyre::Result<()> {
        let mut fixture = SweepFixture::new_with_partition_chunks(1024)?;
        let chunk_count = 1024;
        let (commitment, cached) = fixture.seed_cached_run(chunk_count, 0, chunk_count)?;
        let tx_id = cached.txid_set[0];
        let shutdown = Arc::clone(&fixture.service.shutdown);
        let generation_state = fixture.service.generation_state.clone();
        let observed_batches = Arc::new(AtomicU64::new(0));
        let batches = Arc::clone(&observed_batches);
        fixture.service.build_batch_observer = Some(Arc::new(move |_, _| {
            assert!(generation_state.is_generating(tx_id, 0, chunk_count));
            assert_eq!(batches.fetch_add(1, Ordering::SeqCst), 0);
            shutdown.store(true, Ordering::Release);
        }));
        let mut budget = TickBudget::new();
        let mut stats = SweepStats::default();
        let placements = [(0, chunk_count)];
        let result = fixture
            .service
            .process_commitment(
                commitment,
                &cached,
                &placements,
                0,
                UnixTimestamp::from_secs(0),
                &fixture.snapshot,
                false,
                &mut budget,
                &mut stats,
            )
            .await;

        assert!(result.stop_tick);
        assert_eq!(observed_batches.load(Ordering::SeqCst), 1);
        assert_eq!(stats.failed, 0);
        assert_eq!(budget.new_builds_left, 4);
        Ok(())
    }

    #[test]
    fn reanchor_live_stale_proof_uses_the_latest_migrated_anchor() -> eyre::Result<()> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let fixture = runtime.block_on(async { SweepFixture::new() })?;
        let (_commitment, cached) = fixture.seed_cached_run(2, 0, 2)?;
        let (indexed_hash, _, tip_hash) = fixture.migrated_parent_under_tip(cached.txid_set[0], 2);
        let proof = fixture.store_local_proof(&cached, 0, 2, fixture.anchor)?;
        let refreshed = reanchor_and_store_held_ingress_proof(
            &fixture.service.block_tree,
            &fixture.service.block_index,
            &fixture.service.db,
            &fixture.service.config,
            &fixture.service.modules,
            &proof,
            &fixture.service.gossip,
            &fixture.service.generation_state,
        )?
        .expect("live proof past the refresh margin is reanchored")
        .0;
        assert_eq!(refreshed.anchor, indexed_hash);
        assert_ne!(refreshed.anchor, tip_hash);
        assert_eq!((refreshed.chunk_start, refreshed.chunk_end), (0, 2));
        Ok(())
    }

    #[test]
    fn build_range_signs_at_the_latest_migrated_block() -> eyre::Result<()> {
        let fixture = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async { SweepFixture::new() })?;
        let (commitment, cached) = fixture.seed_cached_run(2, 0, 2)?;
        let (indexed_hash, _, tip_hash) = fixture.migrated_parent_under_tip(cached.txid_set[0], 2);
        let result = build_range(fixture.build_request(commitment, &cached, 0, 2))?;
        assert!(matches!(result.disposition, BuildDisposition::Stored(_)));
        let proofs = fixture.stored_local_anchors(cached.txid_set[0])?;
        assert_eq!(proofs, vec![indexed_hash]);
        assert_ne!(indexed_hash, tip_hash);
        Ok(())
    }

    /// The tip and the index move during the fold. The early anchor falls below
    /// the signing floor. The proof uses the index anchor selected after the fold.
    #[test]
    fn build_range_signs_the_index_anchor_selected_after_the_fold() -> eyre::Result<()> {
        let fixture = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async { SweepFixture::new() })?;
        let (commitment, cached) = fixture.seed_cached_run(2, 0, 2)?;
        let batches = Arc::new(AtomicU64::new(0));
        let seen = Arc::clone(&batches);
        let advanced = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = Arc::clone(&advanced);
        let mut request = fixture.build_request(commitment, &cached, 0, 2);
        request.batch_observer = Some(advance_tip_once_during_batch(
            &fixture,
            cached.txid_set[0],
            2,
            3,
            true,
            seen,
            recorded,
        ));

        let result = build_range(request)?;

        assert!(matches!(result.disposition, BuildDisposition::Stored(_)));
        assert_eq!(batches.load(Ordering::Relaxed), 1);
        let anchor = *advanced
            .lock()
            .expect("advanced hashes")
            .last()
            .expect("indexed anchor");
        assert_ne!(anchor, fixture.anchor);
        assert_eq!(
            fixture.stored_local_anchors(cached.txid_set[0])?,
            vec![anchor]
        );
        Ok(())
    }

    /// The tip moves during the fold and the index does not. The finished root
    /// is signed on the next attempt. That attempt does not fold the leaves again.
    #[test]
    fn build_range_reuses_a_finished_root_when_the_index_lags_after_the_fold() -> eyre::Result<()> {
        let fixture = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async { SweepFixture::new() })?;
        let (commitment, cached) = fixture.seed_cached_run(2, 0, 2)?;
        let batches = Arc::new(AtomicU64::new(0));
        let seen = Arc::clone(&batches);
        let advanced = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = Arc::clone(&advanced);
        let mut request = fixture.build_request(commitment, &cached, 0, 2);
        request.batch_observer = Some(advance_tip_once_during_batch(
            &fixture,
            cached.txid_set[0],
            2,
            3,
            false,
            seen,
            recorded,
        ));

        let lagged = build_range(request)?;

        assert!(matches!(
            lagged.disposition,
            BuildDisposition::SkippedAnchorLag
        ));
        assert_eq!(batches.load(Ordering::Relaxed), 1);
        assert!(fixture.stored_local_anchors(cached.txid_set[0])?.is_empty());
        fixture.service.db.update_cache_eyre(|tx| {
            irys_database::delete_ingress_chunk_roots_by_commitment(tx, commitment)?;
            Ok(())
        })?;
        let hashes = advanced.lock().expect("advanced hashes").clone();
        for (offset, hash) in hashes.iter().copied().enumerate() {
            fixture.index_block(hash, u64::try_from(offset)? + 1);
        }

        let signed = build_range(fixture.build_request(commitment, &cached, 0, 2))?;

        assert!(matches!(signed.disposition, BuildDisposition::Stored(_)));
        assert_eq!(batches.load(Ordering::Relaxed), 1);
        assert_eq!(
            fixture.stored_local_anchors(cached.txid_set[0])?,
            vec![*hashes.last().expect("indexed anchor")]
        );
        Ok(())
    }

    /// Index lag stops the tick on the first tx. The next tick signs that tx
    /// after the index catches up.
    #[tokio::test]
    async fn sweep_tick_stops_on_the_first_anchor_lag() -> eyre::Result<()> {
        let mut fixture = SweepFixture::new()?;
        let (commitment_a, cached_a) = fixture.seed_cached_run(2, 0, 2)?;
        let (commitment_b, cached_b) = fixture.seed_cached_run(3, 0, 3)?;
        let (first_commitment, first_cached, first_chunks, second_cached, second_chunks) =
            if commitment_a <= commitment_b {
                (commitment_a, cached_a, 2_u32, cached_b, 3_u32)
            } else {
                (commitment_b, cached_b, 3_u32, cached_a, 2_u32)
            };
        let first_tx = first_cached.txid_set[0];
        let second_tx = second_cached.txid_set[0];
        // The index stays at genesis, below the signing floor of this tip.
        let mut lagged_anchor = fixture.anchor;
        for _ in 0..4 {
            lagged_anchor = fixture.push_child(None, 0);
        }
        fixture.push_child(Some(first_tx), first_chunks);
        fixture.push_child(Some(second_tx), second_chunks);

        let builds = Arc::new(AtomicU64::new(0));
        let batch_end = Arc::new(AtomicU64::new(u64::MAX));
        let builds_observer = Arc::clone(&builds);
        let end_observer = Arc::clone(&batch_end);
        fixture.service.build_batch_observer = Some(Arc::new(move |_start, end| {
            builds_observer.fetch_add(1, Ordering::SeqCst);
            end_observer.store(u64::from(end), Ordering::SeqCst);
        }));

        fixture.service.tick().await;

        assert_eq!(
            fixture.service.cursor,
            Some((first_commitment, first_tx)),
            "the tick leaves the cursor on the lagged tx"
        );
        assert_eq!(
            read_cursor(&fixture.service.db)?,
            Some((first_commitment, first_tx))
        );
        assert_eq!(
            fixture.service.build_range_calls.load(Ordering::SeqCst),
            1,
            "the later tx is not visited"
        );
        assert_eq!(
            builds.load(Ordering::SeqCst),
            0,
            "index lag reads no leaves"
        );
        assert_eq!(
            batch_end.load(Ordering::SeqCst),
            u64::MAX,
            "index lag reads no leaves"
        );
        assert!(fixture.stored_local_anchors(first_tx)?.is_empty());
        assert!(fixture.stored_local_anchors(second_tx)?.is_empty());

        fixture.index_block(lagged_anchor, 4);
        fixture.service.tick().await;

        assert_eq!(fixture.stored_local_anchors(first_tx)?, vec![lagged_anchor]);
        Ok(())
    }

    /// Index lag returns before the leaf fold. A later tick must not repeat that fold.
    #[test]
    fn build_range_anchor_lag_reads_no_leaves() -> eyre::Result<()> {
        let fixture = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async { SweepFixture::new() })?;
        let (commitment, cached) = fixture.seed_cached_run(2, 0, 2)?;
        for _ in 0..4 {
            fixture.push_child(None, 0);
        }
        fixture.push_child(Some(cached.txid_set[0]), 2);
        let batches = Arc::new(AtomicU64::new(0));
        let observed = Arc::clone(&batches);
        let mut request = fixture.build_request(commitment, &cached, 0, 2);
        request.batch_observer = Some(Arc::new(move |_, _| {
            observed.fetch_add(1, Ordering::Relaxed);
        }));

        let lagged = build_range(request)?;

        assert!(matches!(
            lagged.disposition,
            BuildDisposition::SkippedAnchorLag
        ));
        assert_eq!(lagged.body_chunks, 0);
        assert_eq!(batches.load(Ordering::Relaxed), 0);
        assert!(fixture.stored_local_anchors(cached.txid_set[0])?.is_empty());
        Ok(())
    }

    #[test]
    fn build_range_skips_until_the_index_meets_the_signing_floor() -> eyre::Result<()> {
        let fixture = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async { SweepFixture::new() })?;
        let (commitment, cached) = fixture.seed_cached_run(2, 0, 2)?;
        let mut parent = fixture.anchor;
        for _ in 0..4 {
            parent = fixture.push_child(None, 0);
        }
        let tip = fixture.push_child(Some(cached.txid_set[0]), 2);
        let lagged = build_range(fixture.build_request(commitment, &cached, 0, 2))?;
        assert!(matches!(
            lagged.disposition,
            BuildDisposition::SkippedAnchorLag
        ));
        assert!(fixture.stored_local_anchors(cached.txid_set[0])?.is_empty());

        fixture.index_block(parent, 4);
        let signed = build_range(fixture.build_request(commitment, &cached, 0, 2))?;
        assert!(matches!(signed.disposition, BuildDisposition::Stored(_)));
        assert_eq!(
            fixture.stored_local_anchors(cached.txid_set[0])?,
            vec![parent]
        );
        assert_ne!(parent, tip);
        Ok(())
    }

    /// The tip moves after the store commits. The stored proof stays. Gossip stays empty.
    #[test]
    fn build_range_keeps_the_proof_when_the_tip_passes_the_signing_floor_after_the_store()
    -> eyre::Result<()> {
        let mut fixture = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async { SweepFixture::new() })?;
        let (commitment, cached) = fixture.seed_cached_run(2, 0, 2)?;
        let (gossip_tx, mut gossip_rx) = tokio::sync::mpsc::unbounded_channel();
        fixture.service.gossip = gossip_tx;
        let block_tree = fixture.service.block_tree.clone();
        let hook_ran = Arc::new(AtomicBool::new(false));
        let ran = Arc::clone(&hook_ran);
        let _hook_guard =
            crate::chunk_ingress_service::ingress_proofs::PostStoreSigningFloorHookGuard;
        crate::chunk_ingress_service::ingress_proofs::set_post_store_signing_floor_hook(
            move || {
                // Tip 0 accepts anchor height 0. Three more blocks put the floor at 1.
                advance_canonical_tip(&block_tree, 3);
                ran.store(true, Ordering::Release);
            },
        );

        let result = build_range(fixture.build_request(commitment, &cached, 0, 2))?;

        assert!(
            hook_ran.load(Ordering::Acquire),
            "the post-store signing-floor read did not run"
        );
        assert!(matches!(
            result.disposition,
            BuildDisposition::SkippedAnchorLag
        ));
        assert_eq!(
            fixture.stored_local_anchors(cached.txid_set[0])?,
            vec![fixture.anchor]
        );
        assert!(gossip_rx.try_recv().is_err());
        Ok(())
    }

    #[test]
    fn fresh_sweep_anchor_stays_canonical_after_one_block_reorg() -> eyre::Result<()> {
        let fixture = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async { SweepFixture::new() })?;
        let (commitment, cached) = fixture.seed_cached_run(2, 0, 2)?;
        let tip = fixture.push_child(Some(cached.txid_set[0]), 2);
        let result = build_range(fixture.build_request(commitment, &cached, 0, 2))?;
        assert!(matches!(result.disposition, BuildDisposition::Stored(_)));
        let anchors = fixture.stored_local_anchors(cached.txid_set[0])?;
        assert_eq!(anchors, vec![fixture.anchor]);
        let sibling = fixture.replace_tip_with_sibling();
        assert_ne!(sibling, tip);
        let anchor_height = crate::anchor_validation::get_anchor_height(
            &fixture.service.block_tree,
            &fixture.service.db,
            fixture.anchor,
            true,
        )?;
        let orphan_height = crate::anchor_validation::get_anchor_height(
            &fixture.service.block_tree,
            &fixture.service.db,
            tip,
            true,
        )?;
        assert_eq!(anchor_height, Some(0));
        assert_eq!(orphan_height, None);
        Ok(())
    }

    #[test]
    fn reanchor_skips_until_the_index_meets_the_signing_floor() -> eyre::Result<()> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let fixture = runtime.block_on(async { SweepFixture::new() })?;
        let (_commitment, cached) = fixture.seed_cached_run(2, 0, 2)?;
        let mut parent = fixture.anchor;
        // Height 5 is one past the re-anchor margin of a genesis anchor.
        // Height 4 meets the signing floor for this tip and the store still drops it.
        for _ in 0..5 {
            parent = fixture.push_child(None, 0);
        }
        let tip = fixture.push_child(Some(cached.txid_set[0]), 2);
        let proof = fixture.store_local_proof(&cached, 0, 2, fixture.anchor)?;
        let lagged = reanchor_and_store_held_ingress_proof(
            &fixture.service.block_tree,
            &fixture.service.block_index,
            &fixture.service.db,
            &fixture.service.config,
            &fixture.service.modules,
            &proof,
            &fixture.service.gossip,
            &fixture.service.generation_state,
        );
        assert!(matches!(
            lagged,
            Err(crate::chunk_ingress_service::ingress_proofs::IngressProofGenerationError::MigratedAnchorTooOld { .. })
        ));
        assert_eq!(
            fixture.stored_local_anchors(cached.txid_set[0])?,
            vec![fixture.anchor]
        );

        fixture.index_block(parent, 5);
        let refreshed = reanchor_and_store_held_ingress_proof(
            &fixture.service.block_tree,
            &fixture.service.block_index,
            &fixture.service.db,
            &fixture.service.config,
            &fixture.service.modules,
            &proof,
            &fixture.service.gossip,
            &fixture.service.generation_state,
        )?
        .expect("the next attempt signs once the index catches up")
        .0;
        assert_eq!(refreshed.anchor, parent);
        assert_ne!(refreshed.anchor, tip);
        assert_eq!(
            fixture.stored_local_anchors(cached.txid_set[0])?,
            vec![parent]
        );
        Ok(())
    }

    /// The tip moves after the replacement commits. The new proof stays. Gossip stays empty.
    #[test]
    fn reanchor_keeps_the_proof_when_the_tip_passes_the_signing_floor_after_the_store()
    -> eyre::Result<()> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let mut fixture = runtime.block_on(async { SweepFixture::new() })?;
        let (_commitment, cached) = fixture.seed_cached_run(2, 0, 2)?;
        let (indexed_hash, _, _) = fixture.migrated_parent_under_tip(cached.txid_set[0], 2);
        let proof = fixture.store_local_proof(&cached, 0, 2, fixture.anchor)?;
        let (gossip_tx, mut gossip_rx) = tokio::sync::mpsc::unbounded_channel();
        fixture.service.gossip = gossip_tx;
        let block_tree = fixture.service.block_tree.clone();
        let hook_ran = Arc::new(AtomicBool::new(false));
        let ran = Arc::clone(&hook_ran);
        let _hook_guard =
            crate::chunk_ingress_service::ingress_proofs::PostStoreSigningFloorHookGuard;
        crate::chunk_ingress_service::ingress_proofs::set_post_store_signing_floor_hook(
            move || {
                // Tip 6 accepts anchor height 5. Two more blocks put the floor at 6.
                advance_canonical_tip(&block_tree, 2);
                ran.store(true, Ordering::Release);
            },
        );

        let lagged = reanchor_and_store_held_ingress_proof(
            &fixture.service.block_tree,
            &fixture.service.block_index,
            &fixture.service.db,
            &fixture.service.config,
            &fixture.service.modules,
            &proof,
            &fixture.service.gossip,
            &fixture.service.generation_state,
        );

        assert!(
            hook_ran.load(Ordering::Acquire),
            "the post-store signing-floor read did not run"
        );
        assert!(matches!(
            lagged,
            Err(IngressProofGenerationError::MigratedAnchorTooOld {
                anchor_height: 5,
                min_anchor_height: 6,
            })
        ));
        assert_eq!(
            fixture.stored_local_anchors(cached.txid_set[0])?,
            vec![indexed_hash]
        );
        assert!(gossip_rx.try_recv().is_err());
        Ok(())
    }

    #[test]
    fn reanchor_refuses_promoted_or_unheld_ranges() -> eyre::Result<()> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;

        let promoted = runtime.block_on(async { SweepFixture::new() })?;
        let (_commitment, cached) = promoted.seed_cached_run(2, 0, 2)?;
        let proof = promoted.store_local_proof(&cached, 0, 2, promoted.anchor)?;
        promoted.tip_advance_hook(cached.txid_set[0], 2, true)(0, 2);
        assert!(
            reanchor_and_store_held_ingress_proof(
                &promoted.service.block_tree,
                &promoted.service.block_index,
                &promoted.service.db,
                &promoted.service.config,
                &promoted.service.modules,
                &proof,
                &promoted.service.gossip,
                &promoted.service.generation_state,
            )
            .is_err(),
            "a promoted transaction cannot be reanchored"
        );

        let unheld = runtime.block_on(async { SweepFixture::new() })?;
        let (commitment, cached) = unheld.seed_cached_run(2, 0, 2)?;
        let proof = unheld.store_local_proof(&cached, 0, 2, unheld.anchor)?;
        unheld.tip_advance_hook(cached.txid_set[0], 2, false)(0, 2);
        unheld.service.db.update_cache_eyre(|tx| {
            tx.delete::<CachedChunksIndex>(commitment, None)?;
            Ok(())
        })?;
        assert!(
            reanchor_and_store_held_ingress_proof(
                &unheld.service.block_tree,
                &unheld.service.block_index,
                &unheld.service.db,
                &unheld.service.config,
                &unheld.service.modules,
                &proof,
                &unheld.service.gossip,
                &unheld.service.generation_state,
            )
            .is_err(),
            "an unheld range cannot be reanchored"
        );
        Ok(())
    }

    #[test]
    fn index_tip_on_the_margin_stays_fresh_and_one_past_is_stored() -> eyre::Result<()> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let fixture =
            runtime.block_on(async { SweepFixture::new_with_anchor_window(10, 8, Some(3)) })?;
        let (_commitment, cached) = fixture.seed_cached_run(2, 0, 2)?;
        let tx_id = cached.txid_set[0];
        let proof = fixture.store_local_proof(&cached, 0, 2, fixture.anchor)?;
        let expiry = u64::from(
            fixture
                .service
                .config
                .consensus
                .mempool
                .ingress_proof_anchor_expiry_depth,
        );
        let migration = u64::from(fixture.service.config.consensus.block_migration_depth);
        let margin = expiry / 2;
        let mut canonical = vec![fixture.anchor];
        while canonical.len() as u64 <= margin {
            let hash = fixture.push_child(None, 0);
            fixture.index_block(hash, canonical.len() as u64);
            canonical.push(hash);
        }
        while canonical.len() as u64 <= margin + migration {
            let next_height = canonical.len() as u64;
            let tx = (next_height == margin + migration).then_some(tx_id);
            canonical.push(fixture.push_child(tx, 2));
        }
        let tip_height = fixture
            .service
            .block_tree
            .latest_canonical_block_height()
            .expect("canonical tip");
        let index_tip = fixture
            .service
            .block_index
            .read()
            .try_latest_item()?
            .map(|(height, _item)| height);
        assert_eq!(index_tip, Some(margin));
        assert_eq!(tip_height, margin + migration);
        assert!(
            tip_height.saturating_sub(expiry) == 0,
            "the original anchor must stay inside the canonical expiry window"
        );
        let address = fixture.service.config.irys_signer().address();
        let minimum = tip_height.saturating_sub(expiry);
        let at_margin = classify_own_proofs(
            &fixture.service.db,
            &fixture.service.block_tree,
            &fixture.service.block_index,
            tx_id,
            address,
            minimum,
            tip_height,
            margin,
        )?;
        assert_eq!(
            (
                at_margin.fresh.len(),
                at_margin.live_stale.len(),
                at_margin.dead.len()
            ),
            (1, 0, 0),
            "index tip at old + E/2 keeps the proof fresh"
        );
        let unsigned = reanchor_and_store_held_ingress_proof(
            &fixture.service.block_tree,
            &fixture.service.block_index,
            &fixture.service.db,
            &fixture.service.config,
            &fixture.service.modules,
            &proof,
            &fixture.service.gossip,
            &fixture.service.generation_state,
        )?;
        assert!(unsigned.is_none(), "a fresh proof is not signed again");
        assert_eq!(fixture.stored_local_anchors(tx_id)?, vec![fixture.anchor]);

        let next_height = margin + 1;
        let next_anchor = canonical[usize::try_from(next_height)?];
        fixture.index_block(next_anchor, next_height);
        let past_margin = classify_own_proofs(
            &fixture.service.db,
            &fixture.service.block_tree,
            &fixture.service.block_index,
            tx_id,
            address,
            minimum,
            tip_height,
            margin,
        )?;
        assert_eq!(
            (
                past_margin.fresh.len(),
                past_margin.live_stale.len(),
                past_margin.dead.len()
            ),
            (0, 1, 0),
            "index tip at old + E/2 + 1 is live_stale"
        );
        let (refreshed, outcome) = reanchor_and_store_held_ingress_proof(
            &fixture.service.block_tree,
            &fixture.service.block_index,
            &fixture.service.db,
            &fixture.service.config,
            &fixture.service.modules,
            &proof,
            &fixture.service.gossip,
            &fixture.service.generation_state,
        )?
        .expect("the re-anchored proof is signed");
        assert!(
            matches!(outcome, StoreOutcome::Stored | StoreOutcome::Replaced),
            "the store accepts the re-anchor, got {outcome:?}"
        );
        assert_eq!(refreshed.anchor, next_anchor);
        assert_eq!(fixture.stored_local_anchors(tx_id)?, vec![next_anchor]);
        Ok(())
    }

    #[test]
    fn reanchor_boundary_is_strictly_after_the_margin() -> eyre::Result<()> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let fixture = runtime.block_on(async { SweepFixture::new() })?;
        let (commitment, cached) = fixture.seed_cached_run(2, 0, 2)?;
        fixture.store_local_proof(&cached, 0, 2, fixture.anchor)?;
        let address = fixture.service.config.irys_signer().address();
        for height in 1_u64..=4 {
            fixture.index_block(H256::from_low_u64_be(height), height);
        }

        let at_margin = classify_own_proofs(
            &fixture.service.db,
            &fixture.service.block_tree,
            &fixture.service.block_index,
            commitment.0,
            address,
            0,
            4,
            4,
        )?;
        assert_eq!(at_margin.fresh.len(), 1);
        assert!(at_margin.live_stale.is_empty());

        fixture.index_block(H256::from_low_u64_be(5), 5);
        let after_margin = classify_own_proofs(
            &fixture.service.db,
            &fixture.service.block_tree,
            &fixture.service.block_index,
            commitment.0,
            address,
            0,
            5,
            4,
        )?;
        assert!(after_margin.fresh.is_empty());
        assert_eq!(after_margin.live_stale.len(), 1);
        Ok(())
    }

    /// Tip 8 and expiry 8. Height 0 is `tip - expiry`. Height 1 is the next
    /// block's inclusion floor. The index is at height 4, on the margin.
    #[test]
    fn next_block_floor_marks_tip_minus_expiry_dead_and_one_later_live() -> eyre::Result<()> {
        let fixture = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async { SweepFixture::new_with_anchor_window(10, 8, Some(1)) })?;
        let (commitment, cached) = fixture.seed_cached_run(2, 0, 2)?;
        let mut hashes = vec![fixture.anchor];
        for height in 1..=8 {
            let tx = (height == 8).then_some(cached.txid_set[0]);
            hashes.push(fixture.push_child(tx, 2));
        }
        for height in 1..=4 {
            fixture.index_block(hashes[usize::try_from(height)?], height);
        }
        fixture.store_local_proof(&cached, 0, 2, fixture.anchor)?;
        let mut request = fixture.build_request(commitment, &cached, 0, 2);
        assert!(!fresh_covering_proof_at_height(&request, 8)?);
        let batches = Arc::new(AtomicU64::new(0));
        let seen = Arc::clone(&batches);
        request.batch_observer = Some(Arc::new(move |_, _| {
            seen.fetch_add(1, Ordering::Relaxed);
        }));

        let rebuilt = build_range(request)?;

        assert!(matches!(
            rebuilt.disposition,
            BuildDisposition::Stored(StoreOutcome::Replaced)
        ));
        assert_eq!(batches.load(Ordering::Relaxed), 1);
        assert_eq!(
            fixture.stored_local_anchors(cached.txid_set[0])?,
            vec![hashes[4]]
        );

        let live_proof = fixture.store_local_proof(&cached, 0, 2, hashes[1])?;
        let kept = reanchor_and_store_held_ingress_proof(
            &fixture.service.block_tree,
            &fixture.service.block_index,
            &fixture.service.db,
            &fixture.service.config,
            &fixture.service.modules,
            &live_proof,
            &fixture.service.gossip,
            &fixture.service.generation_state,
        )?;
        assert!(kept.is_none(), "a next-block-usable proof is kept");
        let mut live = fixture.build_request(commitment, &cached, 0, 2);
        assert!(fresh_covering_proof_at_height(&live, 8)?);
        let seen = Arc::clone(&batches);
        live.batch_observer = Some(Arc::new(move |_, _| {
            seen.fetch_add(1, Ordering::Relaxed);
        }));
        let skipped = build_range(live)?;
        assert!(matches!(
            skipped.disposition,
            BuildDisposition::SkippedFresh
        ));
        assert_eq!(batches.load(Ordering::Relaxed), 1);
        assert_eq!(
            fixture.stored_local_anchors(cached.txid_set[0])?,
            vec![hashes[1]]
        );
        Ok(())
    }

    /// The old anchor is valid at tip 10 but unusable by block 11. The index
    /// anchor replaces it even though it has not moved past the margin.
    #[test]
    fn reanchor_replaces_a_next_block_dead_proof_inside_the_margin() -> eyre::Result<()> {
        let fixture = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async { SweepFixture::new_with_anchor_window(10, 5, Some(2)) })?;
        let (_commitment, cached) = fixture.seed_cached_run(2, 0, 2)?;
        let mut hashes = vec![fixture.anchor];
        for height in 1..=10 {
            let tx = (height == 10).then_some(cached.txid_set[0]);
            hashes.push(fixture.push_child(tx, 2));
        }
        for height in 1..=7 {
            fixture.index_block(hashes[usize::try_from(height)?], height);
        }
        let old = fixture.store_local_proof(&cached, 0, 2, hashes[5])?;

        let (refreshed, outcome) = reanchor_and_store_held_ingress_proof(
            &fixture.service.block_tree,
            &fixture.service.block_index,
            &fixture.service.db,
            &fixture.service.config,
            &fixture.service.modules,
            &old,
            &fixture.service.gossip,
            &fixture.service.generation_state,
        )?
        .expect("the next-block-dead proof is replaced");

        assert_eq!(outcome, StoreOutcome::Replaced);
        assert_eq!(refreshed.anchor, hashes[7]);
        assert_eq!(
            fixture.stored_local_anchors(cached.txid_set[0])?,
            vec![hashes[7]]
        );
        Ok(())
    }

    /// The same boundary through `process_tx`. A whole-tx proof at `tip - expiry`
    /// must not count as fresh, so the narrower held run is revisited.
    #[tokio::test]
    async fn process_tx_revisits_a_proof_the_next_block_cannot_include() -> eyre::Result<()> {
        let mut fixture = SweepFixture::new_with_anchor_window(10, 20, Some(6))?;
        let (commitment, cached) = fixture.seed_cached_run(4, 1, 3)?;
        let mut hashes = vec![fixture.anchor];
        for _height in 1..=20 {
            hashes.push(fixture.push_child(None, 0));
        }
        for height in 1..=6 {
            fixture.index_block(hashes[usize::try_from(height)?], height);
        }
        fixture.store_local_proof(&cached, 0, 4, fixture.anchor)?;
        let tip = fixture
            .service
            .block_tree
            .read()
            .get_latest_canonical_entry()
            .block_hash();
        let mut budget = TickBudget::new();
        let mut stats = SweepStats::default();

        let result = fixture
            .service
            .process_tx(
                cached.txid_set[0],
                commitment,
                &cached,
                &[(0, 4)],
                tip,
                20,
                UnixTimestamp::from_secs(0),
                &fixture.snapshot,
                false,
                &mut budget,
                TxDeferral::default(),
                &mut stats,
            )
            .await;

        assert!(!result.stop_tick);
        assert_eq!(budget.new_builds_left, 3);
        assert_eq!(budget.reanchors_left, 4);
        assert_eq!(stats.duplicate, 0);
        assert_eq!(stats.stored, 1);
        assert_eq!(stats.skipped, 0);
        assert_eq!(
            fixture.stored_local_anchors(cached.txid_set[0])?,
            vec![hashes[6]]
        );
        Ok(())
    }

    /// The hook moves the tip after the expiry floor is sampled and before the
    /// anchor check samples it. Expiry uses the later tip. Migration is 1 so
    /// the new anchor stays inside the re-anchor margin.
    #[test]
    fn build_range_store_expiry_uses_the_tip_sampled_in_the_write() -> eyre::Result<()> {
        let fixture = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async { SweepFixture::new_with_anchor_window(10, 8, Some(1)) })?;
        let (commitment, cached) = fixture.seed_cached_run(2, 0, 2)?;
        let mut hashes = vec![fixture.anchor];
        for height in 1..=10 {
            let tx = (height == 10).then_some(cached.txid_set[0]);
            hashes.push(fixture.push_child(tx, 2));
        }
        for height in 1..=5 {
            fixture.index_block(hashes[usize::try_from(height)?], height);
        }
        let db = fixture.service.db.clone();
        let block_tree = fixture.service.block_tree.clone();
        let address = fixture.service.config.irys_signer().address();
        let geometry = fixture.service.config.data_tree_geometry();
        let old_anchor = hashes[2];
        let cached_proof = cached.clone();
        let _hook_guard = crate::chunk_ingress_service::ingress_proofs::StoreTipSampleHookGuard;
        crate::chunk_ingress_service::ingress_proofs::set_store_tip_sample_hook(move || {
            let mut proof = IngressProof::default();
            proof.tx_id = cached_proof.txid_set[0];
            proof.data_root = cached_proof.data_root;
            proof.data_size = cached_proof.data_size;
            proof.chunk_start = 0;
            proof.chunk_end = 2;
            proof.ingress_root = irys_types::IngressRoot(H256::random());
            proof.anchor = old_anchor;
            db.update_cache_eyre(|tx| {
                irys_database::store_external_ingress_proof_checked(
                    tx,
                    &proof,
                    address,
                    &geometry,
                    Some(u64::MAX),
                    0,
                    0,
                    |_| Ok(Some(0)),
                )?;
                Ok(())
            })
            .expect("insert the proof at height 2");
            advance_canonical_tip(&block_tree, 2);
        });

        let result = build_range(fixture.build_request(commitment, &cached, 0, 2))?;

        assert!(matches!(
            result.disposition,
            BuildDisposition::Stored(StoreOutcome::Replaced)
        ));
        assert_eq!(
            fixture.stored_local_anchors(cached.txid_set[0])?,
            vec![hashes[5]]
        );
        Ok(())
    }

    #[test]
    fn merge_runs_joins_cache_and_module_boundaries() {
        assert_eq!(
            merge_half_open(vec![(4, 8), (0, 2), (2, 4), (12, 16), (14, 20)]),
            vec![(0, 8), (12, 20)]
        );
    }

    #[test]
    fn covered_length_counts_only_the_requested_union() {
        assert_eq!(covered_len(4, 14, &[(0, 6), (8, 10), (12, 20)]), 6);
    }

    #[test]
    fn cursor_persists_across_database_reopen() {
        let temp = TempDirBuilder::new().prefix("proof-sweep-restart").build();
        let cache_path = temp.path().join("cache");
        let cursor = (DataCommitment(H256::repeat_byte(9)), H256::repeat_byte(10));
        {
            let db =
                DatabaseProvider::for_testing(temp.path(), &cache_path).expect("open database");
            db.update_cache_eyre(|tx| {
                let mut bytes = cursor.0.0.0.to_vec();
                bytes.extend_from_slice(cursor.1.0.as_slice());
                tx.put::<CacheMetadata>(MetadataKey::IngressProofSweepCursor, bytes)?;
                Ok(())
            })
            .expect("write cursor");
        }
        let db = DatabaseProvider::for_testing(temp.path(), &cache_path).expect("reopen database");
        assert_eq!(read_cursor(&db).expect("read cursor"), Some(cursor));
    }

    #[test]
    fn cursor_wrap_visits_single_and_small_tables() {
        let (db, _temp) = test_db();
        let keys = [1_u8, 2, 3].map(|byte| DataCommitment(H256::repeat_byte(byte)));
        seed_roots(&db, &keys);

        let page = page_sweep_work(&db, Some((keys[1], keys[1].0)), 256, 512).expect("page roots");
        assert_eq!(
            page.units
                .into_iter()
                .map(|unit| unit.data_commitment)
                .collect::<Vec<_>>(),
            vec![keys[1], keys[2], keys[0]]
        );

        let (single_db, _single_temp) = test_db();
        seed_roots(&single_db, &keys[..1]);
        let page = page_sweep_work(&single_db, Some((keys[0], keys[0].0)), 256, 512)
            .expect("page one root");
        assert_eq!(page.units.len(), 1);
        assert_eq!(page.units[0].data_commitment, keys[0]);
    }

    #[test]
    fn pair_cursor_obeys_small_commitment_and_transaction_limits() {
        let (db, _temp) = test_db();
        let keys = [1_u8, 2, 3].map(|byte| DataCommitment(H256::repeat_byte(byte)));
        seed_roots(&db, &keys);
        let page = page_sweep_work(&db, Some((keys[1], keys[1].0)), 2, 10)
            .expect("page exact commitment limit");
        assert_eq!(
            page.units
                .iter()
                .map(|unit| (unit.data_commitment, unit.tx_id))
                .collect::<Vec<_>>(),
            vec![(keys[1], keys[1].0), (keys[2], keys[2].0)]
        );
        assert_eq!(page.commitments_paged, 2);
        assert_eq!(page.after_last, None);
        let wrapped = page_sweep_work(&db, page.after_last, 2, 10)
            .expect("bounded page after exact-limit wrap");
        assert_eq!(wrapped.commitments_paged, 2);
        assert_eq!(wrapped.units[0].data_commitment, keys[0]);

        let tx_ids = [H256::repeat_byte(4), H256::repeat_byte(5)];
        db.update_cache_eyre(|tx| {
            let mut cached = tx.get::<CachedDataRoots>(keys[0])?.expect("cached root");
            cached.txid_set = tx_ids.to_vec();
            tx.put::<CachedDataRoots>(keys[0], cached)?;
            Ok(())
        })
        .expect("replace tx ids");
        let page = page_sweep_work(&db, Some((keys[0], tx_ids[0])), 1, 1)
            .expect("split one commitment by tx limit");
        assert_eq!(page.units.len(), 1);
        assert_eq!(page.units[0].tx_id, tx_ids[0]);
        assert_eq!(page.after_last, Some((keys[0], tx_ids[1])));
    }

    #[test]
    fn wrapped_limit_does_not_skip_the_starting_commitment() {
        let (db, _temp) = test_db();
        let keys = [1_u8, 2].map(|byte| DataCommitment(H256::repeat_byte(byte)));
        seed_roots(&db, &keys);
        let start = Some((keys[1], keys[1].0));
        let first = page_sweep_work(&db, start, 2, 10).expect("bounded wrapped page");
        assert_eq!(first.commitments_paged, 2);
        assert_eq!(first.after_last, start);

        let inserted = H256::repeat_byte(0x7f);
        db.update_cache_eyre(|tx| {
            let mut cached = tx.get::<CachedDataRoots>(keys[1])?.expect("cached root");
            cached.txid_set.push(inserted);
            tx.put::<CachedDataRoots>(keys[1], cached)?;
            Ok(())
        })
        .expect("insert tx at starting commitment");
        let second = page_sweep_work(&db, first.after_last, 2, 10).expect("next bounded page");
        assert_eq!(second.commitments_paged, 2);
        assert!(
            second
                .units
                .iter()
                .any(|unit| { unit.data_commitment == keys[1] && unit.tx_id == inserted })
        );
    }

    #[test]
    fn pair_cursor_advances_across_empty_rows() {
        let (db, _temp) = test_db();
        let keys = [1_u8, 2].map(|byte| DataCommitment(H256::repeat_byte(byte)));
        db.update_cache_eyre(|tx| {
            for key in keys {
                tx.put::<CachedDataRoots>(
                    key,
                    irys_database::db_cache::CachedDataRoot {
                        data_size: 32,
                        txid_set: Vec::new(),
                        ..Default::default()
                    },
                )?;
            }
            Ok(())
        })
        .expect("seed empty roots");
        let page = page_sweep_work(&db, None, 1, 1).expect("page empty row");
        assert!(page.units.is_empty());
        assert_eq!(page.after_last, Some((keys[1], H256::repeat_byte(0xff))));
    }

    #[test]
    fn cursor_finds_a_key_inserted_behind_it_within_one_pass() {
        let (db, _temp) = test_db();
        let low = DataCommitment(H256::repeat_byte(1));
        let cursor = DataCommitment(H256::repeat_byte(5));
        let high = DataCommitment(H256::repeat_byte(9));
        seed_roots(&db, &[cursor, high]);
        seed_roots(&db, &[low]);
        let page = page_sweep_work(&db, Some((cursor, cursor.0)), 256, 512).expect("page roots");
        assert_eq!(
            page.units
                .into_iter()
                .map(|unit| unit.data_commitment)
                .collect::<Vec<_>>(),
            vec![cursor, high, low]
        );
    }

    #[test]
    fn malformed_or_deleted_cursor_starts_at_the_first_key() {
        let (db, _temp) = test_db();
        db.update_cache_eyre(|tx| {
            tx.put::<CacheMetadata>(MetadataKey::IngressProofSweepCursor, vec![1, 2, 3])?;
            Ok(())
        })
        .expect("write malformed cursor");
        assert_eq!(read_cursor(&db).expect("read malformed cursor"), None);
        db.update_cache_eyre(|tx| {
            tx.delete::<CacheMetadata>(MetadataKey::IngressProofSweepCursor, None)?;
            Ok(())
        })
        .expect("delete cursor");
        assert_eq!(read_cursor(&db).expect("read deleted cursor"), None);
    }

    #[tokio::test]
    async fn large_build_batches_hold_the_lease_and_stop_on_shutdown() -> eyre::Result<()> {
        let fixture = SweepFixture::new()?;
        let chunk_end = LARGE_BUILD_LEAF_BATCH * 3;
        let (commitment, cached) = fixture.seed_cached_run(chunk_end, 0, chunk_end)?;
        let tx_id = cached.txid_set[0];
        let state = fixture.service.generation_state.clone();
        let worker_state = state.clone();
        let shutdown = Arc::clone(&fixture.service.shutdown);
        let observer_shutdown = Arc::clone(&shutdown);
        let batches = Arc::new(AtomicU64::new(0));
        let observer_batches = Arc::clone(&batches);
        let mut request = fixture.build_request(commitment, &cached, 0, chunk_end);
        request.batch_observer = Some(Arc::new(move |_, _| {
            assert!(worker_state.is_generating(tx_id, 0, chunk_end));
            if observer_batches.fetch_add(1, Ordering::SeqCst) == 1 {
                observer_shutdown.store(true, Ordering::Release);
            }
        }));
        let result = tokio::task::spawn_blocking(move || build_range(request))
            .await
            .expect("large build worker joins");
        assert!(result.is_err());
        assert_eq!(batches.load(Ordering::SeqCst), 2);
        assert!(!state.is_generating(tx_id, 0, chunk_end));
        Ok(())
    }

    #[rstest::rstest]
    #[case(None, 5, 5, true)]
    #[case(None, 5, 6, false)]
    #[case(Some(2), 6, 4, true)]
    #[case(Some(2), 6, 6, true)]
    #[case(Some(2), 6, 2, false)]
    #[case(Some(2), 6, 7, false)]
    #[case(Some(2), 6, 1, false)]
    #[case(Some(8), 2, 9, true)]
    #[case(Some(8), 2, 1, true)]
    #[case(Some(8), 2, 2, true)]
    #[case(Some(8), 2, 5, false)]
    #[case(Some(8), 2, 8, false)]
    #[case(Some(5), 5, 1, true)]
    #[case(Some(5), 5, 5, true)]
    #[case(Some(5), 5, 9, true)]
    fn cyclic_step_reaches_covers_exact_forward_wrap_and_single_entry(
        #[case] prev: Option<u64>,
        #[case] pair: u64,
        #[case] target: u64,
        #[case] expected: bool,
    ) {
        let mk = |v: u64| {
            (
                DataCommitment(H256::from_low_u64_be(v)),
                H256::from_low_u64_be(v),
            )
        };
        assert_eq!(
            cyclic_step_reaches(prev.map(mk), mk(pair), mk(target)),
            expected
        );
    }

    #[tokio::test]
    async fn failing_build_fairness_mid_table_single_page_wrap() -> eyre::Result<()> {
        let mut fixture = SweepFixture::new_with_partition_chunks(1024)?;
        let fail_chunks = MAX_INGRESS_PROOF_SWEEP_BODY_CHUNKS_PER_TICK;
        let (c1, r1, ch1, p1) = fixture.build_payload_matching(fail_chunks, |_| true)?;
        let (c0, r0, ch0, p0) = fixture.build_payload_matching(2, |c| c < c1)?;
        let (c2, r2, ch2, p2) = fixture.build_payload_matching(2, |c| c > c1)?;
        // Also seed a stale-proof tx between c0 and c1 to prove renewals run while deferred.
        let (c_stale, r_stale, ch_stale, p_stale) =
            fixture.build_payload_matching(2, |c| c > c0 && c < c1)?;
        let seeded = fixture.seed_module_txs_in_single_slot(&[
            (c0, r0, ch0, p0, false),
            (c_stale, r_stale, ch_stale, p_stale, false),
            (c1, r1, ch1, p1, true),
            (c2, r2, ch2, p2, false),
        ])?;
        let mut indexed_hash = fixture.anchor;
        for height in 1..=5 {
            let hash = fixture.push_child(None, 0);
            fixture.index_block(hash, height);
            indexed_hash = hash;
        }
        let tx_entries = seeded
            .iter()
            .map(|(commitment, _, chunks)| (commitment.0, *chunks))
            .collect::<Vec<_>>();
        fixture.push_child_with_txs(&tx_entries);
        fixture.store_local_proof(&seeded[1].1, 0, 2, fixture.anchor)?;

        // Start mid-table at c1 (failing tx). Page order: [c1, c2, c0, c_stale].
        fixture.service.cursor = Some((c1, c1.0));
        fixture.service.tick().await;

        assert_eq!(
            fixture.service.deferred_build_cursor,
            Some((c2, c2.0)),
            "failing tx1 draining body budget must defer onto healthy tx2"
        );
        assert!(fixture.stored_local_anchors(c2.0)?.is_empty());
        assert!(fixture.stored_local_anchors(c0.0)?.is_empty());
        assert_eq!(
            fixture.stored_local_anchors(c_stale.0)?,
            vec![indexed_hash],
            "renewals must keep running unconditionally while deferred_build_cursor is set"
        );
        assert_eq!(fixture.service.cursor, Some((c1, c1.0)));

        // Tick 2 wraps past c1 (skipping c1's new build) and builds c2 and c0.
        fixture.service.tick().await;

        assert_eq!(fixture.service.deferred_build_cursor, None);
        assert_eq!(
            fixture.stored_local_anchors(c2.0)?,
            vec![indexed_hash],
            "tx2 must build once the wrapped scan reaches deferred_build_cursor"
        );
        assert_eq!(
            fixture.stored_local_anchors(c0.0)?,
            vec![indexed_hash],
            "tx0 must also build once deferral clears"
        );
        Ok(())
    }

    #[tokio::test]
    async fn failing_build_fairness_multi_page_wrap() -> eyre::Result<()> {
        let mut fixture = SweepFixture::new_with_partition_chunks(1024)?;
        let fail_chunks = MAX_INGRESS_PROOF_SWEEP_BODY_CHUNKS_PER_TICK;
        let low_bound = DataCommitment(H256::from_low_u64_be(500));
        let (c_fail, r_fail, ch_fail, p_fail) =
            fixture.build_payload_matching(fail_chunks, |c| c > low_bound)?;
        let (c_healthy, r_healthy, ch_healthy, p_healthy) =
            fixture.build_payload_matching(2, |c| c > c_fail)?;
        let seeded = fixture.seed_module_txs_in_single_slot(&[
            (c_fail, r_fail, ch_fail, p_fail, true),
            (c_healthy, r_healthy, ch_healthy, p_healthy, false),
        ])?;
        // Add 260 dummy commitments below c_fail so the table spans 2 pages (262 > 256).
        let dummies = (1_u64..=260)
            .map(|value| DataCommitment(H256::from_low_u64_be(value)))
            .collect::<Vec<_>>();
        seed_roots(&fixture.service.db, &dummies);
        let tx_entries = seeded
            .iter()
            .map(|(commitment, _, chunks)| (commitment.0, *chunks))
            .collect::<Vec<_>>();
        fixture.push_child_with_txs(&tx_entries);

        // Tick 1 starts at c_fail: processes [c_fail, c_healthy, dummy_1..254], lands on dummy_255.
        fixture.service.cursor = Some((c_fail, c_fail.0));
        fixture.service.tick().await;

        assert_eq!(
            fixture.service.deferred_build_cursor,
            Some((c_healthy, c_healthy.0))
        );
        assert_eq!(fixture.service.cursor, Some((dummies[254], dummies[254].0)));
        assert!(fixture.stored_local_anchors(c_healthy.0)?.is_empty());

        // Tick 2 pages [dummy_255..260, c_fail, c_healthy, dummy_1..248]: skips c_fail, builds c_healthy.
        fixture.service.tick().await;

        assert_eq!(fixture.service.deferred_build_cursor, None);
        assert_eq!(
            fixture.stored_local_anchors(c_healthy.0)?,
            vec![fixture.anchor],
            "healthy tx must build after multi-page wrap reaches deferred_build_cursor"
        );
        Ok(())
    }

    #[tokio::test]
    async fn failing_build_fairness_evicted_target_crossing() -> eyre::Result<()> {
        let mut fixture = SweepFixture::new_with_partition_chunks(1024)?;
        let fail_chunks = MAX_INGRESS_PROOF_SWEEP_BODY_CHUNKS_PER_TICK;
        let (c_fail, r_fail, ch_fail, p_fail) =
            fixture.build_payload_matching(fail_chunks, |_| true)?;
        let (c_evicted, r_evicted, ch_evicted, p_evicted) =
            fixture.build_payload_matching(2, |c| c > c_fail)?;
        let (c_after, r_after, ch_after, p_after) =
            fixture.build_payload_matching(2, |c| c > c_evicted)?;
        let seeded = fixture.seed_module_txs_in_single_slot(&[
            (c_fail, r_fail, ch_fail, p_fail, true),
            (c_evicted, r_evicted, ch_evicted, p_evicted, false),
            (c_after, r_after, ch_after, p_after, false),
        ])?;
        let tx_entries = seeded
            .iter()
            .map(|(commitment, _, chunks)| (commitment.0, *chunks))
            .collect::<Vec<_>>();
        fixture.push_child_with_txs(&tx_entries);

        // Tick 1: c_fail fails -> defers c_evicted -> skips c_after -> wraps to c_fail.
        fixture.service.cursor = Some((c_fail, c_fail.0));
        fixture.service.tick().await;
        assert_eq!(
            fixture.service.deferred_build_cursor,
            Some((c_evicted, c_evicted.0))
        );
        assert!(fixture.stored_local_anchors(c_after.0)?.is_empty());

        // Evict c_evicted before Tick 2.
        fixture.service.db.update_cache_eyre(|tx| {
            tx.delete::<CachedDataRoots>(c_evicted, None)?;
            Ok(())
        })?;

        // Tick 2: skips c_fail, then step c_fail -> c_after crosses evicted c_evicted and builds c_after.
        fixture.service.tick().await;
        assert_eq!(fixture.service.deferred_build_cursor, None);
        assert_eq!(
            fixture.stored_local_anchors(c_after.0)?,
            vec![fixture.anchor],
            "crossing an evicted deferred target must clear deferral and build c_after"
        );
        Ok(())
    }

    #[tokio::test]
    async fn healthy_multi_page_backlog_keeps_deferred_build_cursor_none() -> eyre::Result<()> {
        let mut fixture = SweepFixture::new_with_partition_chunks(1024)?;
        let mut seeded = (0..260)
            .map(|_| fixture.seed_cached_run(2, 0, 2))
            .collect::<eyre::Result<Vec<_>>>()?;
        seeded.sort_by_key(|(commitment, _)| *commitment);
        let tx_entries = seeded
            .iter()
            .map(|(_, cached)| (cached.txid_set[0], 2_u32))
            .collect::<Vec<_>>();
        fixture.push_child_with_txs(&tx_entries);

        // Tick 1 builds first 4 healthy txs and pages through index 255 looking for renewals.
        fixture.service.tick().await;
        assert_eq!(
            fixture.service.deferred_build_cursor, None,
            "healthy build-budget exhaustion must never set deferred_build_cursor"
        );
        assert_eq!(
            fixture.service.cursor,
            Some((seeded[256].0, seeded[256].1.txid_set[0]))
        );
        for (_, cached) in &seeded[..4] {
            assert_eq!(
                fixture.stored_local_anchors(cached.txid_set[0])?,
                vec![fixture.anchor]
            );
        }

        // Tick 2 immediately builds the next 4 txs starting at index 256 (no wrap delay).
        fixture.service.tick().await;
        assert_eq!(fixture.service.deferred_build_cursor, None);
        for (_, cached) in &seeded[256..260] {
            assert_eq!(
                fixture.stored_local_anchors(cached.txid_set[0])?,
                vec![fixture.anchor]
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn intra_tx_corrupt_run_defers_and_prioritizes_later_healthy_run() -> eyre::Result<()> {
        let mut fixture = SweepFixture::new_with_partition_chunks(1024)?;
        let corrupt_len = MAX_INGRESS_PROOF_SWEEP_BODY_CHUNKS_PER_TICK;
        let total_chunks = corrupt_len + 3; // [0..256] corrupt, 256 gap, [257..259] healthy
        let (commitment, data_tree_root, chunks, data_paths) =
            fixture.build_payload_matching(total_chunks, |_| true)?;
        let local_address = fixture.service.config.irys_signer().address();
        let partition_chunks = fixture.service.config.consensus.num_chunks_in_partition;
        let data_size = u64::from(total_chunks) * fixture.service.config.consensus.chunk_size;
        let module = Arc::new(StorageModule::new(
            &StorageModuleInfo {
                id: 0,
                partition_assignment: Some(PartitionAssignment {
                    partition_hash: H256::random(),
                    miner_address: local_address,
                    ledger_id: Some(irys_types::DataLedger::Submit.into()),
                    slot_index: Some(0),
                    packing: irys_types::partition_packing::PartitionPacking::legacy(
                        &fixture.service.config.consensus,
                    ),
                }),
                submodules: vec![(
                    partition_chunk_offset_ie!(0, u32::try_from(partition_chunks)?),
                    "slot_0/chunks".into(),
                )],
            },
            &fixture.service.config,
        )?);
        let tx_header = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1 {
                id: commitment.0,
                data_root: data_tree_root,
                data_size,
                ..Default::default()
            },
            metadata: DataTransactionMetadata::new(),
        });
        let (_, tx_paths) =
            DataTransactionLedger::merklize_tx_root(std::slice::from_ref(&tx_header));
        module.index_transaction_data(
            &tx_header,
            &tx_paths[0].proof,
            LedgerChunkRange(irys_types::ledger_chunk_offset_ii!(
                0,
                u64::from(total_chunks - 1)
            )),
            0,
        )?;
        let partition_hash = module.partition_hash().expect("assigned module").0;
        for offset in (0..corrupt_len).chain((corrupt_len + 1)..total_chunks) {
            let mut entropy = Vec::with_capacity(32);
            irys_packing::capacity_single::compute_entropy_chunk(
                local_address,
                u64::from(offset),
                partition_hash,
                fixture.service.config.consensus.entropy_packing_iterations,
                32,
                &mut entropy,
                fixture.service.config.consensus.chain_id,
            );
            assert!(module.write_chunk(
                PartitionChunkOffset::from(offset),
                entropy,
                irys_domain::ChunkType::Entropy,
            ));
        }
        module.force_sync_pending_chunks()?;
        for offset in (0..corrupt_len).chain((corrupt_len + 1)..total_chunks) {
            let idx = usize::try_from(offset)?;
            module.write_data_chunk(&UnpackedChunk {
                data_root: data_tree_root,
                data_size,
                data_path: Base64(data_paths[idx].clone()),
                bytes: Base64(chunks[idx].clone()),
                tx_offset: TxChunkOffset::from(offset),
            })?;
        }
        module.force_sync_pending_chunks()?;
        // Corrupt chunk 0 of the wider [0..256) run while leaving [257..259) valid.
        assert!(module.write_chunk(
            PartitionChunkOffset::from(0),
            vec![0xA5; 32],
            irys_domain::ChunkType::Data,
        ));
        module.force_sync_pending_chunks()?;
        let cached = irys_database::db_cache::CachedDataRoot {
            data_size,
            txid_set: vec![commitment.0],
            block_set: vec![fixture.anchor],
            expiry_height: None,
            cached_at: UnixTimestamp::now()?,
            data_root: data_tree_root,
        };
        fixture.service.db.update_cache_eyre(|tx| {
            tx.put::<CachedDataRoots>(commitment, cached.clone())?;
            Ok(())
        })?;
        fixture.service.modules = StorageModulesReadGuard::new(Arc::new(RwLock::new(vec![module])));
        fixture.push_child(Some(commitment.0), total_chunks);

        // Tick 1: [0..256) runs first, fails, drains body_chunks_left; [257..259) is skipped and deferred.
        fixture.service.tick().await;
        assert_eq!(
            fixture.service.deferred_build_cursor,
            Some((commitment, commitment.0))
        );
        assert_eq!(
            fixture.service.deferred_build_run,
            Some((corrupt_len + 1, total_chunks))
        );
        assert!(fixture.stored_local_anchors(commitment.0)?.is_empty());

        // Tick 2: prioritizes [257..259) before the corrupt run and stores its proof.
        fixture.service.tick().await;
        assert_eq!(fixture.service.deferred_build_cursor, None);
        assert_eq!(fixture.service.deferred_build_run, None);
        let ranges = fixture.service.db.view_cache_eyre(|tx| {
            Ok(
                ingress_proofs_by_tx_signer(tx, commitment.0, local_address)?
                    .into_iter()
                    .map(|compact| (compact.proof.chunk_start, compact.proof.chunk_end))
                    .collect::<Vec<_>>(),
            )
        })?;
        assert_eq!(ranges, vec![(corrupt_len + 1, total_chunks)]);
        Ok(())
    }

    #[tokio::test]
    async fn failed_large_build_gives_next_large_candidate_a_turn_without_rewinding_cursor()
    -> eyre::Result<()> {
        let mut fixture = SweepFixture::new_with_partition_chunks(40_000)?;
        let large_chunks = MAX_INGRESS_PROOF_SWEEP_LEAF_HASHES_PER_TICK + 1;
        let (c_a, cached_a) = fixture.seed_cached_run(large_chunks, 0, large_chunks)?;
        let (c_b, cached_b) = fixture.seed_cached_run(large_chunks, 0, large_chunks)?;
        let ((first_c, first_cached), (second_c, second_cached)) = if c_a < c_b {
            ((c_a, cached_a), (c_b, cached_b))
        } else {
            ((c_b, cached_b), (c_a, cached_a))
        };
        let first_tx = first_cached.txid_set[0];
        let second_tx = second_cached.txid_set[0];
        fixture.push_child_with_txs(&[(first_tx, large_chunks), (second_tx, large_chunks)]);

        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let started_once = Arc::new(AtomicBool::new(false));
        let release_timed_out = Arc::new(AtomicBool::new(false));
        let observer_timed_out = Arc::clone(&release_timed_out);
        let release_rx = Arc::new(std::sync::Mutex::new(release_rx));
        fixture.service.build_batch_observer = Some(Arc::new(move |_, _| {
            if !started_once.swap(true, Ordering::AcqRel) {
                let _ = started_tx.send(());
                if matches!(
                    release_rx
                        .lock()
                        .expect("release lock")
                        .recv_timeout(Duration::from_secs(5)),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                ) {
                    observer_timed_out.store(true, Ordering::Release);
                }
            }
        }));
        fixture.service.cursor = Some((first_c, first_tx));

        // Tick 1: starts large build on first_tx, skips second_tx (recorded as next_large_candidate),
        // and wraps cursor back onto first_tx.
        fixture.service.tick().await;
        assert!(
            !release_timed_out.load(Ordering::Acquire),
            "observer timed out waiting for release; tick() may have awaited the large worker"
        );
        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("first large build did not start before timeout");
        assert_eq!(fixture.service.cursor, Some((first_c, first_tx)));
        assert_eq!(
            fixture
                .service
                .active_build
                .as_ref()
                .expect("first large build active")
                .next_large_candidate,
            Some(((second_c, second_tx), (0, large_chunks)))
        );

        // Fail first_tx's worker by temporarily evicting its index before releasing it.
        fixture.service.db.update_cache_eyre(|tx| {
            tx.delete::<CachedChunksIndex>(first_c, None)?;
            Ok(())
        })?;
        release_tx.send(()).expect("release first large build");
        while !fixture
            .service
            .active_build
            .as_ref()
            .expect("first large build")
            .handle
            .is_finished()
        {
            tokio::task::yield_now().await;
        }
        // Restore first_tx's CachedChunksIndex so first_tx remains fully eligible on Tick 2;
        // only deferred_large_build_cursor prevents first_tx from retaking the slot ahead of second_tx.
        fixture.service.db.update_cache_eyre(|tx| {
            for offset in 0..large_chunks {
                tx.put::<CachedChunksIndex>(
                    first_c,
                    CachedChunkIndexEntry {
                        index: TxChunkOffset::from(offset),
                        ..Default::default()
                    },
                )?;
            }
            Ok(())
        })?;
        // Clear observer so second_tx's build does not block.
        fixture.service.build_batch_observer = None;

        // Tick 2: reaps first_tx failure, defers first_tx's large build, and starts second_tx.
        fixture.service.tick().await;
        assert_eq!(fixture.service.deferred_large_build_cursor, None);
        assert_eq!(fixture.service.deferred_large_build_run, None);
        let active = fixture
            .service
            .active_build
            .take()
            .expect("second large build starts");
        assert_eq!(active.tx_id, second_tx);
        active.handle.await??;
        assert_eq!(
            fixture.stored_local_anchors(second_tx)?,
            vec![fixture.anchor]
        );
        Ok(())
    }

    #[tokio::test]
    async fn empty_txid_set_wrap_preserves_deferred_build_cursor() -> eyre::Result<()> {
        let mut fixture = SweepFixture::new_with_partition_chunks(1024)?;
        let fail_chunks = MAX_INGRESS_PROOF_SWEEP_BODY_CHUNKS_PER_TICK;
        let high_floor = DataCommitment(H256::repeat_byte(0xfd));
        let (c_fail, r_fail, ch_fail, p_fail) =
            fixture.build_payload_matching(fail_chunks, |c| c < high_floor)?;
        let (c_healthy, r_healthy, ch_healthy, p_healthy) =
            fixture.build_payload_matching(2, |c| c > c_fail && c < high_floor)?;
        let seeded = fixture.seed_module_txs_in_single_slot(&[
            (c_fail, r_fail, ch_fail, p_fail, true),
            (c_healthy, r_healthy, ch_healthy, p_healthy, false),
        ])?;
        // Add exactly MAX_INGRESS_PROOF_SWEEP_CHECKS_PER_TICK (256) empty-txid_set rows at the tail
        // so Tick 2 pages all 256 empty rows and returns units=[], after_last=None (wrap_next_tick).
        let empty_keys = (0_u64..u64::try_from(MAX_INGRESS_PROOF_SWEEP_CHECKS_PER_TICK)?)
            .map(|idx| {
                let mut bytes = [0xff_u8; 32];
                bytes[24..].copy_from_slice(&(u64::MAX - 256 + idx).to_be_bytes());
                DataCommitment(H256(bytes))
            })
            .collect::<Vec<_>>();
        fixture.service.db.update_cache_eyre(|tx| {
            for &key in &empty_keys {
                tx.put::<CachedDataRoots>(
                    key,
                    irys_database::db_cache::CachedDataRoot {
                        data_size: 32,
                        txid_set: Vec::new(),
                        ..Default::default()
                    },
                )?;
            }
            Ok(())
        })?;
        // Add 254 non-empty filler rows between c_healthy and empty_keys? No: Tick 1 starts at c_fail,
        // visits c_fail, c_healthy, and 254 of the 256 empty_keys if we only add 256! So add 510 empty
        // keys total: Tick 1 consumes [c_fail, c_healthy, empty[0..254]], leaving exactly 256 empty rows
        // empty[254..510] for Tick 2!
        let extra_empty_keys = (0_u64..254)
            .map(|idx| {
                let mut bytes = [0xfe_u8; 32];
                bytes[24..].copy_from_slice(&idx.to_be_bytes());
                DataCommitment(H256(bytes))
            })
            .collect::<Vec<_>>();
        fixture.service.db.update_cache_eyre(|tx| {
            for &key in &extra_empty_keys {
                tx.put::<CachedDataRoots>(
                    key,
                    irys_database::db_cache::CachedDataRoot {
                        data_size: 32,
                        txid_set: Vec::new(),
                        ..Default::default()
                    },
                )?;
            }
            Ok(())
        })?;
        let tx_entries = seeded
            .iter()
            .map(|(commitment, _, chunks)| (commitment.0, *chunks))
            .collect::<Vec<_>>();
        fixture.push_child_with_txs(&tx_entries);

        // Tick 1: c_fail fails, c_healthy deferred, cursor lands on empty_keys[0].
        fixture.service.cursor = Some((c_fail, c_fail.0));
        fixture.service.tick().await;
        assert_eq!(
            fixture.service.deferred_build_cursor,
            Some((c_healthy, c_healthy.0))
        );
        assert_eq!(
            fixture.service.cursor,
            Some((empty_keys[0], H256::repeat_byte(0xff)))
        );

        // Tick 2: pages exactly 256 empty-txid_set rows -> units=[], after_last=None (wrap).
        // Deferral MUST be preserved across this empty wrap.
        fixture.service.tick().await;
        assert_eq!(fixture.service.cursor, None);
        assert_eq!(
            fixture.service.deferred_build_cursor,
            Some((c_healthy, c_healthy.0)),
            "empty-txid_set wrap must not clear deferred_build_cursor"
        );

        // Tick 3: starts at table beginning, skips c_fail, reaches c_healthy, builds c_healthy.
        fixture.service.tick().await;
        assert_eq!(fixture.service.deferred_build_cursor, None);
        assert_eq!(
            fixture.stored_local_anchors(c_healthy.0)?,
            vec![fixture.anchor]
        );
        Ok(())
    }

    #[tokio::test]
    async fn failing_inline_builds_consume_new_builds_left_budget() -> eyre::Result<()> {
        let mut fixture = SweepFixture::new_with_partition_chunks(1024)?;
        let mut specs = Vec::new();
        for _ in 0..5 {
            let (c, r, ch, p) = fixture.build_payload_matching(2, |candidate| {
                specs
                    .iter()
                    .all(|(existing, _, _, _, _)| *existing != candidate)
            })?;
            specs.push((c, r, ch, p, true));
        }
        specs.sort_by_key(|(c, _, _, _, _)| *c);
        let seeded = fixture.seed_module_txs_in_single_slot(&specs)?;
        let tx_entries = seeded
            .iter()
            .map(|(commitment, _, chunks)| (commitment.0, *chunks))
            .collect::<Vec<_>>();
        fixture.push_child_with_txs(&tx_entries);

        fixture.service.tick().await;

        assert_eq!(
            fixture.service.build_range_calls.load(Ordering::SeqCst),
            u64::try_from(MAX_INGRESS_PROOF_SWEEP_NEW_BUILDS_PER_TICK)?,
            "failed inline builds must consume new_builds_left so at most 4 run per tick"
        );
        assert_eq!(
            fixture.service.deferred_build_cursor,
            Some((seeded[4].0, seeded[4].0.0)),
            "5th tx skipped by exhausted new_builds_left after failures must be deferred"
        );
        Ok(())
    }

    #[tokio::test]
    async fn unstaked_reap_preserves_next_large_candidate_for_resume() -> eyre::Result<()> {
        let mut fixture = SweepFixture::new()?;
        let local_address = fixture.service.config.irys_signer().address();
        let failed_pair = (
            DataCommitment(H256::from_low_u64_be(1)),
            H256::from_low_u64_be(1),
        );
        let candidate_pair = (
            DataCommitment(H256::from_low_u64_be(2)),
            H256::from_low_u64_be(2),
        );
        let candidate_run = (0, MAX_INGRESS_PROOF_SWEEP_BODY_CHUNKS_PER_TICK + 1);
        fixture.service.cursor = Some(failed_pair);
        fixture.service.active_build = Some(ActiveBuild {
            tx_id: failed_pair.1,
            data_commitment: failed_pair.0,
            chunk_start: 0,
            chunk_end: candidate_run.1,
            next_large_candidate: Some((candidate_pair, candidate_run)),
            remaining: Arc::new(AtomicU64::new(1)),
            handle: tokio::task::spawn_blocking(|| eyre::bail!("worker failed while unstaked")),
        });
        while !fixture
            .service
            .active_build
            .as_ref()
            .expect("active build")
            .handle
            .is_finished()
        {
            tokio::task::yield_now().await;
        }
        // Unstake local signer before the tick reaps the finished worker.
        {
            let mut tree = fixture.service.block_tree.write();
            let tip = tree.tip;
            let mut unstaked_snapshot = (*tree.canonical_epoch_snapshot()).clone();
            unstaked_snapshot
                .commitment_state
                .stake_commitments
                .remove(&local_address);
            tree.blocks.get_mut(&tip).expect("tip entry").epoch_snapshot =
                Arc::new(unstaked_snapshot);
        }

        fixture.service.tick().await;

        assert!(fixture.service.active_build.is_none());
        assert_eq!(fixture.service.cursor, Some(failed_pair));
        assert_eq!(
            fixture.service.deferred_large_build_cursor,
            Some(candidate_pair),
            "unstaked reap must preserve next_large_candidate for when sweeping resumes"
        );
        assert_eq!(
            fixture.service.deferred_large_build_run,
            Some(candidate_run)
        );
        Ok(())
    }

    #[tokio::test]
    async fn body_budget_overflow_still_allows_later_cached_only_build_when_reanchors_exhausted()
    -> eyre::Result<()> {
        let mut fixture = SweepFixture::new_with_partition_chunks(1024)?;
        let full_body_budget = MAX_INGRESS_PROOF_SWEEP_BODY_CHUNKS_PER_TICK;
        // Order commitments: 4 stale-proof txs < 256-body healthy tx < 2-body tx < 2-leaf cached-only tx.
        let (c_body_full, r_full, ch_full, p_full) =
            fixture.build_payload_matching(full_body_budget, |c| {
                c > DataCommitment(H256::repeat_byte(0x20))
                    && c < DataCommitment(H256::repeat_byte(0xc0))
            })?;
        let (c_body_small, r_small, ch_small, p_small) = fixture
            .build_payload_matching(2, |c| {
                c > c_body_full && c < DataCommitment(H256::repeat_byte(0xe0))
            })?;
        let mut stale_txs = Vec::new();
        while stale_txs.len() < 4 {
            let root = DataRoot(H256::random());
            let data_size = 2 * fixture.service.config.consensus.chunk_size;
            let commitment = irys_types::data_tree::data_commitment(
                &fixture.service.config.data_tree_geometry(),
                root,
                data_size,
            );
            if commitment < c_body_full
                && stale_txs
                    .iter()
                    .all(|(existing, _): &(DataCommitment, _)| *existing != commitment)
            {
                let cached = irys_database::db_cache::CachedDataRoot {
                    data_size,
                    txid_set: vec![commitment.0],
                    block_set: vec![fixture.anchor],
                    expiry_height: None,
                    cached_at: UnixTimestamp::now()?,
                    data_root: root,
                };
                let address = fixture.service.config.irys_signer().address();
                fixture.service.db.update_cache_eyre(|tx| {
                    tx.put::<CachedDataRoots>(commitment, cached.clone())?;
                    for offset in 0_u32..2 {
                        irys_database::cache_chunk(
                            tx,
                            &UnpackedChunk {
                                data_root: root,
                                data_size,
                                data_path: Base64::default(),
                                bytes: Base64(vec![u8::try_from(offset).unwrap_or(0); 32]),
                                tx_offset: TxChunkOffset::from(offset),
                            },
                            &fixture.service.config.data_tree_geometry(),
                        )?;
                        irys_database::store_signer_chunk_root(
                            tx,
                            commitment,
                            address,
                            TxChunkOffset::from(offset),
                            generate_signer_chunk_root(
                                &fixture.service.config.data_tree_geometry(),
                                &[u8::try_from(offset).unwrap_or(0); 32],
                                address,
                            )?,
                        )?;
                    }
                    Ok(())
                })?;
                stale_txs.push((commitment, cached));
            }
        }
        stale_txs.sort_by_key(|(c, _)| *c);

        // Cached-only tx sorted strictly after c_body_small.
        let (c_cached_only, cached_only) = loop {
            let root = DataRoot(H256::random());
            let data_size = 2 * fixture.service.config.consensus.chunk_size;
            let commitment = irys_types::data_tree::data_commitment(
                &fixture.service.config.data_tree_geometry(),
                root,
                data_size,
            );
            if commitment > c_body_small {
                let cached = irys_database::db_cache::CachedDataRoot {
                    data_size,
                    txid_set: vec![commitment.0],
                    block_set: vec![fixture.anchor],
                    expiry_height: None,
                    cached_at: UnixTimestamp::now()?,
                    data_root: root,
                };
                let address = fixture.service.config.irys_signer().address();
                fixture.service.db.update_cache_eyre(|tx| {
                    tx.put::<CachedDataRoots>(commitment, cached.clone())?;
                    for offset in 0_u32..2 {
                        irys_database::cache_chunk(
                            tx,
                            &UnpackedChunk {
                                data_root: root,
                                data_size,
                                data_path: Base64::default(),
                                bytes: Base64(vec![u8::try_from(offset).unwrap_or(0); 32]),
                                tx_offset: TxChunkOffset::from(offset),
                            },
                            &fixture.service.config.data_tree_geometry(),
                        )?;
                        irys_database::store_signer_chunk_root(
                            tx,
                            commitment,
                            address,
                            TxChunkOffset::from(offset),
                            generate_signer_chunk_root(
                                &fixture.service.config.data_tree_geometry(),
                                &[u8::try_from(offset).unwrap_or(0); 32],
                                address,
                            )?,
                        )?;
                    }
                    Ok(())
                })?;
                break (commitment, cached);
            }
        };

        // Module txs sit at submit offsets [0..256) and [256..258); cached txs follow after them.
        let module_seeded = fixture.seed_module_txs_in_single_slot(&[
            (c_body_full, r_full, ch_full, p_full, false),
            (c_body_small, r_small, ch_small, p_small, false),
        ])?;
        let mut indexed_hash = fixture.anchor;
        for height in 1..=5 {
            let hash = fixture.push_child(None, 0);
            fixture.index_block(hash, height);
            indexed_hash = hash;
        }
        let mut block_txs = module_seeded
            .iter()
            .map(|(c, _, chunks)| (c.0, *chunks))
            .collect::<Vec<_>>();
        for (c, _) in &stale_txs {
            block_txs.push((c.0, 2));
        }
        block_txs.push((c_cached_only.0, 2));
        fixture.push_child_with_txs(&block_txs);
        for (_, cached) in &stale_txs {
            fixture.store_local_proof(cached, 0, 2, fixture.anchor)?;
        }

        // Tick 1: 4 stale txs exhaust reanchors_left; c_body_full exhausts body_chunks_left;
        // c_body_small does not fit body budget; c_cached_only MUST still build in the same tick.
        fixture.service.tick().await;

        for (c, _) in &stale_txs {
            assert_eq!(fixture.stored_local_anchors(c.0)?, vec![indexed_hash]);
        }
        assert_eq!(
            fixture.stored_local_anchors(c_body_full.0)?,
            vec![indexed_hash]
        );
        assert!(
            fixture.stored_local_anchors(c_body_small.0)?.is_empty(),
            "2-body tx cannot fit once body_chunks_left == 0"
        );
        assert_eq!(
            fixture.stored_local_anchors(cached_only.txid_set[0])?,
            vec![indexed_hash],
            "later cached-only tx must build using remaining leaf and new-build budget"
        );
        Ok(())
    }

    #[tokio::test]
    async fn intra_tx_failed_large_run_defers_and_prioritizes_second_large_run() -> eyre::Result<()>
    {
        let mut fixture = SweepFixture::new_with_partition_chunks(1024)?;
        let run_len = MAX_INGRESS_PROOF_SWEEP_BODY_CHUNKS_PER_TICK + 1; // 257 bodies -> large
        let second_start = run_len + 1; // gap at 257 -> two disjoint 257-body runs
        let total_chunks = second_start + run_len; // 515 chunks
        let (commitment, data_tree_root, chunks, data_paths) =
            fixture.build_payload_matching(total_chunks, |_| true)?;
        let local_address = fixture.service.config.irys_signer().address();
        let partition_chunks = fixture.service.config.consensus.num_chunks_in_partition;
        let data_size = u64::from(total_chunks) * fixture.service.config.consensus.chunk_size;
        let module = Arc::new(StorageModule::new(
            &StorageModuleInfo {
                id: 0,
                partition_assignment: Some(PartitionAssignment {
                    partition_hash: H256::random(),
                    miner_address: local_address,
                    ledger_id: Some(irys_types::DataLedger::Submit.into()),
                    slot_index: Some(0),
                    packing: irys_types::partition_packing::PartitionPacking::legacy(
                        &fixture.service.config.consensus,
                    ),
                }),
                submodules: vec![(
                    partition_chunk_offset_ie!(0, u32::try_from(partition_chunks)?),
                    "slot_0/chunks".into(),
                )],
            },
            &fixture.service.config,
        )?);
        let tx_header = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1 {
                id: commitment.0,
                data_root: data_tree_root,
                data_size,
                ..Default::default()
            },
            metadata: DataTransactionMetadata::new(),
        });
        let (_, tx_paths) =
            DataTransactionLedger::merklize_tx_root(std::slice::from_ref(&tx_header));
        module.index_transaction_data(
            &tx_header,
            &tx_paths[0].proof,
            LedgerChunkRange(irys_types::ledger_chunk_offset_ii!(
                0,
                u64::from(total_chunks - 1)
            )),
            0,
        )?;
        let partition_hash = module.partition_hash().expect("assigned module").0;
        for offset in (0..run_len).chain(second_start..total_chunks) {
            let mut entropy = Vec::with_capacity(32);
            irys_packing::capacity_single::compute_entropy_chunk(
                local_address,
                u64::from(offset),
                partition_hash,
                fixture.service.config.consensus.entropy_packing_iterations,
                32,
                &mut entropy,
                fixture.service.config.consensus.chain_id,
            );
            assert!(module.write_chunk(
                PartitionChunkOffset::from(offset),
                entropy,
                irys_domain::ChunkType::Entropy,
            ));
        }
        module.force_sync_pending_chunks()?;
        for offset in (0..run_len).chain(second_start..total_chunks) {
            let idx = usize::try_from(offset)?;
            module.write_data_chunk(&UnpackedChunk {
                data_root: data_tree_root,
                data_size,
                data_path: Base64(data_paths[idx].clone()),
                bytes: Base64(chunks[idx].clone()),
                tx_offset: TxChunkOffset::from(offset),
            })?;
        }
        module.force_sync_pending_chunks()?;
        // Corrupt chunk 0 of the first large run [0..257), leaving [258..515) valid.
        assert!(module.write_chunk(
            PartitionChunkOffset::from(0),
            vec![0xA5; 32],
            irys_domain::ChunkType::Data,
        ));
        module.force_sync_pending_chunks()?;
        let cached = irys_database::db_cache::CachedDataRoot {
            data_size,
            txid_set: vec![commitment.0],
            block_set: vec![fixture.anchor],
            expiry_height: None,
            cached_at: UnixTimestamp::now()?,
            data_root: data_tree_root,
        };
        fixture.service.db.update_cache_eyre(|tx| {
            tx.put::<CachedDataRoots>(commitment, cached.clone())?;
            Ok(())
        })?;
        fixture.service.modules = StorageModulesReadGuard::new(Arc::new(RwLock::new(vec![module])));
        fixture.push_child(Some(commitment.0), total_chunks);

        // Tick 1: starts large run [0..257) and records same-tx run [258..515) as next_large_candidate.
        fixture.service.tick().await;
        let active = fixture
            .service
            .active_build
            .as_ref()
            .expect("first large run started");
        assert_eq!((active.chunk_start, active.chunk_end), (0, run_len));
        assert_eq!(
            active.next_large_candidate,
            Some(((commitment, commitment.0), (second_start, total_chunks)))
        );
        while !fixture
            .service
            .active_build
            .as_ref()
            .expect("first large run")
            .handle
            .is_finished()
        {
            tokio::task::yield_now().await;
        }

        // Tick 2: reaps failed [0..257) and prioritizes same-tx [258..515) for the large slot.
        fixture.service.tick().await;
        assert_eq!(fixture.service.deferred_large_build_cursor, None);
        assert_eq!(fixture.service.deferred_large_build_run, None);
        let active = fixture
            .service
            .active_build
            .take()
            .expect("second large run started");
        assert_eq!(
            (active.chunk_start, active.chunk_end),
            (second_start, total_chunks)
        );
        active.handle.await??;
        let ranges = fixture.service.db.view_cache_eyre(|tx| {
            Ok(
                ingress_proofs_by_tx_signer(tx, commitment.0, local_address)?
                    .into_iter()
                    .map(|compact| (compact.proof.chunk_start, compact.proof.chunk_end))
                    .collect::<Vec<_>>(),
            )
        })?;
        assert_eq!(ranges, vec![(second_start, total_chunks)]);
        Ok(())
    }
}
