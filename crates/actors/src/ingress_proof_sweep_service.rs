use crate::chunk_ingress_service::ingress_proofs::{
    IngressProofGenerationLease, IngressProofGenerationState, gossip_ingress_proof,
    reanchor_and_store_held_ingress_proof,
};
use crate::ingress_proof_coverage::{
    assigned_slot_ranges_to_prove, live_submit_module_intervals, live_submit_modules,
    resolve_live_canonical_submit_placements,
};
use crate::metrics::record_ingress_proof_sweep;
use irys_database::db::DatabaseProviderCacheExt as _;
use irys_database::db_cache::CachedIngressLeafKey;
use irys_database::metadata::MetadataKey;
use irys_database::tables::{
    CacheMetadata, CachedChunks, CachedChunksIndex, CachedDataRoots, CachedIngressLeaves,
};
use irys_database::{
    DatabaseProvider, StoreOutcome, get_cache_size, ingress_proofs_by_commitment_signer,
};
use irys_domain::{BlockTreeReadGuard, EpochSnapshot, StorageModule, StorageModulesReadGuard};
use irys_types::ingress::generate_ingress_proof_from_root;
use irys_types::v2::GossipBroadcastMessageV2;
use irys_types::{
    Config, DataCommitment, H256, IngressMerkleHasher, IngressMerkleLeaf, IngressProof,
    PartitionChunkOffset, TokioServiceHandle, Traced, TxChunkOffset, expected_chunk_byte_range,
    generate_ingress_data_hash, generate_ingress_leaf_from_data_hash,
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

struct PendingPlacements {
    data_commitment: DataCommitment,
    cached: irys_database::db_cache::CachedDataRoot,
    offset: usize,
    placements: BTreeSet<(u64, u32)>,
}

struct ActiveBuild {
    data_commitment: DataCommitment,
    resume_cursor: Option<DataCommitment>,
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
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ProcessResult {
    unattempted_runs: bool,
}

/// Maintains usable local ingress proofs for cached live Submit placements.
pub struct IngressProofSweepService {
    db: DatabaseProvider,
    block_tree: BlockTreeReadGuard,
    config: Config,
    gossip: UnboundedSender<Traced<GossipBroadcastMessageV2>>,
    modules: StorageModulesReadGuard,
    generation_state: IngressProofGenerationState,
    runtime: tokio::runtime::Handle,
    shutdown: Arc<AtomicBool>,
    cursor: Option<DataCommitment>,
    cursor_dirty: bool,
    pending_placements: Option<PendingPlacements>,
    active_build: Option<ActiveBuild>,
    last_tick: Instant,
}

impl IngressProofSweepService {
    pub fn spawn_service(
        db: DatabaseProvider,
        block_tree: BlockTreeReadGuard,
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
                config,
                gossip,
                modules,
                generation_state,
                runtime: task_runtime,
                shutdown: task_shutdown,
                cursor,
                cursor_dirty: false,
                pending_placements: None,
                active_build: None,
                last_tick: Instant::now(),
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
            self.pending_placements = None;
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
            match active.handle.await {
                Ok(Ok(result)) => {
                    stats.large_completed = 1;
                    stats.body_chunks += result.body_chunks;
                    classify_build_disposition(result.disposition, &mut stats);
                }
                Ok(Err(error)) => {
                    if self.shutdown.load(Ordering::Acquire) {
                        stats.large_aborted = 1;
                        self.cursor = active.resume_cursor;
                        self.cursor_dirty = true;
                    } else {
                        stats.failed = 1;
                        warn!(proof.data_commitment = ?active.data_commitment, ?error, "Large ingress-proof build failed");
                    }
                }
                Err(error) => {
                    if self.shutdown.load(Ordering::Acquire) {
                        stats.large_aborted = 1;
                        self.cursor = active.resume_cursor;
                        self.cursor_dirty = true;
                    } else {
                        stats.failed = 1;
                        warn!(proof.data_commitment = ?active.data_commitment, ?error, "Large ingress-proof worker stopped");
                    }
                }
            }
        }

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

        let mut signatures_left = MAX_INGRESS_PROOF_SWEEP_SIGNATURES_PER_TICK;
        let mut txids_left = MAX_INGRESS_PROOF_SWEEP_TXIDS_PER_TICK;
        let checks_left = MAX_INGRESS_PROOF_SWEEP_CHECKS_PER_TICK;
        let mut body_chunks_left = MAX_INGRESS_PROOF_SWEEP_BODY_CHUNKS_PER_TICK;
        let mut leaf_hashes_left = MAX_INGRESS_PROOF_SWEEP_LEAF_HASHES_PER_TICK;
        if let Some(mut pending) = self.pending_placements.take() {
            let end = pending
                .offset
                .saturating_add(txids_left)
                .min(pending.cached.txid_set.len());
            match self
                .resolve_placements(
                    pending.cached.txid_set[pending.offset..end].to_vec(),
                    pending.cached.data_size,
                    latest_hash,
                    latest_height,
                    Arc::clone(&snapshot),
                )
                .await
            {
                Ok(placements) => pending.placements.extend(placements),
                Err(error) => {
                    stats.failed += 1;
                    warn!(proof.data_commitment = ?pending.data_commitment, ?error, "Ingress-proof placement resolution failed");
                    self.advance_cursor(pending.data_commitment);
                    self.finish_tick(stats, cached_commitments, started).await;
                    return;
                }
            }
            pending.offset = end;
            if end < pending.cached.txid_set.len() {
                self.pending_placements = Some(pending);
                self.finish_tick(stats, cached_commitments, started).await;
                return;
            }
            stats.checked += 1;
            let commitment = pending.data_commitment;
            let placements = pending.placements.into_iter().collect::<Vec<_>>();
            let result = self
                .process_commitment(
                    commitment,
                    &pending.cached,
                    &placements,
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
            if result.unattempted_runs {
                self.finish_tick(stats, cached_commitments, started).await;
                return;
            }
            if self.cursor.is_some_and(|cursor| commitment <= cursor) {
                stats.wraps += 1;
            }
            self.advance_cursor(commitment);
            self.finish_tick(stats, cached_commitments, started).await;
            return;
        }

        if signatures_left == 0 || txids_left == 0 || checks_left == 0 {
            self.finish_tick(stats, cached_commitments, started).await;
            return;
        }
        let db = self.db.clone();
        let cursor = self.cursor;
        let page = match self
            .runtime
            .spawn_blocking(move || page_cached_roots(&db, cursor, checks_left))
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
        for (commitment, cached) in page.rows {
            if self.shutdown.load(Ordering::Acquire) || signatures_left == 0 || txids_left == 0 {
                break;
            }
            let take = txids_left.min(cached.txid_set.len());
            let placements = match self
                .resolve_placements(
                    cached.txid_set[..take].to_vec(),
                    cached.data_size,
                    latest_hash,
                    latest_height,
                    Arc::clone(&snapshot),
                )
                .await
            {
                Ok(placements) => placements,
                Err(error) => {
                    stats.checked += 1;
                    stats.failed += 1;
                    warn!(proof.data_commitment = ?commitment, ?error, "Ingress-proof placement resolution failed");
                    self.advance_cursor(commitment);
                    continue;
                }
            };
            txids_left -= take;
            if take < cached.txid_set.len() {
                self.pending_placements = Some(PendingPlacements {
                    data_commitment: commitment,
                    cached,
                    offset: take,
                    placements: placements.into_iter().collect(),
                });
                break;
            }
            stats.checked += 1;
            let result = self
                .process_commitment(
                    commitment,
                    &cached,
                    &placements,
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
            if result.unattempted_runs {
                break;
            }
            if self.cursor.is_some_and(|cursor| commitment <= cursor) {
                stats.wraps += 1;
            }
            self.advance_cursor(commitment);
        }
        self.finish_tick(stats, cached_commitments, started).await;
    }

    async fn resolve_placements(
        &self,
        txids: Vec<H256>,
        data_size: u64,
        latest_hash: H256,
        latest_height: u64,
        snapshot: Arc<EpochSnapshot>,
    ) -> eyre::Result<Vec<(u64, u32)>> {
        let config = self.config.clone();
        let block_tree = self.block_tree.clone();
        let db = self.db.clone();
        self.runtime
            .spawn_blocking(move || {
                resolve_live_canonical_submit_placements(
                    &txids,
                    data_size,
                    latest_hash,
                    latest_height,
                    &config,
                    &block_tree,
                    &db,
                    &snapshot,
                )
            })
            .await?
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the sweep passes one bounded tick context into each commitment"
    )]
    async fn process_commitment(
        &mut self,
        data_commitment: DataCommitment,
        cached: &irys_database::db_cache::CachedDataRoot,
        placements: &[(u64, u32)],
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
        let minimum = latest_height.saturating_sub(expiry);
        let db = self.db.clone();
        let block_tree = self.block_tree.clone();
        let own = match self
            .runtime
            .spawn_blocking(move || {
                classify_own_proofs(
                    &db,
                    &block_tree,
                    data_commitment,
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
                    unattempted_runs: self.shutdown.load(Ordering::Acquire),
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
                            unattempted_runs: true,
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
                            unattempted_runs: true,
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
                            unattempted_runs: true,
                        };
                    }
                    stats.failed += 1;
                    warn!(
                        ?data_commitment,
                        ?error,
                        "Failed to read cached ingress leaves"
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
            irys_database::MAX_STORED_INGRESS_PROOFS_PER_SIGNER,
        ));

        for (start, end) in runs {
            if self.shutdown.load(Ordering::Acquire) {
                return ProcessResult {
                    unattempted_runs: true,
                };
            }
            if *signatures_left == 0 {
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
                    && !(proof.chunk_start <= start && proof.chunk_end >= end)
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
                let block_tree = self.block_tree.clone();
                let db = self.db.clone();
                let config = self.config.clone();
                let proof = proof.clone();
                let gossip = self.gossip.clone();
                let generation_state = self.generation_state.clone();
                match self
                    .runtime
                    .spawn_blocking(move || {
                        reanchor_and_store_held_ingress_proof(
                            &block_tree,
                            &db,
                            &config,
                            &proof,
                            &gossip,
                            &generation_state,
                        )
                    })
                    .await
                {
                    Ok(Ok(Some((proof, outcome)))) => {
                        *signatures_left -= 1;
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
                    Ok(Err(crate::chunk_ingress_service::ingress_proofs::IngressProofGenerationError::NodeNotStaked)) => {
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
                .try_acquire(data_commitment, start, end)
            else {
                stats.lease_deferred += 1;
                continue;
            };
            let build = BuildRequest {
                db: self.db.clone(),
                block_tree: self.block_tree.clone(),
                config: self.config.clone(),
                gossip: self.gossip.clone(),
                modules: modules.clone(),
                placements: placements.to_vec(),
                data_commitment,
                data_tree_root: cached.data_tree_root,
                data_size: cached.data_size,
                chunk_start: start,
                chunk_end: end,
                shutdown: Arc::clone(&self.shutdown),
                remaining: Arc::new(AtomicU64::new(u64::from(end - start))),
                lease: Some(lease),
                #[cfg(test)]
                batch_observer: None,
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
                    BuildDisposition::SkippedFresh => stats.skipped += 1,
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

    fn advance_cursor(&mut self, commitment: DataCommitment) {
        if self.cursor == Some(commitment) {
            return;
        }
        self.cursor = Some(commitment);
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
                        tx.put::<CacheMetadata>(
                            MetadataKey::IngressProofSweepCursor,
                            cursor.0.0.to_vec(),
                        )?;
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

struct CachedPage {
    rows: Vec<(DataCommitment, irys_database::db_cache::CachedDataRoot)>,
}

#[derive(Default)]
struct OwnProofs {
    fresh: Vec<IngressProof>,
    live_stale: Vec<IngressProof>,
    dead: Vec<IngressProof>,
}

fn classify_own_proofs(
    db: &DatabaseProvider,
    block_tree: &BlockTreeReadGuard,
    data_commitment: DataCommitment,
    local_address: irys_types::IrysAddress,
    minimum: u64,
    latest_height: u64,
    margin: u64,
) -> eyre::Result<OwnProofs> {
    let proofs = db.view_cache_eyre(|tx| {
        ingress_proofs_by_commitment_signer(tx, data_commitment, local_address)
    })?;
    let mut classified = OwnProofs::default();
    for compact in proofs {
        match crate::anchor_validation::get_anchor_height(
            block_tree,
            db,
            compact.proof.anchor,
            true,
        )? {
            Some(height) if height >= minimum && latest_height <= height.saturating_add(margin) => {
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

fn read_cursor(db: &DatabaseProvider) -> eyre::Result<Option<DataCommitment>> {
    db.view_cache_eyre(|tx| {
        let Some(bytes) = tx.get::<CacheMetadata>(MetadataKey::IngressProofSweepCursor)? else {
            return Ok(None);
        };
        let Ok(bytes) = <[u8; 32]>::try_from(bytes.as_slice()) else {
            return Ok(None);
        };
        Ok(Some(DataCommitment(H256(bytes))))
    })
}

fn shutdown_requested(
    shutdown: &AtomicBool,
    shutdown_watch: &tokio::sync::watch::Receiver<bool>,
) -> bool {
    shutdown.load(Ordering::Acquire) || *shutdown_watch.borrow()
}

fn page_cached_roots(
    db: &DatabaseProvider,
    previous: Option<DataCommitment>,
    limit: usize,
) -> eyre::Result<CachedPage> {
    db.view_cache_eyre(|tx| {
        let mut cursor = tx.cursor_read::<CachedDataRoots>()?;
        let mut walker = cursor.walk(previous)?;
        let mut rows = Vec::new();
        let mut wrapped = false;
        loop {
            while let Some((key, value)) = walker.next().transpose()? {
                if previous == Some(key) && !wrapped {
                    continue;
                }
                if wrapped && previous.is_some_and(|previous| key > previous) {
                    break;
                }
                rows.push((key, value));
                if rows.len() >= limit {
                    break;
                }
            }
            if rows.len() >= limit || wrapped || previous.is_none() {
                break;
            }
            wrapped = true;
            walker = cursor.walk(None)?;
        }
        Ok(CachedPage { rows })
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
        let key = CachedIngressLeafKey {
            data_commitment,
            address,
        };
        let mut cursor = tx.cursor_dup_read::<CachedIngressLeaves>()?;
        let mut walker = cursor.walk_dup(Some(key), None)?;
        let mut runs = Vec::new();
        let mut start = None;
        let mut previous = None;
        while let Some((walked, leaf)) = walker.next().transpose()? {
            if shutdown.load(Ordering::Acquire) {
                eyre::bail!("ingress-proof scan interrupted by shutdown");
            }
            if walked != key || u32::from(leaf.tx_offset) >= chunk_count {
                break;
            }
            let offset = u32::from(leaf.tx_offset);
            if previous.is_some_and(|previous| offset != previous + 1) {
                runs.push((
                    start.take().expect("run has a start"),
                    previous.unwrap() + 1,
                ));
            }
            start.get_or_insert(offset);
            previous = Some(offset);
        }
        if let (Some(start), Some(end)) = (start, previous) {
            runs.push((start, end + 1));
        }
        Ok(runs)
    })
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
    config: Config,
    gossip: UnboundedSender<Traced<GossipBroadcastMessageV2>>,
    modules: Vec<Arc<StorageModule>>,
    placements: Vec<(u64, u32)>,
    data_commitment: DataCommitment,
    data_tree_root: irys_types::DataTreeRoot,
    data_size: u64,
    chunk_start: u32,
    chunk_end: u32,
    shutdown: Arc<AtomicBool>,
    remaining: Arc<AtomicU64>,
    lease: Option<IngressProofGenerationLease>,
    #[cfg(test)]
    batch_observer: Option<Arc<dyn Fn(u32, u32) + Send + Sync>>,
}

fn build_range(mut request: BuildRequest) -> eyre::Result<BuildResult> {
    let _lease = request
        .lease
        .take()
        .expect("build owns its generation lease");
    if fresh_covering_proof(&request)? {
        return Ok(BuildResult {
            disposition: BuildDisposition::SkippedFresh,
            body_chunks: 0,
        });
    }
    let mut hasher = IngressMerkleHasher::new();
    let mut body_chunks = 0_u64;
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
            let mut leaves = load_cached_leaf_batch(&request, batch_start, batch_end)?;
            fill_module_leaf_batch(
                &request,
                batch_start,
                batch_end,
                &mut leaves,
                &mut body_chunks,
            )?;
            for offset in batch_start..batch_end {
                let leaf = leaves
                    .remove(&offset)
                    .ok_or_else(|| eyre::eyre!("missing held ingress leaf at offset {offset}"))?;
                hasher.push(leaf)?;
            }
            request
                .remaining
                .store(u64::from(request.chunk_end - batch_end), Ordering::Release);
            Ok(())
        },
    )?;
    if request.shutdown.load(Ordering::Acquire) {
        eyre::bail!("ingress-proof build interrupted by shutdown");
    }
    let root = H256(hasher.finish()?.id);
    let signer = request.config.irys_signer();
    eyre::ensure!(
        request
            .block_tree
            .read()
            .canonical_epoch_snapshot()
            .is_staked(signer.address()),
        "local signer is no longer staked"
    );
    let (anchor, height) = {
        let tree = request.block_tree.read();
        let latest = tree.get_latest_canonical_entry();
        (latest.block_hash(), latest.height())
    };
    let proof = generate_ingress_proof_from_root(
        &signer,
        request.data_tree_root,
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
    let outcome = request.db.update_cache_eyre(|tx| {
        irys_database::store_ingress_proof_checked(
            tx,
            &proof,
            &signer,
            &request.config.data_tree_geometry(),
            Some(height),
            height.saturating_sub(expiry),
            expiry / 2,
            |stored_anchor| {
                crate::anchor_validation::get_anchor_height(
                    &request.block_tree,
                    &request.db,
                    stored_anchor,
                    true,
                )
            },
        )
    })?;
    if matches!(outcome, StoreOutcome::Stored | StoreOutcome::Replaced) {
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
    let signer = request.config.irys_signer();
    let proofs = request.db.view_cache_eyre(|tx| {
        ingress_proofs_by_commitment_signer(tx, request.data_commitment, signer.address())
    })?;
    let latest = request
        .block_tree
        .read()
        .get_latest_canonical_entry()
        .height();
    let expiry = u64::from(
        request
            .config
            .consensus
            .mempool
            .ingress_proof_anchor_expiry_depth,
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
                height >= latest.saturating_sub(expiry)
                    && latest <= height.saturating_add(expiry / 2)
            }) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn load_cached_leaf_batch(
    request: &BuildRequest,
    start: u32,
    end: u32,
) -> eyre::Result<BTreeMap<u32, IngressMerkleLeaf>> {
    request.db.view_cache_eyre(|tx| {
        let key = CachedIngressLeafKey {
            data_commitment: request.data_commitment,
            address: request.config.irys_signer().address(),
        };
        let mut cursor = tx.cursor_dup_read::<CachedIngressLeaves>()?;
        let mut walker = cursor.walk_dup(Some(key), Some(start))?;
        let mut leaves = BTreeMap::new();
        while let Some((walked, cached)) = walker.next().transpose()? {
            let offset = u32::from(cached.tx_offset);
            if walked != key || offset >= end {
                break;
            }
            let (_, max) = expected_chunk_byte_range(
                TxChunkOffset::from(offset),
                request.data_size,
                request.config.consensus.chunk_size,
            )?;
            leaves.insert(
                offset,
                generate_ingress_leaf_from_data_hash(cached.ingress_data_hash, max)?,
            );
        }
        Ok(leaves)
    })
}

fn fill_module_leaf_batch(
    request: &BuildRequest,
    start: u32,
    end: u32,
    leaves: &mut BTreeMap<u32, IngressMerkleLeaf>,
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
                        if !leaves.contains_key(&tx_offset) {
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
                        if leaves.contains_key(&tx_offset) {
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
                        let (_, max) = expected_chunk_byte_range(
                            body.tx_offset,
                            request.data_size,
                            request.config.consensus.chunk_size,
                        )?;
                        leaves.insert(
                            tx_offset,
                            generate_ingress_leaf_from_data_hash(
                                generate_ingress_data_hash(
                                    &body.bytes.0,
                                    request.config.irys_signer().address(),
                                ),
                                max,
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
        BuildDisposition::SkippedFresh => stats.skipped += 1,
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
    use irys_domain::{BlockTree, StakeEntry, StorageModuleInfo};
    use irys_testing_utils::{IrysBlockHeaderTestExt as _, TempDirBuilder, new_mock_signed_header};
    use irys_types::{
        Base64, CommitmentStatus, DataTransactionHeader, DataTransactionHeaderV1,
        DataTransactionHeaderV1WithMetadata, DataTransactionLedger, DataTransactionMetadata,
        DataTreeRoot, LedgerChunkOffset, LedgerChunkRange, NodeConfig, UnixTimestamp,
        UnpackedChunk, partition::PartitionAssignment, partition_chunk_offset_ie,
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
                .ingress_proof_anchor_expiry_depth = 8;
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
                config,
                gossip,
                modules,
                generation_state: IngressProofGenerationState::default(),
                runtime: tokio::runtime::Handle::current(),
                shutdown: Arc::new(AtomicBool::new(false)),
                cursor: None,
                cursor_dirty: false,
                pending_placements: None,
                active_build: None,
                last_tick: Instant::now(),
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
            let data_tree_root = DataTreeRoot(H256::random());
            let data_commitment = irys_types::data_tree::data_commitment(
                &self.service.config.data_tree_geometry(),
                data_tree_root,
                data_size,
            );
            let cached = irys_database::db_cache::CachedDataRoot {
                data_size,
                txid_set: Vec::new(),
                block_set: vec![self.anchor],
                expiry_height: None,
                cached_at: UnixTimestamp::now()?,
                data_tree_root,
            };
            let address = self.service.config.irys_signer().address();
            self.service.db.update_cache_eyre(|tx| {
                tx.put::<CachedDataRoots>(data_commitment, cached.clone())?;
                for offset in start..end {
                    irys_database::store_ingress_data_hash(
                        tx,
                        data_commitment,
                        address,
                        TxChunkOffset::from(offset),
                        generate_ingress_data_hash(
                            [u8::try_from(offset).unwrap_or(0); 32],
                            address,
                        ),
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
                    irys_database::store_ingress_data_hash(
                        tx,
                        data_commitment,
                        address,
                        TxChunkOffset::from(offset),
                        generate_ingress_data_hash(
                            [u8::try_from(offset).unwrap_or(0); 32],
                            address,
                        ),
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
            proof.data_tree_root = cached.data_tree_root;
            proof.data_size = cached.data_size;
            proof.chunk_start = chunk_start;
            proof.chunk_end = chunk_end;
            proof.proof = H256::random();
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
            BuildRequest {
                db: self.service.db.clone(),
                block_tree: self.service.block_tree.clone(),
                config: self.service.config.clone(),
                gossip: self.service.gossip.clone(),
                modules: Vec::new(),
                placements: Vec::new(),
                data_commitment,
                data_tree_root: cached.data_tree_root,
                data_size: cached.data_size,
                chunk_start,
                chunk_end,
                shutdown: Arc::clone(&self.service.shutdown),
                remaining: Arc::new(AtomicU64::new(u64::from(chunk_end - chunk_start))),
                lease: self.service.generation_state.try_acquire(
                    data_commitment,
                    chunk_start,
                    chunk_end,
                ),
                batch_observer: None,
            }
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
            let data_tree_root = DataTreeRoot(H256::random());
            let tx_header = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
                tx: DataTransactionHeaderV1 {
                    data_tree_root,
                    data_size,
                    ..Default::default()
                },
                metadata: DataTransactionMetadata::new(),
            });
            let data_commitment =
                tx_header.data_commitment(&self.service.config.data_tree_geometry());
            let (_, tx_paths) =
                DataTransactionLedger::merklize_tx_root(std::slice::from_ref(&tx_header));
            let chunks = vec![vec![9_u8; 32], vec![9_u8; 31]];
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
                    data_tree_root,
                    data_size,
                    data_path: Base64(vec![u8::try_from(id)? + 1]),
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
                txid_set: Vec::new(),
                block_set: vec![self.anchor],
                expiry_height: None,
                cached_at: UnixTimestamp::now()?,
                data_tree_root,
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
                tx.put::<CachedDataRoots>(*key, Default::default())?;
            }
            Ok(())
        })
        .expect("seed cached roots");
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
        assert_eq!(fixture.service.cursor, Some(keys[255]));
        fixture.service.tick().await;
        assert_eq!(fixture.service.cursor, Some(keys[211]));
        assert_eq!(read_cursor(&fixture.service.db)?, Some(keys[211]));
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
            data_tree_root: DataTreeRoot(H256::random()),
        };
        fixture.service.db.update_cache_eyre(|tx| {
            tx.put::<CachedDataRoots>(commitment, cached)?;
            Ok(())
        })?;
        assert_eq!(fixture.service.cursor, None);
        fixture.service.tick().await;
        assert_eq!(fixture.service.cursor, None);
        assert_eq!(
            fixture
                .service
                .pending_placements
                .as_ref()
                .expect("txids remain")
                .offset,
            512
        );
        fixture.service.tick().await;
        assert_eq!(fixture.service.cursor, Some(commitment));
        assert!(fixture.service.pending_placements.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn process_commitment_replaces_a_partially_overlapping_dead_proof() -> eyre::Result<()> {
        let mut fixture = SweepFixture::new()?;
        let (commitment, cached) = fixture.seed_cached_run(8, 2, 8)?;
        fixture.store_local_proof(&cached, 0, 6, H256::random())?;
        let mut signatures = 4;
        let mut bodies = MAX_INGRESS_PROOF_SWEEP_BODY_CHUNKS_PER_TICK;
        let mut leaves = MAX_INGRESS_PROOF_SWEEP_LEAF_HASHES_PER_TICK;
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
                &mut signatures,
                &mut bodies,
                &mut leaves,
                &mut stats,
            )
            .await;

        assert!(!result.unattempted_runs);
        assert_eq!(stats.stored, 1);
        let ranges = fixture.service.db.view_cache_eyre(|tx| {
            Ok(ingress_proofs_by_commitment_signer(
                tx,
                commitment,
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
        let mut signatures = 4;
        let mut bodies = MAX_INGRESS_PROOF_SWEEP_BODY_CHUNKS_PER_TICK;
        let mut leaves = 7;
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
                &mut signatures,
                &mut bodies,
                &mut leaves,
                &mut stats,
            )
            .await;

        assert!(result.unattempted_runs);
        assert!(fixture.service.active_build.is_none());
        assert_eq!(signatures, 4);
        assert_eq!(stats.large_started, 0);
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
            data_commitment: DataCommitment(H256::repeat_byte(0xaa)),
            resume_cursor: None,
            remaining: Arc::new(AtomicU64::new(1)),
            handle: tokio::task::spawn_blocking(move || {
                release_rx.recv().expect("test releases active build");
                Ok(BuildResult {
                    disposition: BuildDisposition::SkippedFresh,
                    body_chunks: 0,
                })
            }),
        });
        let mut signatures = 4;
        let mut bodies = MAX_INGRESS_PROOF_SWEEP_BODY_CHUNKS_PER_TICK;
        let mut leaves = MAX_INGRESS_PROOF_SWEEP_LEAF_HASHES_PER_TICK;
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
                &mut signatures,
                &mut bodies,
                &mut leaves,
                &mut stats,
            )
            .await;

        assert!(!result.unattempted_runs);
        assert_eq!(stats.skipped, 1);
        assert_eq!(signatures, 4);
        let active = fixture.service.active_build.take().expect("active build");
        release_tx.send(()).expect("active build remains alive");
        active.handle.await??;
        Ok(())
    }

    #[tokio::test]
    async fn starting_a_large_build_continues_with_later_runs() -> eyre::Result<()> {
        let mut fixture = SweepFixture::new_with_partition_chunks(20_000)?;
        let previous = DataCommitment(H256::repeat_byte(0x01));
        fixture.service.cursor = Some(previous);
        let large_end = MAX_INGRESS_PROOF_SWEEP_LEAF_HASHES_PER_TICK + 1;
        let small_start = large_end + 1;
        let chunk_count = small_start + 1;
        let mut offsets = (0..large_end).collect::<Vec<_>>();
        offsets.push(small_start);
        let (commitment, cached) = fixture.seed_cached_offsets(chunk_count, &offsets)?;
        let mut signatures = 4;
        let mut bodies = MAX_INGRESS_PROOF_SWEEP_BODY_CHUNKS_PER_TICK;
        let mut leaves = MAX_INGRESS_PROOF_SWEEP_LEAF_HASHES_PER_TICK;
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
                &mut signatures,
                &mut bodies,
                &mut leaves,
                &mut stats,
            )
            .await;

        assert!(!result.unattempted_runs);
        fixture.service.advance_cursor(commitment);
        assert_eq!(fixture.service.cursor, Some(commitment));
        assert_eq!(stats.large_started, 1);
        let ranges = fixture.service.db.view_cache_eyre(|tx| {
            Ok(ingress_proofs_by_commitment_signer(
                tx,
                commitment,
                fixture.service.config.irys_signer().address(),
            )?
            .into_iter()
            .map(|compact| (compact.proof.chunk_start, compact.proof.chunk_end))
            .collect::<Vec<_>>())
        })?;
        assert!(ranges.contains(&(small_start, chunk_count)));
        let active = fixture.service.active_build.take().expect("large build");
        assert_eq!(active.resume_cursor, Some(previous));
        active.handle.await??;
        Ok(())
    }

    #[tokio::test]
    async fn capacity_excludes_a_leaf_only_range() -> eyre::Result<()> {
        let mut fixture = SweepFixture::new()?;
        let (commitment, cached) = fixture.seed_cached_run(2, 0, 2)?;
        let mut signatures = 4;
        let mut bodies = MAX_INGRESS_PROOF_SWEEP_BODY_CHUNKS_PER_TICK;
        let mut leaves = MAX_INGRESS_PROOF_SWEEP_LEAF_HASHES_PER_TICK;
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
                &mut signatures,
                &mut bodies,
                &mut leaves,
                &mut stats,
            )
            .await;

        assert!(!result.unattempted_runs);
        assert_eq!(signatures, 4);
        assert_eq!(stats.stored + stats.reanchored, 0);
        assert!(fixture.service.db.view_cache_eyre(|tx| {
            Ok(ingress_proofs_by_commitment_signer(
                tx,
                commitment,
                fixture.service.config.irys_signer().address(),
            )?
            .is_empty())
        })?);
        Ok(())
    }

    #[tokio::test]
    async fn fresh_full_proof_skips_range_scans() -> eyre::Result<()> {
        let mut fixture = SweepFixture::new()?;
        let (commitment, cached) = fixture.seed_cached_run(2, 0, 2)?;
        fixture.store_local_proof(&cached, 0, 2, fixture.anchor)?;
        fixture.service.shutdown.store(true, Ordering::Release);
        let mut signatures = 4;
        let mut bodies = MAX_INGRESS_PROOF_SWEEP_BODY_CHUNKS_PER_TICK;
        let mut leaves = MAX_INGRESS_PROOF_SWEEP_LEAF_HASHES_PER_TICK;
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
                &mut signatures,
                &mut bodies,
                &mut leaves,
                &mut stats,
            )
            .await;

        assert!(!result.unattempted_runs);
        assert_eq!(stats.skipped, 1);
        assert_eq!(signatures, 4);
        Ok(())
    }

    #[tokio::test]
    async fn lease_contention_does_not_pin_the_commitment() -> eyre::Result<()> {
        let mut fixture = SweepFixture::new()?;
        let (commitment, cached) = fixture.seed_cached_run(2, 0, 2)?;
        let lease = fixture
            .service
            .generation_state
            .try_acquire(commitment, 0, 2)
            .expect("test owns the range");
        let mut signatures = 4;
        let mut bodies = MAX_INGRESS_PROOF_SWEEP_BODY_CHUNKS_PER_TICK;
        let mut leaves = MAX_INGRESS_PROOF_SWEEP_LEAF_HASHES_PER_TICK;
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
                &mut signatures,
                &mut bodies,
                &mut leaves,
                &mut stats,
            )
            .await;

        assert!(!result.unattempted_runs);
        assert_eq!(stats.lease_deferred, 1);
        assert_eq!(signatures, 4);
        drop(lease);
        Ok(())
    }

    #[tokio::test]
    async fn wider_held_run_replaces_a_stale_narrow_proof() -> eyre::Result<()> {
        let mut fixture = SweepFixture::new()?;
        let (commitment, cached) = fixture.seed_cached_run(2, 0, 2)?;
        fixture.store_local_proof(&cached, 0, 1, fixture.anchor)?;
        let mut signatures = 4;
        let mut bodies = MAX_INGRESS_PROOF_SWEEP_BODY_CHUNKS_PER_TICK;
        let mut leaves = MAX_INGRESS_PROOF_SWEEP_LEAF_HASHES_PER_TICK;
        let mut stats = SweepStats::default();

        let result = fixture
            .service
            .process_commitment(
                commitment,
                &cached,
                &[(0, 2)],
                5,
                UnixTimestamp::from_secs(0),
                &fixture.snapshot,
                false,
                &mut signatures,
                &mut bodies,
                &mut leaves,
                &mut stats,
            )
            .await;

        assert!(!result.unattempted_runs);
        assert_eq!(stats.stored, 1);
        let ranges = fixture.service.db.view_cache_eyre(|tx| {
            Ok(ingress_proofs_by_commitment_signer(
                tx,
                commitment,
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
    async fn final_run_exhausting_signature_budget_does_not_hold_cursor() -> eyre::Result<()> {
        let mut fixture = SweepFixture::new()?;
        let (commitment, cached) = fixture.seed_cached_run(2, 0, 2)?;
        let mut signatures = 1;
        let mut bodies = MAX_INGRESS_PROOF_SWEEP_BODY_CHUNKS_PER_TICK;
        let mut leaves = MAX_INGRESS_PROOF_SWEEP_LEAF_HASHES_PER_TICK;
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
                &mut signatures,
                &mut bodies,
                &mut leaves,
                &mut stats,
            )
            .await;
        assert_eq!(signatures, 0);
        assert!(!result.unattempted_runs);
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
        let mut signatures = 1;
        let mut bodies = MAX_INGRESS_PROOF_SWEEP_BODY_CHUNKS_PER_TICK;
        let mut leaves = MAX_INGRESS_PROOF_SWEEP_LEAF_HASHES_PER_TICK;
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
                &mut signatures,
                &mut bodies,
                &mut leaves,
                &mut stats,
            )
            .await;

        assert!(result.unattempted_runs);
        let ranges = fixture.service.db.view_cache_eyre(|tx| {
            Ok(
                ingress_proofs_by_commitment_signer(tx, commitment, local_address)?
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
        let mut signatures = 4;
        let mut bodies = MAX_INGRESS_PROOF_SWEEP_BODY_CHUNKS_PER_TICK;
        let mut leaves = MAX_INGRESS_PROOF_SWEEP_LEAF_HASHES_PER_TICK;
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
                &mut signatures,
                &mut bodies,
                &mut leaves,
                &mut stats,
            )
            .await;
        assert!(!result.unattempted_runs);
        assert_eq!(stats.stored, 1);
        assert_eq!(stats.body_chunks, 2);
        let proof = fixture.service.db.view_cache_eyre(|tx| {
            Ok(ingress_proofs_by_commitment_signer(
                tx,
                commitment,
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
                fixture.service.config.consensus.chunk_size,
            )?,
            fixture.service.config.irys_signer().address(),
        );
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
            let mut signatures = 4;
            let mut bodies = MAX_INGRESS_PROOF_SWEEP_BODY_CHUNKS_PER_TICK;
            let mut leaves = MAX_INGRESS_PROOF_SWEEP_LEAF_HASHES_PER_TICK;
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
                    &mut signatures,
                    &mut bodies,
                    &mut leaves,
                    &mut stats,
                )
                .await;
            let count = fixture.service.db.view_cache_eyre(|tx| {
                Ok(ingress_proofs_by_commitment_signer(
                    tx,
                    commitment,
                    fixture.service.config.irys_signer().address(),
                )?
                .len())
            })?;
            assert_eq!(u64::try_from(count)?, expected_total);
        }
        let ranges = fixture.service.db.view_cache_eyre(|tx| {
            Ok(ingress_proofs_by_commitment_signer(
                tx,
                commitment,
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
            let mut signatures = 4;
            let mut bodies = MAX_INGRESS_PROOF_SWEEP_BODY_CHUNKS_PER_TICK;
            let mut leaves = MAX_INGRESS_PROOF_SWEEP_LEAF_HASHES_PER_TICK;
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
                    &mut signatures,
                    &mut bodies,
                    &mut leaves,
                    &mut stats,
                )
                .await;
        }
        let proofs = fixture.service.db.view_cache_eyre(|tx| {
            ingress_proofs_by_commitment_signer(
                tx,
                commitment,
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
                .is_generating(commitment, 0, 2)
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
    async fn shutdown_rewinds_only_an_incomplete_active_build() -> eyre::Result<()> {
        let mut completed = SweepFixture::new()?;
        let previous = DataCommitment(H256::repeat_byte(1));
        let current = DataCommitment(H256::repeat_byte(2));
        completed.service.cursor = Some(current);
        completed.service.active_build = Some(ActiveBuild {
            data_commitment: current,
            resume_cursor: Some(previous),
            remaining: Arc::new(AtomicU64::new(0)),
            handle: tokio::task::spawn_blocking(|| {
                Ok(BuildResult {
                    disposition: BuildDisposition::SkippedFresh,
                    body_chunks: 0,
                })
            }),
        });
        completed.service.finish_shutdown().await;
        assert_eq!(completed.service.cursor, Some(current));

        let mut interrupted = SweepFixture::new()?;
        interrupted.service.cursor = Some(current);
        interrupted.service.active_build = Some(ActiveBuild {
            data_commitment: current,
            resume_cursor: Some(previous),
            remaining: Arc::new(AtomicU64::new(1)),
            handle: tokio::task::spawn_blocking(|| eyre::bail!("interrupted")),
        });
        interrupted.service.finish_shutdown().await;
        assert_eq!(interrupted.service.cursor, Some(previous));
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
    async fn tick_rewinds_a_shutdown_aborted_active_build() -> eyre::Result<()> {
        let mut fixture = SweepFixture::new()?;
        let previous = DataCommitment(H256::repeat_byte(1));
        let current = DataCommitment(H256::repeat_byte(2));
        fixture.service.cursor = Some(current);
        fixture.service.active_build = Some(ActiveBuild {
            data_commitment: current,
            resume_cursor: Some(previous),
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
        assert_eq!(fixture.service.cursor, Some(previous));
        assert_eq!(read_cursor(&fixture.service.db)?, Some(previous));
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
        let mut signatures = 4;
        let mut bodies = MAX_INGRESS_PROOF_SWEEP_BODY_CHUNKS_PER_TICK;
        let mut leaves = MAX_INGRESS_PROOF_SWEEP_LEAF_HASHES_PER_TICK;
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
                &mut signatures,
                &mut bodies,
                &mut leaves,
                &mut stats,
            )
            .await;

        assert!(result.unattempted_runs);
        assert_eq!(stats.failed, 0);
        Ok(())
    }

    #[tokio::test]
    async fn inline_build_shutdown_error_holds_the_commitment() -> eyre::Result<()> {
        let mut fixture = SweepFixture::new_with_partition_chunks(1024)?;
        let chunk_count = 1024;
        let (commitment, cached) = fixture.seed_cached_run(chunk_count, 0, chunk_count)?;
        let shutdown = Arc::clone(&fixture.service.shutdown);
        let generation_state = fixture.service.generation_state.clone();
        let mut signatures = 4;
        let mut bodies = MAX_INGRESS_PROOF_SWEEP_BODY_CHUNKS_PER_TICK;
        let mut leaves = MAX_INGRESS_PROOF_SWEEP_LEAF_HASHES_PER_TICK;
        let mut stats = SweepStats::default();
        let placements = [(0, chunk_count)];
        let process = fixture.service.process_commitment(
            commitment,
            &cached,
            &placements,
            0,
            UnixTimestamp::from_secs(0),
            &fixture.snapshot,
            false,
            &mut signatures,
            &mut bodies,
            &mut leaves,
            &mut stats,
        );
        let interrupt = async move {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            while !generation_state.is_generating(commitment, 0, chunk_count) {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "the inline build never took its lease"
                );
                tokio::task::yield_now().await;
            }
            shutdown.store(true, Ordering::Release);
        };

        let (result, ()) = tokio::join!(process, interrupt);

        assert!(result.unattempted_runs);
        assert_eq!(stats.failed, 0);
        assert_eq!(signatures, 4);
        Ok(())
    }

    #[test]
    fn reanchor_and_store_held_proof_uses_the_latest_canonical_anchor() -> eyre::Result<()> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let fixture = runtime.block_on(async { SweepFixture::new() })?;
        let (_commitment, cached) = fixture.seed_cached_run(2, 0, 2)?;
        let proof = fixture.store_local_proof(&cached, 0, 2, H256::random())?;
        let refreshed = reanchor_and_store_held_ingress_proof(
            &fixture.service.block_tree,
            &fixture.service.db,
            &fixture.service.config,
            &proof,
            &fixture.service.gossip,
            &fixture.service.generation_state,
        )?
        .expect("dead proof is reanchored")
        .0;
        assert_eq!(refreshed.anchor, fixture.anchor);
        assert_eq!((refreshed.chunk_start, refreshed.chunk_end), (0, 2));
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

        let at_margin = classify_own_proofs(
            &fixture.service.db,
            &fixture.service.block_tree,
            commitment,
            address,
            0,
            4,
            4,
        )?;
        assert_eq!(at_margin.fresh.len(), 1);
        assert!(at_margin.live_stale.is_empty());

        let after_margin = classify_own_proofs(
            &fixture.service.db,
            &fixture.service.block_tree,
            commitment,
            address,
            0,
            5,
            4,
        )?;
        assert!(after_margin.fresh.is_empty());
        assert_eq!(after_margin.live_stale.len(), 1);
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
        let cursor = DataCommitment(H256::repeat_byte(9));
        {
            let db =
                DatabaseProvider::for_testing(temp.path(), &cache_path).expect("open database");
            db.update_cache_eyre(|tx| {
                tx.put::<CacheMetadata>(MetadataKey::IngressProofSweepCursor, cursor.0.0.to_vec())?;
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

        let page = page_cached_roots(&db, Some(keys[1]), 256).expect("page roots");
        assert_eq!(
            page.rows
                .into_iter()
                .map(|(key, _)| key)
                .collect::<Vec<_>>(),
            vec![keys[2], keys[0], keys[1]]
        );

        let (single_db, _single_temp) = test_db();
        seed_roots(&single_db, &keys[..1]);
        let page = page_cached_roots(&single_db, Some(keys[0]), 256).expect("page one root");
        assert_eq!(page.rows.len(), 1);
        assert_eq!(page.rows[0].0, keys[0]);
    }

    #[test]
    fn cursor_finds_a_key_inserted_behind_it_within_one_pass() {
        let (db, _temp) = test_db();
        let low = DataCommitment(H256::repeat_byte(1));
        let cursor = DataCommitment(H256::repeat_byte(5));
        let high = DataCommitment(H256::repeat_byte(9));
        seed_roots(&db, &[cursor, high]);
        seed_roots(&db, &[low]);
        let page = page_cached_roots(&db, Some(cursor), 256).expect("page roots");
        assert_eq!(
            page.rows
                .into_iter()
                .map(|(key, _)| key)
                .collect::<Vec<_>>(),
            vec![high, low, cursor]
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
        let state = fixture.service.generation_state.clone();
        let worker_state = state.clone();
        let shutdown = Arc::clone(&fixture.service.shutdown);
        let observer_shutdown = Arc::clone(&shutdown);
        let batches = Arc::new(AtomicU64::new(0));
        let observer_batches = Arc::clone(&batches);
        let mut request = fixture.build_request(commitment, &cached, 0, chunk_end);
        request.batch_observer = Some(Arc::new(move |_, _| {
            assert!(worker_state.is_generating(commitment, 0, chunk_end));
            if observer_batches.fetch_add(1, Ordering::SeqCst) == 1 {
                observer_shutdown.store(true, Ordering::Release);
            }
        }));
        let result = tokio::task::spawn_blocking(move || build_range(request))
            .await
            .expect("large build worker joins");
        assert!(result.is_err());
        assert_eq!(batches.load(Ordering::SeqCst), 2);
        assert!(!state.is_generating(commitment, 0, chunk_end));
        Ok(())
    }
}
