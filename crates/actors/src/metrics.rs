use opentelemetry::KeyValue;

irys_utils::define_metrics! {
    meter: "irys-actors";

    counter BLOCKS_PRODUCED("irys.block_producer.blocks_produced_total", "Total blocks produced");
    counter BLOCK_PRODUCER_RETRIES("irys.block_producer.retry_attempts_total", "Block production retry attempts");
    counter BLOCK_PRODUCER_REBUILDS("irys.block_producer.rebuilds_total", "Block production rebuilds due to parent changes");
    counter BLOCK_PRODUCER_DROPPED("irys.block_producer.dropped_total", "Block production attempts dropped after an error; the service keeps running (labelled by reason)");
    counter REORGS("irys.block_tree.reorgs_total", "Chain reorganization events");
    gauge REORG_DEPTH("irys.block_tree.latest_reorg_depth", "Depth of the most recent reorg (blocks discarded from the canonical chain). Mirrors Reth's reth_blockchain_tree_latest_reorg_depth for side-by-side comparison.");
    gauge CANONICAL_TIP_HEIGHT("irys.block_tree.canonical_tip_height", "Height of the canonical chain tip");
    gauge BLOCK_TREE_LAST_REORG_AT_MS("irys.block_tree.last_reorg_at_ms", "Unix ms of most recent reorg observed by block-tree service");
    gauge BLOCK_TREE_LAST_BLOCK_AT_MS("irys.block_tree.last_block_at_ms", "Unix ms of most recent canonical advance observed by block-tree service");
    gauge VDF_PENDING("irys.validation.vdf_pending", "Pending VDF validation tasks (labelled by priority class)");
    gauge CONCURRENT_ACTIVE("irys.validation.concurrent_active", "Active concurrent validation tasks");
    gauge VALIDATION_QUEUE_OLDEST_AGE_MS("irys.validation.queue_oldest_age_ms", "Age of the oldest pending VDF task in milliseconds");
    counter VALIDATION_TASK_FORCE_ABORTED("irys.validation.task_force_aborted_total", "Validation watchdog force-aborts of stalled VDF tasks");
    counter VALIDATION_CONCURRENT_CANCEL_REQUEUED("irys.validation.concurrent_cancel_requeued_total", "Concurrent validation tasks requeued after unexpected JoinError::Cancelled (sustained occurrence implies Tokio distress or external abort source)");
    counter VALIDATION_CONCURRENT_CANCEL_REPEATED("irys.validation.concurrent_cancel_repeated_total", "Concurrent validation tasks parked as RepeatedCancellation SoftInternal after exceeding MAX_CONCURRENT_CANCEL_RETRIES (recovery delegated to fresh gossip).");
    gauge CACHE_CHUNK_COUNT("irys.cache.chunk_count", "Number of cached chunks");
    gauge CACHE_CHUNK_SIZE_BYTES("irys.cache.chunk_size_bytes", "Total size of cached chunks in bytes");
    gauge CACHE_PRUNE_PASS_BODIES("irys.cache.prune_pass_bodies", "Cached bodies the last chunk-pruning pass deleted or kept, by outcome");
    counter CACHE_INGRESS_PROOFS_KEPT_STORED_COPY("irys.cache.ingress_proofs_kept_stored_copy_total", "Expired local ingress proofs kept at cache capacity because live Submit modules store the proof range");
    counter INGRESS_PROOF_SWEEP_TICKS("irys.ingress_proof_sweep.ticks_total", "Ingress-proof sweep ticks");
    counter INGRESS_PROOF_SWEEP_TXS("irys.ingress_proof_sweep.txs_checked_total", "Transactions checked by the ingress-proof sweep");
    counter INGRESS_PROOF_SWEEP_COMMITMENTS_PAGED("irys.ingress_proof_sweep.commitments_paged_total", "Cached commitments paged by the ingress-proof sweep");
    counter INGRESS_PROOF_SWEEP_WRAPS("irys.ingress_proof_sweep.wraps_total", "Ingress-proof sweep cursor wraps");
    counter INGRESS_PROOF_SWEEP_OUTCOMES("irys.ingress_proof_sweep.outcomes_total", "Ingress-proof sweep results by outcome");
    counter INGRESS_PROOF_SWEEP_BODY_CHUNKS("irys.ingress_proof_sweep.body_chunks_read_total", "Module body chunks read by the ingress-proof sweep");
    counter INGRESS_PROOF_SWEEP_LARGE_BUILDS("irys.ingress_proof_sweep.large_builds_total", "Large ingress-proof builds by outcome");
    gauge INGRESS_PROOF_SWEEP_LAST_TICK_AGE("irys.ingress_proof_sweep.last_tick_age_secs", "Monotonic age of the last completed ingress-proof sweep tick");
    gauge INGRESS_PROOF_SWEEP_CACHED_COMMITMENTS("irys.ingress_proof_sweep.cached_commitments", "Cached commitments visible to the ingress-proof sweep");
    gauge INGRESS_PROOF_SWEEP_ACTIVE_REMAINING("irys.ingress_proof_sweep.active_build_remaining_chunks", "Chunks remaining in the active ingress-proof build");
    gauge INGRESS_PROOF_MIGRATION_LAG_BLOCKS("irys.ingress_proof.migration_lag_blocks", "Canonical tip height minus latest migrated block-index height observed when selecting an ingress-proof signing anchor");
    counter INGRESS_PROOF_MIGRATION_LAG_WARNINGS("irys.ingress_proof.migration_lag_warnings_total", "Ingress-proof anchor checks where block-migration lag exceeded the early-warning threshold, labelled by state (approaching or stalled)");
    counter BLOCK_DISCOVERY_ERRORS("irys.block_discovery.errors_total", "Block discovery errors by type");
    counter BLOCK_DISCOVERY_SUCCESS("irys.block_discovery.success_total", "Successful block pre-validations");
    // `chunks_completed_total` is kept as a durable-store success counter (historical name).
    // Prefer `chunks_fetched_total` / `chunks_stored_total` for new dashboards.
    counter DATA_SYNC_CHUNKS_COMPLETED("irys.data_sync.chunks_completed_total", "Data sync chunks durably stored as Data (legacy name; same as chunks_stored_total)");
    counter DATA_SYNC_CHUNKS_FETCHED("irys.data_sync.chunks_fetched_total", "Data sync chunks successfully fetched from a peer (HTTP/body OK; not yet written)");
    counter DATA_SYNC_CHUNKS_STORED("irys.data_sync.chunks_stored_total", "Data sync chunks durably written (interval is Data)");
    counter DATA_SYNC_CHUNK_FAILURES("irys.data_sync.chunk_failures_total", "Data sync peer fetch failures/timeouts");
    counter DATA_SYNC_CHUNK_WRITE_FAILED("irys.data_sync.chunk_write_failed_total", "Data sync local write failures after a successful fetch (labelled by reason)");
    counter DATA_SYNC_CHUNK_BLOCKED("irys.data_sync.chunk_blocked_total", "Data sync offsets blocked from hot re-fetch (labelled by reason)");
    counter DATA_SYNC_CHUNK_UNBLOCKED("irys.data_sync.chunk_unblocked_total", "Data sync Blocked offsets re-queued after local index-ready probe (MissingDataRootIndex → Pending)");
    gauge BODY_MIGRATION_PENDING_JOBS("irys.chunk_migration.body_pending_jobs", "Body-migration jobs the last pass left open. A pass that stops on the write budget has not read every job, so this is a lower bound until a pass reaches the last key");
    gauge BODY_MIGRATION_OLDEST_PENDING_HEIGHT("irys.chunk_migration.body_oldest_pending_height", "Lowest block height among body-migration jobs the last pass read (0 when it read none). A pass that stops early has not seen later keys");
    counter BODY_MIGRATION_CHUNKS_WRITTEN("irys.chunk_migration.body_chunks_written_total", "Chunk bodies the body worker enqueued to storage modules");
    counter BODY_MIGRATION_JOBS_SETTLED("irys.chunk_migration.body_jobs_settled_total", "Body-migration jobs completed with every offset durable");
    counter BODY_MIGRATION_JOBS_RETIRED("irys.chunk_migration.body_jobs_retired_total", "Body-migration jobs abandoned to data sync after repeated passes with no local source");
    counter BODY_MIGRATION_THROTTLED("irys.chunk_migration.body_throttled_total", "Body-migration jobs cut short by a storage module's pending-write ceiling");
    counter DATA_SYNC_DURABILITY_STALLED("irys.data_sync.durability_stalled_total", "Data sync writes that did not become durable before the monotonic durability deadline");
    counter DATA_INDEX_HEAL_UNREPAIRED("irys.storage.index_heal_unrepaired_total", "Ledger SMs still gapped/uncertain after a heal pass (labelled by reason)");
    counter DATA_SYNC_FETCH_BY_SOURCE("irys.data_sync.fetch_by_source_total", "Data sync chunk fetches by source (assigned, ingress_proof, local_cache) and classified outcome");
    counter DATA_SYNC_PENDING_BODY_SKIPPED("irys.data_sync.pending_body_skipped_total", "Data sync offsets left to a live body-migration job, counted once when the hold starts");
    counter DATA_SYNC_PENDING_BODY_HOLD_EXPIRED("irys.data_sync.pending_body_hold_expired_total", "Data sync offsets released from a body-worker hold after the hold timed out without the row key moving");
    counter DATA_SYNC_FETCH_FAILURES("irys.data_sync.fetch_failures_total", "Data sync fetch failures by ledger, peer, and failure class");
    counter DATA_SYNC_ATTEMPTS("irys.data_sync.attempts_total", "Data sync scheduling attempts by ledger and fresh/retry class");
    counter DATA_SYNC_UNIQUE_OFFSETS_ATTEMPTED("irys.data_sync.unique_offsets_attempted_total", "Offsets attempted for the first time in the current in-memory scheduler lifecycle");
    counter DATA_SYNC_PEERS_EXHAUSTED("irys.data_sync.peer_cycles_exhausted_total", "Offsets delayed after exhausting all currently eligible peers");
    counter DATA_SYNC_DELIVERY_ROUTE("irys.data_sync.delivery_route_total", "Peer bodies by how they reach the storage module: ingress (Submit, or no local placement) or direct");
    counter DATA_SYNC_HINT_SKIPPED("irys.data_sync.hint_skipped_chunks_total", "Local Entropy offsets the scan skipped because every assignee answered without them");
    gauge DATA_SYNC_READY("irys.data_sync.ready_work", "Ready data sync offsets by ledger and storage module");
    gauge DATA_SYNC_FETCHING("irys.data_sync.fetching_work", "Fetching data sync offsets by ledger and storage module");
    gauge DATA_SYNC_DELAYED("irys.data_sync.delayed_work", "Delayed data sync offsets by ledger and storage module");
    gauge DATA_SYNC_ELIGIBLE_PEERS("irys.data_sync.eligible_peers", "Currently eligible data sync peers by ledger and storage module");
    gauge DATA_SYNC_OLDEST_READY_AGE_MS("irys.data_sync.oldest_ready_age_ms", "Monotonic age of the oldest ready offset by ledger and storage module");
    gauge DATA_SYNC_SCAN_CURSOR("irys.data_sync.scan_cursor", "Partition-relative data sync discovery cursor by ledger and storage module");
    gauge DATA_SYNC_ACTIVE_PEERS("irys.data_sync.active_peers", "Number of active data sync peers");
    counter MINING_SOLUTIONS_FOUND("irys.mining.solutions_found_total", "Mining solutions found");
    counter TX_PATH_DERIVE_FAILED(
        "irys.mining.tx_path_derive_failed_total",
        "Tx path derive failures. Reason `startup` is a startup check: the service still mines and no solution was dropped. A dropped solution uses the derive error's reason."
    );
    gauge PACKING_ACTIVE_WORKERS("irys.packing.active_workers", "Number of active packing workers");
    gauge PACKING_SEMAPHORE_AVAILABLE("irys.packing.semaphore_available", "Available packing semaphore permits");
    counter DATA_TX_INGESTED("irys.mempool.data_tx_ingested_total", "Data transactions ingested into mempool");
    counter DATA_TX_UNFUNDED("irys.mempool.data_tx_unfunded_total", "Data transactions rejected due to insufficient funds");
    gauge MEMPOOL_PENDING_SUBMIT_UNRESOLVABLE_ANCHORS("irys.mempool.pending_submit_unresolvable_anchors", "Count of pending Submit-txs whose anchor block is not resolvable locally (periodic sweep, ~30s lag)");
    counter CACHED_DATA_ROOT_EVICTED("irys.cache.cached_data_root_evicted_total", "CachedDataRoots entries evicted by prune_data_root_cache");
    counter BLOCK_PRE_VALIDATION_FAILED("irys.block.pre_validation_failed_total", "Block pre-validation failures by reason (labelled)");
    counter BLOCK_VALIDATION_FAILED("irys.block.validation_failed_total", "Block full-validation failures (post pre-validation) by reason (labelled)");
    counter CHAIN_SYNC_BLOCK_REJECTED("irys.chain_sync.block_rejected_total", "Chain-sync block rejections by reason (labelled)");
    counter CACHE_TXID_SCRUB_FAILED("irys.cache.txid_scrub_failed_total", "CachedDataRoot.txid_set scrub batches that returned Err. Visible signal that stale tombstones may pin CDRs until the next scrub trigger.");

    histogram PREVALIDATION_DURATION_MS(
        "irys.validation.prevalidation_duration_ms",
        "End-to-end pre-validation duration in milliseconds",
        vec![1.0, 5.0, 10.0, 25.0, 50.0, 100.0, 250.0, 500.0, 1000.0, 2500.0, 5000.0, 10000.0]
    );
    histogram VDF_DURATION_MS(
        "irys.validation.vdf_duration_ms",
        "VDF validation duration (preemptible task) in milliseconds",
        vec![1.0, 5.0, 10.0, 25.0, 50.0, 100.0, 250.0, 500.0, 1000.0, 2500.0, 5000.0, 10000.0, 30000.0]
    );
    histogram VDF_STEP_WAIT_DURATION_MS(
        "irys.validation.vdf_step_wait_duration_ms",
        "Time spent waiting for VDF state to reach the required step in milliseconds",
        vec![1.0, 5.0, 10.0, 25.0, 50.0, 100.0, 250.0, 500.0, 1000.0, 2500.0, 5000.0, 10000.0]
    );
    histogram VALIDATION_STAGE_DURATION_MS(
        "irys.validation.stage_duration_ms",
        "Duration of an individual validation stage in milliseconds (labelled by stage)",
        vec![1.0, 5.0, 10.0, 25.0, 50.0, 100.0, 250.0, 500.0, 1000.0, 2500.0, 5000.0, 10000.0]
    );
    histogram PARENT_WAIT_DURATION_MS(
        "irys.validation.parent_wait_duration_ms",
        "Time concurrent validation waits for parent block to be validated in milliseconds",
        vec![10.0, 100.0, 500.0, 1000.0, 5000.0, 10000.0, 30000.0, 60000.0, 300000.0, 600000.0]
    );
    histogram REORG_REEVALUATE_DURATION_MS(
        "irys.validation.reorg_reevaluate_duration_ms",
        "Time spent re-evaluating validation queue priorities after a reorg in milliseconds",
        vec![0.1, 0.5, 1.0, 5.0, 10.0, 25.0, 50.0, 100.0, 250.0, 500.0]
    );
    histogram BLOCK_AGE_AT_VALIDATION_MS(
        "irys.validation.block_age_at_completion_ms",
        "Wall-clock age of a block (block timestamp -> validation completion) in milliseconds",
        vec![100.0, 500.0, 1000.0, 2500.0, 5000.0, 10000.0, 30000.0, 60000.0, 300000.0, 600000.0]
    );
    histogram VALIDATION_FULL_DURATION_MS(
        "irys.validation.full_duration_ms",
        "End-to-end full validation pipeline duration (queue receipt -> result reported) in milliseconds",
        vec![10.0, 50.0, 100.0, 250.0, 500.0, 1000.0, 2500.0, 5000.0, 10000.0, 30000.0, 60000.0, 300000.0]
    );
    histogram PRODUCER_PARENT_WAIT_DURATION_MS(
        "irys.block_producer.parent_wait_duration_ms",
        "Time the block producer waits for the chosen parent block to be fully validated in milliseconds",
        vec![10.0, 100.0, 500.0, 1000.0, 5000.0, 10000.0, 30000.0, 60000.0, 300000.0, 600000.0]
    );
    histogram DATA_SYNC_RETRY_DELAY_MS(
        "irys.data_sync.retry_delay_ms",
        "Delay assigned after a data sync offset exhausts all currently eligible peers",
        vec![1000.0, 2000.0, 4000.0, 8000.0, 16000.0, 32000.0, 60000.0]
    );

    counter VALIDATION_RESULTS("irys.validation.results_total", "Validation results by stage and result (labelled)");
    counter VDF_PREEMPTIONS("irys.validation.vdf_preemptions_total", "VDF tasks preempted by higher-priority work");
    counter VALIDATION_CANCELLATIONS("irys.validation.cancellations_total", "Validation cancellations by reason (labelled)");
    counter VALIDATION_NODE_FAULTS_DOWNGRADED("irys.validation.node_faults_downgraded_total", "Stage node faults downgraded to a cancel because the parent or block state did not confirm them (labelled by cause)");
    counter REORG_PRIORITY_REEVALUATIONS("irys.validation.reorg_priority_reevaluations_total", "Validation priority re-evaluations triggered by reorg events");
    counter PRODUCER_PARENT_WAIT_TARGET_SWITCHES("irys.block_producer.parent_wait_target_switches_total", "Times block producer switched parent target while waiting for validation");
    counter SOFT_INTERNAL_DISCARD("irys.block.soft_internal_discard_total", "Blocks discarded from block_tree due to soft-internal validation failure (labelled by reason). Pairs with soft_internal_recovered_total to gauge whether gossip-driven recovery is sufficient.");
    counter SOFT_INTERNAL_RECOVERED("irys.block.soft_internal_recovered_total", "Blocks previously discarded as soft-internal that later reached Valid (labelled by the original discard reason). Pair with soft_internal_discard_total to gauge gossip-driven recovery rate.");
    counter VDF_REANCHOR_WATCHDOG_RETRIES("irys.block_tree.vdf_reanchor_watchdog_retries_total", "VDF re-anchor requests re-fired by the block-tree buffer-suspect watchdog (suspect persisted with changed inputs and no message-driven retry)");
}

