use crate::chunk_ingress_service::ingress_proofs::{
    IngressProofGenerationError, IngressProofGenerationLease, IngressProofGenerationState,
    OwnProofs, ProofContext, ProofTarget, reanchor_and_store_held_ingress_proof,
    reanchor_signing_height,
};
use crate::ingress_proof_coverage::{
    assigned_slot_ranges_to_prove, cached_bodies_unpersisted_in_range,
    cached_ingress_chunk_roots_in_range, for_each_persisted_submit_range,
    live_submit_module_intervals, live_submit_modules, merge_half_open_u32 as merge_half_open,
    resolve_live_submit_placements_by_tx,
};
use crate::metrics::record_ingress_proof_sweep;
use irys_database::db::DatabaseProviderCacheExt as _;
use irys_database::db_cache::CachedIngressChunkRootKey;
#[cfg(test)]
use irys_database::ingress_proofs_by_tx_signer;
use irys_database::metadata::MetadataKey;
use irys_database::tables::{
    CacheMetadata, CachedChunks, CachedChunksIndex, CachedDataRoots, CachedIngressChunkRoots,
};
use irys_database::{DatabaseProvider, StoreOutcome, get_cache_size};
use irys_domain::{
    BlockIndexReadGuard, BlockTreeReadGuard, EpochSnapshot, StorageModule, StorageModulesReadGuard,
};
#[cfg(test)]
use irys_types::IngressProof;
use irys_types::v2::GossipBroadcastMessageV2;
use irys_types::{
    Config, DataCommitment, H256, PartitionChunkOffset, TokioServiceHandle, Traced, TxChunkOffset,
    generate_signer_chunk_root,
};
use reth_db::cursor::{DbCursorRO as _, DbDupCursorRO as _};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::UnboundedSender;
use tracing::{debug, info, warn};

async fn run_blocking<T: Send + 'static>(
    runtime: &tokio::runtime::Handle,
    f: impl FnOnce() -> eyre::Result<T> + Send + 'static,
) -> eyre::Result<T> {
    runtime
        .spawn_blocking(f)
        .await
        .map_err(eyre::Report::from)?
}

const INGRESS_PROOF_SWEEP_INTERVAL: Duration = Duration::from_secs(5);
const MAX_INGRESS_PROOF_SWEEP_CHECKS_PER_TICK: usize = 256;
const MAX_INGRESS_PROOF_SWEEP_TXIDS_PER_TICK: usize = 512;
const MAX_INGRESS_PROOF_SWEEP_SIGNATURES_PER_TICK: usize = 4;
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
    resume_cursor: Option<(DataCommitment, H256)>,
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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ProcessResult {
    unattempted_runs: bool,
}

/// Shared cloned handles passed into blocking sweep workers.
#[derive(Clone)]
struct SweepDeps {
    db: DatabaseProvider,
    block_tree: BlockTreeReadGuard,
    block_index: BlockIndexReadGuard,
    config: Config,
    gossip: UnboundedSender<Traced<GossipBroadcastMessageV2>>,
    module_guard: StorageModulesReadGuard,
    generation_state: IngressProofGenerationState,
    shutdown: Arc<AtomicBool>,
}

impl SweepDeps {
    fn proof_ctx(&self) -> ProofContext<'_> {
        ProofContext {
            block_tree: &self.block_tree,
            block_index: &self.block_index,
            db: &self.db,
            config: &self.config,
        }
    }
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
    active_build: Option<ActiveBuild>,
    last_tick: Instant,
    #[cfg(test)]
    build_batch_observer: Option<Arc<dyn Fn(u32, u32) + Send + Sync>>,
    /// Counts `build_range` entries. Tests use it to see which txs the tick reached.
    #[cfg(test)]
    build_range_calls: Arc<AtomicU64>,
}

impl IngressProofSweepService {
    #[cfg(test)]
    fn proof_ctx(&self) -> ProofContext<'_> {
        ProofContext {
            block_tree: &self.block_tree,
            block_index: &self.block_index,
            db: &self.db,
            config: &self.config,
        }
    }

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
        let shutdown = Arc::new(AtomicBool::new(false));
        let task_shutdown = Arc::clone(&shutdown);
        let watcher_shutdown = Arc::clone(&shutdown);
        let (shutdown_watch_tx, mut shutdown_watch_rx) = tokio::sync::watch::channel(false);
        let task_runtime = runtime.clone();
        crate::services::spawn_service_task(
            "ingress_proof_sweep_service",
            &runtime,
            |mut shutdown_rx| async move {
                let shutdown_watcher = task_runtime.spawn(async move {
                    let _ = (&mut shutdown_rx).await;
                    watcher_shutdown.store(true, Ordering::Release);
                    let _ = shutdown_watch_tx.send(true);
                });
                let cursor_db = db.clone();
                let cursor = run_blocking(&task_runtime, move || read_cursor(&cursor_db))
                    .await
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
            },
        )
    }

    async fn finish_shutdown(&mut self) {
        if let Some(active) = self.active_build.take() {
            let completed = matches!(active.handle.await, Ok(Ok(_)));
            if !completed {
                self.cursor = active.resume_cursor;
                self.cursor_dirty = true;
            }
        }
        self.persist_cursor().await;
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
            if self
                .active_build
                .as_ref()
                .is_some_and(|active| active.handle.is_finished())
            {
                let active = self.active_build.take().expect("active build exists");
                let _ = active.handle.await;
            }
            return;
        }

        let mut stats = SweepStats::default();
        if let Some(active) = self.active_build.as_ref()
            && active.handle.is_finished()
        {
            let active = self.active_build.take().expect("active build exists");
            let pair = (active.data_commitment, active.tx_id);
            match active
                .handle
                .await
                .map_err(eyre::Report::from)
                .and_then(|r| r)
            {
                Ok(result) => {
                    stats.large_completed = 1;
                    stats.body_chunks += result.body_chunks;
                    match result.disposition {
                        BuildDisposition::Stored(outcome) => {
                            classify_store_outcome(outcome, &mut stats);
                            if outcome == StoreOutcome::RejectedOverLimit {
                                self.set_cursor(cursor_after(pair));
                            }
                        }
                        BuildDisposition::SkippedFresh | BuildDisposition::SkippedAnchorLag => {
                            stats.skipped += 1;
                        }
                    }
                }
                Err(error) if self.shutdown.load(Ordering::Acquire) => {
                    let _ = error;
                    stats.large_aborted = 1;
                    self.cursor = active.resume_cursor;
                    self.cursor_dirty = true;
                }
                Err(error) => {
                    stats.failed = 1;
                    self.set_cursor(cursor_after(pair));
                    warn!(proof.tx_id = ?active.tx_id, proof.data_commitment = ?active.data_commitment, ?error, "Large ingress-proof build failed");
                }
            }
        }

        if self.shutdown.load(Ordering::Acquire) || self.active_build.is_some() {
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
        let (cached_commitments, at_capacity) = match run_blocking(&self.runtime, move || {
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
            Ok(value) => value,
            Err(error) => {
                stats.failed += 1;
                warn!(?error, "Ingress-proof sweep could not read cache size");
                stats.record(0, self.active_remaining(), self.last_tick.elapsed());
                return;
            }
        };

        let mut signatures_left = MAX_INGRESS_PROOF_SWEEP_SIGNATURES_PER_TICK;
        let mut body_chunks_left = MAX_INGRESS_PROOF_SWEEP_BODY_CHUNKS_PER_TICK;
        let mut leaf_hashes_left = MAX_INGRESS_PROOF_SWEEP_LEAF_HASHES_PER_TICK;
        let db = self.db.clone();
        let cursor = self.cursor;
        let page = match run_blocking(&self.runtime, move || {
            page_sweep_work(
                &db,
                cursor,
                MAX_INGRESS_PROOF_SWEEP_CHECKS_PER_TICK,
                MAX_INGRESS_PROOF_SWEEP_TXIDS_PER_TICK,
            )
        })
        .await
        {
            Ok(page) => page,
            Err(error) => {
                stats.failed += 1;
                warn!(?error, "Ingress-proof sweep paging failed");
                self.finish_tick(stats, cached_commitments, started).await;
                return;
            }
        };
        stats.commitments_paged = page.commitments_paged;
        let tx_sizes = page
            .units
            .iter()
            .map(|unit| (unit.tx_id, unit.cached.data_size))
            .collect::<BTreeMap<_, _>>();
        let deps = self.clone_deps();
        let placement_snapshot = Arc::clone(&snapshot);
        let placements = match run_blocking(&self.runtime, move || {
            Ok(resolve_live_submit_placements_by_tx(
                &tx_sizes,
                latest_hash,
                latest_height,
                &deps.config,
                &deps.block_tree,
                &deps.db,
                &placement_snapshot,
                false,
            )?
            .by_tx)
        })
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
        for (index, unit) in page.units.iter().enumerate() {
            if self.shutdown.load(Ordering::Acquire) || signatures_left == 0 {
                break;
            }
            stats.checked += 1;
            let pair = (unit.data_commitment, unit.tx_id);
            let tx_placements = placements
                .get(&unit.tx_id)
                .map_or(&[][..], std::slice::from_ref);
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
                    &mut signatures_left,
                    &mut body_chunks_left,
                    &mut leaf_hashes_left,
                    &mut stats,
                )
                .await;
            if result.unattempted_runs || self.active_build.is_some() {
                self.set_cursor(Some(pair));
                break;
            }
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
            self.set_cursor(page.after_last);
        }
        self.finish_tick(stats, cached_commitments, started).await;
    }

    fn clone_deps(&self) -> SweepDeps {
        SweepDeps {
            db: self.db.clone(),
            block_tree: self.block_tree.clone(),
            block_index: self.block_index.clone(),
            config: self.config.clone(),
            gossip: self.gossip.clone(),
            module_guard: self.modules.clone(),
            generation_state: self.generation_state.clone(),
            shutdown: Arc::clone(&self.shutdown),
        }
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
        signatures_left: &mut usize,
        body_chunks_left: &mut u32,
        leaf_hashes_left: &mut u32,
        stats: &mut SweepStats,
    ) -> ProcessResult {
        if placements.is_empty() {
            stats.skipped += 1;
            return ProcessResult::default();
        }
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
        let modules = live_submit_modules(&self.modules, snapshot);
        let assigned = assigned_slot_ranges_to_prove(
            &self.config,
            latest_timestamp,
            snapshot,
            self.config.irys_signer().address(),
            placements,
        );
        let deps = self.clone_deps();
        let plan_modules = modules.clone();
        let plan_placements = placements.to_vec();
        let TxSweepPlan::Runs {
            own,
            cache_runs,
            runs,
        } = (match run_blocking(&self.runtime, move || {
            plan_tx_sweep(
                &deps,
                &plan_modules,
                &plan_placements,
                tx_id,
                data_commitment,
                chunk_count,
                latest_height,
                at_capacity,
                &assigned,
            )
        })
        .await
        {
            Ok(TxSweepPlan::AlreadyFresh) => {
                stats.skipped += 1;
                return ProcessResult::default();
            }
            Ok(plan) => plan,
            Err(error) => {
                let stopping = self.shutdown.load(Ordering::Acquire);
                if !stopping {
                    stats.failed += 1;
                    warn!(
                        ?data_commitment,
                        ?error,
                        "Failed to plan ingress-proof sweep"
                    );
                }
                return ProcessResult {
                    unattempted_runs: stopping,
                };
            }
        })
        else {
            unreachable!()
        };

        for (start, end) in runs {
            if self.shutdown.load(Ordering::Acquire) || *signatures_left == 0 {
                return ProcessResult {
                    unattempted_runs: true,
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
                let deps = self.clone_deps();
                let proof = proof.clone();
                match self
                    .runtime
                    .spawn_blocking(move || {
                        reanchor_and_store_held_ingress_proof(
                            deps.proof_ctx(),
                            &deps.module_guard,
                            &proof,
                            &deps.gossip,
                            &deps.generation_state,
                        )
                    })
                    .await
                {
                    Ok(Ok(Some((proof, outcome)))) => {
                        *signatures_left -= 1;
                        match outcome {
                            StoreOutcome::Stored | StoreOutcome::Replaced => {
                                stats.reanchored += 1;
                                info!(
                                    ?data_commitment,
                                    proof.chunk_start,
                                    proof.chunk_end,
                                    "Reanchored held ingress proof"
                                );
                            }
                            StoreOutcome::DroppedAsDuplicate => stats.duplicate += 1,
                            StoreOutcome::RejectedOverLimit => stats.over_limit += 1,
                        }
                    }
                    Ok(Ok(None) | Err(IngressProofGenerationError::NodeNotStaked)) => {
                        stats.skipped += 1;
                    }
                    Ok(Err(IngressProofGenerationError::MigratedAnchorTooOld { .. })) => {
                        // The same index lag applies to every later tx in this tick.
                        stats.skipped += 1;
                        return ProcessResult {
                            unattempted_runs: true,
                        };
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
            let body_chunks = (end - start).saturating_sub(covered_len(start, end, &cache_runs));
            let large = end - start > MAX_INGRESS_PROOF_SWEEP_LEAF_HASHES_PER_TICK
                || body_chunks > MAX_INGRESS_PROOF_SWEEP_BODY_CHUNKS_PER_TICK;
            if !large && (end - start > *leaf_hashes_left || body_chunks > *body_chunks_left) {
                return ProcessResult {
                    unattempted_runs: true,
                };
            }
            if large && self.active_build.is_some() {
                stats.skipped += 1;
                continue;
            }
            let Some(lease) = self
                .generation_state
                .try_acquire(tx_id, data_commitment, start, end)
            else {
                stats.lease_deferred += 1;
                continue;
            };
            let build = BuildRequest {
                deps: self.clone_deps(),
                modules: modules.clone(),
                placements: placements.to_vec(),
                resolved_tip_hash: latest_hash,
                resolved_tip_height: latest_height,
                target: ProofTarget {
                    tx_id,
                    data_commitment,
                    data_root: cached.data_root,
                    data_size: cached.data_size,
                    chunk_start: start,
                    chunk_end: end,
                },
                remaining: Arc::new(AtomicU64::new(u64::from(end - start))),
                lease: Some(lease),
                #[cfg(test)]
                batch_observer: self.build_batch_observer.clone(),
                #[cfg(test)]
                build_range_calls: Arc::clone(&self.build_range_calls),
            };
            let build = match run_blocking(&self.runtime, move || {
                let fresh = fresh_covering_proof(&build)?;
                Ok((build, fresh))
            })
            .await
            {
                Ok((build, false)) => build,
                Ok((_build, true)) => {
                    stats.skipped += 1;
                    continue;
                }
                Err(error) => {
                    stats.failed += 1;
                    warn!(?data_commitment, ?error, "Fresh-proof recheck failed");
                    continue;
                }
            };
            if large {
                let remaining = Arc::clone(&build.remaining);
                let handle = self.runtime.spawn_blocking(move || build_range(build));
                self.active_build = Some(ActiveBuild {
                    tx_id,
                    data_commitment,
                    resume_cursor: self.cursor,
                    remaining,
                    handle,
                });
                *signatures_left -= 1;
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
                            unattempted_runs: true,
                        };
                    }
                    BuildDisposition::Stored(outcome) => {
                        *signatures_left -= 1;
                        *leaf_hashes_left -= end - start;
                        *body_chunks_left = body_chunks_left
                            .saturating_sub(u32::try_from(result.body_chunks).unwrap_or(u32::MAX));
                        stats.body_chunks += result.body_chunks;
                        classify_store_outcome(outcome, stats);
                    }
                },
                Ok(Err(error)) => {
                    if self.shutdown.load(Ordering::Acquire) {
                        return ProcessResult {
                            unattempted_runs: true,
                        };
                    }
                    *leaf_hashes_left = leaf_hashes_left.saturating_sub(end - start);
                    *body_chunks_left = body_chunks_left.saturating_sub(body_chunks);
                    stats.failed += 1;
                    warn!(?data_commitment, ?error, "Ingress-proof build failed");
                }
                Err(error) => {
                    if self.shutdown.load(Ordering::Acquire) {
                        return ProcessResult {
                            unattempted_runs: true,
                        };
                    }
                    stats.failed += 1;
                    warn!(
                        ?data_commitment,
                        ?error,
                        "Ingress-proof build worker stopped"
                    );
                }
            }
        }
        ProcessResult::default()
    }

    fn set_cursor(&mut self, cursor: Option<(DataCommitment, H256)>) {
        if self.cursor != cursor {
            self.cursor = cursor;
            self.cursor_dirty = true;
        }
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
        match run_blocking(&self.runtime, move || {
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
        .await
        {
            Ok(()) => self.cursor_dirty = false,
            Err(error) => warn!(?error, "Failed to persist ingress-proof sweep cursor"),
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

fn cursor_after(pair: (DataCommitment, H256)) -> Option<(DataCommitment, H256)> {
    let mut tx_id = pair.1.0;
    if increment_be(&mut tx_id) {
        return Some((pair.0, H256(tx_id)));
    }
    let mut commitment = pair.0.0.0;
    increment_be(&mut commitment).then_some((DataCommitment(H256(commitment)), H256::zero()))
}

fn increment_be(bytes: &mut [u8; 32]) -> bool {
    for byte in bytes.iter_mut().rev() {
        let (next, overflowed) = byte.overflowing_add(1);
        *byte = next;
        if !overflowed {
            return true;
        }
    }
    false
}

fn page_sweep_work(
    db: &DatabaseProvider,
    next: Option<(DataCommitment, H256)>,
    commitment_limit: usize,
    tx_limit: usize,
) -> eyre::Result<SweepWorkPage> {
    let in_window = |pair: (DataCommitment, H256), wrapped: bool| {
        !next.is_some_and(|start| (!wrapped && pair < start) || (wrapped && pair >= start))
    };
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
                let mut tx_ids = value.txid_set.clone();
                tx_ids.sort_unstable();
                tx_ids.dedup();
                if commitments_paged >= commitment_limit {
                    let empty = tx_ids.is_empty();
                    after_limit = tx_ids
                        .into_iter()
                        .map(|tx_id| (key, tx_id))
                        .find(|&pair| in_window(pair, wrapped));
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
                for tx_id in tx_ids {
                    if !in_window((key, tx_id), wrapped) {
                        continue;
                    }
                    units.push(SweepWorkUnit {
                        data_commitment: key,
                        tx_id,
                        cached: value.clone(),
                    });
                    if units.len() > tx_limit {
                        break 'scan;
                    }
                }
            }
            if commitments_paged >= commitment_limit || wrapped || next.is_none() {
                wrap_next_tick = !wrapped
                    && next.is_some()
                    && commitments_paged >= commitment_limit
                    && after_limit.is_none();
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
                .or_else(|| units.first().map(|u| (u.data_commitment, u.tx_id)))
                .or_else(|| last_scanned.map(|key| (key, H256::repeat_byte(0xff))))
        };
        Ok(SweepWorkPage {
            units,
            after_last,
            commitments_paged: u64::try_from(commitments_paged)?,
        })
    })
}

/// Streams the intersection of `CachedIngressChunkRoots` and `CachedChunksIndex`
/// directly into coalesced `[start, end)` runs in O(runs) memory without
/// materializing chunk roots or offset sets.
fn cached_leaf_runs(
    db: &DatabaseProvider,
    data_commitment: DataCommitment,
    address: irys_types::IrysAddress,
    chunk_count: u32,
    shutdown: &AtomicBool,
) -> eyre::Result<Vec<(u32, u32)>> {
    db.view_cache_eyre(|tx| {
        let leaf_key = CachedIngressChunkRootKey {
            data_commitment,
            address,
        };
        let mut leaf_cursor = tx.cursor_dup_read::<CachedIngressChunkRoots>()?;
        let mut leaf_walker = leaf_cursor.walk_dup(Some(leaf_key), None)?;
        let mut chunk_cursor = tx.cursor_dup_read::<CachedChunksIndex>()?;
        let mut chunk_walker = chunk_cursor.walk_dup(Some(data_commitment), None)?;

        let mut next_leaf = || -> eyre::Result<Option<u32>> {
            let Some((walked, leaf)) = leaf_walker.next().transpose()? else {
                return Ok(None);
            };
            if shutdown.load(Ordering::Acquire) {
                eyre::bail!("ingress-proof scan interrupted by shutdown");
            }
            let offset = u32::from(leaf.tx_offset);
            Ok((walked == leaf_key && offset < chunk_count).then_some(offset))
        };
        let mut next_chunk = || -> eyre::Result<Option<u32>> {
            let Some((walked, entry)) = chunk_walker.next().transpose()? else {
                return Ok(None);
            };
            if shutdown.load(Ordering::Acquire) {
                eyre::bail!("ingress-proof scan interrupted by shutdown");
            }
            let offset = u32::from(entry.index);
            Ok((walked == data_commitment && offset < chunk_count).then_some(offset))
        };

        let mut runs: Vec<(u32, u32)> = Vec::new();
        let mut leaf_off = next_leaf()?;
        let mut chunk_off = next_chunk()?;
        while let (Some(l), Some(c)) = (leaf_off, chunk_off) {
            match l.cmp(&c) {
                std::cmp::Ordering::Less => leaf_off = next_leaf()?,
                std::cmp::Ordering::Greater => chunk_off = next_chunk()?,
                std::cmp::Ordering::Equal => {
                    if let Some(last) = runs.last_mut()
                        && l <= last.1
                    {
                        last.1 = last.1.max(l + 1);
                    } else {
                        runs.push((l, l + 1));
                    }
                    leaf_off = next_leaf()?;
                    chunk_off = next_chunk()?;
                }
            }
        }
        Ok(runs)
    })
}

enum TxSweepPlan {
    AlreadyFresh,
    Runs {
        own: OwnProofs,
        cache_runs: Vec<(u32, u32)>,
        runs: Vec<(u32, u32)>,
    },
}

#[expect(clippy::too_many_arguments)]
fn plan_tx_sweep(
    deps: &SweepDeps,
    modules: &[Arc<StorageModule>],
    placements: &[(u64, u32)],
    tx_id: H256,
    data_commitment: DataCommitment,
    chunk_count: u32,
    latest_height: u64,
    at_capacity: bool,
    assigned: &[crate::ingress_proof_coverage::SlotRange],
) -> eyre::Result<TxSweepPlan> {
    let local_address = deps.config.irys_signer().address();
    let expiry = u64::from(
        deps.config
            .consensus
            .mempool
            .ingress_proof_anchor_expiry_depth,
    );
    let minimum = crate::tx_selector::helpers::min_ingress_proof_anchor_height(
        latest_height.saturating_add(1),
        &deps.config,
    );
    let own = deps
        .proof_ctx()
        .classify_own_proofs(tx_id, minimum, latest_height, expiry / 2)?;
    if own
        .fresh
        .iter()
        .any(|proof| proof.chunk_start == 0 && proof.chunk_end >= chunk_count)
    {
        return Ok(TxSweepPlan::AlreadyFresh);
    }
    let mut intervals = live_submit_module_intervals(
        modules,
        data_commitment,
        placements,
        0,
        chunk_count,
        Some(&deps.shutdown),
    )?;
    let include_cache = !at_capacity
        || cached_bodies_unpersisted_in_range(
            &deps.db,
            &deps.module_guard,
            data_commitment,
            None,
            None,
            Some(&deps.shutdown),
        )?;
    let cache_runs = if include_cache {
        let runs = cached_leaf_runs(
            &deps.db,
            data_commitment,
            local_address,
            chunk_count,
            &deps.shutdown,
        )?;
        intervals.extend(runs.iter().copied());
        runs
    } else {
        Vec::new()
    };
    let mut runs = merge_half_open(intervals);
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
    Ok(TxSweepPlan::Runs {
        own,
        cache_runs,
        runs,
    })
}

struct BuildRequest {
    deps: SweepDeps,
    modules: Vec<Arc<StorageModule>>,
    placements: Vec<(u64, u32)>,
    resolved_tip_hash: H256,
    resolved_tip_height: u64,
    target: ProofTarget,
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
    let ctx = request.deps.proof_ctx();
    let target = request.target;
    // Index lag before the fold reads no leaves. The sign step reads the index again.
    match ctx.latest_migrated_anchor() {
        Ok(_anchor) => {}
        Err(IngressProofGenerationError::MigratedAnchorTooOld { .. }) => {
            return Ok(BuildResult {
                disposition: BuildDisposition::SkippedAnchorLag,
                body_chunks: 0,
            });
        }
        Err(error) => return Err(error.into()),
    }
    let geometry = request.deps.config.data_tree_geometry();
    let mut body_chunks = 0_u64;
    let root = if let Some(root) = ctx.find_reusable_root(&generation_state, target)? {
        request.remaining.store(0, Ordering::Release);
        root
    } else {
        let mut builder = irys_data_tree::IngressTreeBuilder::new(
            geometry,
            target.data_commitment.into(),
            target.data_size,
            request.deps.config.irys_signer().address().0.0,
            target.chunk_start,
            target.chunk_end,
        )?;
        let mut batch_start = target.chunk_start;
        while batch_start < target.chunk_end {
            if request.deps.shutdown.load(Ordering::Acquire) {
                eyre::bail!("ingress-proof build interrupted by shutdown");
            }
            let batch_end = batch_start
                .saturating_add(LARGE_BUILD_LEAF_BATCH)
                .min(target.chunk_end);
            #[cfg(test)]
            if let Some(observer) = &request.batch_observer {
                observer(batch_start, batch_end);
            }
            let mut roots = request.deps.db.view_cache_eyre(|tx| {
                cached_ingress_chunk_roots_in_range(
                    tx.inner(),
                    target.data_commitment,
                    request.deps.config.irys_signer().address(),
                    batch_start,
                    batch_end,
                    None,
                )
            })?;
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
                    geometry.chunk_len(target.data_size, offset)?,
                )?;
            }
            request
                .remaining
                .store(u64::from(target.chunk_end - batch_end), Ordering::Release);
            batch_start = batch_end;
        }
        builder.finish()?.into()
    };
    if request.deps.shutdown.load(Ordering::Acquire) {
        eyre::bail!("ingress-proof build interrupted by shutdown");
    }
    let revalidated = ctx.revalidate_held_range(
        &request.deps.module_guard,
        target,
        Some((
            request.resolved_tip_hash,
            request.resolved_tip_height,
            &request.placements,
        )),
        Some(&request.deps.shutdown),
    )?;
    if fresh_covering_proof_at_height(&request, revalidated.tip_height)? {
        return Ok(BuildResult {
            disposition: BuildDisposition::SkippedFresh,
            body_chunks,
        });
    }
    let tip_height = request
        .deps
        .block_tree
        .latest_canonical_block_height()
        .unwrap_or(revalidated.tip_height)
        .max(revalidated.tip_height);
    let (proof, outcome) = match ctx.sign_store_and_gossip(
        &generation_state,
        target,
        root,
        tip_height,
        &request.deps.gossip,
        |_| Ok(()),
    ) {
        Ok(res) => res,
        Err(IngressProofGenerationError::MigratedAnchorTooOld { .. }) => {
            return Ok(BuildResult {
                disposition: BuildDisposition::SkippedAnchorLag,
                body_chunks,
            });
        }
        Err(error) => return Err(error.into()),
    };
    if matches!(outcome, StoreOutcome::Stored | StoreOutcome::Replaced) {
        info!(proof.data_commitment = ?target.data_commitment, proof.chunk_start, proof.chunk_end, "Stored swept ingress proof");
    }
    Ok(BuildResult {
        disposition: BuildDisposition::Stored(outcome),
        body_chunks,
    })
}

fn fresh_covering_proof(request: &BuildRequest) -> eyre::Result<bool> {
    let latest = request
        .deps
        .block_tree
        .read()
        .get_latest_canonical_entry()
        .height();
    fresh_covering_proof_at_height(request, latest)
}

fn fresh_covering_proof_at_height(request: &BuildRequest, latest: u64) -> eyre::Result<bool> {
    let expiry = u64::from(
        request
            .deps
            .config
            .consensus
            .mempool
            .ingress_proof_anchor_expiry_depth,
    );
    // The next block includes an anchor at or above this height. The margin uses the signing height.
    let signing_height = reanchor_signing_height(&request.deps.block_index, latest);
    let floor = crate::tx_selector::helpers::min_ingress_proof_anchor_height(
        latest.saturating_add(1),
        &request.deps.config,
    );
    request.deps.proof_ctx().has_covering_local_proof(
        request.target.tx_id,
        request.target.chunk_start,
        request.target.chunk_end,
        floor,
        Some((signing_height, expiry / 2)),
    )
}

fn fill_module_leaf_batch(
    request: &BuildRequest,
    start: u32,
    end: u32,
    roots: &mut BTreeMap<u32, H256>,
    body_chunks: &mut u64,
) -> eyre::Result<()> {
    let geometry = request.deps.config.data_tree_geometry();
    let local_address = request.deps.config.irys_signer().address();
    for_each_persisted_submit_range(
        &request.modules,
        request.target.data_commitment,
        &request.placements,
        start,
        end,
        Some(&request.deps.shutdown),
        |module, slot_start, submit_start, persisted| {
            let read_limit = u32::try_from(
                (module.config.node_config.storage.entropy_sweep_max_bytes
                    / module.config.consensus.chunk_size.max(1))
                .max(1)
                .min(u64::from(MAX_INGRESS_PROOF_SWEEP_BODY_CHUNKS_PER_TICK)),
            )?;
            let tx_offset_for = |part: u32| -> eyre::Result<u32> {
                Ok(u32::try_from(slot_start + u64::from(part) - submit_start)?)
            };
            let mut read_start = persisted.start().0;
            while read_start <= persisted.end().0 {
                if request.deps.shutdown.load(Ordering::Acquire) {
                    eyre::bail!("ingress-proof build interrupted by shutdown");
                }
                while read_start <= persisted.end().0
                    && roots.contains_key(&tx_offset_for(read_start)?)
                {
                    if read_start == u32::MAX {
                        break;
                    }
                    read_start += 1;
                }
                if read_start > persisted.end().0 || roots.contains_key(&tx_offset_for(read_start)?)
                {
                    break;
                }
                let mut read_end = read_start;
                while read_end < persisted.end().0
                    && read_end - read_start + 1 < read_limit
                    && !roots.contains_key(&tx_offset_for(read_end + 1)?)
                {
                    read_end += 1;
                }
                let loaded = module.read_durable_bodies(
                    PartitionChunkOffset::from(read_start),
                    PartitionChunkOffset::from(read_end),
                )?;
                for (index, body) in loaded.into_iter().enumerate() {
                    let Some(body) = body else { continue };
                    let partition_offset = read_start + u32::try_from(index)?;
                    let tx_offset = tx_offset_for(partition_offset)?;
                    if body.data_commitment(&geometry) != request.target.data_commitment
                        || body.tx_offset != TxChunkOffset::from(tx_offset)
                    {
                        continue;
                    }
                    if let Err(error) = crate::chunk_ingress_service::chunks::verify_anchored_chunk(
                        &geometry,
                        request.target.data_commitment,
                        request.target.data_size,
                        &body,
                    ) {
                        warn!(
                            ?error,
                            ?request.target.data_commitment,
                            tx_offset,
                            partition_offset,
                            "Skipping invalid durable body during ingress-proof sweep"
                        );
                        continue;
                    }
                    roots.insert(
                        tx_offset,
                        generate_signer_chunk_root(&geometry, &body.bytes.0, local_address)?,
                    );
                    *body_chunks += 1;
                }
                if read_end == u32::MAX {
                    break;
                }
                read_start = read_end + 1;
            }
            Ok(())
        },
    )
}

fn classify_store_outcome(outcome: StoreOutcome, stats: &mut SweepStats) {
    match outcome {
        StoreOutcome::Stored | StoreOutcome::Replaced => stats.stored += 1,
        StoreOutcome::DroppedAsDuplicate => stats.duplicate += 1,
        StoreOutcome::RejectedOverLimit => stats.over_limit += 1,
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
    use irys_database::db_cache::{CachedChunkIndexEntry, CachedDataRoot};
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
    use nodit::interval::ii;
    use std::sync::RwLock;

    struct SweepFixture {
        service: IngressProofSweepService,
        snapshot: Arc<EpochSnapshot>,
        anchor: H256,
        _temp: irys_testing_utils::utils::tempfile::TempDir,
    }

    fn push_block(
        block_tree: &BlockTreeReadGuard,
        snapshot: &Arc<EpochSnapshot>,
        chunk_size: u64,
        submit_txs: &[(H256, u32)],
        publish_txs: &[(H256, u32)],
        sibling_of_tip: bool,
    ) -> (H256, u64) {
        let mut tree = block_tree.write();
        let ref_hdr = tree.get_latest_canonical_entry().header().clone();
        let mut hdr = new_mock_signed_header();
        hdr.height = if sibling_of_tip {
            ref_hdr.height
        } else {
            ref_hdr.height + 1
        };
        hdr.previous_block_hash = if sibling_of_tip {
            ref_hdr.previous_block_hash
        } else {
            ref_hdr.block_hash
        };
        hdr.cumulative_diff = ref_hdr.cumulative_diff + U256::from(1);
        let base_submit = if sibling_of_tip {
            0
        } else {
            ref_hdr.data_ledgers[DataLedger::Submit].total_chunks
        };
        let added_submit: u64 = submit_txs.iter().map(|(_, c)| u64::from(*c)).sum();
        hdr.data_ledgers[DataLedger::Submit].total_chunks = base_submit + added_submit;
        let mut transactions = BlockTransactions::default();
        for (ledger, txs) in [
            (DataLedger::Submit, submit_txs),
            (DataLedger::Publish, publish_txs),
        ] {
            if !txs.is_empty() {
                hdr.data_ledgers[ledger].tx_ids = H256List(txs.iter().map(|(id, _)| *id).collect());
                if ledger == DataLedger::Publish {
                    hdr.data_ledgers[ledger].total_chunks =
                        txs.iter().map(|(_, c)| u64::from(*c)).sum();
                }
                let headers = txs
                    .iter()
                    .map(|&(id, chunks)| {
                        let mut tx = DataTransactionHeader::default();
                        tx.id = id;
                        tx.data_size = u64::from(chunks) * chunk_size;
                        tx
                    })
                    .collect();
                transactions.data_txs.insert(ledger, headers);
            }
        }
        hdr.test_sign();
        let sealed = Arc::new(SealedBlock::new_unchecked(
            Arc::new(hdr.clone()),
            transactions,
        ));
        tree.add_common(
            hdr.block_hash,
            &sealed,
            Arc::new(CommitmentSnapshot::default()),
            Arc::clone(snapshot),
            dummy_ema_snapshot(),
            ChainState::Onchain,
        )
        .expect("add canonical block");
        tree.mark_tip(&hdr.block_hash).expect("mark canonical tip");
        (hdr.block_hash, hdr.height)
    }

    fn advance_canonical_tip(block_tree: &BlockTreeReadGuard, steps: u64) {
        let snapshot = block_tree.read().canonical_epoch_snapshot();
        for _ in 0..steps {
            push_block(block_tree, &snapshot, 32, &[], &[], false);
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
            for &key in keys {
                tx.put::<CachedDataRoots>(
                    key,
                    CachedDataRoot {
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

    impl SweepFixture {
        fn new() -> eyre::Result<Self> {
            Self::new_with_anchor_window(10, 8, None)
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
            let c = node_config.consensus.get_mut();
            c.chunk_size = 32;
            c.num_chunks_in_partition = partition_chunks;
            c.num_chunks_in_recall_range = 2;
            c.mempool.ingress_proof_anchor_expiry_depth = ingress_proof_anchor_expiry_depth;
            if let Some(depth) = block_migration_depth {
                c.block_migration_depth = depth;
            }
            c.hardforks.frontier.number_of_ingress_proofs_total = 1;
            c.hardforks.frontier.number_of_ingress_proofs_from_assignees = 1;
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
            let block_index = BlockIndexReadGuard::new(block_index);
            let local_address = config.irys_signer().address();
            let mut snapshot = EpochSnapshot::default();
            snapshot.commitment_state.stake_commitments.insert(
                local_address,
                StakeEntry {
                    id: H256::random(),
                    commitment_status: CommitmentStatus::Active,
                    signer: local_address,
                    amount: U256::from(10_000_u64),
                    reward_address: local_address,
                },
            );
            snapshot.ledgers[DataLedger::Submit].allocate_slots(2, 0);
            let snapshot = Arc::new(snapshot);
            let mut tree = BlockTree::new(&genesis, config.consensus.clone());
            tree.blocks
                .get_mut(&anchor)
                .expect("genesis")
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
        ) -> eyre::Result<(DataCommitment, CachedDataRoot)> {
            let offsets: Vec<u32> = (start..end).collect();
            self.seed_cached_offsets(chunk_count, &offsets)
        }

        fn seed_cached_offsets(
            &self,
            chunk_count: u32,
            offsets: &[u32],
        ) -> eyre::Result<(DataCommitment, CachedDataRoot)> {
            let data_size = u64::from(chunk_count) * self.service.config.consensus.chunk_size;
            let data_root = DataRoot(H256::random());
            let geometry = self.service.config.data_tree_geometry();
            let data_commitment =
                irys_types::data_tree::data_commitment(&geometry, data_root, data_size);
            let cached = CachedDataRoot {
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
                for &offset in offsets {
                    let byte = u8::try_from(offset).unwrap_or(0);
                    irys_database::cache_chunk(
                        tx,
                        &UnpackedChunk {
                            data_root,
                            data_size,
                            data_path: Base64::default(),
                            bytes: Base64(vec![byte; 32]),
                            tx_offset: TxChunkOffset::from(offset),
                        },
                        &geometry,
                    )?;
                    irys_database::store_signer_chunk_root(
                        tx,
                        data_commitment,
                        address,
                        TxChunkOffset::from(offset),
                        generate_signer_chunk_root(&geometry, &[byte; 32], address)?,
                    )?;
                }
                Ok(())
            })?;
            Ok((data_commitment, cached))
        }

        fn store_local_proof(
            &self,
            cached: &CachedDataRoot,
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

        fn latest_tip(&self) -> (H256, u64) {
            let tree = self.service.block_tree.read();
            let latest = tree.get_latest_canonical_entry();
            (latest.block_hash(), latest.height())
        }

        fn build_request(
            &self,
            data_commitment: DataCommitment,
            cached: &CachedDataRoot,
            chunk_start: u32,
            chunk_end: u32,
        ) -> BuildRequest {
            let (resolved_tip_hash, resolved_tip_height) = self.latest_tip();
            BuildRequest {
                deps: self.service.clone_deps(),
                modules: Vec::new(),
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
                target: ProofTarget {
                    tx_id: cached.txid_set[0],
                    data_commitment,
                    data_root: cached.data_root,
                    data_size: cached.data_size,
                    chunk_start,
                    chunk_end,
                },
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

        fn stored_local_proofs(&self, tx_id: H256) -> eyre::Result<Vec<IngressProof>> {
            let address = self.service.config.irys_signer().address();
            self.service.db.view_cache_eyre(|tx| {
                Ok(ingress_proofs_by_tx_signer(tx, tx_id, address)?
                    .into_iter()
                    .map(|c| c.proof.clone())
                    .collect())
            })
        }

        fn stored_local_ranges(&self, tx_id: H256) -> eyre::Result<Vec<(u32, u32)>> {
            Ok(self
                .stored_local_proofs(tx_id)?
                .into_iter()
                .map(|p| (p.chunk_start, p.chunk_end))
                .collect())
        }

        fn stored_local_anchors(&self, tx_id: H256) -> eyre::Result<Vec<H256>> {
            Ok(self
                .stored_local_proofs(tx_id)?
                .into_iter()
                .map(|p| p.anchor)
                .collect())
        }

        fn reanchor(
            &self,
            proof: &IngressProof,
        ) -> Result<Option<(IngressProof, StoreOutcome)>, IngressProofGenerationError> {
            reanchor_and_store_held_ingress_proof(
                self.service.proof_ctx(),
                &self.service.modules,
                proof,
                &self.service.gossip,
                &self.service.generation_state,
            )
        }

        #[expect(clippy::too_many_arguments)]
        async fn run_tx(
            &mut self,
            tx_id: H256,
            commitment: DataCommitment,
            cached: &CachedDataRoot,
            placements: &[(u64, u32)],
            latest_height: u64,
            at_capacity: bool,
            mut signatures: usize,
            mut leaves: u32,
        ) -> (ProcessResult, SweepStats, usize) {
            let latest_hash = self.latest_tip().0;
            let mut bodies = MAX_INGRESS_PROOF_SWEEP_BODY_CHUNKS_PER_TICK;
            let mut stats = SweepStats::default();
            let result = self
                .service
                .process_tx(
                    tx_id,
                    commitment,
                    cached,
                    placements,
                    latest_hash,
                    latest_height,
                    UnixTimestamp::from_secs(0),
                    &self.snapshot,
                    at_capacity,
                    &mut signatures,
                    &mut bodies,
                    &mut leaves,
                    &mut stats,
                )
                .await;
            (result, stats, signatures)
        }

        async fn run_commitment(
            &mut self,
            commitment: DataCommitment,
            cached: &CachedDataRoot,
            placements: &[(u64, u32)],
            latest_height: u64,
            at_capacity: bool,
            signatures: usize,
            leaves: u32,
        ) -> (ProcessResult, SweepStats, usize) {
            let tx_id = cached
                .txid_set
                .iter()
                .copied()
                .min()
                .unwrap_or(commitment.0);
            self.run_tx(
                tx_id,
                commitment,
                cached,
                placements,
                latest_height,
                at_capacity,
                signatures,
                leaves,
            )
            .await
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

        fn push_child(&self, tx_id: Option<H256>, chunk_count: u32) -> H256 {
            let submit = tx_id.map(|id| (id, chunk_count));
            push_block(
                &self.service.block_tree,
                &self.snapshot,
                self.service.config.consensus.chunk_size,
                submit.as_slice(),
                &[],
                false,
            )
            .0
        }

        fn replace_tip_with_sibling(&self) -> H256 {
            push_block(
                &self.service.block_tree,
                &self.snapshot,
                self.service.config.consensus.chunk_size,
                &[],
                &[],
                true,
            )
            .0
        }

        /// Indexes through height 5 (past the re-anchor margin of a genesis anchor) and leaves the tx on tip 6.
        fn migrated_parent_under_tip(&self, tx_id: H256, chunk_count: u32) -> (H256, u64, H256) {
            let mut indexed = self.anchor;
            for height in 1..=5 {
                indexed = self.push_child(None, 0);
                self.index_block(indexed, height);
            }
            let tip = self.push_child(Some(tx_id), chunk_count);
            (indexed, 5, tip)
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
                let txs = [(tx_id, chunk_count)];
                let publish = if promote { &txs[..] } else { &[] };
                push_block(&block_tree, &snapshot, chunk_size, &txs, publish, false);
            })
        }

        fn advance_tip_once_during_batch(
            &self,
            tx_id: H256,
            chunk_count: u32,
            steps: u64,
            index: bool,
            batches: Arc<AtomicU64>,
            hashes: Arc<std::sync::Mutex<Vec<H256>>>,
        ) -> Arc<dyn Fn(u32, u32) + Send + Sync> {
            let block_tree = self.service.block_tree.clone();
            let block_index = self.service.block_index.clone();
            let snapshot = Arc::clone(&self.snapshot);
            let chunk_size = self.service.config.consensus.chunk_size;
            let advanced = Arc::new(AtomicBool::new(false));
            Arc::new(move |_, _| {
                batches.fetch_add(1, Ordering::Relaxed);
                if advanced.swap(true, Ordering::AcqRel) {
                    return;
                }
                let mut recorded = Vec::new();
                for step in 0..steps {
                    let submit = (step + 1 == steps).then_some((tx_id, chunk_count));
                    let (hash, height) = push_block(
                        &block_tree,
                        &snapshot,
                        chunk_size,
                        submit.as_slice(),
                        &[],
                        false,
                    );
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
                            .expect("index child during fold");
                    }
                    recorded.push(hash);
                }
                *hashes.lock().expect("advanced hashes") = recorded;
            })
        }

        async fn wait_active_build_finished(&self) {
            while !self
                .service
                .active_build
                .as_ref()
                .expect("active build")
                .handle
                .is_finished()
            {
                tokio::task::yield_now().await;
            }
        }

        fn seed_straddling_module_copy(
            &mut self,
            submit_start: u64,
            persist_data: bool,
        ) -> eyre::Result<(
            DataCommitment,
            CachedDataRoot,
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
                &self.service.config.data_tree_geometry(),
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
                            ledger_id: Some(DataLedger::Submit.into()),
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
                    DataLedger::Submit,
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
            let cached = CachedDataRoot {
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
    }

    // === Pure helpers, cursor paging & persistence ===

    #[test]
    fn pure_helpers_merge_covered_len_cursor_after_and_leaf_runs() -> eyre::Result<()> {
        assert_eq!(
            merge_half_open(vec![(4, 8), (0, 2), (2, 4), (12, 16), (14, 20)]),
            vec![(0, 8), (12, 20)]
        );
        assert_eq!(covered_len(4, 14, &[(0, 6), (8, 10), (12, 20)]), 6);

        let commitment = DataCommitment(H256::from_low_u64_be(1));
        assert_eq!(
            cursor_after((commitment, H256::from_low_u64_be(2))),
            Some((commitment, H256::from_low_u64_be(3)))
        );
        assert_eq!(
            cursor_after((commitment, H256::repeat_byte(0xff))),
            Some((DataCommitment(H256::from_low_u64_be(2)), H256::zero()))
        );
        assert_eq!(
            cursor_after((
                DataCommitment(H256::repeat_byte(0xff)),
                H256::repeat_byte(0xff)
            )),
            None
        );

        // `cached_leaf_runs` streams sorted intersection within `chunk_count`.
        let (db, _temp) = test_db();
        let c = DataCommitment(H256::repeat_byte(0x42));
        let addr = irys_types::IrysAddress::from([0x11; 20]);
        db.update_cache_eyre(|tx| {
            for offset in [0_u32, 1, 2, 4, 5, 7, 9, 10] {
                irys_database::store_signer_chunk_root(
                    tx,
                    c,
                    addr,
                    TxChunkOffset::from(offset),
                    H256::from_low_u64_be(u64::from(offset) + 1),
                )?;
            }
            for offset in [1_u32, 2, 3, 5, 6, 7, 8, 9, 10] {
                tx.put::<CachedChunksIndex>(
                    c,
                    CachedChunkIndexEntry {
                        index: TxChunkOffset::from(offset),
                        meta: Default::default(),
                    },
                )?;
            }
            Ok(())
        })?;
        assert_eq!(
            cached_leaf_runs(&db, c, addr, 10, &AtomicBool::new(false))?,
            vec![(1, 3), (5, 6), (7, 8), (9, 10)]
        );
        Ok(())
    }

    #[test]
    fn cursor_persistence_malformed_and_paging_edge_cases() {
        // 1. Cursor persists across database reopen.
        let temp = TempDirBuilder::new().prefix("proof-sweep-restart").build();
        let cache_path = temp.path().join("cache");
        let cursor = (DataCommitment(H256::repeat_byte(9)), H256::repeat_byte(10));
        {
            let db = DatabaseProvider::for_testing(temp.path(), &cache_path).expect("open");
            db.update_cache_eyre(|tx| {
                let mut bytes = cursor.0.0.0.to_vec();
                bytes.extend_from_slice(cursor.1.0.as_slice());
                tx.put::<CacheMetadata>(MetadataKey::IngressProofSweepCursor, bytes)?;
                Ok(())
            })
            .expect("write cursor");
        }
        let db = DatabaseProvider::for_testing(temp.path(), &cache_path).expect("reopen");
        assert_eq!(read_cursor(&db).expect("read cursor"), Some(cursor));

        // 2. Malformed or deleted cursor resets to None.
        let (db, _t) = test_db();
        db.update_cache_eyre(|tx| {
            tx.put::<CacheMetadata>(MetadataKey::IngressProofSweepCursor, vec![1, 2, 3])?;
            Ok(())
        })
        .unwrap();
        assert_eq!(read_cursor(&db).unwrap(), None);
        db.update_cache_eyre(|tx| {
            tx.delete::<CacheMetadata>(MetadataKey::IngressProofSweepCursor, None)?;
            Ok(())
        })
        .unwrap();
        assert_eq!(read_cursor(&db).unwrap(), None);

        // 3. Wrap across small and single-entry tables; key inserted behind cursor found in one pass.
        let keys = [1_u8, 2, 3].map(|b| DataCommitment(H256::repeat_byte(b)));
        seed_roots(&db, &keys);
        let page = page_sweep_work(&db, Some((keys[1], keys[1].0)), 256, 512).unwrap();
        assert_eq!(
            page.units
                .into_iter()
                .map(|u| u.data_commitment)
                .collect::<Vec<_>>(),
            vec![keys[1], keys[2], keys[0]]
        );
        let (single_db, _st) = test_db();
        seed_roots(&single_db, &keys[..1]);
        let page = page_sweep_work(&single_db, Some((keys[0], keys[0].0)), 256, 512).unwrap();
        assert_eq!(page.units.len(), 1);
        assert_eq!(page.units[0].data_commitment, keys[0]);

        let (behind_db, _bt) = test_db();
        let (low, mid, high) = (
            DataCommitment(H256::repeat_byte(1)),
            DataCommitment(H256::repeat_byte(5)),
            DataCommitment(H256::repeat_byte(9)),
        );
        seed_roots(&behind_db, &[mid, high]);
        seed_roots(&behind_db, &[low]);
        let page = page_sweep_work(&behind_db, Some((mid, mid.0)), 256, 512).unwrap();
        assert_eq!(
            page.units
                .into_iter()
                .map(|u| u.data_commitment)
                .collect::<Vec<_>>(),
            vec![mid, high, low]
        );

        // 4. Small commitment and transaction limits + exact-limit wrap.
        let page = page_sweep_work(&db, Some((keys[1], keys[1].0)), 2, 10).unwrap();
        assert_eq!(
            page.units
                .iter()
                .map(|u| (u.data_commitment, u.tx_id))
                .collect::<Vec<_>>(),
            vec![(keys[1], keys[1].0), (keys[2], keys[2].0)]
        );
        assert_eq!((page.commitments_paged, page.after_last), (2, None));
        let wrapped = page_sweep_work(&db, page.after_last, 2, 10).unwrap();
        assert_eq!(
            (wrapped.commitments_paged, wrapped.units[0].data_commitment),
            (2, keys[0])
        );

        let tx_ids = [H256::repeat_byte(4), H256::repeat_byte(5)];
        db.update_cache_eyre(|tx| {
            let mut cached = tx.get::<CachedDataRoots>(keys[0])?.expect("cached root");
            cached.txid_set = tx_ids.to_vec();
            tx.put::<CachedDataRoots>(keys[0], cached)?;
            Ok(())
        })
        .unwrap();
        let page = page_sweep_work(&db, Some((keys[0], tx_ids[0])), 1, 1).unwrap();
        assert_eq!(page.units.len(), 1);
        assert_eq!(page.units[0].tx_id, tx_ids[0]);
        assert_eq!(page.after_last, Some((keys[0], tx_ids[1])));

        // 5. Wrapped limit does not skip a newly inserted tx on the starting commitment.
        let (wrap_db, _wt) = test_db();
        seed_roots(&wrap_db, &keys[..2]);
        let start = Some((keys[1], keys[1].0));
        let first = page_sweep_work(&wrap_db, start, 2, 10).unwrap();
        assert_eq!((first.commitments_paged, first.after_last), (2, start));
        let inserted = H256::repeat_byte(0x7f);
        wrap_db
            .update_cache_eyre(|tx| {
                let mut cached = tx.get::<CachedDataRoots>(keys[1])?.expect("cached root");
                cached.txid_set.push(inserted);
                tx.put::<CachedDataRoots>(keys[1], cached)?;
                Ok(())
            })
            .unwrap();
        let second = page_sweep_work(&wrap_db, first.after_last, 2, 10).unwrap();
        assert_eq!(second.commitments_paged, 2);
        assert!(
            second
                .units
                .iter()
                .any(|u| u.data_commitment == keys[1] && u.tx_id == inserted)
        );

        // 6. Empty `txid_set` rows advance cursor past them.
        let (empty_db, _et) = test_db();
        empty_db
            .update_cache_eyre(|tx| {
                for &key in &keys[..2] {
                    tx.put::<CachedDataRoots>(
                        key,
                        CachedDataRoot {
                            data_size: 32,
                            txid_set: Vec::new(),
                            ..Default::default()
                        },
                    )?;
                }
                Ok(())
            })
            .unwrap();
        let page = page_sweep_work(&empty_db, None, 1, 1).unwrap();
        assert!(page.units.is_empty());
        assert_eq!(page.after_last, Some((keys[1], H256::repeat_byte(0xff))));
    }

    #[tokio::test]
    async fn tick_paging_empty_check_budget_and_txid_slicing() -> eyre::Result<()> {
        // 1. Empty table does not dirty cursor.
        let mut empty = SweepFixture::new()?;
        empty.service.tick().await;
        assert_eq!(empty.service.cursor, None);
        assert!(!empty.service.cursor_dirty);

        // 2. 300 commitments page at check budget (256) and wrap to 212 on next tick.
        let mut paged = SweepFixture::new()?;
        let keys: Vec<_> = (1_u64..=300)
            .map(|v| DataCommitment(H256::from_low_u64_be(v)))
            .collect();
        seed_roots(&paged.service.db, &keys);
        paged.service.tick().await;
        assert_eq!(paged.service.cursor, Some((keys[256], keys[256].0)));
        paged.service.tick().await;
        assert_eq!(paged.service.cursor, Some((keys[212], keys[212].0)));
        assert_eq!(
            read_cursor(&paged.service.db)?,
            Some((keys[212], keys[212].0))
        );

        // 3. >512 txids under one commitment slice at 512 without advancing early.
        let mut sliced = SweepFixture::new()?;
        let commitment = DataCommitment(H256::repeat_byte(3));
        sliced.service.db.update_cache_eyre(|tx| {
            tx.put::<CachedDataRoots>(
                commitment,
                CachedDataRoot {
                    data_size: 32,
                    txid_set: (0_u64..513).map(H256::from_low_u64_be).collect(),
                    block_set: vec![sliced.anchor],
                    expiry_height: None,
                    cached_at: UnixTimestamp::now()?,
                    data_root: DataRoot(H256::random()),
                },
            )?;
            Ok(())
        })?;
        sliced.service.tick().await;
        assert_eq!(
            sliced.service.cursor,
            Some((commitment, H256::from_low_u64_be(512)))
        );
        sliced.service.tick().await;
        assert_eq!(
            sliced.service.cursor,
            Some((commitment, H256::from_low_u64_be(511)))
        );
        Ok(())
    }

    // === Commitment processing: overlaps, budgets, leases, capacity, priority & reuse ===

    #[tokio::test]
    async fn process_commitment_overlap_and_replacement_rules() -> eyre::Result<()> {
        let max_leaves = MAX_INGRESS_PROOF_SWEEP_LEAF_HASHES_PER_TICK;

        // 1. Partially overlapping dead proof (0..6) replaced by held (2..8).
        let mut fx = SweepFixture::new()?;
        let (c, cached) = fx.seed_cached_run(8, 2, 8)?;
        fx.store_local_proof(&cached, 0, 6, H256::random())?;
        let (res, stats, _) = fx
            .run_commitment(c, &cached, &[(0, 8)], 0, false, 4, max_leaves)
            .await;
        assert!(!res.unattempted_runs);
        assert_eq!(stats.stored, 1);
        assert_eq!(fx.stored_local_ranges(c.0)?, vec![(2, 8)]);

        // 2. Wider held run (0..2) replaces dead narrow proof (0..1).
        let mut wider = SweepFixture::new()?;
        let (c, cached) = wider.seed_cached_run(2, 0, 2)?;
        wider.store_local_proof(&cached, 0, 1, H256::random())?;
        let (res, stats, _) = wider
            .run_commitment(c, &cached, &[(0, 2)], 0, false, 4, max_leaves)
            .await;
        assert!(!res.unattempted_runs);
        assert_eq!(stats.stored, 1);
        assert_eq!(wider.stored_local_ranges(c.0)?, vec![(0, 2)]);

        // 3. Narrower held run (1..3) inside live stale proof (0..4) skips build as duplicate.
        let mut narrow = SweepFixture::new()?;
        let (c, cached) = narrow.seed_cached_run(4, 1, 3)?;
        narrow.tip_advance_hook(cached.txid_set[0], 4, false)(0, 4);
        {
            let mut tree = narrow.service.block_tree.write();
            let tip = tree.tip;
            let meta = tree.blocks.get_mut(&tip).expect("advanced tip");
            let mut hdr = (**meta.block.header()).clone();
            hdr.height = 5;
            meta.block = Arc::new(SealedBlock::new_unchecked(
                Arc::new(hdr),
                (**meta.block.transactions()).clone(),
            ));
            tree.mark_tip(&tip)?;
        }
        narrow.store_local_proof(&cached, 0, 4, narrow.anchor)?;
        for h in 1_u64..=5 {
            narrow.index_block(H256::from_low_u64_be(h), h);
        }
        let batches = Arc::new(AtomicU64::new(0));
        let seen = Arc::clone(&batches);
        narrow.service.build_batch_observer = Some(Arc::new(move |_, _| {
            seen.fetch_add(1, Ordering::SeqCst);
        }));
        let (res, stats, sigs) = narrow
            .run_commitment(c, &cached, &[(0, 4)], 5, false, 4, max_leaves)
            .await;
        assert!(!res.unattempted_runs);
        assert_eq!(
            (sigs, batches.load(Ordering::SeqCst), stats.duplicate),
            (4, 0, 1)
        );

        // 4. Exact live stale held run (0..4) reanchors to migrated parent (not tip).
        let mut reanch = SweepFixture::new()?;
        let (c, cached) = reanch.seed_cached_run(4, 0, 4)?;
        let (indexed_hash, indexed_height, latest_hash) =
            reanch.migrated_parent_under_tip(cached.txid_set[0], 4);
        reanch.store_local_proof(&cached, 0, 4, reanch.anchor)?;
        let (res, stats, sigs) = reanch
            .run_tx(
                cached.txid_set[0],
                c,
                &cached,
                &[(0, 4)],
                indexed_height + 1,
                false,
                4,
                max_leaves,
            )
            .await;
        assert!(!res.unattempted_runs);
        assert_eq!((sigs, stats.reanchored), (3, 1));
        assert_eq!(
            reanch.stored_local_anchors(cached.txid_set[0])?,
            vec![indexed_hash]
        );
        assert_ne!(indexed_hash, latest_hash);

        // 5. Fresh full proof skips range scans even when shutdown is set.
        let mut fresh = SweepFixture::new()?;
        let (c, cached) = fresh.seed_cached_run(2, 0, 2)?;
        fresh.store_local_proof(&cached, 0, 2, fresh.anchor)?;
        fresh.service.shutdown.store(true, Ordering::Release);
        let (res, stats, sigs) = fresh
            .run_commitment(c, &cached, &[(0, 2)], 0, false, 4, max_leaves)
            .await;
        assert!(!res.unattempted_runs);
        assert_eq!((stats.skipped, sigs), (1, 4));
        Ok(())
    }

    #[tokio::test]
    async fn process_commitment_budgets_leases_capacity_and_priority() -> eyre::Result<()> {
        let max_leaves = MAX_INGRESS_PROOF_SWEEP_LEAF_HASHES_PER_TICK;

        // 1. Normal range exceeding remaining leaf budget holds commitment without starting large build.
        let mut budget = SweepFixture::new()?;
        let (c, cached) = budget.seed_cached_run(8, 0, 8)?;
        let (res, stats, sigs) = budget
            .run_commitment(c, &cached, &[(0, 8)], 0, false, 4, 7)
            .await;
        assert!(res.unattempted_runs);
        assert!(budget.service.active_build.is_none());
        assert_eq!((sigs, stats.large_started), (4, 0));

        // 2. Final run exhausting signature budget does not hold cursor.
        let mut final_sig = SweepFixture::new()?;
        let (c, cached) = final_sig.seed_cached_run(2, 0, 2)?;
        let (res, _, sigs) = final_sig
            .run_commitment(c, &cached, &[(0, 2)], 0, false, 1, max_leaves)
            .await;
        assert_eq!(sigs, 0);
        assert!(!res.unattempted_runs);

        // 3. Lease contention defers without pinning commitment.
        let mut lease_fx = SweepFixture::new()?;
        let (c, cached) = lease_fx.seed_cached_run(2, 0, 2)?;
        let lease = lease_fx
            .service
            .generation_state
            .try_acquire(cached.txid_set[0], c, 0, 2)
            .expect("test owns range");
        let (res, stats, sigs) = lease_fx
            .run_commitment(c, &cached, &[(0, 2)], 0, false, 4, max_leaves)
            .await;
        assert!(!res.unattempted_runs);
        assert_eq!((stats.lease_deferred, sigs), (1, 4));
        drop(lease);

        // 4. At capacity excludes leaf-only range (bodies evicted).
        let mut cap = SweepFixture::new()?;
        let (c, cached) = cap.seed_cached_run(2, 0, 2)?;
        cap.service.db.update_cache_eyre(|tx| {
            tx.clear::<CachedChunksIndex>()?;
            tx.clear::<CachedChunks>()?;
            Ok(())
        })?;
        let (res, stats, sigs) = cap
            .run_commitment(c, &cached, &[(0, 2)], 0, true, 4, max_leaves)
            .await;
        assert!(!res.unattempted_runs);
        assert_eq!((sigs, stats.stored + stats.reanchored), (4, 0));
        assert!(cap.stored_local_proofs(c.0)?.is_empty());

        // 5. Assigned slot run (0..2) precedes wider unassigned run (3..10) at signature limit 1.
        let mut prio = SweepFixture::new()?;
        let local_address = prio.service.config.irys_signer().address();
        Arc::make_mut(&mut prio.snapshot)
            .partition_assignments
            .data_partitions
            .insert(
                H256::repeat_byte(0x44),
                PartitionAssignment {
                    partition_hash: H256::repeat_byte(0x44),
                    miner_address: local_address,
                    ledger_id: Some(DataLedger::Submit.into()),
                    slot_index: Some(0),
                    packing: irys_types::partition_packing::PartitionPacking::legacy(
                        &prio.service.config.consensus,
                    ),
                },
            );
        let (c, cached) = prio.seed_cached_offsets(10, &[0, 1, 3, 4, 5, 6, 7, 8, 9])?;
        assert_eq!(
            assigned_slot_ranges_to_prove(
                &prio.service.config,
                UnixTimestamp::from_secs(0),
                &prio.snapshot,
                local_address,
                &[(8, 10)],
            )
            .into_iter()
            .map(|r| (r.chunk_start, r.chunk_end))
            .collect::<Vec<_>>(),
            vec![(0, 2)]
        );
        let (res, _, _) = prio
            .run_commitment(c, &cached, &[(8, 10)], 0, false, 1, max_leaves)
            .await;
        assert!(res.unattempted_runs);
        assert_eq!(prio.stored_local_ranges(c.0)?, vec![(0, 2)]);
        Ok(())
    }

    #[tokio::test]
    async fn disjoint_runs_limit_and_placement_reuse() -> eyre::Result<()> {
        let max_leaves = MAX_INGRESS_PROOF_SWEEP_LEAF_HASHES_PER_TICK;

        // 1. Disjoint runs converge to MAX_STORED_INGRESS_PROOFS_PER_SIGNER (8) across ticks.
        let mut fx = SweepFixture::new()?;
        let offsets: Vec<u32> = (0_u32..10).map(|i| i * 2).collect();
        let (c, cached) = fx.seed_cached_offsets(20, &offsets)?;
        for expected in [4_usize, 8, 8] {
            fx.run_commitment(c, &cached, &[(0, 20)], 0, false, 4, max_leaves)
                .await;
            assert_eq!(fx.stored_local_proofs(c.0)?.len(), expected);
        }
        assert_eq!(
            fx.stored_local_ranges(c.0)?,
            offsets[..8].iter().map(|&o| (o, o + 1)).collect::<Vec<_>>()
        );

        // 2. One proof is reused across multiple placements and a moved Submit offset.
        let mut reuse = SweepFixture::new()?;
        let (c, cached) = reuse.seed_cached_run(2, 0, 2)?;
        for placements in [vec![(0, 2), (10, 2)], vec![(20, 2)]] {
            reuse
                .run_commitment(c, &cached, &placements, 0, false, 4, max_leaves)
                .await;
        }
        assert_eq!(reuse.stored_local_ranges(c.0)?, vec![(0, 2)]);
        Ok(())
    }

    // === Large builds & shutdown lifecycle ===

    #[tokio::test]
    async fn large_build_scheduling_and_outcomes() -> eyre::Result<()> {
        let max_leaves = MAX_INGRESS_PROOF_SWEEP_LEAF_HASHES_PER_TICK;

        // 1. Active build tick neither pages nor advances cursor.
        let mut active_tick = SweepFixture::new()?;
        let cursor = (DataCommitment(H256::repeat_byte(7)), H256::repeat_byte(8));
        active_tick.service.cursor = Some(cursor);
        seed_roots(
            &active_tick.service.db,
            &[DataCommitment(H256::repeat_byte(9))],
        );
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        active_tick.service.active_build = Some(ActiveBuild {
            tx_id: H256::repeat_byte(10),
            data_commitment: DataCommitment(H256::repeat_byte(11)),
            resume_cursor: Some(cursor),
            remaining: Arc::new(AtomicU64::new(1)),
            handle: tokio::task::spawn_blocking(move || {
                release_rx.recv().expect("release active build");
                Ok(BuildResult {
                    disposition: BuildDisposition::SkippedFresh,
                    body_chunks: 0,
                })
            }),
        });
        active_tick.service.tick().await;
        assert_eq!(active_tick.service.cursor, Some(cursor));
        let active = active_tick.service.active_build.take().unwrap();
        release_tx.send(()).unwrap();
        active.handle.await??;

        // 2. Active large build skips another large run without holding cursor.
        let mut skip_large = SweepFixture::new_with_partition_chunks(20_000)?;
        let chunk_count = max_leaves + 1;
        let (c, cached) = skip_large.seed_cached_run(chunk_count, 0, chunk_count)?;
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        skip_large.service.active_build = Some(ActiveBuild {
            tx_id: H256::repeat_byte(0xbb),
            data_commitment: DataCommitment(H256::repeat_byte(0xaa)),
            resume_cursor: None,
            remaining: Arc::new(AtomicU64::new(1)),
            handle: tokio::task::spawn_blocking(move || {
                release_rx.recv().expect("release active build");
                Ok(BuildResult {
                    disposition: BuildDisposition::SkippedFresh,
                    body_chunks: 0,
                })
            }),
        });
        let (res, stats, sigs) = skip_large
            .run_commitment(c, &cached, &[(0, chunk_count)], 0, false, 4, max_leaves)
            .await;
        assert!(!res.unattempted_runs);
        assert_eq!((stats.skipped, sigs), (1, 4));
        let active = skip_large.service.active_build.take().unwrap();
        release_tx.send(()).unwrap();
        active.handle.await??;

        // 3. Starting a large build preserves `resume_cursor` and still processes later small runs.
        let mut cont = SweepFixture::new_with_partition_chunks(20_000)?;
        let previous = DataCommitment(H256::repeat_byte(0x01));
        cont.service.cursor = Some((previous, H256::zero()));
        let large_end = max_leaves + 1;
        let small_start = large_end + 1;
        let total = small_start + 1;
        let mut offsets: Vec<u32> = (0..large_end).collect();
        offsets.push(small_start);
        let (c, cached) = cont.seed_cached_offsets(total, &offsets)?;
        let (res, stats, _) = cont
            .run_commitment(c, &cached, &[(0, total)], 0, false, 4, max_leaves)
            .await;
        assert!(!res.unattempted_runs);
        cont.service.set_cursor(Some((c, cached.txid_set[0])));
        assert_eq!(cont.service.cursor, Some((c, cached.txid_set[0])));
        assert_eq!(stats.large_started, 1);
        assert!(
            cont.stored_local_ranges(c.0)?
                .contains(&(small_start, total))
        );
        let active = cont.service.active_build.take().expect("large build");
        assert_eq!(active.resume_cursor, Some((previous, H256::zero())));
        active.handle.await??;

        // 4. Failed large build advances to the later tx_id on the same commitment.
        let mut failed = SweepFixture::new_with_partition_chunks(20_000)?;
        let (c, mut cached) = failed.seed_cached_run(chunk_count, 0, chunk_count)?;
        let (first_tx, later_tx) = (H256::from_low_u64_be(1), H256::from_low_u64_be(2));
        cached.txid_set = vec![first_tx, later_tx];
        failed.service.db.update_cache_eyre(|tx| {
            tx.put::<CachedDataRoots>(c, cached.clone())?;
            Ok(())
        })?;
        push_block(
            &failed.service.block_tree,
            &failed.snapshot,
            failed.service.config.consensus.chunk_size,
            &[(first_tx, chunk_count), (later_tx, chunk_count)],
            &[],
            false,
        );
        failed.service.cursor = Some((c, first_tx));
        failed.service.active_build = Some(ActiveBuild {
            tx_id: first_tx,
            data_commitment: c,
            resume_cursor: None,
            remaining: Arc::new(AtomicU64::new(1)),
            handle: tokio::task::spawn_blocking(|| eyre::bail!("terminal build failure")),
        });
        failed.wait_active_build_finished().await;
        failed.service.tick().await;
        let active = failed
            .service
            .active_build
            .take()
            .expect("later build starts");
        assert_eq!(active.tx_id, later_tx);
        assert_eq!(failed.service.cursor, Some((c, later_tx)));
        failed.service.shutdown.store(true, Ordering::Release);
        let _ = active.handle.await;

        // 5. RejectedOverLimit large build advances and persists `cursor_after(pair)`.
        let mut over = SweepFixture::new()?;
        let pair = (
            DataCommitment(H256::from_low_u64_be(1)),
            H256::from_low_u64_be(2),
        );
        over.service.cursor = Some(pair);
        over.service.active_build = Some(ActiveBuild {
            tx_id: pair.1,
            data_commitment: pair.0,
            resume_cursor: None,
            remaining: Arc::new(AtomicU64::new(0)),
            handle: tokio::task::spawn_blocking(|| {
                Ok(BuildResult {
                    disposition: BuildDisposition::Stored(StoreOutcome::RejectedOverLimit),
                    body_chunks: 0,
                })
            }),
        });
        over.wait_active_build_finished().await;
        over.service.shutdown.store(true, Ordering::Release);
        over.service.tick().await;
        assert_eq!(over.service.cursor, cursor_after(pair));
        assert_eq!(read_cursor(&over.service.db)?, cursor_after(pair));
        Ok(())
    }

    #[tokio::test]
    async fn shutdown_rewinds_active_build_and_holds_interrupted_work() -> eyre::Result<()> {
        let max_leaves = MAX_INGRESS_PROOF_SWEEP_LEAF_HASHES_PER_TICK;

        // 1. Drop sets shutdown flag; shutdown watch retains pre-wait signal.
        let fx = SweepFixture::new()?;
        let shutdown_flag = Arc::clone(&fx.service.shutdown);
        drop(fx);
        assert!(shutdown_flag.load(Ordering::Acquire));

        let (watch_tx, watch_rx) = tokio::sync::watch::channel(false);
        watch_tx.send(true).unwrap();
        assert!(shutdown_requested(&AtomicBool::new(false), &watch_rx));

        // 2. `finish_shutdown` keeps cursor for completed build and rewinds only incomplete builds.
        let prev = DataCommitment(H256::repeat_byte(1));
        let curr = DataCommitment(H256::repeat_byte(2));
        let tx_id = H256::repeat_byte(3);
        for (completed_ok, expected_c) in [(true, curr), (false, prev)] {
            let mut fx = SweepFixture::new()?;
            fx.service.cursor = Some((curr, tx_id));
            fx.service.active_build = Some(ActiveBuild {
                tx_id,
                data_commitment: curr,
                resume_cursor: Some((prev, tx_id)),
                remaining: Arc::new(AtomicU64::new(u64::from(!completed_ok))),
                handle: tokio::task::spawn_blocking(move || {
                    if completed_ok {
                        Ok(BuildResult {
                            disposition: BuildDisposition::SkippedFresh,
                            body_chunks: 0,
                        })
                    } else {
                        eyre::bail!("interrupted")
                    }
                }),
            });
            fx.service.finish_shutdown().await;
            assert_eq!(fx.service.cursor, Some((expected_c, tx_id)));
        }

        // 3. `tick` rewinds and persists a shutdown-aborted active build.
        let mut aborted = SweepFixture::new()?;
        aborted.service.cursor = Some((curr, tx_id));
        aborted.service.active_build = Some(ActiveBuild {
            tx_id,
            data_commitment: curr,
            resume_cursor: Some((prev, tx_id)),
            remaining: Arc::new(AtomicU64::new(1)),
            handle: tokio::task::spawn_blocking(|| eyre::bail!("shutdown")),
        });
        aborted.wait_active_build_finished().await;
        aborted.service.shutdown.store(true, Ordering::Release);
        aborted.service.tick().await;
        assert!(aborted.service.active_build.is_none());
        assert_eq!(aborted.service.cursor, Some((prev, tx_id)));
        assert_eq!(read_cursor(&aborted.service.db)?, Some((prev, tx_id)));

        // 4. Cached-body shutdown error holds commitment without recording failure.
        let mut body_sd = SweepFixture::new()?;
        let (c, cached) = body_sd.seed_cached_run(1, 0, 1)?;
        body_sd.service.db.update_cache_eyre(|tx| {
            tx.put::<CachedChunksIndex>(
                c,
                CachedChunkIndexEntry {
                    index: TxChunkOffset::from(0),
                    ..Default::default()
                },
            )?;
            Ok(())
        })?;
        body_sd.service.shutdown.store(true, Ordering::Release);
        let (res, stats, _) = body_sd
            .run_commitment(c, &cached, &[(0, 1)], 0, true, 4, max_leaves)
            .await;
        assert!(res.unattempted_runs);
        assert_eq!(stats.failed, 0);

        // 5. Inline build interrupted mid-batch holds commitment, releases lease, and counts 0 failures.
        let mut inline_sd = SweepFixture::new_with_partition_chunks(1024)?;
        let (c, cached) = inline_sd.seed_cached_run(1024, 0, 1024)?;
        let tx_id = cached.txid_set[0];
        let sd = Arc::clone(&inline_sd.service.shutdown);
        let gen_state = inline_sd.service.generation_state.clone();
        let observed = Arc::new(AtomicU64::new(0));
        let obs_clone = Arc::clone(&observed);
        inline_sd.service.build_batch_observer = Some(Arc::new(move |_, _| {
            assert!(gen_state.is_generating(tx_id, 0, 1024));
            assert_eq!(obs_clone.fetch_add(1, Ordering::SeqCst), 0);
            sd.store(true, Ordering::Release);
        }));
        let (res, stats, sigs) = inline_sd
            .run_commitment(c, &cached, &[(0, 1024)], 0, false, 4, max_leaves)
            .await;
        assert!(res.unattempted_runs);
        assert_eq!(
            (observed.load(Ordering::SeqCst), stats.failed, sigs),
            (1, 0, 4)
        );
        Ok(())
    }

    #[tokio::test]
    async fn build_range_shutdown_and_batch_lease_release() -> eyre::Result<()> {
        // 1. Pre-set shutdown stops `build_range` immediately and releases lease.
        let fx = SweepFixture::new()?;
        let (c, cached) = fx.seed_cached_run(2, 0, 2)?;
        fx.service.shutdown.store(true, Ordering::Release);
        assert!(build_range(fx.build_request(c, &cached, 0, 2)).is_err());
        assert!(
            !fx.service
                .generation_state
                .is_generating(cached.txid_set[0], 0, 2)
        );

        // 2. Multi-batch large build holds lease across batches, stops on shutdown in batch 2, releases lease.
        let batch_fx = SweepFixture::new()?;
        let chunk_end = LARGE_BUILD_LEAF_BATCH * 3;
        let (c, cached) = batch_fx.seed_cached_run(chunk_end, 0, chunk_end)?;
        let tx_id = cached.txid_set[0];
        let state = batch_fx.service.generation_state.clone();
        let worker_state = state.clone();
        let sd = Arc::clone(&batch_fx.service.shutdown);
        let batches = Arc::new(AtomicU64::new(0));
        let obs_batches = Arc::clone(&batches);
        let mut req = batch_fx.build_request(c, &cached, 0, chunk_end);
        req.batch_observer = Some(Arc::new(move |_, _| {
            assert!(worker_state.is_generating(tx_id, 0, chunk_end));
            if obs_batches.fetch_add(1, Ordering::SeqCst) == 1 {
                sd.store(true, Ordering::Release);
            }
        }));
        let result = tokio::task::spawn_blocking(move || build_range(req))
            .await
            .expect("large build worker joins");
        assert!(result.is_err());
        assert_eq!(batches.load(Ordering::SeqCst), 2);
        assert!(!state.is_generating(tx_id, 0, chunk_end));
        Ok(())
    }

    // === Module rebuilds ===

    #[tokio::test]
    async fn module_rebuild_straddling_verification_and_corrupt_body_handling() -> eyre::Result<()>
    {
        let max_leaves = MAX_INGRESS_PROOF_SWEEP_LEAF_HASHES_PER_TICK;

        // 1. Straddling 2 modules union placements, rebuild at capacity, and pass range verification.
        let mut fx = SweepFixture::new()?;
        let (c, cached, modules, chunks) = fx.seed_straddling_module_copy(9, true)?;
        assert!(
            crate::ingress_proof_coverage::live_submit_modules_hold_proof_range(
                &modules,
                c,
                cached.data_size,
                &[(9, 2)],
                0,
                2,
            )?
        );
        assert!(
            !crate::ingress_proof_coverage::live_submit_modules_hold_proof_range(
                &modules[..1],
                c,
                cached.data_size,
                &[(9, 2)],
                0,
                2,
            )?
        );
        let (res, stats, _) = fx
            .run_commitment(c, &cached, &[(9, 2)], 0, true, 4, max_leaves)
            .await;
        assert!(!res.unattempted_runs);
        assert_eq!((stats.stored, stats.body_chunks), (1, 2));
        let proof = fx
            .stored_local_proofs(c.0)?
            .into_iter()
            .next()
            .expect("proof");
        assert_eq!(
            irys_types::ingress::verify_ingress_proof_range(
                &proof,
                &chunks,
                fx.service.config.consensus.chain_id,
                &fx.service.config.data_tree_geometry(),
                fx.service.config.irys_signer().address(),
            )?,
            fx.service.config.irys_signer().address(),
        );

        // 2. Corrupt durable body is skipped in leaf batch and fails the sweep cleanly with 0 cached roots.
        let mut corrupt = SweepFixture::new()?;
        let (c, cached, modules, _) = corrupt.seed_straddling_module_copy(9, true)?;
        assert!(modules[0].write_chunk(
            PartitionChunkOffset::from(9),
            vec![0xA5; 32],
            irys_domain::ChunkType::Data,
        ));
        modules[0].force_sync_pending_chunks()?;

        let mut request = corrupt.build_request(c, &cached, 0, 2);
        request.modules = modules;
        request.placements = vec![(9, 2)];
        let (mut roots, mut body_chunks) = (BTreeMap::new(), 0);
        fill_module_leaf_batch(&request, 0, 2, &mut roots, &mut body_chunks)?;
        assert!(!roots.contains_key(&0) && roots.contains_key(&1) && body_chunks == 1);
        drop(request);

        let (res, stats, _) = corrupt
            .run_commitment(c, &cached, &[(9, 2)], 0, true, 4, max_leaves)
            .await;
        assert!(!res.unattempted_runs);
        assert_eq!(stats.failed, 1);
        corrupt.service.db.view_cache_eyre(|tx| {
            assert_eq!(tx.entries::<CachedIngressChunkRoots>()?, 0);
            Ok(())
        })?;
        assert!(corrupt.stored_local_proofs(c.0)?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn module_union_handles_zero_anchor_lag_holes_and_overflow() -> eyre::Result<()> {
        let mut zero = SweepFixture::new_with_partition_chunks(1)?;
        let (c, cached, modules, _) = zero.seed_straddling_module_copy(0, true)?;
        assert!(
            crate::ingress_proof_coverage::live_submit_modules_hold_proof_range(
                &modules,
                c,
                cached.data_size,
                &[(0, 2)],
                0,
                2,
            )?
        );
        assert!(
            !crate::ingress_proof_coverage::live_submit_modules_hold_proof_range(
                &modules[..1],
                c,
                cached.data_size,
                &[(0, 2)],
                0,
                2,
            )?
        );

        let mut lagged = SweepFixture::new()?;
        let (c, cached, modules, _) = lagged.seed_straddling_module_copy(9, false)?;
        assert!(
            !crate::ingress_proof_coverage::live_submit_modules_hold_proof_range(
                &modules,
                c,
                cached.data_size,
                &[(9, 2)],
                0,
                2,
            )?
        );
        assert!(
            crate::ingress_proof_coverage::live_submit_modules_hold_proof_range(
                &modules,
                c,
                cached.data_size,
                &[(u64::MAX, 2)],
                0,
                2,
            )
            .is_err()
        );
        Ok(())
    }

    // === Build range revalidation, root copy, anchor lag, reanchor & boundaries ===

    #[tokio::test]
    async fn build_range_fresh_skip_root_copy_eviction_and_tip_revalidation() -> eyre::Result<()> {
        let max_leaves = MAX_INGRESS_PROOF_SWEEP_LEAF_HASHES_PER_TICK;

        // 1. Fresh covering proof skips without hashing.
        let fresh = SweepFixture::new()?;
        let (c, cached) = fresh.seed_cached_run(2, 0, 2)?;
        fresh.store_local_proof(&cached, 0, 2, fresh.anchor)?;
        let remaining = Arc::new(AtomicU64::new(2));
        let mut req = fresh.build_request(c, &cached, 0, 2);
        req.remaining = Arc::clone(&remaining);
        let res = build_range(req)?;
        assert!(matches!(res.disposition, BuildDisposition::SkippedFresh));
        assert_eq!((res.body_chunks, remaining.load(Ordering::Acquire)), (0, 2));

        // 2. Exact root copy to sibling tx_id reads 0 bodies and folds 0 leaves.
        let mut copy = SweepFixture::new()?;
        let (c, mut cached) = copy.seed_cached_run(2, 0, 2)?;
        let target_tx = H256::repeat_byte(0x73);
        cached.txid_set.push(target_tx);
        copy.service.db.update_cache_eyre(|tx| {
            tx.put::<CachedDataRoots>(c, cached.clone())?;
            Ok(())
        })?;
        let source = copy.store_local_proof(&cached, 0, 2, copy.anchor)?;
        copy.service.db.update_cache_eyre(|tx| {
            tx.clear::<CachedChunks>()?;
            Ok(())
        })?;
        let batches = Arc::new(AtomicU64::new(0));
        let obs = Arc::clone(&batches);
        copy.service.build_batch_observer = Some(Arc::new(move |_, _| {
            obs.fetch_add(1, Ordering::Relaxed);
        }));
        let height = copy.latest_tip().1;
        let (_, stats, _) = copy
            .run_tx(
                target_tx,
                c,
                &cached,
                &[(0, 2)],
                height,
                false,
                1,
                max_leaves,
            )
            .await;
        assert_eq!((stats.body_chunks, batches.load(Ordering::Relaxed)), (0, 0));
        let copied = copy.stored_local_proofs(target_tx)?;
        assert_eq!(copied.len(), 1);
        assert_eq!(copied[0].ingress_root, source.ingress_root);

        // 3. Exact root copy refused when range is not held.
        let unheld = SweepFixture::new()?;
        let (c, mut cached) = unheld.seed_cached_run(2, 0, 0)?;
        let target_tx = H256::repeat_byte(0x74);
        cached.txid_set.push(target_tx);
        unheld.service.db.update_cache_eyre(|tx| {
            tx.put::<CachedDataRoots>(c, cached.clone())?;
            Ok(())
        })?;
        unheld.store_local_proof(&cached, 0, 2, unheld.anchor)?;
        let mut req = unheld.build_request(c, &cached, 0, 2);
        req.target.tx_id = target_tx;
        req.lease = unheld
            .service
            .generation_state
            .try_acquire(target_tx, c, 0, 2);
        let err = build_range(req)
            .err()
            .expect("unheld bytes cannot authorize root copy");
        assert!(err.to_string().contains("no longer held"));
        assert!(unheld.stored_local_proofs(target_tx)?.is_empty());

        // 4. Eviction during fold is caught by final revalidation before signing.
        let evict = SweepFixture::new()?;
        let (c, cached) = evict.seed_cached_run(2, 0, 2)?;
        let db = evict.service.db.clone();
        let evicted = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&evicted);
        let mut req = evict.build_request(c, &cached, 0, 2);
        req.batch_observer = Some(Arc::new(move |_, _| {
            if !flag.swap(true, Ordering::AcqRel) {
                db.update_cache_eyre(|tx| {
                    tx.delete::<CachedChunksIndex>(c, None)?;
                    Ok(())
                })
                .unwrap();
            }
        }));
        let err = build_range(req)
            .err()
            .expect("evicted bytes cannot be signed");
        assert!(err.to_string().contains("no longer held") && evicted.load(Ordering::Acquire));
        assert!(evict.stored_local_proofs(cached.txid_set[0])?.is_empty());

        // 5. Harmless tip advance keeps finished root anchored at migrated anchor; promoting tip rejects it.
        let harmless = SweepFixture::new()?;
        let (c, cached) = harmless.seed_cached_run(2, 0, 2)?;
        let mut req = harmless.build_request(c, &cached, 0, 2);
        req.batch_observer = Some(harmless.tip_advance_hook(cached.txid_set[0], 2, false));
        assert!(matches!(
            build_range(req)?.disposition,
            BuildDisposition::Stored(_)
        ));
        let tip = harmless.latest_tip().0;
        assert_eq!(
            harmless.stored_local_anchors(cached.txid_set[0])?,
            vec![harmless.anchor]
        );
        assert_ne!(harmless.anchor, tip);

        let promoted = SweepFixture::new()?;
        let (c, cached) = promoted.seed_cached_run(2, 0, 2)?;
        let mut req = promoted.build_request(c, &cached, 0, 2);
        req.batch_observer = Some(promoted.tip_advance_hook(cached.txid_set[0], 2, true));
        let err = build_range(req)
            .err()
            .expect("promoted tx must not be signed");
        assert!(err.to_string().contains("no live Submit placement"));
        assert!(promoted.stored_local_proofs(cached.txid_set[0])?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn anchor_lag_skips_reads_reuses_finished_root_and_stops_tick() -> eyre::Result<()> {
        // 1. `build_range` signs at the latest migrated block, not the unmigrated tip.
        let mig = SweepFixture::new()?;
        let (c, cached) = mig.seed_cached_run(2, 0, 2)?;
        let (indexed_hash, _, tip_hash) = mig.migrated_parent_under_tip(cached.txid_set[0], 2);
        let res = build_range(mig.build_request(c, &cached, 0, 2))?;
        assert!(matches!(res.disposition, BuildDisposition::Stored(_)));
        assert_eq!(
            mig.stored_local_anchors(cached.txid_set[0])?,
            vec![indexed_hash]
        );
        assert_ne!(indexed_hash, tip_hash);

        // 2. Tip + index advance during fold -> proof uses post-fold index anchor.
        let post = SweepFixture::new()?;
        let (c, cached) = post.seed_cached_run(2, 0, 2)?;
        let batches = Arc::new(AtomicU64::new(0));
        let advanced = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut req = post.build_request(c, &cached, 0, 2);
        req.batch_observer = Some(post.advance_tip_once_during_batch(
            cached.txid_set[0],
            2,
            3,
            true,
            Arc::clone(&batches),
            Arc::clone(&advanced),
        ));
        assert!(matches!(
            build_range(req)?.disposition,
            BuildDisposition::Stored(_)
        ));
        assert_eq!(batches.load(Ordering::Relaxed), 1);
        let anchor = *advanced.lock().unwrap().last().expect("indexed anchor");
        assert_ne!(anchor, post.anchor);
        assert_eq!(post.stored_local_anchors(cached.txid_set[0])?, vec![anchor]);

        // 3. Tip advances without index during fold -> SkippedAnchorLag; once index catches up,
        // next attempt reuses the finished root without folding leaves again (even after cached roots deleted).
        let reuse = SweepFixture::new()?;
        let (c, cached) = reuse.seed_cached_run(2, 0, 2)?;
        let batches = Arc::new(AtomicU64::new(0));
        let advanced = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut req = reuse.build_request(c, &cached, 0, 2);
        req.batch_observer = Some(reuse.advance_tip_once_during_batch(
            cached.txid_set[0],
            2,
            3,
            false,
            Arc::clone(&batches),
            Arc::clone(&advanced),
        ));
        assert!(matches!(
            build_range(req)?.disposition,
            BuildDisposition::SkippedAnchorLag
        ));
        assert_eq!(batches.load(Ordering::Relaxed), 1);
        assert!(reuse.stored_local_anchors(cached.txid_set[0])?.is_empty());
        reuse.service.db.update_cache_eyre(|tx| {
            irys_database::delete_ingress_chunk_roots_by_commitment(tx, c)?;
            Ok(())
        })?;
        let hashes = advanced.lock().unwrap().clone();
        for (i, &h) in hashes.iter().enumerate() {
            reuse.index_block(h, u64::try_from(i)? + 1);
        }
        let signed = build_range(reuse.build_request(c, &cached, 0, 2))?;
        assert!(matches!(signed.disposition, BuildDisposition::Stored(_)));
        assert_eq!(batches.load(Ordering::Relaxed), 1);
        assert_eq!(
            reuse.stored_local_anchors(cached.txid_set[0])?,
            vec![*hashes.last().unwrap()]
        );

        // 4. Pre-existing index lag returns SkippedAnchorLag reading 0 leaves until index catches up.
        let pre_lag = SweepFixture::new()?;
        let (c, cached) = pre_lag.seed_cached_run(2, 0, 2)?;
        let mut parent = pre_lag.anchor;
        for _ in 0..4 {
            parent = pre_lag.push_child(None, 0);
        }
        let tip = pre_lag.push_child(Some(cached.txid_set[0]), 2);
        let batches = Arc::new(AtomicU64::new(0));
        let obs = Arc::clone(&batches);
        let mut req = pre_lag.build_request(c, &cached, 0, 2);
        req.batch_observer = Some(Arc::new(move |_, _| {
            obs.fetch_add(1, Ordering::Relaxed);
        }));
        let lagged = build_range(req)?;
        assert!(matches!(
            lagged.disposition,
            BuildDisposition::SkippedAnchorLag
        ));
        assert_eq!(
            (lagged.body_chunks, batches.load(Ordering::Relaxed)),
            (0, 0)
        );
        assert!(pre_lag.stored_local_anchors(cached.txid_set[0])?.is_empty());

        pre_lag.index_block(parent, 4);
        let signed = build_range(pre_lag.build_request(c, &cached, 0, 2))?;
        assert!(matches!(signed.disposition, BuildDisposition::Stored(_)));
        assert_eq!(
            pre_lag.stored_local_anchors(cached.txid_set[0])?,
            vec![parent]
        );
        assert_ne!(parent, tip);

        // 5. `sweep_tick` stops on the first anchor lag (cursor pinned, later tx unvisited, 0 leaves read),
        // then signs on the next tick once the index catches up.
        let mut tick_lag = SweepFixture::new()?;
        let (ca, a) = tick_lag.seed_cached_run(2, 0, 2)?;
        let (cb, b) = tick_lag.seed_cached_run(3, 0, 3)?;
        let (first_c, first_tx, first_n, second_tx, second_n) = if ca <= cb {
            (ca, a.txid_set[0], 2_u32, b.txid_set[0], 3_u32)
        } else {
            (cb, b.txid_set[0], 3_u32, a.txid_set[0], 2_u32)
        };
        let mut lagged_anchor = tick_lag.anchor;
        for _ in 0..4 {
            lagged_anchor = tick_lag.push_child(None, 0);
        }
        tick_lag.push_child(Some(first_tx), first_n);
        tick_lag.push_child(Some(second_tx), second_n);
        let builds = Arc::new(AtomicU64::new(0));
        let b_obs = Arc::clone(&builds);
        tick_lag.service.build_batch_observer = Some(Arc::new(move |_, _| {
            b_obs.fetch_add(1, Ordering::SeqCst);
        }));
        tick_lag.service.tick().await;
        assert_eq!(tick_lag.service.cursor, Some((first_c, first_tx)));
        assert_eq!(
            read_cursor(&tick_lag.service.db)?,
            Some((first_c, first_tx))
        );
        assert_eq!(tick_lag.service.build_range_calls.load(Ordering::SeqCst), 1);
        assert_eq!(builds.load(Ordering::SeqCst), 0);
        assert!(tick_lag.stored_local_anchors(first_tx)?.is_empty());
        assert!(tick_lag.stored_local_anchors(second_tx)?.is_empty());

        tick_lag.index_block(lagged_anchor, 4);
        tick_lag.service.tick().await;
        assert_eq!(
            tick_lag.stored_local_anchors(first_tx)?,
            vec![lagged_anchor]
        );
        Ok(())
    }

    #[tokio::test]
    async fn reanchor_anchor_selection_refusals_and_reorg_safety() -> eyre::Result<()> {
        // 1. Fresh sweep anchor stays canonical after a one-block tip reorg.
        let reorg = SweepFixture::new()?;
        let (c, cached) = reorg.seed_cached_run(2, 0, 2)?;
        let tip = reorg.push_child(Some(cached.txid_set[0]), 2);
        assert!(matches!(
            build_range(reorg.build_request(c, &cached, 0, 2))?.disposition,
            BuildDisposition::Stored(_)
        ));
        assert_eq!(
            reorg.stored_local_anchors(cached.txid_set[0])?,
            vec![reorg.anchor]
        );
        let sibling = reorg.replace_tip_with_sibling();
        assert_ne!(sibling, tip);
        assert_eq!(
            crate::anchor_validation::get_anchor_height(
                &reorg.service.block_tree,
                &reorg.service.db,
                reorg.anchor,
                true,
            )?,
            Some(0)
        );
        assert_eq!(
            crate::anchor_validation::get_anchor_height(
                &reorg.service.block_tree,
                &reorg.service.db,
                tip,
                true,
            )?,
            None
        );

        // 2. Reanchoring a live stale proof uses the latest migrated anchor (not tip).
        let live = SweepFixture::new()?;
        let (_, cached) = live.seed_cached_run(2, 0, 2)?;
        let (indexed_hash, _, tip_hash) = live.migrated_parent_under_tip(cached.txid_set[0], 2);
        let proof = live.store_local_proof(&cached, 0, 2, live.anchor)?;
        let refreshed = live.reanchor(&proof)?.expect("reanchored").0;
        assert_eq!(refreshed.anchor, indexed_hash);
        assert_ne!(refreshed.anchor, tip_hash);
        assert_eq!((refreshed.chunk_start, refreshed.chunk_end), (0, 2));

        // 3. Reanchor returns MigratedAnchorTooOld until index catches up to signing floor, then signs.
        let lag = SweepFixture::new()?;
        let (_, cached) = lag.seed_cached_run(2, 0, 2)?;
        let mut parent = lag.anchor;
        for _ in 0..5 {
            parent = lag.push_child(None, 0);
        }
        let tip = lag.push_child(Some(cached.txid_set[0]), 2);
        let proof = lag.store_local_proof(&cached, 0, 2, lag.anchor)?;
        assert!(matches!(
            lag.reanchor(&proof),
            Err(IngressProofGenerationError::MigratedAnchorTooOld { .. })
        ));
        assert_eq!(
            lag.stored_local_anchors(cached.txid_set[0])?,
            vec![lag.anchor]
        );
        lag.index_block(parent, 5);
        let refreshed = lag.reanchor(&proof)?.expect("reanchored after catch-up").0;
        assert_eq!(refreshed.anchor, parent);
        assert_ne!(refreshed.anchor, tip);
        assert_eq!(lag.stored_local_anchors(cached.txid_set[0])?, vec![parent]);

        // 4. Reanchor refuses promoted transactions and unheld ranges.
        let promoted = SweepFixture::new()?;
        let (_, cached) = promoted.seed_cached_run(2, 0, 2)?;
        let proof = promoted.store_local_proof(&cached, 0, 2, promoted.anchor)?;
        promoted.tip_advance_hook(cached.txid_set[0], 2, true)(0, 2);
        assert!(promoted.reanchor(&proof).is_err());

        let unheld = SweepFixture::new()?;
        let (c, cached) = unheld.seed_cached_run(2, 0, 2)?;
        let proof = unheld.store_local_proof(&cached, 0, 2, unheld.anchor)?;
        unheld.tip_advance_hook(cached.txid_set[0], 2, false)(0, 2);
        unheld.service.db.update_cache_eyre(|tx| {
            tx.delete::<CachedChunksIndex>(c, None)?;
            Ok(())
        })?;
        assert!(unheld.reanchor(&proof).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn reanchor_margin_and_next_block_expiry_floor_boundaries() -> eyre::Result<()> {
        let max_leaves = MAX_INGRESS_PROOF_SWEEP_LEAF_HASHES_PER_TICK;

        // 1. Reanchor boundary is strictly after the margin (at margin -> fresh; margin+1 -> live_stale).
        let boundary = SweepFixture::new()?;
        let (c, cached) = boundary.seed_cached_run(2, 0, 2)?;
        boundary.store_local_proof(&cached, 0, 2, boundary.anchor)?;
        for h in 1_u64..=4 {
            boundary.index_block(H256::from_low_u64_be(h), h);
        }
        let at_m = boundary
            .service
            .proof_ctx()
            .classify_own_proofs(c.0, 0, 4, 4)?;
        assert_eq!((at_m.fresh.len(), at_m.live_stale.len()), (1, 0));
        boundary.index_block(H256::from_low_u64_be(5), 5);
        let past_m = boundary
            .service
            .proof_ctx()
            .classify_own_proofs(c.0, 0, 5, 4)?;
        assert_eq!((past_m.fresh.len(), past_m.live_stale.len()), (0, 1));

        // 2. With migration=3, expiry=8, margin=4: index tip on margin stays fresh; +1 triggers reanchor.
        let margin_fx = SweepFixture::new_with_anchor_window(10, 8, Some(3))?;
        let (_, cached) = margin_fx.seed_cached_run(2, 0, 2)?;
        let tx_id = cached.txid_set[0];
        let proof = margin_fx.store_local_proof(&cached, 0, 2, margin_fx.anchor)?;
        let mut canonical = vec![margin_fx.anchor];
        for h in 1_u64..=4 {
            let hash = margin_fx.push_child(None, 0);
            margin_fx.index_block(hash, h);
            canonical.push(hash);
        }
        for h in 5_u64..=7 {
            canonical.push(margin_fx.push_child((h == 7).then_some(tx_id), 2));
        }
        let at_margin = margin_fx
            .service
            .proof_ctx()
            .classify_own_proofs(tx_id, 0, 7, 4)?;
        assert_eq!(
            (
                at_margin.fresh.len(),
                at_margin.live_stale.len(),
                at_margin.dead.len()
            ),
            (1, 0, 0)
        );
        assert!(margin_fx.reanchor(&proof)?.is_none());
        assert_eq!(
            margin_fx.stored_local_anchors(tx_id)?,
            vec![margin_fx.anchor]
        );

        margin_fx.index_block(canonical[5], 5);
        let past_margin = margin_fx
            .service
            .proof_ctx()
            .classify_own_proofs(tx_id, 0, 7, 4)?;
        assert_eq!(
            (
                past_margin.fresh.len(),
                past_margin.live_stale.len(),
                past_margin.dead.len()
            ),
            (0, 1, 0)
        );
        let (refreshed, outcome) = margin_fx.reanchor(&proof)?.expect("reanchored past margin");
        assert!(matches!(
            outcome,
            StoreOutcome::Stored | StoreOutcome::Replaced
        ));
        assert_eq!(refreshed.anchor, canonical[5]);
        assert_eq!(margin_fx.stored_local_anchors(tx_id)?, vec![canonical[5]]);

        // 3. Next-block floor (tip 8, expiry 8): height 0 (`tip - expiry`) is dead & replaced; height 1 stays fresh.
        let floor_fx = SweepFixture::new_with_anchor_window(10, 8, Some(1))?;
        let (c, cached) = floor_fx.seed_cached_run(2, 0, 2)?;
        let mut hashes = vec![floor_fx.anchor];
        for h in 1..=8 {
            hashes.push(floor_fx.push_child((h == 8).then_some(cached.txid_set[0]), 2));
        }
        for h in 1..=4 {
            floor_fx.index_block(hashes[h], h as u64);
        }
        floor_fx.store_local_proof(&cached, 0, 2, floor_fx.anchor)?;
        let mut req = floor_fx.build_request(c, &cached, 0, 2);
        assert!(!fresh_covering_proof_at_height(&req, 8)?);
        let batches = Arc::new(AtomicU64::new(0));
        let seen = Arc::clone(&batches);
        req.batch_observer = Some(Arc::new(move |_, _| {
            seen.fetch_add(1, Ordering::Relaxed);
        }));
        assert!(matches!(
            build_range(req)?.disposition,
            BuildDisposition::Stored(StoreOutcome::Replaced)
        ));
        assert_eq!(batches.load(Ordering::Relaxed), 1);
        assert_eq!(
            floor_fx.stored_local_anchors(cached.txid_set[0])?,
            vec![hashes[4]]
        );

        let live_proof = floor_fx.store_local_proof(&cached, 0, 2, hashes[1])?;
        assert!(floor_fx.reanchor(&live_proof)?.is_none());
        let mut live_req = floor_fx.build_request(c, &cached, 0, 2);
        assert!(fresh_covering_proof_at_height(&live_req, 8)?);
        let seen = Arc::clone(&batches);
        live_req.batch_observer = Some(Arc::new(move |_, _| {
            seen.fetch_add(1, Ordering::Relaxed);
        }));
        assert!(matches!(
            build_range(live_req)?.disposition,
            BuildDisposition::SkippedFresh
        ));
        assert_eq!(batches.load(Ordering::Relaxed), 1);
        assert_eq!(
            floor_fx.stored_local_anchors(cached.txid_set[0])?,
            vec![hashes[1]]
        );

        // 4. Reanchor replaces a next-block-dead proof even inside the margin (expiry 5, tip 10, index 7).
        let dead_in_margin = SweepFixture::new_with_anchor_window(10, 5, Some(2))?;
        let (_, cached) = dead_in_margin.seed_cached_run(2, 0, 2)?;
        let mut hashes = vec![dead_in_margin.anchor];
        for h in 1..=10 {
            hashes.push(dead_in_margin.push_child((h == 10).then_some(cached.txid_set[0]), 2));
        }
        for h in 1..=7 {
            dead_in_margin.index_block(hashes[h], h as u64);
        }
        let old = dead_in_margin.store_local_proof(&cached, 0, 2, hashes[5])?;
        let (refreshed, outcome) = dead_in_margin.reanchor(&old)?.expect("replaced");
        assert_eq!(
            (outcome, refreshed.anchor),
            (StoreOutcome::Replaced, hashes[7])
        );
        assert_eq!(
            dead_in_margin.stored_local_anchors(cached.txid_set[0])?,
            vec![hashes[7]]
        );

        // 5. Same boundary via `process_tx`: whole-tx proof at `tip - expiry` is not fresh, so narrower run rebuilds.
        let mut proc_fx = SweepFixture::new_with_anchor_window(10, 20, Some(6))?;
        let (c, cached) = proc_fx.seed_cached_run(4, 1, 3)?;
        let mut hashes = vec![proc_fx.anchor];
        for _ in 1..=20 {
            hashes.push(proc_fx.push_child(None, 0));
        }
        for h in 1..=6 {
            proc_fx.index_block(hashes[h], h as u64);
        }
        proc_fx.store_local_proof(&cached, 0, 4, proc_fx.anchor)?;
        let (res, stats, sigs) = proc_fx
            .run_tx(
                cached.txid_set[0],
                c,
                &cached,
                &[(0, 4)],
                20,
                false,
                4,
                max_leaves,
            )
            .await;
        assert!(!res.unattempted_runs);
        assert_eq!(
            (sigs, stats.duplicate, stats.stored, stats.skipped),
            (3, 0, 1, 0)
        );
        assert_eq!(
            proc_fx.stored_local_anchors(cached.txid_set[0])?,
            vec![hashes[6]]
        );
        Ok(())
    }

    /// Tests global post-store and store-tip-sample test hooks sequentially so they never contend.
    #[tokio::test]
    async fn post_store_hooks_signing_floor_and_store_tip_sampling() -> eyre::Result<()> {
        // 1. `build_range`: tip passes signing floor after store commits -> stored proof stays, gossip empty.
        {
            let mut fx = SweepFixture::new()?;
            let (c, cached) = fx.seed_cached_run(2, 0, 2)?;
            let (gossip_tx, mut gossip_rx) = tokio::sync::mpsc::unbounded_channel();
            fx.service.gossip = gossip_tx;
            let block_tree = fx.service.block_tree.clone();
            let ran = Arc::new(AtomicBool::new(false));
            let ran_flag = Arc::clone(&ran);
            let _guard =
                crate::chunk_ingress_service::ingress_proofs::PostStoreSigningFloorHookGuard;
            crate::chunk_ingress_service::ingress_proofs::set_post_store_signing_floor_hook(
                move || {
                    advance_canonical_tip(&block_tree, 3);
                    ran_flag.store(true, Ordering::Release);
                },
            );
            let res = build_range(fx.build_request(c, &cached, 0, 2))?;
            assert!(ran.load(Ordering::Acquire));
            assert!(matches!(
                res.disposition,
                BuildDisposition::SkippedAnchorLag
            ));
            assert_eq!(
                fx.stored_local_anchors(cached.txid_set[0])?,
                vec![fx.anchor]
            );
            assert!(gossip_rx.try_recv().is_err());
        }

        // 2. `reanchor`: tip passes signing floor after replacement commits -> new proof stays, gossip empty.
        {
            let mut fx = SweepFixture::new()?;
            let (_, cached) = fx.seed_cached_run(2, 0, 2)?;
            let (indexed_hash, _, _) = fx.migrated_parent_under_tip(cached.txid_set[0], 2);
            let proof = fx.store_local_proof(&cached, 0, 2, fx.anchor)?;
            let (gossip_tx, mut gossip_rx) = tokio::sync::mpsc::unbounded_channel();
            fx.service.gossip = gossip_tx;
            let block_tree = fx.service.block_tree.clone();
            let ran = Arc::new(AtomicBool::new(false));
            let ran_flag = Arc::clone(&ran);
            let _guard =
                crate::chunk_ingress_service::ingress_proofs::PostStoreSigningFloorHookGuard;
            crate::chunk_ingress_service::ingress_proofs::set_post_store_signing_floor_hook(
                move || {
                    // Tip 6 accepts anchor height 5; two more blocks put the floor at 6.
                    advance_canonical_tip(&block_tree, 2);
                    ran_flag.store(true, Ordering::Release);
                },
            );
            let lagged = fx.reanchor(&proof);
            assert!(ran.load(Ordering::Acquire));
            assert!(matches!(
                lagged,
                Err(IngressProofGenerationError::MigratedAnchorTooOld {
                    anchor_height: 5,
                    min_anchor_height: 6,
                })
            ));
            assert_eq!(
                fx.stored_local_anchors(cached.txid_set[0])?,
                vec![indexed_hash]
            );
            assert!(gossip_rx.try_recv().is_err());
        }

        // 3. `build_range` store expiry uses the tip sampled inside the write transaction.
        {
            let fx = SweepFixture::new_with_anchor_window(10, 8, Some(1))?;
            let (c, cached) = fx.seed_cached_run(2, 0, 2)?;
            let mut hashes = vec![fx.anchor];
            for h in 1..=10 {
                hashes.push(fx.push_child((h == 10).then_some(cached.txid_set[0]), 2));
            }
            for h in 1..=5 {
                fx.index_block(hashes[h], h as u64);
            }
            let db = fx.service.db.clone();
            let block_tree = fx.service.block_tree.clone();
            let address = fx.service.config.irys_signer().address();
            let geometry = fx.service.config.data_tree_geometry();
            let old_anchor = hashes[2];
            let cached_copy = cached.clone();
            let _guard = crate::chunk_ingress_service::ingress_proofs::StoreTipSampleHookGuard;
            crate::chunk_ingress_service::ingress_proofs::set_store_tip_sample_hook(move || {
                let mut proof = IngressProof::default();
                proof.tx_id = cached_copy.txid_set[0];
                proof.data_root = cached_copy.data_root;
                proof.data_size = cached_copy.data_size;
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
                .expect("insert proof at height 2");
                advance_canonical_tip(&block_tree, 2);
            });
            let res = build_range(fx.build_request(c, &cached, 0, 2))?;
            assert!(matches!(
                res.disposition,
                BuildDisposition::Stored(StoreOutcome::Replaced)
            ));
            assert_eq!(
                fx.stored_local_anchors(cached.txid_set[0])?,
                vec![hashes[5]]
            );
        }
        Ok(())
    }
}