// Defined separately: uses the "irys-chain" meter (not "irys-actors") but
// lives in actors because reth_service needs it and chain depends on actors.
static RETH_FCU_HEAD_HEIGHT: std::sync::LazyLock<opentelemetry::metrics::Gauge<u64>> =
    std::sync::LazyLock::new(|| {
        opentelemetry::global::meter("irys-chain")
            .u64_gauge("irys.reth.fcu_head_height")
            .with_description("Reth fork choice update head block height")
            .build()
    });

pub fn record_reth_fcu_head_height(height: u64) {
    RETH_FCU_HEAD_HEIGHT.record(height, &[]);
}

static BLOCK_STREAM_HALTED: std::sync::LazyLock<opentelemetry::metrics::Gauge<u64>> =
    std::sync::LazyLock::new(|| {
        opentelemetry::global::meter("irys-actors")
            .u64_gauge("irys.block_stream.halted")
            .with_description(
                "1 once the block-stream producer has halted; the follower stream is stale until restart",
            )
            .build()
    });

pub(crate) fn record_block_stream_halted() {
    BLOCK_STREAM_HALTED.record(1, &[]);
}

pub(crate) fn record_block_produced() {
    BLOCKS_PRODUCED.add(1, &[]);
}

pub(crate) fn record_block_producer_retry() {
    BLOCK_PRODUCER_RETRIES.add(1, &[]);
}

pub(crate) fn record_block_producer_rebuild(count: u64) {
    BLOCK_PRODUCER_REBUILDS.add(count, &[]);
}

pub(crate) fn record_block_producer_dropped(reason: &'static str) {
    BLOCK_PRODUCER_DROPPED.add(1, &[KeyValue::new("reason", reason)]);
}

pub(crate) fn record_reorg() {
    REORGS.add(1, &[]);
}

pub(crate) fn record_reorg_depth(depth: u64) {
    REORG_DEPTH.record(depth, &[]);
}

pub(crate) fn record_canonical_tip_height(height: u64) {
    CANONICAL_TIP_HEIGHT.record(height, &[]);
}

pub(crate) fn record_block_tree_last_block_at_ms(ms: i64) {
    BLOCK_TREE_LAST_BLOCK_AT_MS.record(u64::try_from(ms).unwrap_or(0), &[]);
}

pub(crate) fn record_block_tree_last_reorg_at_ms(ms: i64) {
    BLOCK_TREE_LAST_REORG_AT_MS.record(u64::try_from(ms).unwrap_or(0), &[]);
}

pub(crate) fn record_vdf_reanchor_watchdog_retry() {
    VDF_REANCHOR_WATCHDOG_RETRIES.add(1, &[]);
}

/// Record a snapshot of the validation queue. `vdf_pending_by_priority` MUST
/// include every priority class so that absent labels don't carry stale values.
pub(crate) fn record_validation_queue_snapshot(
    vdf_pending_by_priority: &[(&'static str, u64)],
    concurrent_active: u64,
    queue_oldest_age_ms: u64,
) {
    for (priority, count) in vdf_pending_by_priority {
        VDF_PENDING.record(*count, &[KeyValue::new("priority", *priority)]);
    }
    CONCURRENT_ACTIVE.record(concurrent_active, &[]);
    VALIDATION_QUEUE_OLDEST_AGE_MS.record(queue_oldest_age_ms, &[]);
}

pub(crate) fn record_validation_task_force_aborted(stage: &'static str) {
    VALIDATION_TASK_FORCE_ABORTED.add(1, &[KeyValue::new("stage", stage)]);
}

pub(crate) fn record_validation_concurrent_cancel_requeued() {
    VALIDATION_CONCURRENT_CANCEL_REQUEUED.add(1, &[]);
}

pub(crate) fn record_validation_concurrent_cancel_repeated() {
    VALIDATION_CONCURRENT_CANCEL_REPEATED.add(1, &[]);
}

pub(crate) fn record_cache_stats(chunk_count: u64, chunk_size_bytes: u64) {
    CACHE_CHUNK_COUNT.record(chunk_count, &[]);
    CACHE_CHUNK_SIZE_BYTES.record(chunk_size_bytes, &[]);
}

pub(crate) fn record_ingress_proof_kept_stored_copy() {
    CACHE_INGRESS_PROOFS_KEPT_STORED_COPY.add(1, &[]);
}

pub(crate) fn record_ingress_proof_sweep(
    txs_checked: u64,
    commitments_paged: u64,
    wraps: u64,
    outcomes: &[(&'static str, u64)],
    body_chunks_read: u64,
    large_builds: &[(&'static str, u64)],
    cached_commitments: Option<u64>,
    active_build_remaining_chunks: u64,
    last_tick_age_secs: u64,
) {
    INGRESS_PROOF_SWEEP_TICKS.add(1, &[]);
    INGRESS_PROOF_SWEEP_TXS.add(txs_checked, &[]);
    INGRESS_PROOF_SWEEP_COMMITMENTS_PAGED.add(commitments_paged, &[]);
    INGRESS_PROOF_SWEEP_WRAPS.add(wraps, &[]);
    for (outcome, count) in outcomes {
        INGRESS_PROOF_SWEEP_OUTCOMES.add(*count, &[KeyValue::new("outcome", *outcome)]);
        #[cfg(test)]
        if *count > 0 {
            TEST_METRICS_SCOPE.with(|slot| {
                if let Some(handle) = slot.borrow().as_ref() {
                    let mut counts = handle
                        .0
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    *counts.sweep_outcomes.entry(*outcome).or_insert(0) += *count;
                }
            });
        }
    }
    INGRESS_PROOF_SWEEP_BODY_CHUNKS.add(body_chunks_read, &[]);
    for (outcome, count) in large_builds {
        INGRESS_PROOF_SWEEP_LARGE_BUILDS.add(*count, &[KeyValue::new("outcome", *outcome)]);
    }
    if let Some(cached_commitments) = cached_commitments {
        INGRESS_PROOF_SWEEP_CACHED_COMMITMENTS.record(cached_commitments, &[]);
        #[cfg(test)]
        TEST_METRICS_SCOPE.with(|slot| {
            if let Some(handle) = slot.borrow().as_ref() {
                let mut counts = handle
                    .0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                counts.last_cached_commitments = Some(cached_commitments);
            }
        });
    }
    INGRESS_PROOF_SWEEP_ACTIVE_REMAINING.record(active_build_remaining_chunks, &[]);
    INGRESS_PROOF_SWEEP_LAST_TICK_AGE.record(last_tick_age_secs, &[]);
}

/// Record live block-migration lag observed while selecting an ingress-proof signing anchor.
pub(crate) fn record_ingress_proof_migration_lag(
    lag_blocks: u64,
    warning_state: Option<&'static str>,
) {
    INGRESS_PROOF_MIGRATION_LAG_BLOCKS.record(lag_blocks, &[]);
    if let Some(state) = warning_state {
        INGRESS_PROOF_MIGRATION_LAG_WARNINGS.add(1, &[KeyValue::new("state", state)]);
        #[cfg(test)]
        TEST_METRICS_SCOPE.with(|slot| {
            if let Some(handle) = slot.borrow().as_ref() {
                let mut counts = handle
                    .0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                *counts.migration_lag_warnings.entry(state).or_insert(0) += 1;
            }
        });
    }
}

#[cfg(test)]
#[derive(Default)]
struct TestMetricsCounts {
    migration_lag_warnings: std::collections::HashMap<&'static str, u64>,
    sweep_outcomes: std::collections::HashMap<&'static str, u64>,
    last_cached_commitments: Option<u64>,
}

/// Handle to a test-scoped metrics recorder that can be propagated across `spawn_blocking`.
#[cfg(test)]
#[derive(Clone)]
pub(crate) struct TestMetricsHandle(std::sync::Arc<std::sync::Mutex<TestMetricsCounts>>);

/// Thread-local guard that captures metric updates for the current test without cross-test races.
#[cfg(test)]
#[must_use = "dropping the guard ends scoped metric capture"]
pub(crate) struct TestMetricsGuard {
    handle: TestMetricsHandle,
    previous: Option<TestMetricsHandle>,
}

#[cfg(test)]
impl TestMetricsGuard {
    pub(crate) fn migration_lag_warning_count(&self, state: &'static str) -> u64 {
        self.handle
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .migration_lag_warnings
            .get(state)
            .copied()
            .unwrap_or(0)
    }

    pub(crate) fn sweep_outcome_count(&self, outcome: &'static str) -> u64 {
        self.handle
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .sweep_outcomes
            .get(outcome)
            .copied()
            .unwrap_or(0)
    }

    pub(crate) fn last_cached_commitments(&self) -> Option<u64> {
        self.handle
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .last_cached_commitments
    }
}

#[cfg(test)]
impl Drop for TestMetricsGuard {
    fn drop(&mut self) {
        TEST_METRICS_SCOPE.with(|slot| {
            *slot.borrow_mut() = self.previous.take();
        });
    }
}

#[cfg(test)]
thread_local! {
    static TEST_METRICS_SCOPE: std::cell::RefCell<Option<TestMetricsHandle>> =
        const { std::cell::RefCell::new(None) };
}

/// Start capturing migration-lag and sweep metric increments on the current thread.
#[cfg(test)]
pub(crate) fn capture_test_metrics() -> TestMetricsGuard {
    let handle = TestMetricsHandle(std::sync::Arc::new(std::sync::Mutex::new(
        TestMetricsCounts::default(),
    )));
    enter_test_metrics_scope(handle)
}

/// Snapshot the active thread-local test metrics scope so worker threads can join it.
#[cfg(test)]
pub(crate) fn current_test_metrics_scope() -> Option<TestMetricsHandle> {
    TEST_METRICS_SCOPE.with(|slot| slot.borrow().clone())
}

/// Install `handle` as the active thread-local test metrics scope until the guard drops.
#[cfg(test)]
pub(crate) fn enter_test_metrics_scope(handle: TestMetricsHandle) -> TestMetricsGuard {
    // clone: shared Arc handle between the thread-local slot and the returned guard.
    let previous = TEST_METRICS_SCOPE.with(|slot| slot.borrow_mut().replace(handle.clone()));
    TestMetricsGuard { handle, previous }
}

pub(crate) fn record_cache_prune_pass(tally: &crate::cache_service::PruneTally) {
    for (outcome, bodies) in [
        ("candidates", tally.candidates),
        ("deleted_durable", tally.deleted_durable),
        ("deleted_unplaced", tally.deleted_unplaced),
        ("kept_too_young", tally.too_young),
        ("kept_not_durable", tally.not_durable),
        ("kept_no_ingress_hash", tally.no_ingress_hash),
        ("kept_root_not_migrated", tally.root_not_migrated),
        ("root_no_record", tally.root_no_record),
        ("root_no_txids", tally.root_no_txids),
        ("root_not_migrated_placed", tally.root_not_migrated_placed),
        ("kept_unreadable", tally.unreadable),
        ("kept_unplaced", tally.unplaced_kept()),
        ("kept_unreplicated", tally.kept_unreplicated),
        ("kept_hold_only", tally.hold_only),
        ("reannounced", tally.reannounced),
    ] {
        CACHE_PRUNE_PASS_BODIES.record(bodies, &[KeyValue::new("outcome", outcome)]);
    }
}

/// One body-worker pass: counters for what it did, gauges for what is left.
pub(crate) fn record_body_migration_pass(
    written: u64,
    settled: u64,
    retired: u64,
    throttled: u64,
    pending_jobs: u64,
    oldest_pending_height: u64,
) {
    BODY_MIGRATION_CHUNKS_WRITTEN.add(written, &[]);
    BODY_MIGRATION_JOBS_SETTLED.add(settled, &[]);
    BODY_MIGRATION_JOBS_RETIRED.add(retired, &[]);
    BODY_MIGRATION_THROTTLED.add(throttled, &[]);
    BODY_MIGRATION_PENDING_JOBS.record(pending_jobs, &[]);
    BODY_MIGRATION_OLDEST_PENDING_HEIGHT.record(oldest_pending_height, &[]);
}

pub(crate) fn record_block_discovery_error(error_type: &'static str) {
    BLOCK_DISCOVERY_ERRORS.add(1, &[KeyValue::new("error_type", error_type)]);
}

pub(crate) fn record_block_discovery_success() {
    BLOCK_DISCOVERY_SUCCESS.add(1, &[]);
}

pub(crate) fn record_prevalidation_duration_ms(ms: f64) {
    PREVALIDATION_DURATION_MS.record(ms, &[]);
}

pub(crate) fn record_vdf_duration_ms(ms: f64) {
    VDF_DURATION_MS.record(ms, &[]);
}

pub(crate) fn record_vdf_step_wait_duration_ms(ms: f64) {
    VDF_STEP_WAIT_DURATION_MS.record(ms, &[]);
}

pub(crate) fn record_validation_stage_duration_ms(stage: &'static str, ms: f64) {
    VALIDATION_STAGE_DURATION_MS.record(ms, &[KeyValue::new("stage", stage)]);
}

pub(crate) fn record_validation_result(stage: &'static str, result: &'static str) {
    VALIDATION_RESULTS.add(
        1,
        &[
            KeyValue::new("stage", stage),
            KeyValue::new("result", result),
        ],
    );
}

pub(crate) fn record_vdf_preemption() {
    VDF_PREEMPTIONS.add(1, &[]);
}

pub(crate) fn record_validation_cancellation(reason: &'static str) {
    VALIDATION_CANCELLATIONS.add(1, &[KeyValue::new("reason", reason)]);
}

pub(crate) fn record_validation_node_fault_downgraded(cause: &'static str) {
    VALIDATION_NODE_FAULTS_DOWNGRADED.add(1, &[KeyValue::new("cause", cause)]);
}

pub(crate) fn record_parent_wait_duration_ms(ms: f64) {
    PARENT_WAIT_DURATION_MS.record(ms, &[]);
}

pub(crate) fn record_block_age_at_validation_ms(ms: f64) {
    BLOCK_AGE_AT_VALIDATION_MS.record(ms, &[]);
}

pub(crate) fn record_validation_full_duration_ms(ms: f64) {
    VALIDATION_FULL_DURATION_MS.record(ms, &[]);
}

pub(crate) fn record_reorg_priority_reevaluation(duration_ms: f64) {
    REORG_PRIORITY_REEVALUATIONS.add(1, &[]);
    REORG_REEVALUATE_DURATION_MS.record(duration_ms, &[]);
}

pub(crate) fn record_producer_parent_wait_duration_ms(ms: f64) {
    PRODUCER_PARENT_WAIT_DURATION_MS.record(ms, &[]);
}

pub(crate) fn record_producer_parent_wait_target_switch() {
    PRODUCER_PARENT_WAIT_TARGET_SWITCHES.add(1, &[]);
}

pub(crate) fn record_data_sync_chunk_fetched() {
    DATA_SYNC_CHUNKS_FETCHED.add(1, &[]);
}

pub(crate) fn record_data_sync_chunk_stored() {
    DATA_SYNC_CHUNKS_STORED.add(1, &[]);
    DATA_SYNC_CHUNKS_COMPLETED.add(1, &[]);
}

pub(crate) fn record_data_sync_durability_stalled() {
    DATA_SYNC_DURABILITY_STALLED.add(1, &[]);
}

pub(crate) fn record_data_sync_chunk_failure() {
    DATA_SYNC_CHUNK_FAILURES.add(1, &[]);
}

/// `reason` values: `missing_data_root_index` (via `ChunkBlockReason::as_metric_label`),
/// `no_writeable_offset`, `other`.
pub(crate) fn record_data_sync_chunk_write_failed(reason: &'static str) {
    DATA_SYNC_CHUNK_WRITE_FAILED.add(1, &[KeyValue::new("reason", reason)]);
}

/// `reason` values: `missing_data_root_index` (via `ChunkBlockReason::as_metric_label`).
pub(crate) fn record_data_sync_chunk_blocked(reason: &'static str) {
    DATA_SYNC_CHUNK_BLOCKED.add(1, &[KeyValue::new("reason", reason)]);
}

/// `reason` values:
/// - `soft_skip` — plan/bounds uncertain
/// - `gap_after_heal` — path-hash still gapped after migrate
/// - `partial_plan` — some hole offsets unresolvable
/// - `not_ready` — path-hash dense but `is_data_root_index_ready_at` fails
///   (same predicate as data_sync re-arm; will retry)
pub(crate) fn record_index_heal_unrepaired(reason: &'static str) {
    DATA_INDEX_HEAL_UNREPAIRED.add(1, &[KeyValue::new("reason", reason)]);
}

pub(crate) fn record_data_sync_chunk_unblocked(count: u64) {
    if count > 0 {
        DATA_SYNC_CHUNK_UNBLOCKED.add(count, &[]);
    }
}

pub(crate) fn record_data_sync_active_peers(count: u64) {
    DATA_SYNC_ACTIVE_PEERS.record(count, &[]);
}

/// `source`: `assigned` | `ingress_proof` | `local_cache`.
/// `outcome`: `success`, a [`crate::chunk_fetcher::ChunkFetchFailureKind`] label,
/// or a local-cache label (`not_found`, `invalid`, `error`, `write_failed`).
pub(crate) fn record_data_sync_fetch_by_source(source: &'static str, outcome: &'static str) {
    DATA_SYNC_FETCH_BY_SOURCE.add(
        1,
        &[
            KeyValue::new("source", source),
            KeyValue::new("outcome", outcome),
        ],
    );
    #[cfg(test)]
    {
        let mut counts = FETCH_BY_SOURCE_TEST
            .lock()
            .expect("fetch-by-source test log");
        *counts.entry((source, outcome)).or_insert(0) += 1;
    }
}

/// Process-wide count of [`record_data_sync_fetch_by_source`] calls.
///
/// Crate tests share one process. Compare a delta, not an absolute total.
#[cfg(test)]
pub(crate) fn test_fetch_by_source_count(source: &'static str, outcome: &'static str) -> u64 {
    FETCH_BY_SOURCE_TEST
        .lock()
        .expect("fetch-by-source test log")
        .get(&(source, outcome))
        .copied()
        .unwrap_or(0)
}

#[cfg(test)]
static FETCH_BY_SOURCE_TEST: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<(&'static str, &'static str), u64>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

/// An offset moved to `HeldByBodyWorker`. Counted once per transition, not per tick.
pub(crate) fn record_data_sync_pending_body_skipped() {
    DATA_SYNC_PENDING_BODY_SKIPPED.add(1, &[]);
}

/// An offset left a body-worker hold because the hold timed out.
pub(crate) fn record_data_sync_pending_body_hold_expired() {
    DATA_SYNC_PENDING_BODY_HOLD_EXPIRED.add(1, &[]);
}

pub(crate) fn record_data_sync_fetch_failure(
    ledger_id: u32,
    peer: irys_types::IrysAddress,
    failure: &'static str,
) {
    DATA_SYNC_FETCH_FAILURES.add(
        1,
        &[
            KeyValue::new("ledger", i64::from(ledger_id)),
            KeyValue::new("peer", peer.to_string()),
            KeyValue::new("failure", failure),
        ],
    );
}

pub(crate) fn record_data_sync_attempt(ledger_id: u32, attempt: &'static str) {
    DATA_SYNC_ATTEMPTS.add(
        1,
        &[
            KeyValue::new("ledger", i64::from(ledger_id)),
            KeyValue::new("attempt", attempt),
        ],
    );
}

pub(crate) fn record_data_sync_unique_offset_attempted(ledger_id: u32) {
    DATA_SYNC_UNIQUE_OFFSETS_ATTEMPTED.add(1, &[KeyValue::new("ledger", i64::from(ledger_id))]);
}

pub(crate) fn record_data_sync_peers_exhausted(ledger_id: u32) {
    DATA_SYNC_PEERS_EXHAUSTED.add(1, &[KeyValue::new("ledger", i64::from(ledger_id))]);
    // A process-wide count moves when another test runs in this process.
    // This counter belongs to the task that set it.
    #[cfg(test)]
    let _ = PEERS_EXHAUSTED_OBSERVER.try_with(|counter| {
        counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    });
}

// Exhaustion count for the task that installed it. Other tests do not move it.
#[cfg(test)]
tokio::task_local! {
    pub(crate) static PEERS_EXHAUSTED_OBSERVER: std::sync::Arc<std::sync::atomic::AtomicU64>;
}

pub(crate) fn record_data_sync_delivery_route(route: &'static str) {
    DATA_SYNC_DELIVERY_ROUTE.add(1, &[KeyValue::new("route", route)]);
}

pub(crate) fn record_data_sync_hint_skipped(ledger_id: u32, chunks: u64) {
    #[cfg(test)]
    HINT_SKIPPED_TEST.fetch_add(chunks, std::sync::atomic::Ordering::Relaxed);
    DATA_SYNC_HINT_SKIPPED.add(chunks, &[KeyValue::new("ledger", i64::from(ledger_id))]);
}

#[cfg(test)]
static HINT_SKIPPED_TEST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(test)]
pub(crate) fn test_hint_skipped_count() -> u64 {
    HINT_SKIPPED_TEST.load(std::sync::atomic::Ordering::Relaxed)
}

pub(crate) fn record_data_sync_retry_delay(ledger_id: u32, delay: std::time::Duration) {
    DATA_SYNC_RETRY_DELAY_MS.record(
        delay.as_secs_f64() * 1000.0,
        &[KeyValue::new("ledger", i64::from(ledger_id))],
    );
}

pub(crate) fn record_data_sync_scheduler_state(
    ledger_id: u32,
    storage_module_id: usize,
    state: &crate::data_sync_service::chunk_orchestrator::OrchestrationMetrics,
) {
    let labels = [
        KeyValue::new("ledger", i64::from(ledger_id)),
        KeyValue::new("storage_module", storage_module_id.to_string()),
    ];
    DATA_SYNC_READY.record(state.pending_requests as u64, &labels);
    DATA_SYNC_FETCHING.record(state.active_requests as u64, &labels);
    DATA_SYNC_DELAYED.record(state.delayed_requests as u64, &labels);
    DATA_SYNC_ELIGIBLE_PEERS.record(state.total_peers as u64, &labels);
    DATA_SYNC_OLDEST_READY_AGE_MS.record(state.oldest_ready_age.as_millis() as u64, &labels);
    DATA_SYNC_SCAN_CURSOR.record(u64::from(state.scan_cursor), &labels);
}

pub(crate) fn record_mining_solution_found() {
    MINING_SOLUTIONS_FOUND.add(1, &[]);
}

pub(crate) fn record_tx_path_derive_failed(reason: &'static str) {
    TX_PATH_DERIVE_FAILED.add(1, &[KeyValue::new("reason", reason)]);
    #[cfg(any(test, feature = "test-utils"))]
    {
        use std::sync::atomic::Ordering;
        TX_PATH_DERIVE_FAILED_FOR_TEST.fetch_add(1, Ordering::Relaxed);
    }
}

/// Count of `irys.mining.tx_path_derive_failed_total` in this process.
#[cfg(any(test, feature = "test-utils"))]
pub fn tx_path_derive_failed_for_test() -> u64 {
    use std::sync::atomic::Ordering;
    TX_PATH_DERIVE_FAILED_FOR_TEST.load(Ordering::Relaxed)
}

#[cfg(any(test, feature = "test-utils"))]
static TX_PATH_DERIVE_FAILED_FOR_TEST: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

pub(crate) fn record_packing_workers(active: u64, semaphore_available: u64) {
    PACKING_ACTIVE_WORKERS.record(active, &[]);
    PACKING_SEMAPHORE_AVAILABLE.record(semaphore_available, &[]);
}

pub(crate) fn record_data_tx_ingested() {
    DATA_TX_INGESTED.add(1, &[]);
}

pub(crate) fn record_data_tx_unfunded() {
    DATA_TX_UNFUNDED.add(1, &[]);
}

/// Update `irys.mempool.pending_submit_unresolvable_anchors` from the
/// 30-second anchor-resolution sweep. Negative counts (impossible in
/// practice) are clamped at zero.
pub(crate) fn set_anchor_unresolvable(count: i64) {
    MEMPOOL_PENDING_SUBMIT_UNRESOLVABLE_ANCHORS.record(u64::try_from(count).unwrap_or(0), &[]);
}

pub(crate) fn record_cached_data_root_evicted() {
    CACHED_DATA_ROOT_EVICTED.add(1, &[]);
}

pub(crate) fn record_block_pre_validation_failed(reason: &'static str) {
    BLOCK_PRE_VALIDATION_FAILED.add(1, &[KeyValue::new("reason", reason)]);
}

pub(crate) fn record_block_validation_failed(reason: &'static str) {
    BLOCK_VALIDATION_FAILED.add(1, &[KeyValue::new("reason", reason)]);
}

pub fn record_chain_sync_block_rejected(reason: &'static str) {
    CHAIN_SYNC_BLOCK_REJECTED.add(1, &[KeyValue::new("reason", reason)]);
}

pub(crate) fn record_cache_txid_scrub_failed() {
    CACHE_TXID_SCRUB_FAILED.add(1, &[]);
}

pub(crate) fn record_soft_internal_discard(reason: &'static str) {
    SOFT_INTERNAL_DISCARD.add(1, &[KeyValue::new("reason", reason)]);
}

pub(crate) fn record_soft_internal_recovered(reason: &'static str) {
    SOFT_INTERNAL_RECOVERED.add(1, &[KeyValue::new("reason", reason)]);
}

#[cfg(test)]
mod anchor_gauge_tests {
    use super::*;

    #[test]
    fn set_anchor_unresolvable_does_not_panic() {
        // OTel gauges expose no `.get()` for read-back; this is a panic-free
        // smoke test confirming the helper accepts both zero and non-zero
        // counts. End-to-end verification happens via the `/metrics` scrape
        // at deploy time.
        set_anchor_unresolvable(0);
        set_anchor_unresolvable(42);
        set_anchor_unresolvable(-1); // exercise the clamp path
    }
}

#[cfg(test)]
mod migration_lag_metrics_tests {
    use super::*;

    #[test]
    fn record_ingress_proof_migration_lag_tracks_approaching_stalled_and_healthy() {
        let metrics = capture_test_metrics();

        record_ingress_proof_migration_lag(6, None);
        assert_eq!(metrics.migration_lag_warning_count("approaching"), 0);
        assert_eq!(metrics.migration_lag_warning_count("stalled"), 0);

        record_ingress_proof_migration_lag(120, Some("approaching"));
        assert_eq!(metrics.migration_lag_warning_count("approaching"), 1);
        assert_eq!(metrics.migration_lag_warning_count("stalled"), 0);

        record_ingress_proof_migration_lag(195, Some("stalled"));
        assert_eq!(metrics.migration_lag_warning_count("approaching"), 1);
        assert_eq!(metrics.migration_lag_warning_count("stalled"), 1);
    }

    #[test]
    fn record_ingress_proof_sweep_tracks_anchor_deferred_outcome() {
        let metrics = capture_test_metrics();
        record_ingress_proof_sweep(0, 0, 0, &[], 0, &[], Some(4), 0, 0);
        assert_eq!(metrics.last_cached_commitments(), Some(4));

        record_ingress_proof_sweep(0, 0, 0, &[("anchor_deferred", 1)], 0, &[], None, 0, 0);
        assert_eq!(metrics.sweep_outcome_count("anchor_deferred"), 1);
        assert_eq!(metrics.last_cached_commitments(), Some(4));
    }
}
