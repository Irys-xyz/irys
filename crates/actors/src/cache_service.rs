use crate::metrics;
use crate::services::{run_traced_service_loop, spawn_service_task};
use eyre::WrapErr as _;
use irys_database::DatabaseProvider;
use irys_database::{
    db::{DatabaseProviderCacheExt as _, IrysDatabaseExt as _},
    delete_cached_chunks_by_data_commitment, get_cache_size,
    tables::{CachedChunks, CachedChunksIndex, CachedDataRoots, IngressProofSubKey, IngressProofs},
};
use irys_database::{
    delete_ingress_proof_if_unchanged, delete_unprotected_cached_chunks_older_than,
    get_data_tx_metadata, reclaim_cached_chunks_older_than, tx_header_by_txid,
};
use irys_domain::{
    BlockBoundsError, BlockIndexReadGuard, BlockTreeReadGuard, ChainState, ChunkPlacementStatus,
    EpochSnapshot, StorageModulesReadGuard,
};
#[cfg(test)]
use irys_types::IngressProof;
#[cfg(test)]
use irys_types::v2::ChunkBroadcastMode;
use irys_types::v2::GossipBroadcastMessageV2;
use irys_types::{
    Config, DataCommitment, DataLedger, DataTransactionHeader, GIGABYTE, H256, IrysBlockHeader,
    LedgerChunkOffset, PartitionChunkOffset, SendTraced as _, TokioServiceHandle, Traced,
    TxChunkOffset, UnixTimestamp,
};
use reth::tasks::shutdown::Shutdown;
use reth_db::cursor::{DbCursorRO as _, DbDupCursorRO as _};
use reth_db::*;
use rust_decimal::prelude::ToPrimitive as _;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::ops::ControlFlow;
use std::sync::Arc;
#[cfg(test)]
use std::sync::Condvar;
#[cfg(test)]
use std::sync::Mutex;
use std::time::Instant;
use tokio::sync::{
    mpsc::{UnboundedReceiver, UnboundedSender},
    oneshot,
};
use tracing::{Instrument as _, debug, error, info, trace, warn};

pub mod replica_custody;
use replica_custody::{
    CoverageCandidate, PassMode, ReplicaCustody, ledger_slot, slot_points, spans_touch_live_slot,
};

/// Outcome of the CDR pruning-horizon policy for one `CachedDataRoots` entry.
struct CdrEvictionState {
    inclusion_max_height: Option<u64>,
    horizon: Option<u64>,
    evictable: bool,
}

/// One transaction's chunk span on a ledger, in ledger offsets.
#[derive(Clone, Copy)]
struct TxLedgerSpan {
    ledger: DataLedger,
    /// First chunk of this transaction on `ledger`.
    start: LedgerChunkOffset,
    /// Chunk length. `start + chunk_count` may not fit in a ledger offset.
    chunk_count: u64,
}

/// `start + count`. `None` when the sum does not fit in a ledger offset.
fn checked_ledger_offset(start: LedgerChunkOffset, count: u64) -> Option<LedgerChunkOffset> {
    (*start).checked_add(count).map(LedgerChunkOffset::from)
}

/// Block walks one prune pass may cache. A walk holds one block's ledger tx
/// ids (32 bytes each) and spans (24 bytes each), so with 100-tx blocks a
/// full cache stays under 26 MB. A full cache is cleared rather than grown.
const MAX_CACHED_BLOCK_WALKS: usize = 4_096;

/// Tx spans resolved from canonical blocks during one capacity-prune pass.
///
/// Spans are read only at or below `migration_height`. Migrated blocks are
/// final, so a resolved span cannot change within the pass. The root's tx
/// list, local placements and the write-time migration check can change, so
/// they are read fresh on every use.
#[derive(Default)]
struct PruneSpanCache {
    walks: HashMap<(u64, DataLedger), Option<BlockLedgerWalk>>,
}

/// Prefix walk over one block's tx list on one ledger. It advances only as
/// far as a requested tx, so each prefix header is read once per pass.
struct BlockLedgerWalk {
    tx_ids: Vec<H256>,
    /// Span of each walked tx, by position in `tx_ids`. `None` for a
    /// zero-chunk tx.
    spans: Vec<Option<TxLedgerSpan>>,
    /// Start of the next unwalked tx. `None` once a missing header or an
    /// overflowing offset leaves every later start unknown.
    cursor: Option<LedgerChunkOffset>,
}

impl BlockLedgerWalk {
    /// Span of the first occurrence of `tx_id`, walking further when needed.
    ///
    /// `chunk_count` reads a tx's chunk count; `None` means its header is
    /// missing. The tx itself, or any earlier tx, being missing gives `None`.
    fn span_of(
        &mut self,
        tx_id: H256,
        ledger: DataLedger,
        mut chunk_count: impl FnMut(&H256) -> eyre::Result<Option<u64>>,
    ) -> eyre::Result<Option<TxLedgerSpan>> {
        if let Some((_, span)) = self
            .tx_ids
            .iter()
            .zip(&self.spans)
            .find(|(id, _)| **id == tx_id)
        {
            return Ok(*span);
        }
        while let (Some(start), Some(&id)) = (self.cursor, self.tx_ids.get(self.spans.len())) {
            let Some(count) = chunk_count(&id)? else {
                self.cursor = None;
                break;
            };
            let span = (count > 0).then_some(TxLedgerSpan {
                ledger,
                start,
                chunk_count: count,
            });
            self.spans.push(span);
            self.cursor = checked_ledger_offset(start, count);
            if id == tx_id {
                return Ok(span);
            }
        }
        Ok(None)
    }
}

/// Maximum evictions per invocation to prevent blocking the service.
/// If this limit is reached, eviction will continue in the next cycle.
const MAX_EVICTIONS_PER_RUN: usize = 10_000;

/// Whether every tx of a cached data commitment is migrated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RootMigration {
    Migrated,
    /// No `CachedDataRoots` row for the root.
    NoRecord,
    /// The row lists no txs.
    NoTxids,
    /// A tx has no inclusion height, or one above the migration height.
    TxPending,
}

/// Result of splitting unprotected candidates into releasable and held sets.
struct SplitReplicated {
    /// Bodies released by remote attestation or (in `Reclaim`, for bodies of
    /// known placement) by the custody hold TTL, grouped by root for batch deletion.
    released_by_root: Vec<(DataCommitment, BTreeSet<TxChunkOffset>)>,
    /// Subset of `released_by_root` released solely by the custody hold TTL so
    /// any key whose deletion is skipped still gets announced in this pass.
    ttl_released: BTreeSet<(DataCommitment, TxChunkOffset)>,
    /// Bodies kept in replica custody (including unknown-placement bodies,
    /// which are exempt from the custody hold TTL).
    held: BTreeSet<(DataCommitment, TxChunkOffset)>,
    /// Candidates whose placement could not be computed (no slot position).
    /// Ordered after known-placement bodies during `CacheFull` pressure eviction.
    unknown_placement: BTreeSet<(DataCommitment, TxChunkOffset)>,
}

/// Why one chunk-pruning pass kept or deleted each cached body it looked at.
/// `too_young` covers every body the scan visited; the rest cover old bodies
/// collected as candidates, each counted once.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PruneTally {
    /// Old enough to evict, collected this pass.
    pub candidates: u64,
    /// Deleted: persisted `Data` here with this signer's ingress hash.
    pub deleted_durable: u64,
    /// Deleted: not stored, proven or owed here, with a migrated root, and
    /// released by remote attestation, the custody hold limit (known placement),
    /// or `CacheFull` pressure eviction.
    pub deleted_unplaced: u64,
    /// Kept: younger than migration depth plus the cache clean lag.
    pub too_young: u64,
    /// Kept: placed, assigned, or proven here, and the offset is not
    /// persisted `Data` yet.
    pub not_durable: u64,
    /// Kept: persisted `Data` here, but this signer has no compact ingress
    /// hash for the chunk. The durable path never deletes these.
    pub no_ingress_hash: u64,
    /// Kept: some tx of its root is not migrated yet.
    pub root_not_migrated: u64,
    /// Of `root_not_migrated`: the root has no `CachedDataRoots` row, so it
    /// can never count as migrated.
    pub root_no_record: u64,
    /// Of `root_not_migrated`: the root's row lists no txs.
    pub root_no_txids: u64,
    /// Of `root_not_migrated`: a local storage module has a placement for
    /// the chunk. The rest are placed nowhere on this node.
    pub root_not_migrated_placed: u64,
    /// Kept: storage metadata for the root could not be read.
    pub unreadable: u64,
    /// Offered to the unplaced path. What it did not delete was placed or
    /// updated since the scan.
    pub unplaced_attempted: u64,
    /// Offered to the unplaced path, then skipped at write time because a tx
    /// of its root was no longer migrated (already counted in
    /// `root_not_migrated`, so excluded from `unplaced_kept()`).
    pub unplaced_unmigrated: u64,
    /// Kept: not stored, proven or owed here, held in replica custody (not
    /// attested, not released by the custody hold limit, and not offered to
    /// `CacheFull` pressure eviction).
    pub kept_unreplicated: u64,
    /// Kept: a `HoldOnly` pass, below the cache threshold, deletes nothing.
    /// These are the durable and released bodies a `Reclaim` pass would
    /// have offered for deletion.
    pub hold_only: u64,
    /// Surviving unplaced bodies announced to peers this pass. Not an outcome:
    /// each is also counted in `kept_unreplicated` (or `unplaced_kept` if its
    /// deletion was skipped).
    pub reannounced: u64,
}

impl PruneTally {
    fn record_unmigrated(&mut self, migration: RootMigration, count: u64, placed: u64) {
        self.root_not_migrated += count;
        self.root_not_migrated_placed += placed;
        match migration {
            RootMigration::NoRecord => self.root_no_record += count,
            RootMigration::NoTxids => self.root_no_txids += count,
            RootMigration::TxPending | RootMigration::Migrated => {}
        }
    }

    pub(crate) fn unplaced_kept(&self) -> u64 {
        self.unplaced_attempted
            .saturating_sub(self.deleted_unplaced)
            .saturating_sub(self.unplaced_unmigrated)
    }
}
/// Maximum ingress proofs to scan per pruning invocation.
const MAX_PROOF_CHECKS_PER_RUN: usize = 1_000;

#[derive(Debug)]
pub enum CacheServiceAction {
    OnBlockMigrated(u64, Option<oneshot::Sender<eyre::Result<()>>>),
    OnEpochProcessed(
        Arc<EpochSnapshot>,
        Option<oneshot::Sender<eyre::Result<()>>>,
    ),
    /// Internal signal: pruning task completed
    PruneCompleted(eyre::Result<()>),
    /// Internal signal: epoch processing task completed
    EpochProcessingCompleted(eyre::Result<()>),
    /// Internal signal: txid pruning task completed
    PruneTxidsCompleted(eyre::Result<()>),
    /// Remove specific txids from `CachedDataRoot.txid_set` entries.
    /// Sent by the mempool when txs are pruned (anchor expired) to prevent stale
    /// txid references from blocking publish candidate selection.
    PruneTxidsFromCachedDataRoots(HashMap<DataCommitment, Vec<H256>>),
}

/// One test pause point inside a prune pass.
#[cfg(test)]
#[derive(Debug)]
struct PruneRecheckPause {
    armed: Mutex<bool>,
    arrived: Mutex<bool>,
    arrived_cv: Condvar,
    release: Mutex<bool>,
    release_cv: Condvar,
}

#[cfg(test)]
impl PruneRecheckPause {
    fn new() -> Self {
        Self {
            armed: Mutex::new(false),
            arrived: Mutex::new(false),
            arrived_cv: Condvar::new(),
            release: Mutex::new(false),
            release_cv: Condvar::new(),
        }
    }

    fn arm(&self) {
        *self.release.lock().unwrap() = false;
        *self.arrived.lock().unwrap() = false;
        *self.armed.lock().unwrap() = true;
    }

    fn wait_arrived(&self, timeout: std::time::Duration) -> bool {
        let guard = self.arrived.lock().unwrap();
        let (guard, _) = self
            .arrived_cv
            .wait_timeout_while(guard, timeout, |arrived| !*arrived)
            .unwrap();
        *guard
    }

    fn release(&self) {
        *self.release.lock().unwrap() = true;
        self.release_cv.notify_all();
    }

    fn wait_if_armed(&self) {
        {
            let mut armed = self.armed.lock().unwrap();
            if !*armed {
                return;
            }
            *armed = false;
        }
        {
            let mut arrived = self.arrived.lock().unwrap();
            *arrived = true;
            self.arrived_cv.notify_all();
        }
        let mut release = self.release.lock().unwrap();
        while !*release {
            release = self.release_cv.wait(release).unwrap();
        }
    }
}

/// Borrowed views already held inside an active cache write transaction so
/// durability rechecks read cache, consensus, and canonical block-tree state
/// without taking nested locks or opening nested MDBX transactions.
struct InTxnView<'a, C, T> {
    cache_tx: &'a C,
    consensus_tx: &'a T,
    tree: &'a irys_domain::BlockTree,
    tree_snapshot: &'a CanonicalTreeSnapshot,
    migrated_tip: Option<u64>,
}

/// Context for cache pruning tasks. You can safely clone this struct to spawn pruning tasks on
/// separate runtimes/threads.
#[derive(Debug, Clone)]
pub struct InnerCacheTask {
    pub db: DatabaseProvider,
    pub block_tree_guard: BlockTreeReadGuard,
    pub block_index_guard: BlockIndexReadGuard,
    pub config: Config,
    pub gossip_broadcast: UnboundedSender<Traced<GossipBroadcastMessageV2>>,
    pub cache_sender: CacheServiceSender,
    /// Read access to local storage modules, used to answer "is this chunk
    /// body durably stored?" at prune time.
    pub storage_modules_guard: StorageModulesReadGuard,
    /// Replica attestations, the re-announce schedule and the pass cadence,
    /// shared by every clone of the task.
    pub replica_custody: ReplicaCustody,
    /// Shared by a cloned task so a test thread can pause before the write batch.
    #[cfg(test)]
    prune_recheck_pause: Arc<PruneRecheckPause>,
    /// Shared by a cloned task so a test thread can pause after in-txn recheck
    /// and delete staging, immediately before the pre-commit fence and commit.
    #[cfg(test)]
    prune_pre_commit_pause: Arc<PruneRecheckPause>,
}

/// Outcome of one [`InnerCacheTask::try_prune_txids_once`] attempt.
#[derive(Debug, PartialEq, Eq)]
enum TxidScrubAttempt {
    /// The scrub ran to completion.
    Done,
    /// The block-tree lock was write-held; nothing was written.
    Deferred,
}

impl InnerCacheTask {
    /// Processes epoch completion by pruning expired data commitments.
    ///
    /// Determines the pruning horizon (one block before active submit ledger slots begin)
    /// and removes data commitments from earlier blocks that are no longer needed for validation.
    /// The prune never goes past the migrated tip.
    ///
    /// # Errors
    ///
    /// Returns error if:
    /// - First unexpired slot index overflows u64
    /// - Block index or canonical chain lookup fails
    /// - Database pruning operation fails
    fn on_epoch_processed(&self, epoch_snapshot: Arc<EpochSnapshot>) -> eyre::Result<()> {
        let ledger_id = DataLedger::Submit;
        let raw_index = epoch_snapshot.get_first_unexpired_slot_index(ledger_id);
        let first_unexpired_slot_index: u64 = raw_index.try_into().map_err(|e| {
            eyre::eyre!(
                "first_unexpired_slot_index overflow: value {} exceeds u64::MAX: {}",
                raw_index,
                e
            )
        })?;

        let chunk_offset = first_unexpired_slot_index * epoch_snapshot.partition_chunks();

        // Check to see if the first overlapping block in our first active submit ledger slot is in the block index
        let prune_height = match self
            .block_index_guard
            .read()
            .get_block_bounds(ledger_id, LedgerChunkOffset::from(chunk_offset))
        {
            // Height 0 has no submit-ledger rows in the block index.
            Ok(block_bounds) => block_bounds.height.saturating_sub(1),
            // Nothing indexed at this offset (yet) — fall back to the canonical-chain scan.
            Err(
                BlockBoundsError::IndexEmpty
                | BlockBoundsError::LedgerInactive { .. }
                | BlockBoundsError::OffsetBeyondFrontier { .. },
            ) => {
                let (canonical, _) = self.block_tree_guard.read().get_canonical_chain();
                let block_height = canonical
                    .iter()
                    .rev()
                    .find_map(|entry| {
                        (entry.header().data_ledgers[ledger_id].total_chunks <= chunk_offset)
                            .then_some(entry.height())
                    })
                    .ok_or_else(|| {
                        eyre::eyre!(
                            "No block found in canonical chain with ledger_total_chunks <= {}. Chain may be incomplete or corrupted.",
                            chunk_offset
                        )
                    })?;
                // Height 0 has no submit-ledger rows on the canonical chain.
                block_height.saturating_sub(1)
            }
            Err(BlockBoundsError::Internal(e)) => {
                return Err(e.wrap_err("Failed to get block bounds for cache pruning"));
            }
        };
        // Term-ledger roots have no `block_set` before migration. A root's `expiry_height` is the
        // maximum over its txs, and each tx's expiry (anchor height + tx_anchor_expiry_depth) is at
        // least its inclusion height. So with this cap a root stays until every tx that
        // references it, included after the migrated tip, has migrated.
        let migrated_tip = self
            .block_index_guard
            .read()
            .try_latest_height()
            .map_err(|e| e.wrap_err("Failed to read the migrated tip for cache pruning"))?
            .unwrap_or(0);
        // A slot the snapshot does not know counts as live: unknown keeps.
        let live = |ledger: DataLedger, slot_index: usize| {
            ledger_slot(&epoch_snapshot, ledger, slot_index).is_none_or(|slot| !slot.is_expired)
        };
        self.prune_data_root_cache(prune_height.min(migrated_tip), &live)
    }

    #[tracing::instrument(level = "trace", skip_all, fields(migration_height))]
    fn prune_cache(&self, migration_height: u64) -> eyre::Result<()> {
        self.prune_cache_at(migration_height, Instant::now())
    }

    fn prune_cache_at(&self, migration_height: u64, pass_now: Instant) -> eyre::Result<()> {
        // First, prune ingress proofs to figure out what data commitments are still in use
        self.prune_ingress_proofs()?;

        let prune_height = migration_height
            .saturating_sub(u64::from(self.config.node_config.cache.cache_clean_lag));
        debug!(
            "Pruning cache for height {} ({})",
            &migration_height, &prune_height
        );

        let ((chunk_cache_count, chunk_cache_size), ingress_proof_count) =
            self.db.view_cache_eyre(|tx| {
                Ok((
                    get_cache_size::<CachedChunks, _>(
                        tx.inner(),
                        self.config.consensus.chunk_size,
                    )?,
                    tx.entries::<IngressProofs>()?,
                ))
            })?;
        info!(
            custom.migration_height= ?migration_height,
            "Chunk cache: {} chunks ({:.3} GB),  {} ingress proofs",
            chunk_cache_count,
            (chunk_cache_size / u64::try_from(GIGABYTE)?),
            ingress_proof_count
        );
        metrics::record_cache_stats(chunk_cache_count, chunk_cache_size);

        // Capacity selects reclamation; custody announcements also run below it.
        let max_cache_size_bytes = self.config.node_config.cache.max_cache_size_bytes;
        let threshold_bytes = max_cache_size_bytes
            .to_f64()
            .ok_or_else(|| eyre::eyre!("cache maximum does not fit f64"))?
            * (self.config.node_config.cache.prune_at_capacity_percent / 100_f64);
        let above_threshold = chunk_cache_size
            .to_f64()
            .ok_or_else(|| eyre::eyre!("cache size does not fit f64"))?
            > threshold_bytes;
        if above_threshold {
            debug!("Cache above target capacity, proceeding with pruning");
            if chunk_cache_size > max_cache_size_bytes {
                warn!(
                    "Cache above configured soft maximum; bodies this node stores or proves stay until durable: size: {} max: {}",
                    &chunk_cache_size, &max_cache_size_bytes
                )
            }
            // This is a correctness-constrained soft target: bodies that have
            // not completed the durable write/leaf handoff may temporarily
            // keep the cache above its configured maximum. Normal terminal
            // lifecycle pruning still removes expired or abandoned roots.
        } else {
            debug!("Cache under target capacity, holding chunk bodies");
        }
        // Below the threshold the pass still runs, at most every
        // `HOLD_ONLY_INTERVAL`, so bodies this node alone holds keep being
        // re-announced to their assignees. It deletes nothing then.
        // One `pass_now` drives the pass-mode decision, hold tracker, and
        // re-announce schedule so consecutive `HoldOnly` passes stay aligned.
        if let Some(mode) = self
            .replica_custody
            .next_pass_mode(above_threshold, pass_now)
        {
            self.prune_chunk_bodies_at(migration_height, mode, pass_now)?;
        }

        Ok(())
    }

    /// Visits this node's own stored ingress proofs for `data_commitment` in
    /// deduplicated tx order, stopping early if `visit` returns `Break`.
    fn visit_local_ingress_proofs<T: reth_db::transaction::DbTx>(
        tx: &T,
        data_commitment: DataCommitment,
        local_address: irys_types::IrysAddress,
        mut visit: impl FnMut(&irys_database::tables::CompactCachedIngressProof) -> ControlFlow<()>,
    ) -> eyre::Result<()> {
        let Some(cached) = tx.get::<CachedDataRoots>(data_commitment)? else {
            return Ok(());
        };
        let mut tx_ids = sorted_deduped_tx_ids(cached.txid_set);
        let mut proofs_cursor = tx.cursor_dup_read::<IngressProofs>()?;
        let subkey = IngressProofSubKey {
            address: local_address,
            chunk_start: 0,
        };
        for tx_id in tx_ids.drain(..) {
            let mut walker = proofs_cursor.walk_dup(Some(tx_id), Some(subkey))?;
            while let Some((key, compact)) = walker.next().transpose()? {
                if key != tx_id || compact.address != local_address {
                    break;
                }
                if visit(&compact).is_break() {
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    /// True when this node's own ingress proof for `data_commitment` is present.
    /// Shared by the scan and write phases of both prune passes so the
    /// local-proof exemption cannot diverge between collect-time and
    /// delete-time (the RO scan and the gated write are separate txns).
    fn has_local_ingress_proof<T: reth_db::transaction::DbTx>(
        tx: &T,
        data_commitment: DataCommitment,
        local_address: irys_types::IrysAddress,
    ) -> eyre::Result<bool> {
        let mut found = false;
        Self::visit_local_ingress_proofs(tx, data_commitment, local_address, |_| {
            found = true;
            ControlFlow::Break(())
        })?;
        Ok(found)
    }

    /// Merged chunk ranges of this node's own ingress proofs for `data_commitment`.
    /// Body pruning keeps only offsets inside these ranges; the scan and the
    /// write recheck both call this so they cannot disagree.
    fn local_ingress_proof_ranges<T: reth_db::transaction::DbTx>(
        tx: &T,
        data_commitment: DataCommitment,
        local_address: irys_types::IrysAddress,
    ) -> eyre::Result<Vec<std::ops::Range<TxChunkOffset>>> {
        let mut ranges = Vec::new();
        // Cached offsets are tx-relative, and every tx for a commitment has the same chunks.
        Self::visit_local_ingress_proofs(tx, data_commitment, local_address, |compact| {
            ranges.push((compact.proof.chunk_start, compact.proof.chunk_end));
            ControlFlow::Continue(())
        })?;
        Ok(crate::ingress_proof_coverage::merge_half_open_u32(ranges)
            .into_iter()
            .map(|(start, end)| TxChunkOffset::from(start)..TxChunkOffset::from(end))
            .collect())
    }

    /// Runs a gated cache write transaction while holding `block_tree_guard`'s
    /// non-blocking `try_read()` guard continuously across BOTH the consensus
    /// DB snapshot (`self.db.tx()`) AND `write_tx.commit()`.
    ///
    /// Lock order & atomicity:
    /// - Deep-reorg may hold `block_tree.write()` before any DB write. Taking
    ///   the cache writer gate first and then calling non-blocking `try_read()`
    ///   on `block_tree_guard` (returning `Ok(None)` on `WouldBlock` without
    ///   committing) guarantees zero lock-order inversion.
    /// - Holding `tree_guard` until AFTER `write_tx.commit()` guarantees no
    ///   promotion can become canonical in `BlockTree` (nor can `BlockTree`
    ///   prune/reorg) between the write-time recheck and the committed delete.
    fn try_update_cache_with_tree_snapshot<T, F>(
        &self,
        call_site: &'static str,
        f: F,
    ) -> eyre::Result<Option<T>>
    where
        F: FnOnce(
            &irys_database::scoped_tx::ScopedTxMut<irys_database::scoped_tx::Cache>,
            &<irys_database::reth_db::DatabaseEnv as reth_db::Database>::TX,
            &CanonicalTreeSnapshot,
            Option<u64>,
        ) -> eyre::Result<T>,
    {
        let _gate = irys_database::db::lock_writer_gate(self.db.cache(), call_site);
        let write_tx = self.db.cache().begin_rw()?;
        let tree_guard = match self.block_tree_guard.try_read() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::WouldBlock) => {
                debug!(
                    call_site,
                    "block tree lock write-held during cache prune; deferring batch"
                );
                return Ok(None);
            }
            Err(std::sync::TryLockError::Poisoned(_)) => {
                eyre::bail!("block tree lock poisoned during {call_site}");
            }
        };
        // Pin `consensus_tx` while `tree_guard` is held (`T_tree_start <= T_db <= T_tree_end`).
        let consensus_tx = self.db.tx()?;
        let tree_snapshot = CanonicalTreeSnapshot::capture(&tree_guard);
        let write_migrated_tip = irys_database::block_index_latest_height(&consensus_tx)?;
        if tree_snapshot.has_gap_above(write_migrated_tip) {
            debug!(
                call_site,
                "canonical tree has gap above migrated tip during cache prune; deferring batch"
            );
            return Ok(None);
        }
        let res = f(&write_tx, &consensus_tx, &tree_snapshot, write_migrated_tip)?;
        // Drop the consensus RO txn before committing, but keep `tree_guard`
        // alive strictly through `write_tx.commit()`.
        drop(consensus_tx);
        write_tx.commit()?;
        drop(tree_guard);
        Ok(Some(res))
    }

    /// Runs a gated cache write transaction while holding `block_tree_guard`'s
    /// non-blocking `try_read()` guard AND every storage module's non-blocking
    /// `try_lock_durability_shared()` guard continuously across the consensus DB
    /// snapshot, the write-time durability recheck, and `write_tx.commit()`.
    ///
    /// Lock order & atomicity:
    /// - Cache writer gate -> MDBX RW txn -> non-blocking `block_tree_guard.try_read()`
    ///   -> non-blocking `sm.try_lock_durability_shared()` (sorted by `sm.id`).
    ///   Because both inner locks are non-blocking, lock-order inversion with
    ///   deep-reorg (`block_tree.write()`) or storage invalidations
    ///   (`durability_gate.write()`) is impossible.
    /// - Capturing each module's `durability_invalidation_epoch` and
    ///   `assignment_snapshot` before the closure and re-checking both right
    ///   before `write_tx.commit()` aborts the transaction without committing
    ///   if a wipe, rollback, CRC cut, partition shrink, assignment transition,
    ///   or placement registration started waiting while the shared guards were held.
    /// - Keeping all `durability_guards` and `tree_guard` alive through
    ///   `write_tx.commit()` prevents any concurrent wipe from overlapping the
    ///   committed deletion.
    fn try_update_cache_with_tree_and_durability_snapshot<T, F>(
        &self,
        call_site: &'static str,
        storage_modules: &[Arc<irys_domain::StorageModule>],
        f: F,
    ) -> eyre::Result<Option<T>>
    where
        F: FnOnce(
            &irys_database::scoped_tx::ScopedTxMut<irys_database::scoped_tx::Cache>,
            &<irys_database::reth_db::DatabaseEnv as reth_db::Database>::TX,
            &irys_domain::BlockTree,
            &CanonicalTreeSnapshot,
            Option<u64>,
        ) -> eyre::Result<T>,
    {
        let _gate = irys_database::db::lock_writer_gate(self.db.cache(), call_site);
        let write_tx = self.db.cache().begin_rw()?;
        let tree_guard = match self.block_tree_guard.try_read() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::WouldBlock) => {
                debug!(
                    call_site,
                    "block tree lock write-held during cache prune; deferring batch"
                );
                return Ok(None);
            }
            Err(std::sync::TryLockError::Poisoned(_)) => {
                eyre::bail!("block tree lock poisoned during {call_site}");
            }
        };
        let mut ordered_modules: Vec<&Arc<irys_domain::StorageModule>> =
            storage_modules.iter().collect();
        ordered_modules.sort_by_key(|sm| sm.id);
        ordered_modules.dedup_by_key(|sm| sm.id);

        let mut durability_guards = Vec::with_capacity(ordered_modules.len());
        let mut module_states = Vec::with_capacity(ordered_modules.len());
        for sm in &ordered_modules {
            let Some(guard) = sm.try_lock_durability_shared()? else {
                debug!(
                    call_site,
                    storage_module.id = sm.id,
                    "storage module durability gate write-held during cache prune; deferring batch"
                );
                return Ok(None);
            };
            let epoch = sm.durability_invalidation_epoch();
            let snapshot = sm.assignment_snapshot();
            if snapshot.registration_in_progress() {
                debug!(
                    call_site,
                    storage_module.id = sm.id,
                    "storage module placement registration active during cache prune; deferring batch"
                );
                return Ok(None);
            }
            durability_guards.push(guard);
            module_states.push((*sm, epoch, snapshot));
        }

        // Pin `consensus_tx` while `tree_guard` and `durability_guards` are held.
        let consensus_tx = self.db.tx()?;
        let tree_snapshot = CanonicalTreeSnapshot::capture(&tree_guard);
        let write_migrated_tip = irys_database::block_index_latest_height(&consensus_tx)?;
        if tree_snapshot.has_gap_above(write_migrated_tip) {
            debug!(
                call_site,
                "canonical tree has gap above migrated tip during cache prune; deferring batch"
            );
            return Ok(None);
        }
        let res = f(
            &write_tx,
            &consensus_tx,
            &tree_guard,
            &tree_snapshot,
            write_migrated_tip,
        )?;
        drop(consensus_tx);

        #[cfg(test)]
        self.wait_if_prune_pre_commit_paused();

        for (sm, epoch_before, snapshot_before) in &module_states {
            if sm.durability_invalidation_epoch() != *epoch_before {
                debug!(
                    call_site,
                    storage_module.id = sm.id,
                    "storage module durability invalidation started before cache commit; aborting batch"
                );
                return Ok(None);
            }
            let snapshot_after = sm.assignment_snapshot();
            if snapshot_after.registration_in_progress() || snapshot_after != *snapshot_before {
                debug!(
                    call_site,
                    storage_module.id = sm.id,
                    "storage module assignment or placement changed before cache commit; aborting batch"
                );
                return Ok(None);
            }
        }

        write_tx.commit()?;
        drop(durability_guards);
        drop(tree_guard);
        Ok(Some(res))
    }

    /// Whether the root has at least one tx and every one is included at or
    /// below `effective_migration_height` with no Publish promotion above
    /// `effective_migration_height`, and if not, why. Placements exist only
    /// after migration.
    fn root_migration<C: reth_db::transaction::DbTx, T: reth_db::transaction::DbTx>(
        tx: &C,
        consensus_tx: &T,
        data_commitment: DataCommitment,
        effective_migration_height: u64,
        canonical_publish_promotions: &HashMap<H256, u64>,
    ) -> eyre::Result<RootMigration> {
        let Some(cached) = tx.get::<CachedDataRoots>(data_commitment)? else {
            return Ok(RootMigration::NoRecord);
        };
        if cached.txid_set.is_empty() {
            return Ok(RootMigration::NoTxids);
        }
        for tx_id in cached.txid_set.iter() {
            let Some(meta) = get_data_tx_metadata(consensus_tx, tx_id)? else {
                return Ok(RootMigration::TxPending);
            };
            match meta.included_height {
                Some(height) if height <= effective_migration_height => {}
                _ => return Ok(RootMigration::TxPending),
            }
            if meta
                .promoted_height
                .is_some_and(|height| height > effective_migration_height)
                || canonical_publish_promotions
                    .get(tx_id)
                    .is_some_and(|&height| height > effective_migration_height)
            {
                return Ok(RootMigration::TxPending);
            }
        }
        Ok(RootMigration::Migrated)
    }

    /// Evaluates the CDR pruning-horizon policy for `cached`, reading tx
    /// metadata through `tx`. Shared by `prune_data_root_cache`'s scan and
    /// write phases so the delete-time re-check applies exactly the
    /// collect-time policy.
    fn cdr_eviction_state<T: reth_db::transaction::DbTx>(
        tx: &T,
        cached: &irys_database::db_cache::CachedDataRoot,
        prune_height: u64,
    ) -> eyre::Result<CdrEvictionState> {
        let mut inclusion_max_height: Option<u64> = None;
        let mut all_txs_confirmed = true;
        for tx_id in cached.txid_set.iter() {
            match get_data_tx_metadata(tx, tx_id)?.and_then(|m| m.included_height) {
                Some(h) => {
                    inclusion_max_height = Some(inclusion_max_height.map_or(h, |x| x.max(h)));
                }
                None => {
                    all_txs_confirmed = false;
                    break;
                }
            }
        }
        // Unmigrated confirmed CDRs carry a non-empty `block_set` hint and
        // may still have `expiry_height` if the cache commit lagged. Evicting
        // on that pre-confirmation TTL would drop roots that persist_metadata
        // already treated as confirmed.
        let horizon = if all_txs_confirmed {
            inclusion_max_height.or(cached.expiry_height)
        } else if cached.block_set.is_empty() {
            cached.expiry_height
        } else {
            None
        };
        let evictable = horizon.map_or(all_txs_confirmed, |max_height| max_height < prune_height);
        Ok(CdrEvictionState {
            inclusion_max_height,
            horizon,
            evictable,
        })
    }

    /// Capacity-prunes cached bodies older than the migration age.
    ///
    /// A body stays when a local ingress-proof range contains its offset, a
    /// placement row contains it, or a module assignment has not persisted it.
    /// Open drops the placement row when the file is not `Data`. The assignment
    /// remains, and the cached body is what a replica reads back until the
    /// file says `Data` for this chunk. A `Data` label whose index names
    /// another chunk is that chunk's bytes.
    ///
    /// A placed or proven body requires persisted `Data` at every local
    /// placement and the current signer's compact ingress hash before deletion.
    /// A body this node neither stores, proves nor owes normally requires a
    /// remote assignee's attestation for every live slot it occupies; in
    /// `Reclaim` mode, bodies of known placement are also released once
    /// `MAX_CUSTODY_HOLD` elapses, and if the cache remains at or above
    /// `max_cache_size_bytes`, the oldest held bodies are evicted under
    /// pressure (known placement first, then unknown placement).
    /// Both paths require every transaction of the root to be migrated:
    /// before migration, "unassigned" cannot be distinguished from
    /// "assigned, not migrated".
    ///
    /// A `HoldOnly` pass classifies and consults replica coverage, then
    /// announces held bodies without deleting anything.
    #[cfg(test)]
    fn prune_chunk_bodies(
        &self,
        migration_height: u64,
        mode: PassMode,
    ) -> eyre::Result<PruneTally> {
        self.prune_chunk_bodies_at(migration_height, mode, Instant::now())
    }

    #[tracing::instrument(level = "trace", skip_all)]
    fn prune_chunk_bodies_at(
        &self,
        migration_height: u64,
        mode: PassMode,
        pass_now: Instant,
    ) -> eyre::Result<PruneTally> {
        let local_address = self.config.irys_signer().address();
        let min_chunk_age_in_blocks = self
            .config
            .consensus
            .block_migration_depth
            .saturating_add(u32::from(self.config.node_config.cache.cache_clean_lag));
        let target_time_between_blocks_secs =
            self.config.consensus.difficulty_adjustment.block_time;
        let min_chunk_age_secs =
            u64::from(min_chunk_age_in_blocks).saturating_mul(target_time_between_blocks_secs);
        let now = UnixTimestamp::now()
            .expect("unable to get current unix timestamp")
            .as_secs();
        let delete_chunks_older_than =
            UnixTimestamp::from_secs(now.saturating_sub(min_chunk_age_secs));

        // Scan candidates under a short-lived read txn, then drop it before any
        // gated write (same shape as `prune_ingress_proofs`): holding a RO txn
        // across cache-writer-gate waits pins MVCC free-page reclamation.
        let mut candidates: BTreeMap<DataCommitment, BTreeSet<TxChunkOffset>> = BTreeMap::new();
        let mut candidate_updated_at: BTreeMap<(DataCommitment, TxChunkOffset), UnixTimestamp> =
            BTreeMap::new();
        let mut tally = PruneTally::default();
        {
            let tx = self.db.cache().begin_ro()?;
            let mut chunk_cursor = tx.cursor_dup_read::<CachedChunksIndex>()?;
            // Cap is on roots with old cached bodies collected in the read phase.
            // Start at a random key and wrap so early non-yielding roots cannot
            // starve later prunable roots; wrap stops at `seek_key`.
            walk_cursor_wrapped(
                &mut chunk_cursor,
                DataCommitment(H256::random()),
                &mut candidates,
                |candidates, data_commitment, entry| {
                    if entry.meta.updated_at >= delete_chunks_older_than {
                        tally.too_young += 1;
                        return Ok(ControlFlow::Continue(()));
                    }
                    if candidates.len() >= MAX_EVICTIONS_PER_RUN
                        && !candidates.contains_key(&data_commitment)
                    {
                        warn!(
                            chunk.candidates = candidates.len(),
                            "Hit max eviction limit collecting prune candidates, will continue next cycle"
                        );
                        return Ok(ControlFlow::Break(()));
                    }

                    candidates
                        .entry(data_commitment)
                        .or_default()
                        .insert(entry.index);
                    candidate_updated_at
                        .insert((data_commitment, entry.index), entry.meta.updated_at);
                    Ok(ControlFlow::Continue(()))
                },
                |candidates| candidates.len() >= MAX_EVICTIONS_PER_RUN,
            )?;
            drop(chunk_cursor);
            drop(tx);
        }

        let (tree_snapshot, consensus_tx) = {
            let tree = self.block_tree_guard.read();
            // Pin `consensus_tx` while `tree` is read-locked (`T_tree_start <= T_db <= T_tree_end`)
            // so no promotion can land in `BlockTree` or migrate/prune between the two views.
            let consensus_tx = self.db.tx()?;
            (CanonicalTreeSnapshot::capture(&tree), consensus_tx)
        };
        let (proof_ranges_by_root, root_migration, effective_migration_height) =
            self.db.view_cache_eyre(|tx| {
                let migrated_tip = irys_database::block_index_latest_height(&consensus_tx)?;
                let effective_migration_height =
                    migrated_tip.map_or(migration_height, |tip| migration_height.min(tip));
                let tree_has_gap = tree_snapshot.has_gap_above(migrated_tip);
                let mut proof_ranges = HashMap::with_capacity(candidates.len());
                let mut migration = HashMap::with_capacity(candidates.len());
                for root in candidates.keys() {
                    proof_ranges.insert(
                        *root,
                        Self::local_ingress_proof_ranges(tx.inner(), *root, local_address)?,
                    );
                    let status = if tree_has_gap {
                        RootMigration::TxPending
                    } else {
                        Self::root_migration(
                            tx.inner(),
                            &consensus_tx,
                            *root,
                            effective_migration_height,
                            &tree_snapshot.publish_promotions,
                        )?
                    };
                    migration.insert(*root, status);
                }
                Ok((proof_ranges, migration, effective_migration_height))
            })?;
        drop(consensus_tx);

        // Resolve placement and durability outside the write txn: each root
        // costs one submodule index read per storage module.
        // clone: pruning needs a stable set of shared module handles outside the guard.
        let storage_modules = self.storage_modules_guard.read().clone();
        let mut span_cache = PruneSpanCache::default();
        let mut durable_by_root: Vec<(DataCommitment, BTreeSet<TxChunkOffset>)> =
            Vec::with_capacity(candidates.len());
        let mut unprotected_by_root: Vec<(DataCommitment, BTreeSet<TxChunkOffset>)> = Vec::new();
        for (root, cached_offsets) in candidates {
            let count = u64::try_from(cached_offsets.len())?;
            tally.candidates += count;
            let status = irys_domain::trace_index_read(irys_domain::CACHE_RECLAIM, || {
                Self::local_chunk_placement_status(&storage_modules, root, &cached_offsets)
            });
            let ChunkPlacementStatus {
                placed,
                unpersisted,
            } = match status {
                Ok(status) => status,
                Err(error) => {
                    tally.unreadable += count;
                    warn!(chunk.data_commitment = ?root, ?error, "Keeping cached bodies with unreadable placement metadata");
                    continue;
                }
            };
            let migration = root_migration
                .get(&root)
                .copied()
                .unwrap_or(RootMigration::NoRecord);
            if migration != RootMigration::Migrated {
                tally.record_unmigrated(migration, count, u64::try_from(placed.len())?);
                continue;
            }
            let durable: BTreeSet<_> = placed.difference(&unpersisted).copied().collect();
            let not_durable = u64::try_from(cached_offsets.difference(&durable).count())?;
            let mut unprotected: BTreeSet<_> =
                cached_offsets.difference(&placed).copied().collect();
            if !unprotected.is_empty() {
                let keep = self.assigned_unpersisted_offsets(
                    root,
                    &unprotected,
                    &storage_modules,
                    effective_migration_height,
                    &mut span_cache,
                )?;
                let proof_ranges = proof_ranges_by_root
                    .get(&root)
                    .map_or(&[][..], Vec::as_slice);
                unprotected.retain(|offset| {
                    !keep.contains(offset) && !proof_ranges.iter().any(|r| r.contains(offset))
                });
            }
            // Placed here, assigned here, or proven here and not yet persisted `Data`.
            let unprotected_not_durable = u64::try_from(unprotected.difference(&durable).count())?;
            tally.not_durable += not_durable - unprotected_not_durable;
            if !unprotected.is_empty() {
                unprotected_by_root.push((root, unprotected));
            }
            if !durable.is_empty() {
                durable_by_root.push((root, durable));
            }
        }

        // No local module stores or owes these bodies, so this node may hold
        // the only copy. Delete one only once a remote assignee attests a
        // persisted copy for every live slot it occupies (or, in `Reclaim`,
        // once the custody hold TTL elapses for bodies of known placement);
        // hold the rest.
        let SplitReplicated {
            released_by_root,
            ttl_released,
            held,
            unknown_placement,
        } = self.split_replicated(
            unprotected_by_root,
            &candidate_updated_at,
            effective_migration_height,
            mode,
            pass_now,
            &mut span_cache,
        )?;
        let mut pruned_chunks = 0_u64;
        if mode == PassMode::HoldOnly {
            tally.hold_only += u64::try_from(
                durable_by_root
                    .iter()
                    .chain(&released_by_root)
                    .map(|(_, offsets)| offsets.len())
                    .sum::<usize>(),
            )?;
            tally.kept_unreplicated += u64::try_from(held.len())?;
            tally.reannounced += self.reannounce_held(&held, pass_now)?;
        } else {
            // The snapshot above can go stale before this delete: a drive wipe,
            // slot exit, rollback, partition shrink, or confirmed CRC mismatch
            // invalidates on-disk durability. Re-check every batch inside the
            // MDBX write transaction while holding each module's shared
            // durability gate and checking its invalidation epoch right before
            // commit so no wipe can race between recheck and commit.
            #[cfg(test)]
            if !durable_by_root.is_empty() {
                self.wait_if_prune_recheck_paused();
            }
            struct DurableBatchOutcome {
                counts: irys_database::ReclaimCounts,
                not_durable: u64,
                unmigrated: Vec<(RootMigration, u64)>,
            }
            for batch in durable_by_root.chunks(256) {
                let offered: usize = batch.iter().map(|(_, offsets)| offsets.len()).sum();
                let Some(outcome) = self.try_update_cache_with_tree_and_durability_snapshot(
                    "cache_service.prune_chunks_batch",
                    &storage_modules,
                    |write_tx, consensus_tx, tree_guard, tree_snapshot, write_migrated_tip| {
                        let write_effective_height = write_migrated_tip.map_or(
                            effective_migration_height,
                            |tip| effective_migration_height.min(tip),
                        );
                        let view = InTxnView {
                            cache_tx: write_tx.inner(),
                            consensus_tx,
                            tree: tree_guard,
                            tree_snapshot,
                            migrated_tip: write_migrated_tip,
                        };
                        let confirmed = self.recheck_durable_chunk_offsets_in_tx(
                            &view,
                            &storage_modules,
                            batch,
                            write_effective_height,
                            &mut span_cache,
                        );
                        let still_durable: usize =
                            confirmed.iter().map(|(_, offsets)| offsets.len()).sum();
                        let not_durable = u64::try_from(offered.saturating_sub(still_durable))?;
                        let mut counts = irys_database::ReclaimCounts::default();
                        let mut unmigrated = Vec::new();
                        for (root, durable_tx_offsets) in &confirmed {
                            let migration = Self::root_migration(
                                write_tx.inner(),
                                consensus_tx,
                                *root,
                                write_effective_height,
                                &tree_snapshot.publish_promotions,
                            )?;
                            if migration != RootMigration::Migrated {
                                let count = u64::try_from(durable_tx_offsets.len())?;
                                unmigrated.push((migration, count));
                                continue;
                            }
                            trace!(chunk.data_commitment = ?root, "Pruning durably stored cached chunk bodies");
                            let root_counts = reclaim_cached_chunks_older_than(
                                write_tx,
                                *root,
                                local_address,
                                durable_tx_offsets,
                                delete_chunks_older_than,
                            )?;
                            if root_counts.deleted > 0 {
                                debug!(chunk.data_commitment = ?root, chunk.pruned_chunks = root_counts.deleted, "Pruned durably stored cached chunk bodies");
                            }
                            counts.deleted += root_counts.deleted;
                            counts.too_young += root_counts.too_young;
                            counts.no_ingress_hash += root_counts.no_ingress_hash;
                        }
                        Ok(DurableBatchOutcome {
                            counts,
                            not_durable,
                            unmigrated,
                        })
                    },
                )?
                else {
                    tally.not_durable += u64::try_from(offered)?;
                    continue;
                };
                // Count only outcomes whose enclosing MDBX transaction committed.
                tally.not_durable += outcome.not_durable;
                for (migration, count) in outcome.unmigrated {
                    tally.record_unmigrated(migration, count, count);
                }
                pruned_chunks = pruned_chunks.saturating_add(outcome.counts.deleted);
                tally.deleted_durable += outcome.counts.deleted;
                tally.too_young += outcome.counts.too_young;
                tally.no_ingress_hash += outcome.counts.no_ingress_hash;
            }

            tally.unplaced_attempted += u64::try_from(
                released_by_root
                    .iter()
                    .map(|(_, offsets)| offsets.len())
                    .sum::<usize>(),
            )?;
            let (batch_pruned, released_deleted) = self.prune_unprotected_batches(
                &released_by_root,
                &storage_modules,
                effective_migration_height,
                local_address,
                delete_chunks_older_than,
                &mut span_cache,
                &mut tally,
            )?;
            pruned_chunks = pruned_chunks.saturating_add(batch_pruned);
            tally.deleted_unplaced += batch_pruned;

            // Pressure fallback: if normal reclamation still leaves the cache
            // at or above `max_cache_size_bytes` (which causes HTTP
            // `POST /v1/chunk` to return `503 CacheFull`), walk held bodies
            // (known placement oldest-first, then unknown placement
            // oldest-first) until enough deletes commit or no candidates
            // remain. Bodies this node stores, proves, or owes remain
            // protected by `prune_unprotected_batches`.
            let mut pressure_attempted = 0_usize;
            let mut pressure_deleted = BTreeSet::new();
            if !held.is_empty() {
                let chunk_size = self.config.consensus.chunk_size;
                let max_cache_size_bytes = self.config.node_config.cache.max_cache_size_bytes;
                let mut ordered: Option<Vec<(DataCommitment, TxChunkOffset)>> = None;
                let mut cursor = 0_usize;
                let mut pressure_pruned = 0_u64;
                loop {
                    // Re-read occupancy before each batch so concurrent
                    // reclamation stops eviction as soon as the cache is
                    // below `max_cache_size_bytes`, while exact capacity
                    // (`==`) still budgets one deletion.
                    let (_, current_cache_size) = self.db.view_cache_eyre(|tx| {
                        get_cache_size::<CachedChunks, _>(tx.inner(), chunk_size)
                    })?;
                    let Some(excess_chunks) = (current_cache_size >= max_cache_size_bytes)
                        .then(|| current_cache_size.saturating_sub(max_cache_size_bytes))
                        .and_then(|excess| excess.checked_div(chunk_size))
                    else {
                        break;
                    };
                    let remaining_needed =
                        usize::try_from(excess_chunks.saturating_add(1)).unwrap_or(usize::MAX);
                    let ordered_list = ordered.get_or_insert_with(|| {
                        warn!(
                            chunk_cache_size = current_cache_size,
                            max_cache_size_bytes,
                            needed_deletions = remaining_needed,
                            held_total = held.len(),
                            "Cache at or above max capacity; releasing oldest held unplaced bodies to relieve CacheFull pressure"
                        );
                        self.replica_custody.oldest_held(&held, &unknown_placement)
                    });
                    if cursor >= ordered_list.len() {
                        break;
                    }
                    let step = remaining_needed.min(256).min(ordered_list.len() - cursor);
                    let slice = &ordered_list[cursor..cursor + step];
                    cursor += step;
                    pressure_attempted += slice.len();
                    tally.unplaced_attempted += u64::try_from(slice.len())?;

                    let mut by_root: BTreeMap<DataCommitment, BTreeSet<TxChunkOffset>> =
                        BTreeMap::new();
                    for &(root, offset) in slice {
                        by_root.entry(root).or_default().insert(offset);
                    }
                    let pressure_batches: Vec<_> = by_root.into_iter().collect();
                    let (step_pruned, step_deleted) = self.prune_unprotected_batches(
                        &pressure_batches,
                        &storage_modules,
                        effective_migration_height,
                        local_address,
                        delete_chunks_older_than,
                        &mut span_cache,
                        &mut tally,
                    )?;
                    pressure_pruned = pressure_pruned.saturating_add(step_pruned);
                    pressure_deleted.extend(step_deleted);
                }
                pruned_chunks = pruned_chunks.saturating_add(pressure_pruned);
                tally.deleted_unplaced += pressure_pruned;
            }

            // Announce after all deletions so no body is announced and then
            // deleted in the same pass, while any TTL-expired key whose delete
            // was skipped still gets announced.
            let mut to_announce: BTreeSet<_> =
                held.difference(&pressure_deleted).copied().collect();
            if !ttl_released.is_empty() {
                let released_deleted_set: BTreeSet<_> = released_deleted.into_iter().collect();
                to_announce.extend(ttl_released.difference(&released_deleted_set).copied());
            }
            // Candidates offered to pressure eviction are already accounted for
            // in `unplaced_attempted` (split across `deleted_unplaced` and
            // `unplaced_kept`); only untouched held bodies count as
            // `kept_unreplicated`.
            tally.kept_unreplicated +=
                u64::try_from(held.len().saturating_sub(pressure_attempted))?;
            tally.reannounced += self.reannounce_held(&to_announce, pass_now)?;
        }

        info!(
            prune.mode = ?mode,
            chunk.pruned_chunks = pruned_chunks,
            prune.candidates = tally.candidates,
            prune.deleted_durable = tally.deleted_durable,
            prune.deleted_unplaced = tally.deleted_unplaced,
            prune.kept_too_young = tally.too_young,
            prune.kept_not_durable = tally.not_durable,
            prune.kept_no_ingress_hash = tally.no_ingress_hash,
            prune.kept_root_not_migrated = tally.root_not_migrated,
            prune.root_no_record = tally.root_no_record,
            prune.root_no_txids = tally.root_no_txids,
            prune.root_not_migrated_placed = tally.root_not_migrated_placed,
            prune.kept_unreadable = tally.unreadable,
            prune.kept_unplaced = tally.unplaced_kept(),
            prune.kept_unreplicated = tally.kept_unreplicated,
            prune.kept_hold_only = tally.hold_only,
            prune.reannounced = tally.reannounced,
            "Completed chunk pruning pass"
        );
        metrics::record_cache_prune_pass(&tally);
        Ok(tally)
    }

    /// One `Reclaim` pass, as `prune_cache` runs above the threshold.
    #[cfg(test)]
    fn prune_durably_migrated_chunk_bodies(
        &self,
        migration_height: u64,
    ) -> eyre::Result<PruneTally> {
        self.prune_chunk_bodies(migration_height, PassMode::Reclaim)
    }

    /// Offsets from `batch` that still have no local placement. A placement
    /// made since the scan, or an unreadable module, keeps the body.
    fn recheck_unplaced_chunk_offsets(
        storage_modules: &[Arc<irys_domain::StorageModule>],
        batch: &[(DataCommitment, BTreeSet<TxChunkOffset>)],
    ) -> Vec<(DataCommitment, BTreeSet<TxChunkOffset>)> {
        let mut still = Vec::with_capacity(batch.len());
        'roots: for (root, offsets) in batch {
            let mut remaining = offsets.clone();
            for storage_module in storage_modules {
                match storage_module.placed_tx_offsets_for_data_commitment(*root, offsets) {
                    Ok(placed) => remaining.retain(|offset| !placed.contains(offset)),
                    Err(_) => continue 'roots,
                }
            }
            if !remaining.is_empty() {
                still.push((*root, remaining));
            }
        }
        still
    }

    /// Partition size of the canonical epoch. Fission changes it at an epoch
    /// boundary, so slot indexes come from the snapshot, not the config.
    fn canonical_partition_chunks(&self) -> u64 {
        self.block_tree_guard
            .read()
            .canonical_epoch_snapshot()
            .partition_chunks()
    }

    /// Re-checks unprotected candidates against local placements, local
    /// assignments, migration, and local ingress proofs before deleting their
    /// cached chunk bodies. Returns `(deleted_count, deleted_keys)` for keys
    /// whose enclosing MDBX transaction committed.
    #[expect(
        clippy::too_many_arguments,
        reason = "shared write-path helper for normal and CacheFull-pressure unprotected pruning"
    )]
    fn prune_unprotected_batches(
        &self,
        unprotected_by_root: &[(DataCommitment, BTreeSet<TxChunkOffset>)],
        storage_modules: &[Arc<irys_domain::StorageModule>],
        migration_height: u64,
        local_address: irys_types::IrysAddress,
        delete_chunks_older_than: UnixTimestamp,
        span_cache: &mut PruneSpanCache,
        tally: &mut PruneTally,
    ) -> eyre::Result<(u64, Vec<(DataCommitment, TxChunkOffset)>)> {
        let mut total_pruned = 0_u64;
        let mut deleted_keys = Vec::new();
        for batch in unprotected_by_root.chunks(256) {
            let Some((batch_pruned, batch_deleted, batch_unmigrated)) = self
                .try_update_cache_with_tree_and_durability_snapshot(
                    "cache_service.prune_unprotected_chunks_batch",
                    storage_modules,
                    |write_tx, consensus_tx, tree_guard, tree_snapshot, write_migrated_tip| {
                        let write_effective_height = write_migrated_tip
                            .map_or(migration_height, |tip| migration_height.min(tip));
                        let view = InTxnView {
                            cache_tx: write_tx.inner(),
                            consensus_tx,
                            tree: tree_guard,
                            tree_snapshot,
                            migrated_tip: write_migrated_tip,
                        };
                        let still = Self::recheck_unplaced_chunk_offsets(storage_modules, batch);
                        let mut batch_pruned = 0_u64;
                        let mut batch_deleted = Vec::new();
                        let mut batch_unmigrated = Vec::new();
                        for (root, offsets) in still {
                            let keep = self.assigned_unpersisted_offsets_in_tx(
                                &view,
                                root,
                                &offsets,
                                storage_modules,
                                write_effective_height,
                                span_cache,
                            )?;
                            let remaining: BTreeSet<TxChunkOffset> =
                                offsets.difference(&keep).copied().collect();
                            if remaining.is_empty() {
                                continue;
                            }
                            let migration = Self::root_migration(
                                write_tx.inner(),
                                consensus_tx,
                                root,
                                write_effective_height,
                                &tree_snapshot.publish_promotions,
                            )?;
                            if migration != RootMigration::Migrated {
                                let count = u64::try_from(remaining.len())?;
                                batch_unmigrated.push((migration, count));
                                continue;
                            }
                            // A proof stored since the scan protects its range.
                            let proof_ranges = Self::local_ingress_proof_ranges(
                                write_tx.inner(),
                                root,
                                local_address,
                            )?;
                            let offsets: BTreeSet<_> = remaining
                                .iter()
                                .filter(|offset| {
                                    !proof_ranges.iter().any(|range| range.contains(offset))
                                })
                                .copied()
                                .collect();
                            if offsets.is_empty() {
                                continue;
                            }
                            let pruned = delete_unprotected_cached_chunks_older_than(
                                write_tx,
                                root,
                                &offsets,
                                delete_chunks_older_than,
                            )?;
                            if pruned > 0 {
                                batch_pruned = batch_pruned.saturating_add(pruned);
                                if pruned == u64::try_from(offsets.len())? {
                                    batch_deleted
                                        .extend(offsets.iter().map(|offset| (root, *offset)));
                                } else {
                                    let mut cursor =
                                        write_tx.cursor_dup_read::<CachedChunksIndex>()?;
                                    for &offset in &offsets {
                                        let still_present = cursor
                                            .seek_by_key_subkey(root, *offset)?
                                            .is_some_and(|entry| entry.index == offset);
                                        if !still_present {
                                            batch_deleted.push((root, offset));
                                        }
                                    }
                                }
                                debug!(chunk.data_commitment = ?root, chunk.pruned_chunks = pruned, "Pruned cached chunk bodies this node does not store");
                            }
                        }
                        Ok((batch_pruned, batch_deleted, batch_unmigrated))
                    },
                )?
            else {
                continue;
            };
            for (migration, count) in batch_unmigrated {
                tally.record_unmigrated(migration, count, 0);
                tally.unplaced_unmigrated += count;
            }
            if !batch_deleted.is_empty() {
                // Clear hold tracking as soon as each batch commits so a
                // failure in a later batch cannot leave stale hold entries for
                // already-deleted chunks.
                self.replica_custody.forget_held(&batch_deleted);
            }
            total_pruned = total_pruned.saturating_add(batch_pruned);
            deleted_keys.extend(batch_deleted);
        }
        Ok((total_pruned, deleted_keys))
    }

    /// Splits unprotected bodies into those replicas have released (or, in
    /// `Reclaim`, bodies of known placement whose custody hold TTL has
    /// expired), still grouped by root, and those this node must hold. One
    /// coverage call covers the whole pass.
    fn split_replicated(
        &self,
        unprotected_by_root: Vec<(DataCommitment, BTreeSet<TxChunkOffset>)>,
        candidate_updated_at: &BTreeMap<(DataCommitment, TxChunkOffset), UnixTimestamp>,
        migration_height: u64,
        mode: PassMode,
        pass_now: Instant,
        span_cache: &mut PruneSpanCache,
    ) -> eyre::Result<SplitReplicated> {
        let chunks_per_partition = self.canonical_partition_chunks();
        let mut candidates = Vec::new();
        let mut unresolved_roots = HashSet::new();
        for (root, offsets) in &unprotected_by_root {
            let resolved = self.resolve_root_ledger_spans(*root, migration_height, span_cache)?;
            if resolved.has_unresolved_publish {
                unresolved_roots.insert(*root);
                continue;
            }
            candidates.extend(offsets.iter().map(|tx_offset| CoverageCandidate {
                data_commitment: *root,
                tx_offset: *tx_offset,
                points: slot_points(&resolved.spans, *tx_offset, chunks_per_partition),
            }));
        }
        let unknown_placement: BTreeSet<(DataCommitment, TxChunkOffset)> = candidates
            .iter()
            .filter(|c| c.points.is_empty())
            .map(|candidate| (candidate.data_commitment, candidate.tx_offset))
            .collect();
        let mut released = self.replica_custody.released(&candidates);
        let unreplicated: BTreeMap<(DataCommitment, TxChunkOffset), UnixTimestamp> = candidates
            .iter()
            .map(|candidate| (candidate.data_commitment, candidate.tx_offset))
            .filter(|key| !released.contains(key))
            .filter_map(|key| candidate_updated_at.get(&key).map(|&ts| (key, ts)))
            .collect();
        let ttl_expired = self
            .replica_custody
            .expire_held(&released, &unreplicated, pass_now);
        // Only evict on TTL expiry when reclaiming space, and only for bodies
        // whose placement is known. Bodies of unknown placement stay held
        // (and tracked for age so pressure eviction can still order them after
        // known-placement bodies at `max_cache_size_bytes`).
        let mut ttl_released = BTreeSet::new();
        if mode == PassMode::Reclaim {
            ttl_released = ttl_expired
                .into_iter()
                .filter(|key| !unknown_placement.contains(key))
                .collect();
            if !ttl_released.is_empty() {
                warn!(
                    expired_count = ttl_released.len(),
                    "Replica custody hold TTL elapsed for unplaced cached bodies; releasing for eviction"
                );
                released.extend(ttl_released.iter().copied());
            }
        }
        let mut held = BTreeSet::new();
        let mut released_by_root = Vec::with_capacity(unprotected_by_root.len());
        for (root, offsets) in unprotected_by_root {
            if unresolved_roots.contains(&root) {
                // Keep unresolved Publish promotions fully protected: never
                // place them in `held` (where `CacheFull` pressure eviction
                // would select them) or `released_by_root`.
                continue;
            }
            let (releasable, unreleased): (BTreeSet<_>, BTreeSet<_>) = offsets
                .into_iter()
                .partition(|offset| released.contains(&(root, *offset)));
            held.extend(unreleased.into_iter().map(|offset| (root, offset)));
            if !releasable.is_empty() {
                released_by_root.push((root, releasable));
            }
        }
        Ok(SplitReplicated {
            released_by_root,
            ttl_released,
            held,
            unknown_placement,
        })
    }

    /// Announces the held bodies that are due, without loading or pushing chunk
    /// bodies: an assignee that lacks one pulls it through its fetch path.
    /// Returns how many were announced.
    fn reannounce_held(
        &self,
        held: &BTreeSet<(DataCommitment, TxChunkOffset)>,
        pass_now: Instant,
    ) -> eyre::Result<u64> {
        let due = self.replica_custody.due_reannouncements(held, pass_now);
        if due.is_empty() {
            return Ok(0);
        }
        let geometry = self.config.data_tree_geometry();
        self.db.view_cache_eyre(|tx| {
            let mut announced = 0_u64;
            for (root, tx_offset) in due {
                // Deleted since the scan: nothing left to announce.
                let Some(announcement) =
                    irys_database::cached_chunk_announcement(tx, root, tx_offset, &geometry)?
                else {
                    continue;
                };
                let message = GossipBroadcastMessageV2::chunk_announcement(announcement, &geometry);
                if self.gossip_broadcast.send_traced(message).is_err() {
                    debug!("Gossip broadcast channel closed, stopping re-announcement");
                    break;
                }
                announced += 1;
            }
            Ok(announced)
        })
    }

    fn local_chunk_placement_status(
        storage_modules: &[Arc<irys_domain::StorageModule>],
        root: DataCommitment,
        offsets: &BTreeSet<TxChunkOffset>,
    ) -> eyre::Result<ChunkPlacementStatus> {
        let mut combined = ChunkPlacementStatus::default();
        for storage_module in storage_modules {
            let status = storage_module
                .chunk_placement_status(root, offsets)
                .wrap_err_with(|| {
                    format!("storage module {} placement lookup", storage_module.id)
                })?;
            combined.placed.extend(status.placed);
            combined.unpersisted.extend(status.unpersisted);
        }
        Ok(combined)
    }

    /// Offsets whose every local placement is still persisted, checked inside
    /// an active cache write transaction under the modules' durability guards.
    /// An unreadable module keeps all bodies of that root until a later pass
    /// can check it.
    fn recheck_durable_chunk_offsets_in_tx<
        C: reth_db::transaction::DbTx,
        T: reth_db::transaction::DbTx,
    >(
        &self,
        view: &InTxnView<'_, C, T>,
        storage_modules: &[Arc<irys_domain::StorageModule>],
        batch: &[(DataCommitment, BTreeSet<TxChunkOffset>)],
        migration_height: u64,
        span_cache: &mut PruneSpanCache,
    ) -> Vec<(DataCommitment, BTreeSet<TxChunkOffset>)> {
        let mut confirmed = Vec::with_capacity(batch.len());
        for (root, offsets) in batch {
            let still = Self::local_chunk_placement_status(storage_modules, *root, offsets)
                .and_then(|mut status| {
                    status
                        .placed
                        .retain(|offset| !status.unpersisted.contains(offset));
                    // Reopen can drop an unwritten placement's index row. A
                    // persisted sibling must not hide that assigned hole.
                    let owed = self.assigned_unpersisted_offsets_in_tx(
                        view,
                        *root,
                        &status.placed,
                        storage_modules,
                        migration_height,
                        span_cache,
                    )?;
                    status.placed.retain(|offset| !owed.contains(offset));
                    Ok(status.placed)
                });
            match still {
                Ok(still) => {
                    if !still.is_empty() {
                        confirmed.push((*root, still));
                    }
                }
                Err(error) => {
                    warn!(chunk.data_commitment = ?root, ?error, "Keeping cached bodies; durability re-check failed");
                }
            }
        }
        confirmed
    }

    /// Offsets in `candidates` that a local module is still assigned to store
    /// and that are not this chunk's persisted `Data`.
    ///
    /// Open drops the placement row when the file is not `Data`. The partition
    /// assignment and the canonical ledger range stay. Keep the cached body
    /// until the file says `Data` and the index does not name another chunk
    /// there. A missing block or tx header skips that span. A database error
    /// fails the prune.
    fn assigned_unpersisted_offsets(
        &self,
        data_commitment: DataCommitment,
        candidates: &BTreeSet<TxChunkOffset>,
        storage_modules: &[Arc<irys_domain::StorageModule>],
        migration_height: u64,
        span_cache: &mut PruneSpanCache,
    ) -> eyre::Result<BTreeSet<TxChunkOffset>> {
        #[cfg(test)]
        let _timer = prune_timing::AssignmentTimer::start();
        if candidates.is_empty() {
            return Ok(BTreeSet::new());
        }
        let resolved =
            self.resolve_root_ledger_spans(data_commitment, migration_height, span_cache)?;
        Self::assigned_unpersisted_offsets_for_spans(
            data_commitment,
            candidates,
            storage_modules,
            resolved,
        )
    }

    /// Same as [`Self::assigned_unpersisted_offsets`], reading cache, consensus,
    /// and canonical block-tree state through `view` without taking nested locks
    /// or opening nested MDBX transactions.
    fn assigned_unpersisted_offsets_in_tx<
        C: reth_db::transaction::DbTx,
        T: reth_db::transaction::DbTx,
    >(
        &self,
        view: &InTxnView<'_, C, T>,
        data_commitment: DataCommitment,
        candidates: &BTreeSet<TxChunkOffset>,
        storage_modules: &[Arc<irys_domain::StorageModule>],
        migration_height: u64,
        span_cache: &mut PruneSpanCache,
    ) -> eyre::Result<BTreeSet<TxChunkOffset>> {
        #[cfg(test)]
        let _timer = prune_timing::AssignmentTimer::start();
        if candidates.is_empty() {
            return Ok(BTreeSet::new());
        }
        let resolved = self.resolve_root_ledger_spans_in_tx(
            view,
            data_commitment,
            migration_height,
            span_cache,
        )?;
        Self::assigned_unpersisted_offsets_for_spans(
            data_commitment,
            candidates,
            storage_modules,
            resolved,
        )
    }

    fn assigned_unpersisted_offsets_for_spans(
        data_commitment: DataCommitment,
        candidates: &BTreeSet<TxChunkOffset>,
        storage_modules: &[Arc<irys_domain::StorageModule>],
        resolved: RootLedgerSpans,
    ) -> eyre::Result<BTreeSet<TxChunkOffset>> {
        let mut keep = BTreeSet::new();
        let has_assigned_module = storage_modules.iter().any(|sm| {
            sm.partition_assignment()
                .is_some_and(|a| a.ledger_id.is_some() && a.slot_index.is_some())
        });
        if resolved.has_unresolved_publish {
            // Cannot rule out a live or local Publish placement until the
            // promotion span resolves; keep every candidate offset
            // conservatively even when no local storage modules are assigned.
            return Ok(candidates.clone());
        }
        if !has_assigned_module || resolved.spans.is_empty() {
            return Ok(keep);
        }
        let spans = resolved.spans;
        for tx_offset in candidates {
            let raw = u64::from(**tx_offset);
            let mut keep_offset = false;
            'spans: for span in &spans {
                if raw >= span.chunk_count {
                    continue;
                }
                let Some(ledger_offset) = checked_ledger_offset(span.start, raw) else {
                    continue;
                };
                for sm in storage_modules {
                    // Read live assignments here so a module assigned during
                    // `ledger_spans_for_root` is never omitted from the check.
                    let Some((ledger_id, slot_index)) = sm
                        .partition_assignment()
                        .and_then(|a| Some((a.ledger_id?, a.slot_index?)))
                    else {
                        continue;
                    };
                    if ledger_id != u32::from(span.ledger) {
                        continue;
                    }
                    // `contains_offset` and the helper multiply `slot * num_chunks`
                    // in `u64`. Debug builds panic on overflow. Release builds wrap.
                    // A product that does not fit is not this slot.
                    if u64::try_from(slot_index)
                        .ok()
                        .and_then(|slot| slot.checked_mul(sm.partition_chunks()))
                        .is_none()
                    {
                        continue;
                    }
                    // A refused mapping (width clamped below the chain's) does
                    // not show that this module holds no copy. Keep the body.
                    if sm.get_storage_module_ledger_offsets().is_err() {
                        keep_offset = true;
                        break 'spans;
                    }
                    if !sm.contains_offset(ledger_offset) {
                        continue;
                    }
                    let Ok(partition_raw) =
                        sm.make_offset_partition_relative_guarded(ledger_offset)
                    else {
                        continue;
                    };
                    let partition_offset = PartitionChunkOffset::from(partition_raw);
                    // One placement point read. A span view would walk every
                    // interval in the partition for a single candidate.
                    let indexed = sm.data_root_and_tx_offset_at(partition_offset)?;
                    let names_this_chunk = indexed.is_some_and(|(commitment, _root, tx_off)| {
                        commitment == data_commitment && tx_off == *tx_offset
                    });
                    // A stored placement for a different chunk means the Data
                    // label is that chunk's bytes, not this one's.
                    if (indexed.is_some() && !names_this_chunk)
                        || !sm.is_data_chunk_persisted_at(partition_offset)
                    {
                        keep_offset = true;
                        break 'spans;
                    }
                }
            }
            if keep_offset {
                keep.insert(*tx_offset);
            }
        }
        Ok(keep)
    }

    /// Resolves ledger spans for `data_commitment` at or below `migration_height`
    /// using the already-held cache write txn, consensus RO txn, and block-tree
    /// read guard without taking nested locks or opening nested MDBX txns.
    fn resolve_root_ledger_spans_in_tx<
        C: reth_db::transaction::DbTx,
        T: reth_db::transaction::DbTx,
    >(
        &self,
        view: &InTxnView<'_, C, T>,
        data_commitment: DataCommitment,
        migration_height: u64,
        span_cache: &mut PruneSpanCache,
    ) -> eyre::Result<RootLedgerSpans> {
        let Some(cached) = view.cache_tx.get::<CachedDataRoots>(data_commitment)? else {
            return Ok(RootLedgerSpans {
                spans: Vec::new(),
                has_unresolved_publish: view.tree_snapshot.has_gap_above(view.migrated_tip),
                evaluated_txs: BTreeMap::new(),
            });
        };
        let mut headers = Vec::with_capacity(cached.txid_set.len());
        for tx_id in &cached.txid_set {
            #[cfg(test)]
            prune_timing::record(prune_timing::Read::RootHeader);
            if let Some(header) = tx_header_by_txid(view.consensus_tx, tx_id)? {
                headers.push(header);
            }
        }
        let migrated_tip_u64 = view.migrated_tip.unwrap_or(0);
        let mut evaluated_txs: BTreeMap<H256, EvaluatedTxMigration> = cached
            .txid_set
            .into_iter()
            .map(|tx_id| {
                (
                    tx_id,
                    EvaluatedTxMigration {
                        included_height: None,
                        promoted_height: None,
                    },
                )
            })
            .collect();
        let mut spans = Vec::new();
        let mut has_unresolved_publish = view.tree_snapshot.has_gap_above(view.migrated_tip);
        for header in &headers {
            let canonical_promoted = if migration_height > migrated_tip_u64
                && view.tree_snapshot.latest_height > migrated_tip_u64
                && header.promoted_height().is_none()
            {
                view.tree_snapshot
                    .publish_promotions
                    .get(&header.id)
                    .copied()
                    .filter(|&h| h > migrated_tip_u64 && h <= migration_height)
            } else {
                None
            };
            evaluated_txs.insert(
                header.id,
                EvaluatedTxMigration {
                    included_height: header.metadata().included_height,
                    promoted_height: header.promoted_height().or(canonical_promoted),
                },
            );
            for (ledger, height) in
                Self::inclusion_placements(header, migration_height, canonical_promoted)
            {
                if let Some(span) = self.tx_span_in_block_in_tx(
                    view.tree,
                    view.consensus_tx,
                    header.id,
                    ledger,
                    height,
                    span_cache,
                )? {
                    spans.push(span);
                } else if ledger == DataLedger::Publish && header.data_size > 0 {
                    has_unresolved_publish = true;
                }
            }
        }
        Ok(RootLedgerSpans {
            spans,
            has_unresolved_publish,
            evaluated_txs,
        })
    }

    /// Resolves ledger spans for `data_commitment` at or below `migration_height`,
    /// supplementing consensus DB metadata with canonical unmigrated Publish
    /// promotions from `BlockTree` whenever `migration_height > migrated_tip`.
    ///
    /// Pins `consensus_tx` while holding `block_tree_guard.read()`
    /// (`T_tree_start <= T_db <= T_tree_end`) so no promotion can land in
    /// `BlockTree` or migrate/prune between the two views.
    fn resolve_root_ledger_spans(
        &self,
        data_commitment: DataCommitment,
        migration_height: u64,
        span_cache: &mut PruneSpanCache,
    ) -> eyre::Result<RootLedgerSpans> {
        let (tree_snapshot, consensus_tx) = {
            let tree = self.block_tree_guard.read();
            let consensus_tx = self.db.tx()?;
            (CanonicalTreeSnapshot::capture(&tree), consensus_tx)
        };
        let (txids, headers, migrated_tip) = self.db.view_cache_eyre(|tx| {
            let migrated_tip = irys_database::block_index_latest_height(&consensus_tx)?;
            let Some(cached) = tx.get::<CachedDataRoots>(data_commitment)? else {
                return Ok((Vec::new(), Vec::new(), migrated_tip));
            };
            let mut headers = Vec::with_capacity(cached.txid_set.len());
            for tx_id in &cached.txid_set {
                #[cfg(test)]
                prune_timing::record(prune_timing::Read::RootHeader);
                if let Some(header) = tx_header_by_txid(&consensus_tx, tx_id)? {
                    headers.push(header);
                }
            }
            Ok((cached.txid_set, headers, migrated_tip))
        })?;
        drop(consensus_tx);
        let migrated_tip_u64 = migrated_tip.unwrap_or(0);
        let unmigrated_promotions = if migration_height > migrated_tip_u64
            && tree_snapshot.latest_height > migrated_tip_u64
        {
            let matching_txids: Vec<H256> = headers
                .iter()
                .filter(|header| {
                    header.promoted_height().is_none()
                        && tree_snapshot
                            .publish_promotions
                            .get(&header.id)
                            .is_some_and(|&h| h > migrated_tip_u64 && h <= migration_height)
                })
                .map(|header| header.id)
                .collect();
            if matching_txids.is_empty() {
                BTreeMap::new()
            } else {
                crate::block_producer::ledger_expiry::resolve_promotion_heights_on_branch(
                    &matching_txids,
                    tree_snapshot.latest_hash,
                    tree_snapshot.latest_height.saturating_add(1),
                    &self.config,
                    &self.block_tree_guard,
                    &self.db,
                )?
            }
        } else {
            BTreeMap::new()
        };
        let mut evaluated_txs: BTreeMap<H256, EvaluatedTxMigration> = txids
            .into_iter()
            .map(|tx_id| {
                (
                    tx_id,
                    EvaluatedTxMigration {
                        included_height: None,
                        promoted_height: None,
                    },
                )
            })
            .collect();
        let mut spans = Vec::new();
        let mut has_unresolved_publish = tree_snapshot.has_gap_above(migrated_tip);
        for header in &headers {
            let canonical_promoted = unmigrated_promotions.get(&header.id).copied();
            evaluated_txs.insert(
                header.id,
                EvaluatedTxMigration {
                    included_height: header.metadata().included_height,
                    promoted_height: header.promoted_height().or(canonical_promoted),
                },
            );
            for (ledger, height) in
                Self::inclusion_placements(header, migration_height, canonical_promoted)
            {
                if let Some(span) = self.tx_span_in_block(header.id, ledger, height, span_cache)? {
                    spans.push(span);
                } else if ledger == DataLedger::Publish && header.data_size > 0 {
                    has_unresolved_publish = true;
                }
            }
        }
        Ok(RootLedgerSpans {
            spans,
            has_unresolved_publish,
            evaluated_txs,
        })
    }

    /// `(ledger, height)` pairs whose chunk range this tx occupies.
    ///
    /// `canonical_promoted_height` supplements `header.promoted_height()` with a
    /// canonical promotion resolved from `BlockTree` before that block migrates
    /// into `IrysDataTxMetadata`.
    fn inclusion_placements(
        header: &DataTransactionHeader,
        migration_height: u64,
        canonical_promoted_height: Option<u64>,
    ) -> Vec<(DataLedger, u64)> {
        let mut placements = Vec::new();
        if let Some(height) = header.metadata().included_height
            && height <= migration_height
        {
            match DataLedger::try_from(header.ledger_id) {
                // Publish-targeted data is staged on Submit. `included_height`
                // is that Submit block, not a Publish block.
                Ok(DataLedger::Submit | DataLedger::Publish) => {
                    placements.push((DataLedger::Submit, height));
                }
                Ok(ledger @ (DataLedger::OneYear | DataLedger::ThirtyDay)) => {
                    placements.push((ledger, height));
                }
                Err(_) => {}
            }
        }
        if let Some(height) = header.promoted_height().or(canonical_promoted_height)
            && height <= migration_height
        {
            placements.push((DataLedger::Publish, height));
        }
        placements
    }

    /// The tx's span inside `ledger` on the canonical block at `height`.
    ///
    /// `None` when the block, a prior tx header, or the tx itself is missing.
    /// Guessing a start of 0 would assign the chunk to slot 0. The block's
    /// prefix walk stays in `span_cache` for later txs of the same block.
    fn tx_span_in_block(
        &self,
        tx_id: H256,
        ledger: DataLedger,
        height: u64,
        span_cache: &mut PruneSpanCache,
    ) -> eyre::Result<Option<TxLedgerSpan>> {
        // The timing fixture's uncached baseline walks afresh on every lookup.
        #[cfg(test)]
        if prune_timing::span_cache_disabled() {
            span_cache.walks.clear();
        }
        let key = (height, ledger);
        if !span_cache.walks.contains_key(&key) {
            if span_cache.walks.len() >= MAX_CACHED_BLOCK_WALKS {
                span_cache.walks.clear();
            }
            let walk = self.block_ledger_walk(ledger, height)?;
            span_cache.walks.insert(key, walk);
        }
        let Some(Some(walk)) = span_cache.walks.get_mut(&key) else {
            return Ok(None);
        };
        let chunk_size = self.config.consensus.chunk_size;
        self.db.view_eyre(|tx| {
            walk.span_of(tx_id, ledger, |id| {
                #[cfg(test)]
                prune_timing::record(prune_timing::Read::PrefixHeader);
                Ok(tx_header_by_txid(tx, id)?.map(|header| header.data_size.div_ceil(chunk_size)))
            })
        })
    }

    /// Unwalked prefix walk of `ledger` on the canonical block at `height`.
    /// `None` when the block or its previous block is missing.
    /// Height 0 starts at 0. A missing previous header is `None` (do not
    /// guess 0). A previous block that has no such ledger started it here.
    fn block_ledger_walk(
        &self,
        ledger: DataLedger,
        height: u64,
    ) -> eyre::Result<Option<BlockLedgerWalk>> {
        let Some(block) = self.onchain_header_at_height(height)? else {
            return Ok(None);
        };
        let start = if block.height == 0 {
            LedgerChunkOffset::from(0_u64)
        } else {
            let Some(prev) = self.onchain_header_at_height(block.height - 1)? else {
                return Ok(None);
            };
            LedgerChunkOffset::from(prev.ledger_total_chunks(ledger))
        };
        let Some(tx_ids) = block.get_data_ledger_tx_ids_ordered(ledger) else {
            return Ok(None);
        };
        Ok(Some(BlockLedgerWalk {
            tx_ids: tx_ids.to_vec(),
            spans: Vec::new(),
            cursor: Some(start),
        }))
    }

    /// Canonical header at `height`: the in-memory on-chain tree, else the
    /// migrated-block tables. The tree guard is dropped before the database read.
    fn onchain_header_at_height(&self, height: u64) -> eyre::Result<Option<IrysBlockHeader>> {
        #[cfg(test)]
        prune_timing::record(prune_timing::Read::CanonicalLookup);
        let from_tree = {
            let tree = self.block_tree_guard.read();
            let (chain, _) = tree.get_canonical_chain();
            chain
                .iter()
                .find(|entry| entry.height() == height)
                .and_then(|entry| {
                    let (header, state) = tree.get_block_and_status(&entry.block_hash())?;
                    (*state == ChainState::Onchain).then(|| header.clone())
                })
        };
        if let Some(header) = from_tree {
            return Ok(Some(header));
        }
        #[cfg(test)]
        prune_timing::record(prune_timing::Read::CanonicalDatabaseLookup);
        self.db
            .view_eyre(|tx| irys_database::canonical_header_at_height(tx, height))
    }

    /// In-transaction counterpart of [`Self::tx_span_in_block`] that reuses the
    /// already-held `BlockTree` guard and consensus RO transaction.
    fn tx_span_in_block_in_tx<T: reth_db::transaction::DbTx>(
        &self,
        tree: &irys_domain::BlockTree,
        consensus_tx: &T,
        tx_id: H256,
        ledger: DataLedger,
        height: u64,
        span_cache: &mut PruneSpanCache,
    ) -> eyre::Result<Option<TxLedgerSpan>> {
        #[cfg(test)]
        if prune_timing::span_cache_disabled() {
            span_cache.walks.clear();
        }
        let key = (height, ledger);
        if !span_cache.walks.contains_key(&key) {
            if span_cache.walks.len() >= MAX_CACHED_BLOCK_WALKS {
                span_cache.walks.clear();
            }
            let walk = Self::block_ledger_walk_in_tx(tree, consensus_tx, ledger, height)?;
            span_cache.walks.insert(key, walk);
        }
        let Some(Some(walk)) = span_cache.walks.get_mut(&key) else {
            return Ok(None);
        };
        let chunk_size = self.config.consensus.chunk_size;
        walk.span_of(tx_id, ledger, |id| {
            #[cfg(test)]
            prune_timing::record(prune_timing::Read::PrefixHeader);
            Ok(tx_header_by_txid(consensus_tx, id)?
                .map(|header| header.data_size.div_ceil(chunk_size)))
        })
    }

    /// In-transaction counterpart of [`Self::block_ledger_walk`].
    fn block_ledger_walk_in_tx<T: reth_db::transaction::DbTx>(
        tree: &irys_domain::BlockTree,
        consensus_tx: &T,
        ledger: DataLedger,
        height: u64,
    ) -> eyre::Result<Option<BlockLedgerWalk>> {
        let Some(block) = Self::onchain_header_at_height_in_tx(tree, consensus_tx, height)? else {
            return Ok(None);
        };
        let start = if block.height == 0 {
            LedgerChunkOffset::from(0_u64)
        } else {
            let Some(prev) =
                Self::onchain_header_at_height_in_tx(tree, consensus_tx, block.height - 1)?
            else {
                return Ok(None);
            };
            LedgerChunkOffset::from(prev.ledger_total_chunks(ledger))
        };
        let Some(tx_ids) = block.get_data_ledger_tx_ids_ordered(ledger) else {
            return Ok(None);
        };
        Ok(Some(BlockLedgerWalk {
            tx_ids: tx_ids.to_vec(),
            spans: Vec::new(),
            cursor: Some(start),
        }))
    }

    /// In-transaction counterpart of [`Self::onchain_header_at_height`].
    fn onchain_header_at_height_in_tx<T: reth_db::transaction::DbTx>(
        tree: &irys_domain::BlockTree,
        consensus_tx: &T,
        height: u64,
    ) -> eyre::Result<Option<IrysBlockHeader>> {
        #[cfg(test)]
        prune_timing::record(prune_timing::Read::CanonicalLookup);
        let (chain, _) = tree.get_canonical_chain();
        if let Some(header) = chain
            .iter()
            .find(|entry| entry.height() == height)
            .and_then(|entry| {
                let (header, state) = tree.get_block_and_status(&entry.block_hash())?;
                (*state == ChainState::Onchain).then(|| header.clone())
            })
        {
            return Ok(Some(header));
        }
        #[cfg(test)]
        prune_timing::record(prune_timing::Read::CanonicalDatabaseLookup);
        irys_database::canonical_header_at_height(consensus_tx, height)
    }

    #[cfg(test)]
    fn arm_prune_recheck_pause(&self) {
        self.prune_recheck_pause.arm();
    }

    #[cfg(test)]
    fn wait_for_prune_recheck_pause(&self, timeout: std::time::Duration) -> bool {
        self.prune_recheck_pause.wait_arrived(timeout)
    }

    #[cfg(test)]
    fn release_prune_recheck_pause(&self) {
        self.prune_recheck_pause.release();
    }

    #[cfg(test)]
    fn wait_if_prune_recheck_paused(&self) {
        self.prune_recheck_pause.wait_if_armed();
    }

    #[cfg(test)]
    fn arm_prune_pre_commit_pause(&self) {
        self.prune_pre_commit_pause.arm();
    }

    #[cfg(test)]
    fn wait_for_prune_pre_commit_pause(&self, timeout: std::time::Duration) -> bool {
        self.prune_pre_commit_pause.wait_arrived(timeout)
    }

    #[cfg(test)]
    fn release_prune_pre_commit_pause(&self) {
        self.prune_pre_commit_pause.release();
    }

    #[cfg(test)]
    fn wait_if_prune_pre_commit_paused(&self) {
        self.prune_pre_commit_pause.wait_if_armed();
    }

    /// True when at least one body of `data_commitment` is cached.
    fn has_cached_bodies<T: reth_db::transaction::DbTx>(
        tx: &T,
        data_commitment: DataCommitment,
    ) -> eyre::Result<bool> {
        Ok(tx
            .cursor_dup_read::<CachedChunksIndex>()?
            .seek_exact(data_commitment)?
            .is_some())
    }

    /// Evaluates whether a `CachedDataRoots` row is eligible for eviction (horizon
    /// reached and no local ingress proof). Shared by the RO scan and RW re-check.
    fn evictable_cdr_state<C: reth_db::transaction::DbTx, T: reth_db::transaction::DbTx>(
        cache_tx: &C,
        consensus_tx: &T,
        data_commitment: DataCommitment,
        cached: &irys_database::db_cache::CachedDataRoot,
        prune_height: u64,
        local_addr: irys_types::IrysAddress,
    ) -> eyre::Result<Option<CdrEvictionState>> {
        let state = Self::cdr_eviction_state(consensus_tx, cached, prune_height)?;
        if !state.evictable || Self::has_local_ingress_proof(cache_tx, data_commitment, local_addr)?
        {
            return Ok(None);
        }
        Ok(Some(state))
    }

    #[tracing::instrument(level = "trace", skip_all, fields(prune_height))]
    fn prune_data_root_cache(
        &self,
        prune_height: u64,
        live: &dyn Fn(DataLedger, usize) -> bool,
    ) -> eyre::Result<()> {
        // Per-eviction observability state, buffered inside each write batch and
        // emitted only after `commit()` succeeds — otherwise a failed commit
        // (or a mid-loop delete error that drops the tx) would report
        // evictions/chunks that never persisted.
        struct EvictionRecord {
            data_commitment: DataCommitment,
            block_set: Vec<H256>,
            txid_set_size: usize,
            inclusion_max_height: Option<u64>,
            expiry_height: Option<u64>,
            horizon: Option<u64>,
        }

        let local_addr = self.config.irys_signer().address();

        // Collect eviction candidates under a short RO txn (random seek + wraparound),
        // then apply deletes in gated write batches so the cache writer gate is
        // released between batches rather than held for the whole table scan.
        let mut candidates: Vec<DataCommitment> = Vec::new();
        {
            let tx = self.db.cache().begin_ro()?;
            let consensus_tx = self.db.tx()?;
            let mut cursor = tx.cursor_read::<CachedDataRoots>()?;
            walk_cursor_wrapped(
                &mut cursor,
                DataCommitment(H256::random()),
                &mut candidates,
                |candidates, data_commitment, cached| {
                    if candidates.len() >= MAX_EVICTIONS_PER_RUN {
                        warn!(
                            candidates = candidates.len(),
                            "Hit max eviction limit collecting prune_data_root_cache candidates, will continue next cycle"
                        );
                        return Ok(ControlFlow::Break(()));
                    }
                    if Self::evictable_cdr_state(
                        tx.inner(),
                        &consensus_tx,
                        data_commitment,
                        &cached,
                        prune_height,
                        local_addr,
                    )?
                    .is_some()
                    {
                        candidates.push(data_commitment);
                    }
                    Ok(ControlFlow::Continue(()))
                },
                |candidates| candidates.len() >= MAX_EVICTIONS_PER_RUN,
            )?;
            drop(cursor);
            drop(tx);
        }

        // The prune height comes from Submit slots. A root's bodies may be
        // the only copy of data still owed to a live term or Publish slot, so
        // a root with cached bodies on a live slot of its own ledger stays;
        // the capacity pass releases those bodies and a later epoch evicts it.
        // Spans at every height: a promotion after the Submit horizon still
        // places the root on Publish.
        let chunks_per_partition = self.canonical_partition_chunks();
        let mut span_cache = PruneSpanCache::default();
        let mut cleared: HashMap<DataCommitment, BTreeMap<H256, EvaluatedTxMigration>> =
            HashMap::new();
        for &data_commitment in &candidates {
            if !self
                .db
                .view_cache_eyre(|tx| Self::has_cached_bodies(tx.inner(), data_commitment))?
            {
                continue;
            }
            let resolved =
                self.resolve_root_ledger_spans(data_commitment, u64::MAX, &mut span_cache)?;
            if spans_touch_live_slot(&resolved.spans, chunks_per_partition, live)
                || resolved.has_unresolved_publish
            {
                debug!(%data_commitment, "Deferring eviction of a root with cached bodies on a live or unresolved Publish slot");
            } else {
                cleared.insert(data_commitment, resolved.evaluated_txs);
            }
        }

        #[cfg(test)]
        if !candidates.is_empty() {
            self.wait_if_prune_recheck_paused();
        }

        let mut chunks_pruned: u64 = 0;
        for batch in candidates.chunks(256) {
            let Some((batch_chunks, batch_applied)) = self.try_update_cache_with_tree_snapshot(
                "cache_service.prune_data_root_cache",
                |write_tx, consensus_tx, tree_snapshot, write_migrated_tip| {
                    let write_migrated_tip_u64 = write_migrated_tip.unwrap_or(0);
                    let mut batch_chunks = 0_u64;
                    let mut batch_applied = Vec::new();
                    for &data_commitment in batch {
                        // Re-validate under the write txn: the root may have been
                        // re-cached, gained a local proof, or left its eviction
                        // horizon between the RO scan and this gated write.
                        let Some(cached) = write_tx.get::<CachedDataRoots>(data_commitment)? else {
                            continue;
                        };
                        let Some(state) = Self::evictable_cdr_state(
                            write_tx.inner(),
                            consensus_tx,
                            data_commitment,
                            &cached,
                            prune_height,
                            local_addr,
                        )?
                        else {
                            continue;
                        };
                        // Bodies arrived since the filter, sit on a live slot, or
                        // gained/changed canonical or migrated promotion state:
                        // keep the root until a later epoch re-evaluates it.
                        if Self::has_cached_bodies(write_tx.inner(), data_commitment)? {
                            let Some(evaluated_txs) = cleared.get(&data_commitment) else {
                                continue;
                            };
                            let mut promotion_or_txset_changed = false;
                            for tx_id in &cached.txid_set {
                                let Some(&evaluated) = evaluated_txs.get(tx_id) else {
                                    promotion_or_txset_changed = true;
                                    break;
                                };
                                let meta = get_data_tx_metadata(consensus_tx, tx_id)?;
                                let fresh_included = meta.as_ref().and_then(|m| m.included_height);
                                let fresh_promoted = meta
                                    .and_then(|m| m.promoted_height)
                                    .or_else(|| {
                                        tree_snapshot
                                            .publish_promotions
                                            .get(tx_id)
                                            .copied()
                                            .filter(|&h| h > write_migrated_tip_u64)
                                    });
                                if evaluated.included_height != fresh_included
                                    || evaluated.promoted_height != fresh_promoted
                                {
                                    promotion_or_txset_changed = true;
                                    break;
                                }
                            }
                            if promotion_or_txset_changed {
                                debug!(
                                    %data_commitment,
                                    "Deferring eviction: canonical or migrated tx state changed since scan"
                                );
                                continue;
                            }
                        }
                        let txid_set_size = cached.txid_set.len();
                        for tx_id in sorted_deduped_tx_ids(cached.txid_set) {
                            write_tx.delete::<IngressProofs>(tx_id, None)?;
                        }
                        batch_chunks = batch_chunks.saturating_add(
                            delete_cached_chunks_by_data_commitment(write_tx, data_commitment)?,
                        );
                        irys_database::delete_ingress_chunk_roots_by_commitment(
                            write_tx,
                            data_commitment,
                        )?;
                        write_tx.delete::<CachedDataRoots>(data_commitment, None)?;
                        // Fresh values from the write txn, not the scan snapshot,
                        // so post-commit logging reflects what was actually deleted.
                        batch_applied.push(EvictionRecord {
                            data_commitment,
                            block_set: cached.block_set,
                            txid_set_size,
                            inclusion_max_height: state.inclusion_max_height,
                            expiry_height: cached.expiry_height,
                            horizon: state.horizon,
                        });
                    }
                    Ok((batch_chunks, batch_applied))
                },
            )?
            else {
                continue;
            };
            chunks_pruned = chunks_pruned.saturating_add(batch_chunks);
            // Post-commit: only report what actually persisted in this committed write batch.
            for entry in &batch_applied {
                info!(
                    data_commitment = %entry.data_commitment,
                    block_set_size = entry.block_set.len(),
                    txid_set_size = entry.txid_set_size,
                    last_inclusion_height = ?entry.inclusion_max_height,
                    expiry_height = ?entry.expiry_height,
                    horizon = ?entry.horizon,
                    %prune_height,
                    has_local_proof = false,
                    "cached_data_commitment.evict"
                );
                debug!(
                    data_commitment = %entry.data_commitment,
                    block_set = ?entry.block_set,
                    "cached_data_commitment.evict.block_set"
                );
                metrics::record_cached_data_root_evicted();
            }
        }
        debug!(data_commitment.chunks_pruned = ?chunks_pruned, "Pruned chunks");

        Ok(())
    }

    /// Background scrub of `CachedDataRoot.txid_set` after mempool prune / reorg.
    /// Keeps any txid that is migrated (`IrysDataTxMetadata`) or still in the
    /// canonical tree window (confirmed but not yet migrated).
    fn spawn_prune_txids_task(&self, by_data_commitment: HashMap<DataCommitment, Vec<H256>>) {
        self.spawn_worker(
            "spawn_prune_txids_task",
            move |task| task.prune_txids_from_cached_data_roots(&by_data_commitment),
            |res| {
                if let Err(e) = &res {
                    warn!("Failed to prune stale txids from CachedDataRoots: {}", e);
                }
                CacheServiceAction::PruneTxidsCompleted(res)
            },
        );
    }

    /// Retrying scrub body: one-shot batches must not be dropped on tree-lock
    /// deferral (stale `txid_set` entries would pin data commitments).
    fn prune_txids_from_cached_data_roots(
        &self,
        by_data_commitment: &HashMap<DataCommitment, Vec<H256>>,
    ) -> eyre::Result<()> {
        let mut attempts = 0_u64;
        loop {
            match self.try_prune_txids_once(by_data_commitment)? {
                TxidScrubAttempt::Done => return Ok(()),
                TxidScrubAttempt::Deferred => {
                    attempts += 1;
                    // 100 × 50 ms — surface sustained contention every ~5 s
                    // without giving up (abandoning the batch pins the cache).
                    if attempts.is_multiple_of(100) {
                        warn!(
                            attempts,
                            "txid scrub still deferred by block-tree lock contention; retrying"
                        );
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
            }
        }
    }

    /// One scrub attempt; [`TxidScrubAttempt::Deferred`] if the tree is write-held.
    fn try_prune_txids_once(
        &self,
        by_data_commitment: &HashMap<DataCommitment, Vec<H256>>,
    ) -> eyre::Result<TxidScrubAttempt> {
        self.db.update_cache_eyre(|db_tx| {
            // Snapshot canonical tree txids after taking the cache writer lock.
            // try_read only: blocking would invert lock order with deep-reorg
            // (tree-write → DB write).
            let canonical = match self.block_tree_guard.try_read() {
                Ok(tree) => tree.get_canonical_chain().0,
                Err(std::sync::TryLockError::WouldBlock) => {
                    debug!(
                        "block tree lock write-held during the txid scrub; deferring this attempt"
                    );
                    return Ok(TxidScrubAttempt::Deferred);
                }
                // A poisoned tree lock is a node fault, not contention:
                // deferring would spin the retry loop forever behind a
                // misleading "write-held" log. Surface it through the
                // worker's `PruneTxidsCompleted(Err(..))` path instead.
                Err(std::sync::TryLockError::Poisoned(_)) => {
                    eyre::bail!("block tree lock poisoned during the txid scrub");
                }
            };
            let mut tree_set = HashSet::new();
            for entry in &canonical {
                for tx_ids in entry.header().get_data_ledger_tx_ids()?.into_values() {
                    tree_set.extend(tx_ids);
                }
            }

            // Read metadata after the tree snapshot so migration from the tree
            // into consensus storage cannot leave a tx absent from both views.
            let consensus_tx = self.db.tx()?;
            for (data_commitment, txids_to_remove) in by_data_commitment {
                let Some(mut cached) = db_tx.get::<CachedDataRoots>(*data_commitment)? else {
                    continue;
                };

                // Build the actually-safe-to-remove set: keep any tx_id that
                // has been (re-)confirmed since the scrub was queued. A tx is
                // (re-)confirmed if its metadata row exists (migrated) OR it
                // appears in the canonical tree snapshot (confirmed but not yet
                // migrated) — see the race rationale in `spawn_prune_txids_task`.
                let mut removal_set = HashSet::new();
                for tx_id in txids_to_remove {
                    if !tree_set.contains(tx_id)
                        && get_data_tx_metadata(&consensus_tx, tx_id)?.is_none()
                    {
                        removal_set.insert(*tx_id);
                    }
                }
                let raced_confirmed = txids_to_remove.len() - removal_set.len();
                if raced_confirmed > 0 {
                    debug!(
                        data_commitment = %data_commitment,
                        raced_confirmed,
                        "Skipped txid scrub for tx(es) (re-)confirmed during scrub window"
                    );
                }
                if removal_set.is_empty() {
                    continue;
                }

                let before_len = cached.txid_set.len();
                cached.txid_set.retain(|id| !removal_set.contains(id));

                if cached.txid_set.len() < before_len {
                    debug!(
                        data_commitment = %data_commitment,
                        removed = before_len - cached.txid_set.len(),
                        remaining = cached.txid_set.len(),
                        "Pruned stale txids from CachedDataRoot.txid_set"
                    );
                    // Mirrors the `(None, None)` warn in
                    // `remove_data_root_block_set_entry`: draining the
                    // last txid while `expiry_height` is already None
                    // leaves the CDR vacuously eviction-eligible (only
                    // the local-proof exemption keeps it alive).
                    // Surface this transition so observability is
                    // symmetric across the two paths that produce it.
                    if cached.txid_set.is_empty() && cached.expiry_height.is_none() {
                        warn!(
                            data_commitment = %data_commitment,
                            "CachedDataRoot left in anomalous (no expiry, empty txid_set) state \
                             after stale-txid prune; entry now eviction-eligible unless held by \
                             a local ingress proof"
                        );
                    }
                    db_tx.put::<CachedDataRoots>(*data_commitment, cached)?;
                }
            }
            Ok(TxidScrubAttempt::Done)
        })
    }

    /// Deletes orphan and expired proofs without generating signatures.
    /// A local expired proof stays while a live placement and retained bytes
    /// let the proof sweep replace it safely.
    #[tracing::instrument(level = "trace", skip_all)]
    fn prune_ingress_proofs(&self) -> eyre::Result<()> {
        self.prune_ingress_proofs_deletion_only(H256::random(), MAX_PROOF_CHECKS_PER_RUN)
    }

    fn prune_ingress_proofs_deletion_only(
        &self,
        seek_key: H256,
        max_checks: usize,
    ) -> eyre::Result<()> {
        self.prune_ingress_proofs_deletion_only_with_cdr_lookup(
            seek_key,
            max_checks,
            |tx, data_commitment| Ok(tx.get::<CachedDataRoots>(data_commitment)?),
        )
    }

    fn prune_ingress_proofs_deletion_only_with_cdr_lookup<F>(
        &self,
        seek_key: H256,
        max_checks: usize,
        mut cdr_lookup: F,
    ) -> eyre::Result<()>
    where
        F: FnMut(
            &irys_database::scoped_tx::ScopedTx<irys_database::scoped_tx::Cache>,
            DataCommitment,
        ) -> eyre::Result<Option<irys_database::db_cache::CachedDataRoot>>,
    {
        let local_address = self.config.irys_signer().address();
        let tx = self.db.cache().begin_ro()?;
        let (_, cache_bytes) =
            get_cache_size::<CachedChunks, _>(tx.inner(), self.config.consensus.chunk_size)?;
        let at_capacity = cache_bytes >= self.config.node_config.cache.max_cache_size_bytes;
        let mut cursor = tx.cursor_read::<IngressProofs>()?;
        let mut checked = 0_usize;
        let mut to_delete = Vec::new();
        let mut candidates = Vec::new();
        walk_cursor_wrapped(
            &mut cursor,
            seek_key,
            &mut checked,
            |checked, tx_id, compact| {
                if *checked >= max_checks {
                    return Ok(ControlFlow::Break(()));
                }
                *checked += 1;
                let data_commitment = match compact
                    .proof
                    .data_commitment(&self.config.data_tree_geometry())
                {
                    Ok(data_commitment) => data_commitment,
                    Err(error) => {
                        warn!(
                            ?tx_id,
                            ?error,
                            "Keeping malformed ingress proof during prune"
                        );
                        return Ok(ControlFlow::Continue(()));
                    }
                };
                let cached = match cdr_lookup(&tx, data_commitment) {
                    Ok(Some(cached)) if cdr_matches_proof(&cached, tx_id, &compact.proof) => cached,
                    Ok(_) => {
                        to_delete.push((tx_id, compact, true));
                        return Ok(ControlFlow::Continue(()));
                    }
                    Err(error) => {
                        warn!(
                            ?tx_id,
                            ?data_commitment,
                            ?error,
                            "Keeping ingress proof: cached data commitment is unreadable"
                        );
                        return Ok(ControlFlow::Continue(()));
                    }
                };
                candidates.push((tx_id, data_commitment, compact, cached));
                Ok(ControlFlow::Continue(()))
            },
            |checked| *checked >= max_checks,
        )?;
        drop(cursor);
        // An open cache read transaction pins its MDBX snapshot, so close it
        // before block-tree, consensus, and storage-module work.
        drop(tx);

        let (latest_hash, latest_height, snapshot, tree_anchor_heights) = {
            let tree = self.block_tree_guard.read();
            let latest = tree.get_latest_canonical_entry();
            let tree_anchor_heights = candidates
                .iter()
                .filter_map(|(_, _, compact, _)| {
                    tree.get_block(&compact.proof.anchor)
                        .map(|header| (compact.proof.anchor, header.height))
                })
                .collect::<BTreeMap<_, _>>();
            (
                latest.block_hash(),
                latest.height(),
                tree.canonical_epoch_snapshot(),
                tree_anchor_heights,
            )
        };
        let modules = crate::ingress_proof_coverage::live_submit_modules(
            &self.storage_modules_guard,
            &snapshot,
        );
        let minimum_anchor_height = latest_height.saturating_sub(u64::from(
            self.config
                .consensus
                .mempool
                .ingress_proof_anchor_expiry_depth,
        ));
        let mut expired_local = Vec::new();
        for (tx_id, data_commitment, compact, cached) in candidates {
            let anchor_height = match tree_anchor_heights.get(&compact.proof.anchor).copied() {
                Some(height) => Some(height),
                None => match self.db.view_eyre(|tx| {
                    irys_database::block_header_by_hash(tx, &compact.proof.anchor, false)
                }) {
                    Ok(header) => header.map(|header| header.height),
                    Err(error) => {
                        warn!(
                            ?data_commitment,
                            ?error,
                            "Keeping ingress proof: anchor metadata is unreadable"
                        );
                        continue;
                    }
                },
            };
            if anchor_height.is_some_and(|height| height >= minimum_anchor_height) {
                continue;
            }
            if compact.address != local_address {
                to_delete.push((tx_id, compact, false));
            } else {
                expired_local.push((tx_id, data_commitment, compact, cached));
            }
        }

        let tx_sizes = expired_local
            .iter()
            .map(|(tx_id, _, _, cached)| (*tx_id, cached.data_size))
            .collect::<BTreeMap<_, _>>();
        match crate::ingress_proof_coverage::resolve_live_submit_placements_by_tx(
            &tx_sizes,
            latest_hash,
            latest_height,
            &self.config,
            &self.block_tree_guard,
            &self.db,
            &snapshot,
            true,
        ) {
            Ok(resolved) => {
                for (tx_id, data_commitment, compact, _cached) in expired_local {
                    if resolved.promoted.contains_key(&tx_id) {
                        to_delete.push((tx_id, compact, false));
                        continue;
                    }
                    if resolved.invalid_geometry.contains(&tx_id) {
                        continue;
                    }
                    let Some(placement) = resolved.by_tx.get(&tx_id) else {
                        to_delete.push((tx_id, compact, false));
                        continue;
                    };
                    if !at_capacity {
                        continue;
                    }
                    match crate::ingress_proof_coverage::cached_bodies_unpersisted_in_range(
                        &self.db,
                        &self.storage_modules_guard,
                        data_commitment,
                        Some(compact.proof.chunk_start),
                        Some(compact.proof.chunk_end),
                        None,
                    ) {
                        Ok(true) => continue,
                        Ok(false) => {}
                        Err(error) => {
                            warn!(
                                ?tx_id,
                                ?data_commitment,
                                ?error,
                                "Keeping local ingress proof: cache or storage metadata is unreadable"
                            );
                            continue;
                        }
                    }
                    match crate::ingress_proof_coverage::live_submit_modules_hold_proof_range(
                        &modules,
                        data_commitment,
                        compact.proof.data_size,
                        std::slice::from_ref(placement),
                        compact.proof.chunk_start,
                        compact.proof.chunk_end,
                    ) {
                        Ok(true) => metrics::record_ingress_proof_kept_stored_copy(),
                        Ok(false) => to_delete.push((tx_id, compact, false)),
                        Err(error) => {
                            warn!(
                                ?data_commitment,
                                ?error,
                                "Keeping local ingress proof: storage metadata is unreadable"
                            );
                        }
                    }
                }
            }
            Err(error) => {
                warn!(
                    ?error,
                    "Keeping local ingress proofs: Submit placements or promotion state are unreadable"
                );
            }
        }

        for (tx_id, compact, orphan) in to_delete {
            if let Err(error) = self.db.update_cache_eyre(|tx| {
                if orphan {
                    let data_commitment = compact
                        .proof
                        .data_commitment(&self.config.data_tree_geometry())?;
                    if tx
                        .get::<CachedDataRoots>(data_commitment)?
                        .is_some_and(|cached| cdr_matches_proof(&cached, tx_id, &compact.proof))
                    {
                        return Ok(false);
                    }
                }
                delete_ingress_proof_if_unchanged(tx, tx_id, compact.clone())
            }) {
                warn!(?tx_id, ?error, "Failed to delete expired ingress proof");
            }
        }
        Ok(())
    }

    /// Spawns a background cache worker thread wrapped in `catch_unwind` so a
    /// panic always drives its completion action back to `ChunkCacheService`
    /// (preventing the single-flight `running` flag from wedging forever).
    fn spawn_worker(
        &self,
        task_name: &'static str,
        work: impl FnOnce(Self) -> eyre::Result<()> + Send + 'static,
        finish: impl FnOnce(eyre::Result<()>) -> CacheServiceAction + Send + 'static,
    ) {
        let clone = self.clone();
        std::thread::spawn(move || {
            let res: eyre::Result<()> = match std::panic::catch_unwind(
                std::panic::AssertUnwindSafe(|| work(clone.clone())),
            ) {
                Ok(r) => r,
                Err(payload) => {
                    let msg = panic_payload_string(payload);
                    error!(custom.panic = %msg, task_name, "cache worker panicked");
                    Err(eyre::eyre!("{task_name} panicked: {msg}"))
                }
            };
            let action = finish(res);
            if let Err(e) = clone.cache_sender.send_traced(action) {
                warn!(custom.error = ?e, task_name, "Failed to notify cache worker completion");
            }
        });
    }

    fn spawn_pruning_task(
        &self,
        migration_height: u64,
        response_senders: Vec<oneshot::Sender<eyre::Result<()>>>,
    ) {
        self.spawn_worker(
            "spawn_pruning_task",
            move |task| task.prune_cache(migration_height),
            move |res| {
                let completion = clone_eyre_result(&res);
                answer_prune_waiters(response_senders, res);
                CacheServiceAction::PruneCompleted(completion)
            },
        );
    }

    fn spawn_epoch_processing(
        &self,
        epoch_snapshot: Arc<EpochSnapshot>,
        response_sender: Option<oneshot::Sender<eyre::Result<()>>>,
    ) {
        self.spawn_worker(
            "spawn_epoch_processing",
            move |task| task.on_epoch_processed(epoch_snapshot),
            move |res| {
                if let Err(e) = &res {
                    warn!(custom.error = ?e, "Epoch cache processing failed");
                }
                let completion = clone_eyre_result(&res);
                if let Some(sender) = response_sender
                    && let Err(e) = sender.send(res)
                {
                    warn!(custom.error = ?e, "Unable to send a response for OnEpochProcessed")
                }
                CacheServiceAction::EpochProcessingCompleted(completion)
            },
        );
    }
}

fn sorted_deduped_tx_ids(mut tx_ids: Vec<H256>) -> Vec<H256> {
    tx_ids.sort_unstable();
    tx_ids.dedup();
    tx_ids
}

fn cdr_matches_proof(
    cached: &irys_database::db_cache::CachedDataRoot,
    tx_id: H256,
    proof: &irys_types::IngressProof,
) -> bool {
    cached.txid_set.contains(&tx_id)
        && cached.data_root == proof.data_root
        && cached.data_size == proof.data_size
}

fn clone_eyre_result(res: &eyre::Result<()>) -> eyre::Result<()> {
    res.as_ref()
        .copied()
        .map_err(|e| eyre::eyre!(e.to_string()))
}

/// Atomic in-memory snapshot of canonical `BlockTree` Publish promotions and
/// chain bounds, always captured while holding `block_tree_guard` across
/// `self.db.tx()` so `T_tree_start <= T_db <= T_tree_end`.
struct CanonicalTreeSnapshot {
    publish_promotions: HashMap<H256, u64>,
    latest_hash: H256,
    latest_height: u64,
    /// Lowest canonical height when `canonical.len() > 1`, used to detect if
    /// `BlockTree` ever pruned past `migrated_tip`.
    multi_block_floor: Option<u64>,
}

impl CanonicalTreeSnapshot {
    fn capture(tree: &irys_domain::BlockTree) -> Self {
        let (canonical, _) = tree.get_canonical_chain();
        let mut publish_promotions = HashMap::new();
        for entry in &canonical {
            let height = entry.height();
            if let Some(tx_ids) = entry
                .header()
                .get_data_ledger_tx_ids_ordered(DataLedger::Publish)
            {
                for &tx_id in tx_ids {
                    publish_promotions
                        .entry(tx_id)
                        .and_modify(|existing: &mut u64| *existing = (*existing).max(height))
                        .or_insert(height);
                }
            }
        }
        let latest = tree.get_latest_canonical_entry();
        let multi_block_floor = (canonical.len() > 1)
            .then(|| canonical.first().map(irys_domain::BlockTreeEntry::height))
            .flatten();
        Self {
            publish_promotions,
            latest_hash: latest.block_hash(),
            latest_height: latest.height(),
            multi_block_floor,
        }
    }

    /// True when a multi-block canonical `BlockTree` starts strictly above
    /// `migrated_tip + 1`, leaving an unmigrated height gap covered by neither
    /// `consensus_tx` nor `BlockTree`.
    fn has_gap_above(&self, migrated_tip: Option<u64>) -> bool {
        matches!(
            (self.multi_block_floor, migrated_tip),
            (Some(floor), Some(tip)) if floor > tip.saturating_add(1)
        )
    }
}

/// Canonical `BlockTree` + consensus-DB tx states observed during
/// `resolve_root_ledger_spans`, reused for write-time revalidation in
/// `prune_data_root_cache`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EvaluatedTxMigration {
    included_height: Option<u64>,
    promoted_height: Option<u64>,
}

/// Result of resolving a root's ledger spans across consensus DB and unmigrated
/// canonical `BlockTree` promotions.
struct RootLedgerSpans {
    spans: Vec<TxLedgerSpan>,
    /// True when at least one non-empty Publish placement's exact chunk span
    /// could not be computed (e.g. an earlier sibling tx in the promoting block
    /// has not migrated its header into `IrysDataTxHeaders` yet). Callers must
    /// conservatively retain the root/bodies without synthesizing a slot index.
    has_unresolved_publish: bool,
    /// Per-tx inclusion/promotion heights evaluated for every txid in
    /// `CachedDataRoot.txid_set` at scan time.
    evaluated_txs: BTreeMap<H256, EvaluatedTxMigration>,
}

/// Walks an MDBX table starting at `seek_key` and wrapping once around to the
/// start of the table, stopping before revisiting `seek_key` or once `visit`
/// returns `Break(())` or `at_limit()` becomes true.
fn walk_cursor_wrapped<T, C, S>(
    cursor: &mut C,
    seek_key: T::Key,
    state: &mut S,
    mut visit: impl FnMut(&mut S, T::Key, T::Value) -> eyre::Result<ControlFlow<()>>,
    mut at_limit: impl FnMut(&S) -> bool,
) -> eyre::Result<()>
where
    T: reth_db::table::Table,
    T::Key: Ord + Copy,
    C: reth_db::cursor::DbCursorRO<T>,
{
    let mut walker = cursor.walk(Some(seek_key))?;
    let mut wrapped = false;
    loop {
        let mut stopped = false;
        while let Some((key, value)) = walker.next().transpose()? {
            if wrapped && key >= seek_key {
                stopped = true;
                break;
            }
            if visit(state, key, value)?.is_break() {
                stopped = true;
                break;
            }
        }
        if wrapped || stopped || at_limit(state) {
            break;
        }
        wrapped = true;
        walker = cursor.walk(None)?;
    }
    Ok(())
}

/// Extract a human-readable message from a `catch_unwind` payload.
/// `Box<dyn Any + Send>` panic payloads in practice carry either `&'static
/// str` or `String`; fall back to a generic label otherwise so the
/// resulting `eyre` chain is never empty.
fn panic_payload_string(payload: Box<dyn std::any::Any + Send>) -> String {
    payload
        .downcast_ref::<&'static str>()
        .map(|s| (*s).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "<non-string panic payload>".to_owned())
}

pub type CacheServiceSender = UnboundedSender<Traced<CacheServiceAction>>;

/// Every queued prune, merged into one pass at the highest queued height.
/// A pass reads its height only as "migrated at or below", so the highest
/// height covers every lower one. `None` when nothing is queued.
fn coalesce_prunes(
    queue: &mut VecDeque<(u64, Option<oneshot::Sender<eyre::Result<()>>>)>,
) -> Option<(u64, Vec<oneshot::Sender<eyre::Result<()>>>)> {
    let (mut height, first) = queue.pop_front()?;
    let mut waiters: Vec<_> = first.into_iter().collect();
    for (queued_height, waiter) in queue.drain(..) {
        height = height.max(queued_height);
        waiters.extend(waiter);
    }
    Some((height, waiters))
}

/// Sends one pass's result to every waiter merged into it. The last waiter
/// receives `res` itself; `eyre::Report` is not `Clone`, so the others
/// receive its message.
fn answer_prune_waiters(waiters: Vec<oneshot::Sender<eyre::Result<()>>>, res: eyre::Result<()>) {
    let send = |waiter: oneshot::Sender<eyre::Result<()>>, value| {
        if let Err(error) = waiter.send(value) {
            warn!(custom.error = ?error, "RX failure for OnBlockMigrated");
        }
    };
    let mut waiters = waiters.into_iter();
    let last = waiters.next_back();
    for waiter in waiters {
        send(waiter, clone_eyre_result(&res));
    }
    if let Some(waiter) = last {
        send(waiter, res);
    }
}

/// Single-flight serialized work queue: at most one worker runs at a time,
/// with arriving items buffered in FIFO order until completion drains the next.
#[derive(Debug)]
struct SerializedQueue<T> {
    running: bool,
    queue: VecDeque<T>,
}

impl<T> Default for SerializedQueue<T> {
    fn default() -> Self {
        Self {
            running: false,
            queue: VecDeque::new(),
        }
    }
}

impl<T> SerializedQueue<T> {
    fn maybe_start_next(&mut self, start: impl FnOnce(T)) {
        if !self.running
            && let Some(next) = self.queue.pop_front()
        {
            self.running = true;
            start(next);
        }
    }

    fn enqueue_or_start(&mut self, item: T, start: impl FnOnce(T)) {
        self.queue.push_back(item);
        self.maybe_start_next(start);
    }

    fn complete_and_next(&mut self, start: impl FnOnce(T)) {
        self.running = false;
        self.maybe_start_next(start);
    }
}

#[derive(Debug)]
pub struct ChunkCacheService {
    pub msg_rx: UnboundedReceiver<Traced<CacheServiceAction>>,
    pub shutdown: Shutdown,
    pub cache_task: InnerCacheTask,
    // Serialized execution for each task type
    pruning: SerializedQueue<(u64, Option<oneshot::Sender<eyre::Result<()>>>)>,
    epoch: SerializedQueue<(
        Arc<EpochSnapshot>,
        Option<oneshot::Sender<eyre::Result<()>>>,
    )>,
    txid_prune: SerializedQueue<HashMap<DataCommitment, Vec<H256>>>,
}

impl ChunkCacheService {
    /// Spawns the chunk cache service on the provided runtime.
    ///
    /// The service manages cache eviction based on the configured strategy
    /// (time-based or size-based) and responds to block migration and epoch
    /// processing events.
    ///
    /// # Arguments
    ///
    /// * `block_index_guard` - Read guard for block index lookups
    /// * `block_tree_guard` - Read guard for canonical chain access
    /// * `db` - Database provider for cache storage
    /// * `replica_custody` - Remote attestations that release cached bodies this node alone holds
    /// * `rx` - Channel receiver for cache service actions
    /// * `config` - Node configuration including eviction strategy
    /// * `runtime_handle` - Tokio runtime for spawning the service
    ///
    /// # Returns
    ///
    /// A `TokioServiceHandle` for managing the service lifecycle
    #[tracing::instrument(level = "trace", skip_all, name = "spawn_service_cache")]
    pub fn spawn_service(
        block_index_guard: BlockIndexReadGuard,
        block_tree_guard: BlockTreeReadGuard,
        db: DatabaseProvider,
        rx: UnboundedReceiver<Traced<CacheServiceAction>>,
        config: Config,
        gossip_broadcast: UnboundedSender<Traced<GossipBroadcastMessageV2>>,
        cache_sender: CacheServiceSender,
        storage_modules_guard: StorageModulesReadGuard,
        replica_custody: ReplicaCustody,
        runtime_handle: tokio::runtime::Handle,
    ) -> TokioServiceHandle {
        info!("Spawning chunk cache service");
        spawn_service_task(
            "chunk_cache_service",
            &runtime_handle,
            |shutdown| async move {
                Self {
                    shutdown,
                    msg_rx: rx,
                    cache_task: InnerCacheTask {
                        db,
                        block_tree_guard,
                        block_index_guard,
                        config,
                        gossip_broadcast,
                        cache_sender,
                        storage_modules_guard,
                        replica_custody,
                        #[cfg(test)]
                        prune_recheck_pause: Arc::new(PruneRecheckPause::new()),
                        #[cfg(test)]
                        prune_pre_commit_pause: Arc::new(PruneRecheckPause::new()),
                    },
                    pruning: SerializedQueue::default(),
                    epoch: SerializedQueue::default(),
                    txid_prune: SerializedQueue::default(),
                }
                .start()
                .in_current_span()
                .await
                .expect("Chunk cache service encountered an irrecoverable error")
            },
        )
    }

    #[tracing::instrument(name = "cache_service_start", level = "trace", skip_all)]
    async fn start(mut self) -> eyre::Result<()> {
        let mut state = (self.cache_task, self.pruning, self.epoch, self.txid_prune);
        run_traced_service_loop(
            "chunk_cache_service",
            &mut self.shutdown,
            &mut self.msg_rx,
            true,
            &mut state,
            async |(cache_task, pruning, epoch, txid_prune), msg, span| {
                let _entered = span.enter();
                handle_cache_action(cache_task, pruning, epoch, txid_prune, msg);
                Ok(ControlFlow::Continue(()))
            },
        )
        .await
    }

    /// Dispatches incoming cache service messages to appropriate handlers.
    #[cfg(test)]
    fn on_handle_message(&mut self, msg: CacheServiceAction) {
        handle_cache_action(
            &self.cache_task,
            &mut self.pruning,
            &mut self.epoch,
            &mut self.txid_prune,
            msg,
        );
    }
}

/// Dispatches incoming cache service messages to appropriate handlers.
fn handle_cache_action(
    cache_task: &InnerCacheTask,
    pruning: &mut SerializedQueue<(u64, Option<oneshot::Sender<eyre::Result<()>>>)>,
    epoch: &mut SerializedQueue<(
        Arc<EpochSnapshot>,
        Option<oneshot::Sender<eyre::Result<()>>>,
    )>,
    txid_prune: &mut SerializedQueue<HashMap<DataCommitment, Vec<H256>>>,
    msg: CacheServiceAction,
) {
    let start_queued_prune =
        |pruning: &mut SerializedQueue<(u64, Option<oneshot::Sender<eyre::Result<()>>>)>| {
            // Starts one pass for everything queued. A pass can wait on replica
            // coverage for longer than a block interval, so prunes queued behind it
            // merge into one pass instead of running one by one.
            if let Some((migration_height, waiters)) = coalesce_prunes(&mut pruning.queue) {
                pruning.running = true;
                cache_task.spawn_pruning_task(migration_height, waiters);
            }
        };
    debug!(
        queue.pruning_running = ?pruning.running,
        queue.pruning_queued = ?pruning.queue.len(),
        queue.epoch_running = ?epoch.running,
        queue.epoch_queued = ?epoch.queue.len(),
        "CacheService received message: {:?}", msg
    );
    match msg {
        CacheServiceAction::OnBlockMigrated(migration_height, sender) => {
            pruning.queue.push_back((migration_height, sender));
            if !pruning.running {
                start_queued_prune(pruning);
            }
        }
        CacheServiceAction::OnEpochProcessed(epoch_snapshot, sender) => {
            epoch.enqueue_or_start((epoch_snapshot, sender), |(e, s)| {
                cache_task.spawn_epoch_processing(e, s)
            });
        }
        CacheServiceAction::PruneCompleted(_res) => {
            pruning.running = false;
            start_queued_prune(pruning);
        }
        CacheServiceAction::EpochProcessingCompleted(_res) => {
            epoch.complete_and_next(|(e, s)| cache_task.spawn_epoch_processing(e, s));
        }
        CacheServiceAction::PruneTxidsFromCachedDataRoots(by_data_commitment) => {
            txid_prune.enqueue_or_start(by_data_commitment, |work| {
                cache_task.spawn_prune_txids_task(work)
            });
        }
        CacheServiceAction::PruneTxidsCompleted(res) => {
            // Surface batch failure so stale tombstones self-heal on next scrub trigger.
            if let Err(e) = res {
                debug!(
                    error = %e,
                    "PruneTxidsCompleted reported worker Err — recording metric and continuing"
                );
                metrics::record_cache_txid_scrub_failed();
            }
            txid_prune.complete_and_next(|work| cache_task.spawn_prune_txids_task(work));
        }
    }
}

#[cfg(test)]
mod prune_timing;

#[cfg(test)]
mod tests {
    use super::*;
    use irys_database::{
        DatabaseProvider, DatabaseProviderTestExt as _, database,
        db_cache::{CachedChunk, CachedChunkIndexEntry, CachedChunkIndexMetadata, CachedDataRoot},
        insert_tx_header,
        tables::{
            CachedChunks, CachedChunksIndex, CachedDataRoots, IrysBlockHeaders, MigratedBlockHashes,
        },
    };
    use irys_domain::{
        BlockIndex, BlockTree, ChainState, ChunkType, CommitmentSnapshot, EpochSnapshot,
        StorageModule, StorageModuleInfo, dummy_ema_snapshot,
    };
    use irys_testing_utils::{
        IrysBlockHeaderTestExt as _, initialize_tracing, new_mock_signed_header,
        utils::TempDirBuilder,
    };
    use irys_types::{
        Base64, BlockIndexItem, BlockTransactions, Config, ConsensusConfig, ConsensusOptions,
        DataRoot, DataTransactionHeader, DataTransactionHeaderV1,
        DataTransactionHeaderV1WithMetadata, DataTransactionLedger, DataTransactionMetadata,
        H256List, IrysAddress, LedgerChunkOffset, LedgerChunkRange, LedgerIndexItem, NodeConfig,
        PartitionChunkOffset, RelativeChunkOffset, ReplicaCount, SealedBlock, TxChunkOffset, U256,
        UnpackedChunk,
        data_tree::{Geometry, data_commitment as compute_commitment},
        hardfork_config::{Fission, ForBlock},
        irys::IrysSigner,
        ledger_chunk_offset_ii,
        partition::PartitionAssignment,
        partition_chunk_offset_ie, partition_chunk_offset_ii,
        partition_packing::PartitionPacking,
        partition_resize::PartitionResizeState,
    };
    use nodit::interval::ii;
    use proptest::strategy::Strategy as _;
    use reth_db::transaction::DbTxMut as _;
    use std::sync::{Arc, RwLock};
    use std::time::Duration;

    // -------------------------------------------------------------------------
    // Shared test fixtures & builders
    // -------------------------------------------------------------------------

    fn testing_commitment(tx: &DataTransactionHeader) -> DataCommitment {
        tx.data_commitment(&Geometry::TESTING)
    }

    fn mock_tx(
        id: H256,
        data_root: DataRoot,
        data_size: u64,
        ledger: DataLedger,
    ) -> DataTransactionHeader {
        DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1 {
                id,
                data_root,
                data_size,
                ledger_id: u32::from(ledger),
                ..Default::default()
            },
            metadata: DataTransactionMetadata::new(),
        })
    }

    fn random_tx(data_size: u64, ledger: DataLedger) -> DataTransactionHeader {
        mock_tx(H256::random(), DataRoot(H256::random()), data_size, ledger)
    }

    fn test_ingress_proof(data_root: DataRoot, data_size: u64) -> IngressProof {
        let mut proof = IngressProof::default();
        proof.data_root = data_root;
        proof.data_size = data_size;
        proof.chunk_start = 0;
        proof.chunk_end = Geometry::TESTING
            .chunk_count(data_size)
            .expect("test data size is valid");
        proof
    }

    fn store_test_ingress_proof(
        tx: &irys_database::ScopedTxMut<irys_database::Cache>,
        proof: &IngressProof,
        address: IrysAddress,
        geometry: &Geometry,
    ) -> eyre::Result<irys_database::StoreOutcome> {
        let data_commitment = proof.data_commitment(geometry)?;
        if let Some(mut cached) = tx.get::<CachedDataRoots>(data_commitment)?
            && !cached.txid_set.contains(&proof.tx_id)
        {
            cached.txid_set.push(proof.tx_id);
            cached.txid_set.sort_unstable();
            cached.txid_set.dedup();
            tx.put::<CachedDataRoots>(data_commitment, cached)?;
        }
        irys_database::store_external_ingress_proof_checked(
            tx,
            proof,
            address,
            geometry,
            Some(u64::MAX),
            0,
            0,
            |_| Ok(Some(0)),
        )
    }

    fn set_included(
        wtx: &(impl reth_db::transaction::DbTxMut + reth_db::transaction::DbTx),
        id: &H256,
        h: u64,
    ) -> eyre::Result<()> {
        irys_database::set_data_tx_included_height(wtx, id, h)
            .map_err(|e| eyre::eyre!("set_data_tx_included_height: {e:?}"))
    }

    fn set_promoted(
        wtx: &(impl reth_db::transaction::DbTxMut + reth_db::transaction::DbTx),
        id: &H256,
        h: u64,
    ) -> eyre::Result<()> {
        irys_database::set_data_tx_promoted_height(wtx, id, h)
            .map_err(|e| eyre::eyre!("set_data_tx_promoted_height: {e:?}"))
    }

    /// Marks every cached chunk index entry for `commitment` with `updated_at = 0`.
    /// Put aged entries back after the walk: MDBX aborts when this table gets a
    /// write while the walk deletes through its cursor.
    fn age_cached_chunks(
        wtx: &irys_database::ScopedTxMut<irys_database::Cache>,
        commitment: DataCommitment,
    ) -> eyre::Result<()> {
        let mut cur = wtx.cursor_dup_write::<CachedChunksIndex>()?;
        let mut walk = cur.walk_dup(Some(commitment), None)?;
        let mut aged = Vec::new();
        while let Some((_k, mut entry)) = walk.next().transpose()? {
            walk.delete_current()?;
            entry.meta.updated_at = UnixTimestamp::from_secs(0);
            aged.push(entry);
        }
        for entry in aged {
            wtx.put::<CachedChunksIndex>(commitment, entry)?;
        }
        Ok(())
    }

    fn cache_unpacked_chunks(
        wtx: &irys_database::ScopedTxMut<irys_database::Cache>,
        data_root: DataRoot,
        data_size: u64,
        count: u32,
        fill_byte: u8,
        geometry: &Geometry,
    ) -> eyre::Result<()> {
        for offset in 0..count {
            let mut path = data_root.0.as_bytes().to_vec();
            path.extend_from_slice(&offset.to_be_bytes());
            database::cache_chunk(
                wtx,
                &UnpackedChunk {
                    data_root,
                    data_size,
                    data_path: Base64(path),
                    bytes: Base64(vec![fill_byte; 8]),
                    tx_offset: TxChunkOffset::from(offset),
                },
                geometry,
            )?;
        }
        Ok(())
    }

    fn has_cdr(db: &DatabaseProvider, commitment: DataCommitment) -> eyre::Result<bool> {
        db.view_cache_eyre(|tx| Ok(tx.get::<CachedDataRoots>(commitment)?.is_some()))
    }

    fn cached_offsets(db: &DatabaseProvider, commitment: DataCommitment) -> eyre::Result<Vec<u32>> {
        db.view_cache_eyre(|rtx| {
            let mut cursor = rtx.cursor_dup_read::<CachedChunksIndex>()?;
            let walker = cursor.walk_dup(Some(commitment), None)?;
            walker
                .map(|row| row.map(|(_, entry)| u32::from(entry.index)))
                .collect::<Result<Vec<_>, _>>()
                .map_err(Into::into)
        })
    }

    fn root_survives(db: &DatabaseProvider, commitment: DataCommitment) -> eyre::Result<bool> {
        Ok(!cached_offsets(db, commitment)?.is_empty())
    }

    fn has_chunk_offset(
        db: &DatabaseProvider,
        commitment: DataCommitment,
        offset: u32,
    ) -> eyre::Result<bool> {
        db.view_cache_eyre(|tx| {
            Ok(irys_database::cached_chunk_meta_by_offset(
                tx,
                commitment,
                TxChunkOffset::from(offset),
            )?
            .is_some())
        })
    }

    /// Empty module guard: "nothing is durably stored locally".
    fn test_storage_modules_guard() -> StorageModulesReadGuard {
        StorageModulesReadGuard::new(Arc::new(RwLock::new(Vec::new())))
    }

    fn no_live_slots(_: DataLedger, _: usize) -> bool {
        false
    }

    fn open_test_db() -> eyre::Result<(
        irys_testing_utils::utils::tempfile::TempDir,
        DatabaseProvider,
    )> {
        let dir = TempDirBuilder::new().build();
        let db = DatabaseProvider::for_testing(dir.path(), &dir.path().join("cache"))?;
        Ok((dir, db))
    }

    fn build_task_with_broadcasts(
        db: DatabaseProvider,
        config: Config,
        block_tree: BlockTree,
        block_index: BlockIndex,
        storage_modules_guard: StorageModulesReadGuard,
        replica_custody: ReplicaCustody,
    ) -> (
        InnerCacheTask,
        Arc<RwLock<BlockTree>>,
        tokio::sync::mpsc::UnboundedReceiver<Traced<GossipBroadcastMessageV2>>,
    ) {
        let tree_arc = Arc::new(RwLock::new(block_tree));
        let (cache_sender, _cache_rx) = tokio::sync::mpsc::unbounded_channel();
        let (gossip_broadcast, broadcasts) = tokio::sync::mpsc::unbounded_channel();
        let task = InnerCacheTask {
            db,
            block_tree_guard: BlockTreeReadGuard::new(Arc::clone(&tree_arc)),
            block_index_guard: BlockIndexReadGuard::new(block_index),
            config,
            gossip_broadcast,
            cache_sender,
            storage_modules_guard,
            replica_custody,
            prune_recheck_pause: Arc::new(PruneRecheckPause::new()),
            prune_pre_commit_pause: Arc::new(PruneRecheckPause::new()),
        };
        (task, tree_arc, broadcasts)
    }

    fn default_task(
        db: DatabaseProvider,
        config: Config,
        storage_modules_guard: StorageModulesReadGuard,
        replica_custody: ReplicaCustody,
    ) -> (
        InnerCacheTask,
        tokio::sync::mpsc::UnboundedReceiver<Traced<GossipBroadcastMessageV2>>,
    ) {
        let genesis = new_mock_signed_header();
        let tree = BlockTree::new(&genesis, config.consensus.clone());
        let index = BlockIndex::new_for_testing(db.clone());
        let (task, _, broadcasts) = build_task_with_broadcasts(
            db,
            config,
            tree,
            index,
            storage_modules_guard,
            replica_custody,
        );
        (task, broadcasts)
    }

    fn make_service(db: DatabaseProvider, config: Config) -> ChunkCacheService {
        let genesis = new_mock_signed_header();
        let tree = BlockTree::new(&genesis, config.consensus.clone());
        let index = BlockIndex::new_for_testing(db.clone());
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let (_shutdown_tx, shutdown) = reth::tasks::shutdown::signal();
        ChunkCacheService {
            msg_rx: rx,
            shutdown,
            cache_task: InnerCacheTask {
                db,
                block_tree_guard: BlockTreeReadGuard::new(Arc::new(RwLock::new(tree))),
                block_index_guard: BlockIndexReadGuard::new(index),
                config,
                gossip_broadcast: tokio::sync::mpsc::unbounded_channel().0,
                cache_sender: tx,
                storage_modules_guard: test_storage_modules_guard(),
                replica_custody: ReplicaCustody::all_replicated(),
                prune_recheck_pause: Arc::new(PruneRecheckPause::new()),
                prune_pre_commit_pause: Arc::new(PruneRecheckPause::new()),
            },
            pruning: SerializedQueue::default(),
            epoch: SerializedQueue::default(),
            txid_prune: SerializedQueue::default(),
        }
    }

    /// Guard that releases `prune_recheck_pause` on drop so panics never deadlock.
    struct PauseRelease<'a>(&'a InnerCacheTask);
    impl Drop for PauseRelease<'_> {
        fn drop(&mut self) {
            self.0.release_prune_recheck_pause();
        }
    }

    /// Build a `StorageModule` on `(ledger, slot_index)` with 10 32-byte chunks
    /// and optional Fission resize config.
    fn assigned_module(
        base_directory: std::path::PathBuf,
        ledger: DataLedger,
        slot_index: usize,
        fission: Option<Fission>,
    ) -> eyre::Result<StorageModulesReadGuard> {
        let num_chunks = 10_u64;
        let mut consensus = ConsensusConfig {
            chunk_size: 32,
            num_chunks_in_partition: num_chunks,
            num_chunks_in_recall_range: 2,
            num_partitions_per_slot: ReplicaCount::new(1),
            entropy_packing_iterations: 1,
            chain_id: 1,
            ..ConsensusConfig::testing()
        };
        consensus.hardforks.fission = fission;
        let sm_config = Config::new_with_random_peer_id(NodeConfig {
            consensus: ConsensusOptions::Custom(consensus),
            base_directory,
            ..NodeConfig::testing()
        });
        let info = StorageModuleInfo {
            id: 0,
            partition_assignment: Some(PartitionAssignment {
                ledger_id: Some(ledger.into()),
                slot_index: Some(slot_index),
                miner_address: sm_config.node_config.miner_address(),
                partition_hash: H256::random(),
                packing: PartitionPacking::legacy(&sm_config.consensus),
            }),
            submodules: vec![(
                partition_chunk_offset_ie!(0, num_chunks as u32),
                "chunks".into(),
            )],
        };
        let sm = Arc::new(StorageModule::new(&info, &sm_config)?);
        Ok(StorageModulesReadGuard::new(Arc::new(RwLock::new(vec![
            sm,
        ]))))
    }

    fn index_test_placement(
        storage: &StorageModule,
        header: &DataTransactionHeader,
        range: LedgerChunkRange,
        block_height: u64,
    ) -> eyre::Result<()> {
        let mut header = header.clone();
        header.ledger_id = u32::from(DataLedger::Submit);
        let (_, paths) = DataTransactionLedger::merklize_tx_root(
            header.ledger_id,
            std::slice::from_ref(&header),
            storage.config.consensus.chunk_size,
        )?;
        storage.index_transaction_data(
            &header,
            &paths[0].proof,
            range,
            block_height,
            DataLedger::Submit,
        )
    }

    /// A guard holding one storage module on slot 0 of `ledger` that genuinely
    /// reports `offsets` of `data_root` as fsynced `Data`.
    fn storage_modules_guard_with_durable_on(
        base_directory: std::path::PathBuf,
        data_root: DataRoot,
        data_size: u64,
        offsets: &[u32],
        ledger: DataLedger,
    ) -> eyre::Result<StorageModulesReadGuard> {
        use irys_database::submodule::tables::{DataRootInfo, TxLeafBinding};

        let guard = assigned_module(base_directory, ledger, 0, None)?;
        let sm = guard.read()[0].clone();
        let placement_end = u32::try_from(
            data_size
                .div_ceil(sm.config.consensus.chunk_size)
                .saturating_sub(1),
        )?;
        let tx_path_hash = H256::random();
        let header = mock_tx(tx_path_hash, data_root, data_size, ledger);
        let binding = TxLeafBinding::from_header(0, &header);
        let data_commitment = binding.data_commitment(&sm.config.data_tree_geometry());
        let (_, submodule) = sm.get_submodule_for_offset(PartitionChunkOffset::from(0_u32))?;
        submodule.db.update(|tx| {
            tx.add_tx_leaf_binding(tx_path_hash, &binding, &sm.config.data_tree_geometry())?;
            tx.add_tx_path_hash_to_offset_range(
                PartitionChunkOffset::from(0_u32),
                PartitionChunkOffset::from(placement_end),
                Some(tx_path_hash),
            )?;
            tx.add_data_root_info(
                data_commitment,
                &DataRootInfo {
                    start_offset: RelativeChunkOffset::from(0_i32),
                    data_size,
                    data_root,
                },
            )
        })?;
        for &offset in offsets {
            sm.write_chunk(
                PartitionChunkOffset::from(offset),
                vec![9_u8; 32],
                ChunkType::Data,
            );
        }
        sm.force_sync_pending_chunks()?;
        for &offset in offsets {
            eyre::ensure!(
                sm.is_data_chunk_durable_at(PartitionChunkOffset::from(offset)),
                "test fixture failed to make offset {offset} durable"
            );
        }
        Ok(guard)
    }

    fn storage_modules_guard_with_durable(
        base_directory: std::path::PathBuf,
        data_root: DataRoot,
        data_size: u64,
        offsets: &[u32],
    ) -> eyre::Result<StorageModulesReadGuard> {
        storage_modules_guard_with_durable_on(
            base_directory,
            data_root,
            data_size,
            offsets,
            DataLedger::Submit,
        )
    }

    /// Helper to construct canonical/fork chains into `BlockTree`, `BlockIndex`,
    /// `IrysBlockHeaders`, and `MigratedBlockHashes` without repeating boilerplate.
    struct TestChain {
        tree: BlockTree,
        index: BlockIndex,
        headers: Vec<IrysBlockHeader>,
    }

    fn push_block_to_tree(
        tree: &mut BlockTree,
        header: &IrysBlockHeader,
        snapshot: Arc<EpochSnapshot>,
        state: ChainState,
        mark_tip: bool,
    ) -> eyre::Result<()> {
        let sealed = Arc::new(SealedBlock::new_unchecked(
            Arc::new(header.clone()),
            BlockTransactions::default(),
        ));
        tree.add_common(
            header.block_hash,
            &sealed,
            Arc::new(CommitmentSnapshot::default()),
            snapshot,
            dummy_ema_snapshot(),
            state,
        )?;
        if mark_tip {
            tree.mark_tip(&header.block_hash)?;
        }
        Ok(())
    }

    fn persist_migrated_block(
        db: &DatabaseProvider,
        block_index: Option<&BlockIndex>,
        header: &IrysBlockHeader,
    ) -> eyre::Result<()> {
        db.update(|wtx| {
            wtx.put::<IrysBlockHeaders>(
                header.block_hash,
                irys_database::tables::CompactIrysBlockHeader::for_key(
                    header.clone(),
                    header.block_hash,
                )?,
            )?;
            wtx.put::<MigratedBlockHashes>(header.height, header.block_hash)?;
            eyre::Ok(())
        })??;
        if let Some(index) = block_index {
            let ledgers = header
                .data_ledgers
                .iter()
                .map(|ledger| LedgerIndexItem {
                    total_chunks: ledger.total_chunks,
                    tx_root: ledger.tx_root,
                    ledger: DataLedger::try_from(ledger.ledger_id).expect("known ledger"),
                })
                .collect::<Vec<_>>();
            index.push_item(
                &BlockIndexItem {
                    block_hash: header.block_hash,
                    num_ledgers: ledgers.len() as u8,
                    ledgers,
                },
                header.height,
            )?;
        }
        Ok(())
    }

    fn build_canonical_chain(
        db: &DatabaseProvider,
        config: &Config,
        canonical_tip: u64,
        migrated_tip: Option<u64>,
        index_migrated: bool,
        epoch_snapshot: Arc<EpochSnapshot>,
        mut configure: impl FnMut(u64, &mut IrysBlockHeader),
    ) -> eyre::Result<TestChain> {
        let index = BlockIndex::new_for_testing(db.clone());
        let mut tree: Option<BlockTree> = None;
        let mut parent_hash = H256::zero();
        let mut headers = Vec::new();
        for height in 0..=canonical_tip {
            let mut header = new_mock_signed_header();
            header.height = height;
            header.previous_block_hash = parent_hash;
            header.cumulative_diff = height.into();
            for ledger in header.data_ledgers.iter_mut() {
                ledger.total_chunks = 0;
            }
            configure(height, &mut header);
            header.test_sign();
            parent_hash = header.block_hash;
            if migrated_tip.is_some_and(|tip| height <= tip) {
                persist_migrated_block(db, index_migrated.then_some(&index), &header)?;
            }
            if let Some(t) = tree.as_mut() {
                push_block_to_tree(
                    t,
                    &header,
                    Arc::clone(&epoch_snapshot),
                    ChainState::Onchain,
                    true,
                )?;
            } else {
                let mut t = BlockTree::new(&header, config.consensus.clone());
                t.blocks
                    .get_mut(&header.block_hash)
                    .expect("genesis entry")
                    .epoch_snapshot = Arc::clone(&epoch_snapshot);
                tree = Some(t);
            }
            headers.push(header);
        }
        Ok(TestChain {
            tree: tree.expect("genesis"),
            index,
            headers,
        })
    }

    /// Writes genesis (height 0) and a migrated Submit block (height 1) into `db`.
    fn install_migrated_submit_block_with_totals(
        db: &DatabaseProvider,
        prev_total: u64,
        included_total: u64,
        tx_ids: Vec<H256>,
    ) -> eyre::Result<()> {
        let mut genesis = IrysBlockHeader::new_mock_header();
        genesis.height = 0;
        genesis.previous_block_hash = H256::zero();
        genesis.data_ledgers[DataLedger::Submit].total_chunks = prev_total;
        genesis.test_sign();

        let mut included = IrysBlockHeader::new_mock_header();
        included.height = 1;
        included.previous_block_hash = genesis.block_hash;
        included.cumulative_diff = U256::from(2_u64);
        included.data_ledgers[DataLedger::Submit].total_chunks = included_total;
        included.data_ledgers[DataLedger::Submit].tx_ids = H256List(tx_ids);
        included.test_sign();

        persist_migrated_block(db, None, &genesis)?;
        persist_migrated_block(db, None, &included)?;
        Ok(())
    }

    fn install_migrated_submit_block(db: &DatabaseProvider, tx_ids: Vec<H256>) -> eyre::Result<()> {
        let count = u64::try_from(tx_ids.len())?;
        install_migrated_submit_block_with_totals(db, 0, count, tx_ids)
    }

    /// Builds an `EpochSnapshot` with 2 Submit slots where slot 0 is expired and slot 1 is live.
    fn expired_submit_slot0_snapshot(partition_chunks: u64) -> EpochSnapshot {
        let mut snapshot = EpochSnapshot::default();
        snapshot.ledgers[DataLedger::Submit].allocate_slots(2, 0);
        snapshot.ledgers.expire_partitions(
            1_000_000,
            ForBlock::inactive(),
            |_| 0,
            partition_chunks,
        );
        let slots = snapshot.ledgers.get_slots(DataLedger::Submit);
        assert!(slots[0].is_expired && !slots[1].is_expired);
        snapshot
    }

    // -------------------------------------------------------------------------
    // 1. CachedDataRoots eviction policy & live-slot deferral
    // -------------------------------------------------------------------------

    #[derive(Clone, Copy)]
    enum CdrEvictionCase {
        UnconfirmedFutureExpiry,
        ExpiredNeverConfirmed,
        ExpiredWithLocalProof,
        AnomalousEmptyTxids,
        AnomalousEmptyTxidsWithOrphanProof,
        PendingSiblingTx,
    }

    #[rstest::rstest]
    #[case::unconfirmed_future(CdrEvictionCase::UnconfirmedFutureExpiry, 1, true)]
    #[case::expired_never_confirmed(CdrEvictionCase::ExpiredNeverConfirmed, 6, false)]
    #[case::local_proof_exempts(CdrEvictionCase::ExpiredWithLocalProof, 6, true)]
    #[case::anomalous_empty_txid_set(CdrEvictionCase::AnomalousEmptyTxids, 1, false)]
    #[case::anomalous_with_orphan_proof(
        CdrEvictionCase::AnomalousEmptyTxidsWithOrphanProof,
        1,
        false
    )]
    #[case::pending_sibling_tx(CdrEvictionCase::PendingSiblingTx, 100, true)]
    #[tokio::test]
    async fn cdr_eviction_policy_matrix(
        #[case] case: CdrEvictionCase,
        #[case] prune_height: u64,
        #[case] survives: bool,
    ) -> eyre::Result<()> {
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let local_addr = config.irys_signer().address();
        let (_tmp, db) = open_test_db()?;
        let tx_header = mock_tx(H256::default(), DataRoot::default(), 64, DataLedger::Submit);
        let commitment = testing_commitment(&tx_header);

        match case {
            CdrEvictionCase::UnconfirmedFutureExpiry
            | CdrEvictionCase::ExpiredNeverConfirmed
            | CdrEvictionCase::ExpiredWithLocalProof => {
                let expiry = if matches!(case, CdrEvictionCase::UnconfirmedFutureExpiry) {
                    100
                } else {
                    5
                };
                db.update_cache_eyre(|wtx| {
                    database::cache_data_root(wtx, &tx_header, None, &Geometry::TESTING)?;
                    let mut cdr = wtx.get::<CachedDataRoots>(commitment)?.expect("cdr");
                    cdr.expiry_height = Some(expiry);
                    wtx.put::<CachedDataRoots>(commitment, cdr)?;
                    if matches!(case, CdrEvictionCase::UnconfirmedFutureExpiry) {
                        cache_unpacked_chunks(
                            wtx,
                            tx_header.data_root,
                            64,
                            1,
                            0,
                            &Geometry::TESTING,
                        )?;
                    }
                    if matches!(case, CdrEvictionCase::ExpiredWithLocalProof) {
                        let proof = test_ingress_proof(tx_header.data_root, 64);
                        store_test_ingress_proof(wtx, &proof, local_addr, &Geometry::TESTING)?;
                    }
                    Ok(())
                })?;
            }
            CdrEvictionCase::AnomalousEmptyTxids
            | CdrEvictionCase::AnomalousEmptyTxidsWithOrphanProof => {
                // Truly anomalous `(None, None)` state: empty `txid_set`, no `expiry_height`.
                db.update_cache_eyre(|wtx| {
                    wtx.put::<CachedDataRoots>(
                        commitment,
                        CachedDataRoot {
                            data_size: 64,
                            txid_set: vec![],
                            block_set: vec![],
                            expiry_height: None,
                            cached_at: UnixTimestamp::now()?,
                            data_root: tx_header.data_root,
                        },
                    )?;
                    if matches!(case, CdrEvictionCase::AnomalousEmptyTxidsWithOrphanProof) {
                        // Raw put without linking tx_id into `txid_set`, so the proof is an orphan.
                        let proof = test_ingress_proof(tx_header.data_root, 64);
                        wtx.put::<IngressProofs>(
                            proof.tx_id,
                            irys_database::tables::CompactCachedIngressProof(
                                irys_types::ingress::CachedIngressProof {
                                    address: local_addr,
                                    proof,
                                },
                            ),
                        )?;
                    }
                    Ok(())
                })?;
            }
            CdrEvictionCase::PendingSiblingTx => {
                // Two txs share a `data_root`: one confirmed (included_height = 5), one pending.
                let confirmed =
                    mock_tx(H256::random(), tx_header.data_root, 64, DataLedger::Submit);
                let pending = mock_tx(H256::random(), tx_header.data_root, 64, DataLedger::Submit);
                db.update(|wtx| {
                    db.update_cache_eyre(|cache_tx| {
                        database::cache_data_root(cache_tx, &confirmed, None, &Geometry::TESTING)?;
                        database::cache_data_root(cache_tx, &pending, None, &Geometry::TESTING)?;
                        set_included(wtx, &confirmed.id, 5)
                    })
                })??;
            }
        }

        let (task, _) = default_task(
            db.clone(),
            config,
            test_storage_modules_guard(),
            ReplicaCustody::all_replicated(),
        );
        task.prune_data_root_cache(prune_height, &no_live_slots)?;

        assert_eq!(has_cdr(&db, commitment)?, survives);
        if matches!(case, CdrEvictionCase::AnomalousEmptyTxidsWithOrphanProof) {
            assert!(
                db.view_cache_eyre(|rtx| Ok(rtx.get::<IngressProofs>(tx_header.id)?.is_some()))?,
                "pruning an unlinked root must not invent a tx id to delete the orphan proof"
            );
        }
        Ok(())
    }

    /// TOCTOU & unmigrated-confirmed pins for `cdr_eviction_state` and `has_local_ingress_proof`:
    /// - Confirmed-but-unmigrated CDR (non-empty `block_set`) does not evict on `expiry_height`.
    /// - Write-phase re-check vetoes eviction if a local proof lands or `expiry_height` reopens.
    #[tokio::test]
    async fn cdr_eviction_predicate_guards_unmigrated_and_stale_candidates() -> eyre::Result<()> {
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let local_addr = config.irys_signer().address();
        let (_tmp, db) = open_test_db()?;

        let unmigrated_key = DataCommitment(H256::random());
        let data_root = DataRoot::default();
        let stale_key = compute_commitment(&Geometry::TESTING, data_root, 64);

        db.update_cache_eyre(|wtx| {
            wtx.put::<CachedDataRoots>(
                unmigrated_key,
                CachedDataRoot {
                    data_size: 64,
                    txid_set: vec![H256::random()],
                    block_set: vec![H256::random()],
                    expiry_height: Some(1),
                    cached_at: UnixTimestamp::now()?,
                    data_root: Default::default(),
                },
            )?;
            wtx.put::<CachedDataRoots>(
                stale_key,
                CachedDataRoot {
                    data_size: 64,
                    txid_set: vec![],
                    block_set: vec![],
                    expiry_height: Some(1),
                    cached_at: UnixTimestamp::now()?,
                    data_root,
                },
            )?;
            Ok(())
        })?;

        db.view_cache_eyre(|tx| {
            let consensus_tx = db.tx()?;
            let unmigrated = tx.get::<CachedDataRoots>(unmigrated_key)?.expect("cdr");
            assert!(
                !InnerCacheTask::cdr_eviction_state(&consensus_tx, &unmigrated, 100)?.evictable,
                "confirmed-but-unmigrated CDR must not evict on expiry_height"
            );
            let stale = tx.get::<CachedDataRoots>(stale_key)?.expect("cdr");
            assert!(InnerCacheTask::cdr_eviction_state(&consensus_tx, &stale, 100)?.evictable);
            assert!(!InnerCacheTask::has_local_ingress_proof(
                tx.inner(),
                stale_key,
                local_addr
            )?);
            Ok(())
        })?;

        // Local proof lands -> vetoed; expiry reopens -> vetoed.
        db.update_cache_eyre(|wtx| {
            let proof = test_ingress_proof(data_root, 64);
            store_test_ingress_proof(wtx, &proof, local_addr, &Geometry::TESTING)?;
            let mut cached = wtx.get::<CachedDataRoots>(stale_key)?.expect("cdr");
            cached.expiry_height = Some(1_000);
            wtx.put::<CachedDataRoots>(stale_key, cached)?;
            Ok(())
        })?;
        db.view_cache_eyre(|tx| {
            let consensus_tx = db.tx()?;
            assert!(InnerCacheTask::has_local_ingress_proof(
                tx.inner(),
                stale_key,
                local_addr
            )?);
            let cached = tx.get::<CachedDataRoots>(stale_key)?.expect("cdr");
            assert!(!InnerCacheTask::cdr_eviction_state(&consensus_tx, &cached, 100)?.evictable);
            Ok(())
        })?;
        Ok(())
    }

    /// Past the Submit horizon, a root keeps its row and bodies only while one of
    /// its spans is on a live slot of its own ledger AND it still has cached bodies.
    #[rstest::rstest]
    #[case::thirty_day_live_with_body(DataLedger::ThirtyDay, true, true, true)]
    #[case::thirty_day_expired_with_body(DataLedger::ThirtyDay, true, false, false)]
    #[case::submit_with_body(DataLedger::Submit, true, true, false)]
    #[case::thirty_day_live_bodiless(DataLedger::ThirtyDay, false, true, false)]
    #[tokio::test]
    async fn root_prune_live_slot_deferral(
        #[case] ledger: DataLedger,
        #[case] with_body: bool,
        #[case] thirty_day_live: bool,
        #[case] survives: bool,
    ) -> eyre::Result<()> {
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let (_tmp, db) = open_test_db()?;
        let header = random_tx(config.consensus.chunk_size, ledger);
        let root = testing_commitment(&header);

        db.update(|wtx| {
            insert_tx_header(wtx, &header)?;
            set_included(wtx, &header.id, 1)
        })??;
        db.update_cache_eyre(|wtx| {
            database::cache_data_root(wtx, &header, None, &Geometry::TESTING)?;
            if with_body {
                cache_unpacked_chunks(
                    wtx,
                    header.data_root,
                    header.data_size,
                    1,
                    3,
                    &Geometry::TESTING,
                )?;
            }
            Ok(())
        })?;

        let mut genesis = IrysBlockHeader::new_mock_header();
        genesis.height = 0;
        genesis.previous_block_hash = H256::zero();
        genesis.test_sign();
        let mut included = IrysBlockHeader::new_mock_header();
        included.height = 1;
        included.previous_block_hash = genesis.block_hash;
        included.cumulative_diff = U256::from(2_u64);
        match ledger {
            DataLedger::Submit => {
                included.data_ledgers[DataLedger::Submit].tx_ids = H256List(vec![header.id]);
            }
            term => included.data_ledgers.push(DataTransactionLedger {
                ledger_id: u32::from(term),
                tx_ids: H256List(vec![header.id]),
                ..Default::default()
            }),
        }
        included.test_sign();
        persist_migrated_block(&db, None, &genesis)?;
        persist_migrated_block(&db, None, &included)?;

        let (task, _) = default_task(
            db.clone(),
            config,
            test_storage_modules_guard(),
            ReplicaCustody::all_replicated(),
        );
        let live = |slot_ledger: DataLedger, _: usize| {
            thirty_day_live && slot_ledger == DataLedger::ThirtyDay
        };
        task.prune_data_root_cache(6, &live)?;

        assert_eq!(has_cdr(&db, root)?, survives);
        assert_eq!(has_chunk_offset(&db, root, 0)?, with_body && survives);
        Ok(())
    }

    // -------------------------------------------------------------------------
    // 2. Queue coalescing & waiter fanout
    // -------------------------------------------------------------------------

    #[tokio::test]
    async fn prune_queue_coalescing_and_waiter_fanout() -> eyre::Result<()> {
        // Pure coalescing: merges at highest height and collects all waiters.
        let mut queue = VecDeque::new();
        assert!(coalesce_prunes(&mut queue).is_none());
        let (first, _first_rx) = oneshot::channel();
        let (second, _second_rx) = oneshot::channel();
        queue.push_back((5, Some(first)));
        queue.push_back((9, None));
        queue.push_back((7, Some(second)));
        let (height, waiters) = coalesce_prunes(&mut queue).expect("queued prunes");
        assert_eq!((height, waiters.len(), queue.is_empty()), (9, 2, true));

        // Failure fanout: every waiter hears the error message.
        let (first, mut first_rx) = oneshot::channel();
        let (second, mut second_rx) = oneshot::channel();
        answer_prune_waiters(vec![first, second], Err(eyre::eyre!("disk gone")));
        for rx in [&mut first_rx, &mut second_rx] {
            let err = rx.try_recv().expect("answered").expect_err("failed");
            assert_eq!(err.to_string(), "disk gone");
        }

        // End-to-end service queue: prunes queued behind a running pass start as one pass.
        let (_tmp, db) = open_test_db()?;
        let mut service = make_service(db, Config::new_with_random_peer_id(NodeConfig::testing()));
        service.pruning.running = true;
        let mut answers = Vec::new();
        for h in [4, 9, 6] {
            let (tx, rx) = oneshot::channel();
            service.on_handle_message(CacheServiceAction::OnBlockMigrated(h, Some(tx)));
            answers.push(rx);
        }
        assert_eq!(service.pruning.queue.len(), 3);
        service.on_handle_message(CacheServiceAction::PruneCompleted(Ok(())));
        assert!(service.pruning.queue.is_empty());
        assert!(service.pruning.running);
        for answer in answers {
            answer.await??;
        }
        Ok(())
    }

    // -------------------------------------------------------------------------
    // 3. Reused root multi-placement durability
    // -------------------------------------------------------------------------

    #[rstest::rstest]
    #[case::same_module(0, false)]
    #[case::different_modules(1, false)]
    #[case::different_modules_reversed(1, true)]
    fn capacity_prune_keeps_reused_root_until_every_local_placement_is_persisted(
        #[case] new_slot: usize,
        #[case] reverse_modules: bool,
    ) -> eyre::Result<()> {
        let temp_dir = TempDirBuilder::new().build();
        let config = Config::new_with_random_peer_id(NodeConfig {
            base_directory: temp_dir.path().join("storage"),
            consensus: ConsensusOptions::Custom(ConsensusConfig {
                chunk_size: 32,
                num_chunks_in_partition: 8,
                num_chunks_in_recall_range: 2,
                num_partitions_per_slot: ReplicaCount::new(1),
                entropy_packing_iterations: 1,
                ..ConsensusConfig::testing()
            }),
            ..NodeConfig::testing()
        });
        let local_address = config.irys_signer().address();
        let db = DatabaseProvider::for_testing(temp_dir.path(), &temp_dir.path().join("cache"))?;
        let make_module = |slot| -> eyre::Result<_> {
            let storage = Arc::new(StorageModule::new(
                &StorageModuleInfo {
                    id: slot,
                    partition_assignment: Some(PartitionAssignment {
                        ledger_id: Some(DataLedger::ThirtyDay.into()),
                        slot_index: Some(slot),
                        miner_address: local_address,
                        partition_hash: H256::repeat_byte(u8::try_from(slot)? + 7),
                        packing: PartitionPacking::legacy(&config.consensus),
                    }),
                    submodules: vec![(
                        partition_chunk_offset_ii!(0, 7),
                        format!("chunks-{slot}").into(),
                    )],
                },
                &config,
            )?);
            storage.pack_with_zeros();
            Ok(storage)
        };
        let storage = make_module(0)?;
        let other_storage = make_module(1)?;
        let new_storage = if new_slot == 0 {
            &storage
        } else {
            &other_storage
        };

        let signer = IrysSigner::random_signer(&config.consensus);
        let make_tx = |anchor| -> eyre::Result<_> {
            let mut tx = signer.create_transaction(vec![9_u8; 32], anchor)?;
            tx.header.ledger_id = DataLedger::ThirtyDay.into();
            signer.sign_transaction(tx)
        };
        let old_tx = make_tx(H256::repeat_byte(1))?;
        let new_tx = make_tx(H256::repeat_byte(2))?;
        assert_ne!(old_tx.header.id, new_tx.header.id);
        assert_eq!(old_tx.header.data_root, new_tx.header.data_root);
        let chunk = old_tx.data_chunks()?.pop().expect("chunk");
        let geometry = config.data_tree_geometry();
        let data_commitment = chunk.data_commitment(&geometry);

        let index_on = |sm: &StorageModule,
                        header: &DataTransactionHeader,
                        lo: u64,
                        h: u64|
         -> eyre::Result<()> {
            let (_, paths) = DataTransactionLedger::merklize_tx_root(
                header.ledger_id,
                std::slice::from_ref(header),
                config.consensus.chunk_size,
            )?;
            sm.index_transaction_data(
                header,
                &paths[0].proof,
                LedgerChunkRange(ledger_chunk_offset_ii!(lo, lo)),
                h,
                DataLedger::ThirtyDay,
            )
        };
        index_on(&storage, &old_tx.header, 0, 1)?;
        storage.write_data_chunk(&chunk)?;
        storage.force_sync_pending_chunks()?;
        assert!(storage.is_data_chunk_persisted_at(PartitionChunkOffset::from(0)));

        let new_ledger_offset = u64::try_from(new_slot)? * 8 + 4;
        index_on(new_storage, &new_tx.header, new_ledger_offset, 2)?;
        new_storage.sync_index_registrations()?;
        assert_eq!(
            storage.collect_data_root_infos(data_commitment)?.0.len()
                + other_storage
                    .collect_data_root_infos(data_commitment)?
                    .0
                    .len(),
            2
        );
        assert_eq!(
            new_storage.get_chunk_type(&PartitionChunkOffset::from(4)),
            Some(ChunkType::Entropy)
        );
        assert!(!new_storage.is_data_chunk_persisted_at(PartitionChunkOffset::from(4)));

        db.update_eyre(|tx| {
            for (header, height) in [(&old_tx.header, 1), (&new_tx.header, 2)] {
                insert_tx_header(tx, header)?;
                set_included(tx, &header.id, height)?;
            }
            Ok(())
        })?;
        db.update_cache_eyre(|tx| {
            for header in [&old_tx.header, &new_tx.header] {
                database::cache_data_root(tx, header, None, &geometry)?;
            }
            database::cache_chunk(tx, &chunk, &geometry)?;
            irys_database::store_signer_chunk_root(
                tx,
                data_commitment,
                local_address,
                chunk.tx_offset,
                irys_types::generate_signer_chunk_root(
                    &Geometry::TESTING,
                    &chunk.bytes.0,
                    local_address,
                )?,
            )?;
            age_cached_chunks(tx, data_commitment)
        })?;

        let migration_height = 10;
        let mut modules = vec![Arc::clone(&storage), Arc::clone(&other_storage)];
        if reverse_modules {
            modules.reverse();
        }
        let (task, _) = default_task(
            db.clone(),
            config,
            StorageModulesReadGuard::new(Arc::new(RwLock::new(modules))),
            ReplicaCustody::all_replicated(),
        );
        let cached_body = || {
            db.view_cache_eyre(|tx| {
                database::cached_chunk_by_chunk_offset(tx, data_commitment, chunk.tx_offset)
            })
        };
        let cached_offset = u32::from(chunk.tx_offset);
        assert!(
            !crate::ingress_proof_coverage::cached_bodies_unpersisted_in_range(
                &task.db,
                &task.storage_modules_guard,
                data_commitment,
                Some(cached_offset + 1),
                Some(cached_offset + 2),
                None,
            )?
        );
        assert!(
            crate::ingress_proof_coverage::cached_bodies_unpersisted_in_range(
                &task.db,
                &task.storage_modules_guard,
                data_commitment,
                Some(0),
                Some(u32::MAX),
                None,
            )?
        );

        let tally = task.prune_durably_migrated_chunk_bodies(migration_height)?;
        assert!(cached_body()?.is_some());
        assert_eq!(tally.deleted_durable, 0);

        new_storage.write_data_chunk(&chunk)?;
        new_storage.force_sync_pending_chunks()?;
        assert!(
            !crate::ingress_proof_coverage::cached_bodies_unpersisted_in_range(
                &task.db,
                &task.storage_modules_guard,
                data_commitment,
                Some(0),
                Some(u32::MAX),
                None,
            )?
        );
        let completed = task.prune_durably_migrated_chunk_bodies(migration_height)?;
        assert_eq!(completed.deleted_durable, 1);
        assert!(cached_body()?.is_none());
        Ok(())
    }

    // -------------------------------------------------------------------------
    // 4. Capacity pruning, replica custody, re-announce, TTL & CacheFull pressure
    // -------------------------------------------------------------------------

    #[derive(Clone, Copy, Default)]
    struct OldBody {
        local_proof: bool,
        assigned: bool,
        migrated: bool,
        durable: bool,
        ingress_hash: bool,
        no_root_record: bool,
    }

    struct OldBodyTask {
        _temp_dir: irys_testing_utils::utils::tempfile::TempDir,
        db: DatabaseProvider,
        data_commitment: DataCommitment,
        task: InnerCacheTask,
        broadcasts: tokio::sync::mpsc::UnboundedReceiver<Traced<GossipBroadcastMessageV2>>,
    }

    impl OldBodyTask {
        fn survives(&self) -> eyre::Result<bool> {
            root_survives(&self.db, self.data_commitment)
        }

        fn set_max_cache_bytes(&mut self, bytes: u64) {
            let mut node_config = self.task.config.node_config.clone();
            node_config.cache.max_cache_size_bytes = bytes;
            self.task.config = Config::new(node_config, self.task.config.peer_id);
        }

        /// Offsets announced since the last call, each checked to be `AnnounceOnly`.
        fn drain_announced(&mut self) -> Vec<(DataCommitment, TxChunkOffset)> {
            let mut out = Vec::new();
            while let Ok(message) = self.broadcasts.try_recv() {
                let (message, _span) = message.into_parts();
                assert_eq!(message.chunk_mode, ChunkBroadcastMode::AnnounceOnly);
                let irys_types::v2::GossipBroadcastDataV2::ChunkAnnouncement(ann) = &message.data
                else {
                    panic!("expected metadata-only chunk announcement broadcast");
                };
                out.push((
                    compute_commitment(
                        &self.task.config.data_tree_geometry(),
                        ann.data_root,
                        ann.data_size,
                    ),
                    ann.tx_offset,
                ));
            }
            out
        }
    }

    fn empty_cache_task(replica_custody: ReplicaCustody) -> eyre::Result<OldBodyTask> {
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let (_temp_dir, db) = open_test_db()?;
        let (task, broadcasts) = default_task(
            db.clone(),
            config,
            test_storage_modules_guard(),
            replica_custody,
        );
        Ok(OldBodyTask {
            _temp_dir,
            db,
            data_commitment: DataCommitment(H256::zero()),
            task,
            broadcasts,
        })
    }

    fn old_body_task(body: OldBody, replica_custody: ReplicaCustody) -> eyre::Result<OldBodyTask> {
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let (_temp_dir, db) = open_test_db()?;
        let tx_header = mock_tx(
            H256::default(),
            DataRoot(H256::random()),
            64,
            DataLedger::Submit,
        );
        let commitment = testing_commitment(&tx_header);
        let signer = config.irys_signer().address();

        db.update(|wtx| {
            db.update_cache_eyre(|cache_tx| {
                database::cache_data_root(cache_tx, &tx_header, None, &Geometry::TESTING)?;
                if body.migrated {
                    set_included(wtx, &tx_header.id, 1)?;
                }
                cache_unpacked_chunks(cache_tx, tx_header.data_root, 64, 1, 2, &Geometry::TESTING)?;
                age_cached_chunks(cache_tx, commitment)?;
                if body.local_proof {
                    let proof = test_ingress_proof(tx_header.data_root, 64);
                    store_test_ingress_proof(cache_tx, &proof, signer, &Geometry::TESTING)?;
                }
                if body.no_root_record {
                    cache_tx.delete::<CachedDataRoots>(commitment, None)?;
                }
                if body.ingress_hash {
                    irys_database::store_signer_chunk_root(
                        cache_tx,
                        commitment,
                        signer,
                        TxChunkOffset::from(0_u32),
                        H256::random(),
                    )?;
                }
                Ok(())
            })
        })??;

        let storage_modules_guard = if body.assigned || body.durable {
            let durable_offsets: &[u32] = if body.durable { &[0] } else { &[] };
            storage_modules_guard_with_durable(
                _temp_dir.path().join("sm"),
                tx_header.data_root,
                tx_header.data_size,
                durable_offsets,
            )?
        } else {
            test_storage_modules_guard()
        };
        let (task, broadcasts) =
            default_task(db.clone(), config, storage_modules_guard, replica_custody);
        Ok(OldBodyTask {
            _temp_dir,
            db,
            data_commitment: commitment,
            task,
            broadcasts,
        })
    }

    fn add_aged_migrated_root(
        db: &DatabaseProvider,
        data_size: u64,
        with_header: bool,
        local_proof_signer: Option<IrysAddress>,
    ) -> eyre::Result<DataTransactionHeader> {
        let tx_header = random_tx(data_size, DataLedger::Submit);
        let commitment = testing_commitment(&tx_header);
        let chunk_count = Geometry::TESTING.chunk_count(data_size)?;
        db.update(|wtx| {
            db.update_cache_eyre(|cache_tx| {
                database::cache_data_root(cache_tx, &tx_header, None, &Geometry::TESTING)?;
                if with_header {
                    insert_tx_header(wtx, &tx_header)?;
                }
                set_included(wtx, &tx_header.id, 1)?;
                cache_unpacked_chunks(
                    cache_tx,
                    tx_header.data_root,
                    data_size,
                    chunk_count,
                    2,
                    &Geometry::TESTING,
                )?;
                age_cached_chunks(cache_tx, commitment)?;
                if let Some(signer) = local_proof_signer {
                    let mut proof = test_ingress_proof(tx_header.data_root, data_size);
                    proof.tx_id = tx_header.id;
                    store_test_ingress_proof(cache_tx, &proof, signer, &Geometry::TESTING)?;
                }
                Ok(())
            })
        })??;
        Ok(tx_header)
    }

    /// Replica custody basics: unattested survives & announces (1 coverage call),
    /// attested deletes, `HoldOnly` deletes nothing & only announces held bodies,
    /// and pass clock aligns `HoldOnly` cadence (300s) with re-announcement.
    #[tokio::test]
    async fn replica_custody_reclaim_hold_only_and_pass_clock() -> eyre::Result<()> {
        let migrated = OldBody {
            migrated: true,
            ..Default::default()
        };

        // 1. Unattested unplaced survives Reclaim, announces once, then does not re-announce immediately.
        let coverage = Arc::new(replica_custody::stubs::ReleasedOnly::default());
        let mut fixture = old_body_task(migrated, ReplicaCustody::new(coverage.clone()))?;
        let tally = fixture.task.prune_durably_migrated_chunk_bodies(10)?;
        assert!(fixture.survives()?);
        assert_eq!(
            tally,
            PruneTally {
                candidates: 1,
                kept_unreplicated: 1,
                reannounced: 1,
                ..Default::default()
            }
        );
        let calls = coverage.calls.lock().unwrap();
        assert_eq!(calls.len(), 1, "one coverage call for the whole pass");
        assert_eq!(
            calls[0]
                .iter()
                .map(|c| (c.data_commitment, c.tx_offset))
                .collect::<Vec<_>>(),
            vec![(fixture.data_commitment, TxChunkOffset::from(0_u32))]
        );
        drop(calls);
        assert_eq!(
            fixture.drain_announced(),
            vec![(fixture.data_commitment, TxChunkOffset::from(0_u32))]
        );
        // Immediate second pass (either mode) does not re-announce within interval.
        let second = fixture.task.prune_chunk_bodies(10, PassMode::HoldOnly)?;
        assert_eq!(second.reannounced, 0);
        assert!(fixture.drain_announced().is_empty());

        // 2. Attested unplaced is deleted.
        coverage
            .keys
            .lock()
            .unwrap()
            .insert((fixture.data_commitment, TxChunkOffset::from(0_u32)));
        let deleted = fixture.task.prune_durably_migrated_chunk_bodies(10)?;
        assert!(!fixture.survives()?);
        assert_eq!(
            deleted,
            PruneTally {
                candidates: 1,
                deleted_unplaced: 1,
                unplaced_attempted: 1,
                ..Default::default()
            }
        );

        // 3. HoldOnly keeps durable & released-unplaced bodies without announcing; Reclaim deletes them.
        for (body, expected_reclaim) in [
            (
                OldBody {
                    durable: true,
                    ingress_hash: true,
                    ..migrated
                },
                PruneTally {
                    candidates: 1,
                    deleted_durable: 1,
                    ..Default::default()
                },
            ),
            (
                migrated,
                PruneTally {
                    candidates: 1,
                    deleted_unplaced: 1,
                    unplaced_attempted: 1,
                    ..Default::default()
                },
            ),
        ] {
            let mut f = old_body_task(body, ReplicaCustody::all_replicated())?;
            let held = f.task.prune_chunk_bodies(10, PassMode::HoldOnly)?;
            assert!(f.survives()?);
            assert_eq!(
                held,
                PruneTally {
                    candidates: 1,
                    hold_only: 1,
                    ..Default::default()
                }
            );
            assert!(
                f.drain_announced().is_empty(),
                "non-held bodies must not announce"
            );
            let reclaimed = f.task.prune_chunk_bodies(10, PassMode::Reclaim)?;
            assert!(!f.survives()?);
            assert_eq!(reclaimed, expected_reclaim);
        }

        // 4. Below capacity threshold, HoldOnly runs at most once per HOLD_ONLY_INTERVAL (300s)
        //    and shares one pass Instant with ReannounceSchedule.
        let cov = Arc::new(replica_custody::stubs::ReleasedOnly::default());
        let mut clock_f = old_body_task(migrated, ReplicaCustody::new(cov.clone()))?;
        let t0 = Instant::now();
        clock_f.task.prune_cache_at(10, t0)?;
        assert_eq!(
            clock_f.drain_announced(),
            vec![(clock_f.data_commitment, TxChunkOffset::from(0_u32))]
        );
        clock_f
            .task
            .prune_cache_at(10, t0 + Duration::from_secs(299))?;
        assert!(clock_f.drain_announced().is_empty());
        assert_eq!(cov.calls.lock().unwrap().len(), 1);
        clock_f
            .task
            .prune_cache_at(10, t0 + Duration::from_secs(300))?;
        assert_eq!(
            clock_f.drain_announced(),
            vec![(clock_f.data_commitment, TxChunkOffset::from(0_u32))]
        );
        assert_eq!(cov.calls.lock().unwrap().len(), 2);
        assert!(clock_f.survives()?);
        Ok(())
    }

    /// Custody hold TTL releases known-placement held bodies in `Reclaim` (not `HoldOnly`),
    /// while unknown-placement bodies are exempt from TTL and continue announcing.
    #[tokio::test]
    async fn custody_hold_ttl_releases_known_placement_only() -> eyre::Result<()> {
        let zero_ttl = || {
            ReplicaCustody::new(Arc::new(replica_custody::stubs::ReleasedOnly::default()))
                .with_max_custody_hold(Duration::ZERO)
        };

        // Known placement: HoldOnly keeps & announces; Reclaim evicts.
        let mut known = empty_cache_task(zero_ttl())?;
        let chunk_size = known.task.config.consensus.chunk_size;
        let tx = add_aged_migrated_root(&known.db, chunk_size, true, None)?;
        install_migrated_submit_block(&known.db, vec![tx.id])?;
        known.data_commitment = testing_commitment(&tx);

        let hold = known.task.prune_chunk_bodies(10, PassMode::HoldOnly)?;
        assert_eq!((hold.kept_unreplicated, hold.reannounced), (1, 1));
        assert_eq!(
            known.drain_announced(),
            vec![(known.data_commitment, TxChunkOffset::from(0_u32))]
        );
        assert!(known.survives()?);

        let reclaim = known.task.prune_chunk_bodies(10, PassMode::Reclaim)?;
        assert_eq!(
            (
                reclaim.deleted_unplaced,
                reclaim.kept_unreplicated,
                reclaim.reannounced
            ),
            (1, 0, 0)
        );
        assert!(known.drain_announced().is_empty());
        assert!(!known.survives()?);

        // Unknown placement: exempt from TTL even in Reclaim.
        let mut unknown = old_body_task(
            OldBody {
                migrated: true,
                ..Default::default()
            },
            zero_ttl(),
        )?;
        let tally = unknown.task.prune_chunk_bodies(10, PassMode::Reclaim)?;
        assert_eq!(
            (
                tally.deleted_unplaced,
                tally.kept_unreplicated,
                tally.reannounced
            ),
            (0, 1, 1)
        );
        assert_eq!(
            unknown.drain_announced(),
            vec![(unknown.data_commitment, TxChunkOffset::from(0_u32))]
        );
        assert!(unknown.survives()?);
        Ok(())
    }

    /// Under `CacheFull` pressure, `Reclaim` evicts only the needed budget:
    /// known-placement oldest-first before unknown-placement, never evicts locally
    /// proven bodies, and never announces a body deleted in the same pass.
    #[tokio::test]
    async fn cache_full_pressure_releases_held_unplaced_body() -> eyre::Result<()> {
        let mut fixture = empty_cache_task(ReplicaCustody::new(Arc::new(
            replica_custody::stubs::ReleasedOnly::default(),
        )))?;
        let chunk_size = fixture.task.config.consensus.chunk_size;
        let signer = fixture.task.config.irys_signer().address();
        let t0 = Instant::now();

        let unknown_older = add_aged_migrated_root(&fixture.db, chunk_size, false, None)?;
        let proven = add_aged_migrated_root(&fixture.db, chunk_size, true, Some(signer))?;
        fixture
            .task
            .prune_chunk_bodies_at(10, PassMode::HoldOnly, t0)?;
        let _ = fixture.drain_announced();

        let known_older = add_aged_migrated_root(&fixture.db, chunk_size, true, None)?;
        install_migrated_submit_block(&fixture.db, vec![proven.id, known_older.id])?;
        fixture
            .task
            .prune_chunk_bodies_at(10, PassMode::HoldOnly, t0 + Duration::from_secs(10))?;
        let _ = fixture.drain_announced();

        let known_newer = add_aged_migrated_root(&fixture.db, chunk_size, true, None)?;
        install_migrated_submit_block(
            &fixture.db,
            vec![proven.id, known_older.id, known_newer.id],
        )?;
        fixture
            .task
            .prune_chunk_bodies_at(10, PassMode::HoldOnly, t0 + Duration::from_secs(20))?;
        let _ = fixture.drain_announced();

        let (c_ko, c_kn, c_uo, c_p) = (
            testing_commitment(&known_older),
            testing_commitment(&known_newer),
            testing_commitment(&unknown_older),
            testing_commitment(&proven),
        );

        // Pass 1: 4 chunks, max=4 -> evict known_older only (not unknown_older).
        fixture.set_max_cache_bytes(4 * chunk_size);
        let t1 = fixture.task.prune_chunk_bodies_at(
            10,
            PassMode::Reclaim,
            t0 + Duration::from_secs(400),
        )?;
        assert_eq!(
            (
                t1.deleted_unplaced,
                t1.unplaced_attempted,
                t1.unplaced_kept(),
                t1.kept_unreplicated
            ),
            (1, 1, 0, 2)
        );
        assert!(!root_survives(&fixture.db, c_ko)?);
        assert!(
            root_survives(&fixture.db, c_kn)?
                && root_survives(&fixture.db, c_uo)?
                && root_survives(&fixture.db, c_p)?
        );
        let ann1 = fixture.drain_announced();
        assert!(!ann1.contains(&(c_ko, TxChunkOffset::from(0_u32))));
        assert!(ann1.contains(&(c_kn, TxChunkOffset::from(0_u32))));
        assert!(ann1.contains(&(c_uo, TxChunkOffset::from(0_u32))));

        // Pass 2: 3 chunks, max=3 -> evict known_newer before unknown_older.
        fixture.set_max_cache_bytes(3 * chunk_size);
        let t2 = fixture.task.prune_chunk_bodies_at(
            10,
            PassMode::Reclaim,
            t0 + Duration::from_secs(800),
        )?;
        assert_eq!((t2.deleted_unplaced, t2.kept_unreplicated), (1, 1));
        assert!(
            !root_survives(&fixture.db, c_kn)?
                && root_survives(&fixture.db, c_uo)?
                && root_survives(&fixture.db, c_p)?
        );

        // Pass 3: 2 chunks, max=2 -> evict unknown_older; proven stays protected.
        fixture.set_max_cache_bytes(2 * chunk_size);
        let t3 = fixture.task.prune_chunk_bodies_at(
            10,
            PassMode::Reclaim,
            t0 + Duration::from_secs(1200),
        )?;
        assert_eq!((t3.deleted_unplaced, t3.kept_unreplicated), (1, 0));
        assert!(!root_survives(&fixture.db, c_uo)? && root_survives(&fixture.db, c_p)?);
        Ok(())
    }

    /// Generic coverage hook running a closure between scan and write phases.
    struct FnCoverageHook<F>(F);
    impl<F> std::fmt::Debug for FnCoverageHook<F> {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("FnCoverageHook")
        }
    }
    impl<F> replica_custody::ReplicaCoverage for FnCoverageHook<F>
    where
        F: Fn(&[CoverageCandidate]) -> BTreeSet<(DataCommitment, TxChunkOffset)> + Send + Sync,
    {
        fn released(
            &self,
            candidates: &[CoverageCandidate],
        ) -> BTreeSet<(DataCommitment, TxChunkOffset)> {
            (self.0)(candidates)
        }
    }

    /// Write-recheck hook scenarios between scan and delete phases:
    /// 1. Pressure eviction skips newly proven older body without wasting budget or double-counting.
    /// 2. TTL-expired body skipped by write recheck is still announced.
    /// 3. Write recheck protects only offsets covered by the newly arrived proof range.
    /// 4. Migration-skipped unplaced candidate counts in `root_not_migrated`, not `unplaced_kept()`.
    #[tokio::test]
    async fn write_recheck_between_scan_and_delete_preserves_invariants() -> eyre::Result<()> {
        let store_proof = |db: &DatabaseProvider,
                           signer: IrysAddress,
                           tx: &DataTransactionHeader,
                           range: std::ops::Range<u32>| {
            let mut proof = test_ingress_proof(tx.data_root, tx.data_size);
            proof.tx_id = tx.id;
            proof.chunk_start = range.start;
            proof.chunk_end = range.end;
            db.update_cache_eyre(|wtx| {
                store_test_ingress_proof(wtx, &proof, signer, &Geometry::TESTING)?;
                Ok(())
            })
            .expect("store hook proof");
        };

        // 1. Pressure eviction skips newly proven older body and moves budget to newer.
        {
            let mut f = empty_cache_task(ReplicaCustody::all_replicated())?;
            let chunk_size = f.task.config.consensus.chunk_size;
            let signer = f.task.config.irys_signer().address();
            let db = f.db.clone();
            let protect: Arc<Mutex<Option<(DataTransactionHeader, std::ops::Range<u32>)>>> =
                Arc::new(Mutex::new(None));
            let protect_c = Arc::clone(&protect);
            f.task.replica_custody = ReplicaCustody::new(Arc::new(FnCoverageHook(
                move |_: &[replica_custody::CoverageCandidate]| {
                    if let Some((tx, range)) = protect_c.lock().unwrap().take() {
                        store_proof(&db, signer, &tx, range);
                    }
                    BTreeSet::new()
                },
            )));
            let t0 = Instant::now();
            let older = add_aged_migrated_root(&f.db, chunk_size, true, None)?;
            install_migrated_submit_block(&f.db, vec![older.id])?;
            f.task.prune_chunk_bodies_at(10, PassMode::HoldOnly, t0)?;
            let newer = add_aged_migrated_root(&f.db, chunk_size, true, None)?;
            install_migrated_submit_block(&f.db, vec![older.id, newer.id])?;
            f.task
                .prune_chunk_bodies_at(10, PassMode::HoldOnly, t0 + Duration::from_secs(10))?;
            let _ = f.drain_announced();

            *protect.lock().unwrap() = Some((older.clone(), 0..1));
            f.set_max_cache_bytes(2 * chunk_size);
            let tally = f.task.prune_chunk_bodies_at(
                10,
                PassMode::Reclaim,
                t0 + Duration::from_secs(400),
            )?;
            assert!(root_survives(&f.db, testing_commitment(&older))?);
            assert!(!root_survives(&f.db, testing_commitment(&newer))?);
            assert_eq!(
                (
                    tally.unplaced_attempted,
                    tally.deleted_unplaced,
                    tally.unplaced_kept(),
                    tally.kept_unreplicated
                ),
                (2, 1, 1, 0)
            );
            assert!(
                !f.drain_announced()
                    .contains(&(testing_commitment(&newer), TxChunkOffset::from(0_u32)))
            );
        }

        // 2. TTL-expired body skipped by write recheck is still announced.
        {
            let mut f = empty_cache_task(ReplicaCustody::all_replicated())?;
            let chunk_size = f.task.config.consensus.chunk_size;
            let signer = f.task.config.irys_signer().address();
            let tx = add_aged_migrated_root(&f.db, chunk_size, true, None)?;
            install_migrated_submit_block(&f.db, vec![tx.id])?;
            let db = f.db.clone();
            let tx_c = tx.clone();
            let armed = Mutex::new(true);
            f.task.replica_custody = ReplicaCustody::new(Arc::new(FnCoverageHook(
                move |_: &[replica_custody::CoverageCandidate]| {
                    if std::mem::take(&mut *armed.lock().unwrap()) {
                        store_proof(&db, signer, &tx_c, 0..1);
                    }
                    BTreeSet::new()
                },
            )))
            .with_max_custody_hold(Duration::ZERO);

            let tally = f.task.prune_chunk_bodies(10, PassMode::Reclaim)?;
            assert!(root_survives(&f.db, testing_commitment(&tx))?);
            assert_eq!(
                (
                    tally.deleted_unplaced,
                    tally.unplaced_attempted,
                    tally.reannounced
                ),
                (0, 1, 1)
            );
            assert_eq!(
                f.drain_announced(),
                vec![(testing_commitment(&tx), TxChunkOffset::from(0_u32))]
            );
        }

        // 3. Write recheck protects only offsets inside the new proof range [0, 1).
        {
            let mut f = empty_cache_task(ReplicaCustody::all_replicated())?;
            let chunk_size = f.task.config.consensus.chunk_size;
            let signer = f.task.config.irys_signer().address();
            let tx = add_aged_migrated_root(&f.db, 4 * chunk_size, true, None)?;
            install_migrated_submit_block(&f.db, vec![tx.id])?;
            let commitment = testing_commitment(&tx);
            let db = f.db.clone();
            let armed = Mutex::new(true);
            f.task.replica_custody = ReplicaCustody::new(Arc::new(FnCoverageHook(
                move |_: &[replica_custody::CoverageCandidate]| {
                    if std::mem::take(&mut *armed.lock().unwrap()) {
                        store_proof(&db, signer, &tx, 0..1);
                    }
                    BTreeSet::new()
                },
            )))
            .with_max_custody_hold(Duration::ZERO);

            let tally = f.task.prune_chunk_bodies(10, PassMode::Reclaim)?;
            assert_eq!(cached_offsets(&f.db, commitment)?, vec![0]);
            assert_eq!(
                (
                    tally.candidates,
                    tally.unplaced_attempted,
                    tally.deleted_unplaced,
                    tally.unplaced_kept()
                ),
                (4, 4, 3, 1)
            );
        }

        // 4. Migration-skipped unplaced candidate is not double-counted in `unplaced_kept()`.
        {
            let mut f = empty_cache_task(ReplicaCustody::all_replicated())?;
            let chunk_size = f.task.config.consensus.chunk_size;
            let tx = add_aged_migrated_root(&f.db, chunk_size, true, None)?;
            install_migrated_submit_block(&f.db, vec![tx.id])?;
            let commitment = testing_commitment(&tx);
            let db = f.db.clone();
            let armed = Mutex::new(true);
            f.task.replica_custody = ReplicaCustody::new(Arc::new(FnCoverageHook(
                move |candidates: &[replica_custody::CoverageCandidate]| {
                    if std::mem::take(&mut *armed.lock().unwrap()) {
                        db.update_cache_eyre(|wtx| {
                            wtx.delete::<CachedDataRoots>(commitment, None)?;
                            Ok(())
                        })
                        .expect("delete cdr in hook");
                    }
                    candidates
                        .iter()
                        .map(|c| (c.data_commitment, c.tx_offset))
                        .collect()
                },
            )));

            let tally = f.task.prune_chunk_bodies(10, PassMode::Reclaim)?;
            assert!(root_survives(&f.db, commitment)?);
            assert_eq!(
                (
                    tally.deleted_unplaced,
                    tally.root_not_migrated,
                    tally.unplaced_unmigrated,
                    tally.unplaced_kept()
                ),
                (0, 1, 1, 0)
            );
        }
        Ok(())
    }

    /// Every old body lands in exactly one `PruneTally` outcome; only stored or proven
    /// bodies wait for local durability.
    #[tokio::test]
    async fn the_prune_tally_names_why_each_body_was_kept() -> eyre::Result<()> {
        let migrated = OldBody {
            migrated: true,
            ..Default::default()
        };
        let cases = [
            (
                migrated,
                true,
                PruneTally {
                    deleted_unplaced: 1,
                    unplaced_attempted: 1,
                    ..Default::default()
                },
            ),
            (
                OldBody::default(),
                false,
                PruneTally {
                    root_not_migrated: 1,
                    ..Default::default()
                },
            ),
            (
                OldBody {
                    no_root_record: true,
                    ..migrated
                },
                false,
                PruneTally {
                    root_not_migrated: 1,
                    root_no_record: 1,
                    ..Default::default()
                },
            ),
            (
                OldBody {
                    assigned: true,
                    ..OldBody::default()
                },
                false,
                PruneTally {
                    root_not_migrated: 1,
                    root_not_migrated_placed: 1,
                    ..Default::default()
                },
            ),
            (
                OldBody {
                    durable: true,
                    ingress_hash: true,
                    ..OldBody::default()
                },
                false,
                PruneTally {
                    root_not_migrated: 1,
                    root_not_migrated_placed: 1,
                    ..Default::default()
                },
            ),
            (
                OldBody {
                    local_proof: true,
                    ..migrated
                },
                false,
                PruneTally {
                    not_durable: 1,
                    ..Default::default()
                },
            ),
            (
                OldBody {
                    assigned: true,
                    ..migrated
                },
                false,
                PruneTally {
                    not_durable: 1,
                    ..Default::default()
                },
            ),
            (
                OldBody {
                    local_proof: true,
                    assigned: true,
                    ..migrated
                },
                false,
                PruneTally {
                    not_durable: 1,
                    ..Default::default()
                },
            ),
            (
                OldBody {
                    durable: true,
                    ..migrated
                },
                false,
                PruneTally {
                    no_ingress_hash: 1,
                    ..Default::default()
                },
            ),
            (
                OldBody {
                    durable: true,
                    ingress_hash: true,
                    ..migrated
                },
                true,
                PruneTally {
                    deleted_durable: 1,
                    ..Default::default()
                },
            ),
        ];
        for (index, (body, deleted, expected)) in cases.into_iter().enumerate() {
            let fixture = old_body_task(body, ReplicaCustody::all_replicated())?;
            let tally = fixture.task.prune_durably_migrated_chunk_bodies(10)?;
            assert_eq!(fixture.survives()?, !deleted, "case {index}");
            assert_eq!(
                tally,
                PruneTally {
                    candidates: 1,
                    ..expected
                },
                "case {index}"
            );
        }
        Ok(())
    }

    // -------------------------------------------------------------------------
    // 5. Expired local proof fences & hard cap
    // -------------------------------------------------------------------------

    #[rstest::rstest]
    #[case::unpersisted_behind_expired_local_proof(0, true, false, 1, None, &[(0, 1)], 1, &[0])]
    #[case::one_persisted_one_unpersisted_sibling(0, true, false, 2, Some(&[0][..]), &[(0, 2)], 1, &[0, 1])]
    #[case::partial_proof_range(0, true, false, 8, None, &[(0, 1)], 1, &[0])]
    #[case::disjoint_proof_ranges(0, true, false, 8, None, &[(5, 7), (0, 2)], 2, &[0, 1, 5, 6])]
    #[case::no_cached_body_deletes_proof(0, true, false, 0, None, &[(0, 1)], 0, &[])]
    #[case::live_submit_module_keeps_local_proof(0, true, false, 1, Some(&[0][..]), &[(0, 1)], 1, &[0])]
    #[case::remote_proof_not_local_fence(0, false, false, 1, None, &[(0, 1)], 0, &[])]
    #[case::promoted_local_proof_expires(0, true, true, 1, None, &[(0, 1)], 0, &[])]
    #[case::under_hard_cap_keeps_both(10_000, true, false, 1, None, &[(0, 1)], 1, &[0])]
    #[tokio::test]
    async fn capacity_prune_expired_proof_fences(
        #[case] max_cache_size_bytes: u64,
        #[case] local_proof: bool,
        #[case] promoted: bool,
        #[case] chunk_count: u32,
        #[case] persisted_offsets: Option<&[u32]>,
        #[case] proof_ranges: &[(u32, u32)],
        #[case] expected_proofs: usize,
        #[case] expected_offsets: &[u32],
    ) -> eyre::Result<()> {
        let mut node_config = NodeConfig::testing();
        node_config.cache.max_cache_size_bytes = max_cache_size_bytes;
        let config = Config::new_with_random_peer_id(node_config);
        let (_tmp, db) = open_test_db()?;
        let data_size = 32_u64.saturating_mul(u64::from(chunk_count.max(1)));
        let tx_header = mock_tx(
            H256::default(),
            DataRoot(H256::random()),
            data_size,
            DataLedger::Submit,
        );
        let data_key = testing_commitment(&tx_header);

        db.update(|wtx| {
            db.update_cache_eyre(|cache_tx| {
                database::cache_data_root(cache_tx, &tx_header, None, &Geometry::TESTING)?;
                insert_tx_header(wtx, &tx_header)?;
                set_included(wtx, &tx_header.id, 1)?;
                if promoted {
                    set_promoted(wtx, &tx_header.id, 2)?;
                }
                if chunk_count > 0 {
                    cache_unpacked_chunks(
                        cache_tx,
                        tx_header.data_root,
                        data_size,
                        chunk_count,
                        2,
                        &Geometry::TESTING,
                    )?;
                    age_cached_chunks(cache_tx, data_key)?;
                }
                let address = if local_proof {
                    config.irys_signer().address()
                } else {
                    IrysAddress::random()
                };
                for &(chunk_start, chunk_end) in proof_ranges {
                    let mut proof = test_ingress_proof(tx_header.data_root, data_size);
                    proof.tx_id = tx_header.id;
                    proof.anchor = H256::random();
                    proof.chunk_start = chunk_start;
                    proof.chunk_end = chunk_end;
                    store_test_ingress_proof(cache_tx, &proof, address, &Geometry::TESTING)?;
                }
                Ok(())
            })
        })??;

        let sm_dir = TempDirBuilder::new().build();
        let storage_modules_guard = match persisted_offsets {
            Some(offsets) => storage_modules_guard_with_durable(
                sm_dir.path().to_path_buf(),
                tx_header.data_root,
                data_size,
                offsets,
            )?,
            None => test_storage_modules_guard(),
        };
        let publish_tx_ids = promoted.then_some(vec![tx_header.id]).unwrap_or_default();
        let mut task = task_with_canonical_txids(&db, config, vec![tx_header.id], publish_tx_ids);
        task.storage_modules_guard = storage_modules_guard;
        task.prune_cache(10)?;

        let proofs = db.view_cache_eyre(|rtx| {
            Ok(irys_database::ingress_proofs_by_tx(rtx, tx_header.id)?.len())
        })?;
        assert_eq!(proofs, expected_proofs);
        assert_eq!(cached_offsets(&db, data_key)?, expected_offsets);
        Ok(())
    }

    // -------------------------------------------------------------------------
    // 6. Placement drop, ledger spans, BlockLedgerWalk proptest, shifted slots
    // -------------------------------------------------------------------------

    /// After open drops a placement, capacity prune keeps the replica's cached body
    /// while the assigned interval is not persisted `Data`; other slots or persisted
    /// `Data` allow reclamation.
    #[rstest::rstest]
    #[case::assigned_slot_unpersisted(0, false, true)]
    #[case::other_slot_unpersisted(1, false, false)]
    #[case::assigned_slot_persisted_data(0, true, false)]
    #[tokio::test]
    async fn capacity_prune_keeps_replica_cache_after_placement_drop(
        #[case] slot_index: usize,
        #[case] persist_data: bool,
        #[case] expected_survives: bool,
    ) -> eyre::Result<()> {
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let chunk_size = config.consensus.chunk_size;
        let (_tmp, db) = open_test_db()?;
        let tx_header = add_aged_migrated_root(&db, chunk_size, true, None)?;
        let data_key = testing_commitment(&tx_header);
        install_migrated_submit_block(&db, vec![tx_header.id])?;

        let sm_dir = TempDirBuilder::new().build();
        let guard = if persist_data {
            let guard = storage_modules_guard_with_durable(
                sm_dir.path().to_path_buf(),
                tx_header.data_root,
                chunk_size,
                &[0],
            )?;
            let sm = guard.read()[0].clone();
            let (_, sub) = sm.get_submodule_for_offset(PartitionChunkOffset::from(0))?;
            sub.db.update(|tx| {
                tx.add_tx_path_hash_to_offset_range(
                    PartitionChunkOffset::from(0),
                    PartitionChunkOffset::from(0),
                    None,
                )
            })?;
            eyre::ensure!(sm.is_data_chunk_persisted_at(PartitionChunkOffset::from(0)));
            guard
        } else {
            assigned_module(
                sm_dir.path().to_path_buf(),
                DataLedger::Submit,
                slot_index,
                None,
            )?
        };
        let sm = guard.read()[0].clone();
        eyre::ensure!(
            sm.placed_tx_offsets_for_data_commitment(
                data_key,
                &BTreeSet::from([TxChunkOffset::from(0)])
            )?
            .is_empty()
        );
        let (task, _) = default_task(db.clone(), config, guard, ReplicaCustody::all_replicated());
        task.prune_durably_migrated_chunk_bodies(10)?;
        assert_eq!(root_survives(&db, data_key)?, expected_survives);
        Ok(())
    }

    struct SpanKeepCase {
        prev_total_chunks: u64,
        prior_chunks: &'static [u64],
        tx_chunks: u64,
        candidate: u32,
        slot_index: usize,
        persisted_own: bool,
        expected_kept: bool,
    }

    /// A fitting assigned chunk is kept via a point read (0 index span views, 0 interval visits).
    /// Out-of-span or overflowing ledger/slot offsets are skipped without wrapping.
    #[tokio::test]
    async fn ledger_span_keeps_a_fitting_offset_and_skips_one_that_does_not_fit() -> eyre::Result<()>
    {
        let overflow_slot = usize::try_from(u64::MAX / 10 + 1).expect("slot fits usize");
        let cases = [
            SpanKeepCase {
                prev_total_chunks: 0,
                prior_chunks: &[],
                tx_chunks: 1,
                candidate: 0,
                slot_index: 0,
                persisted_own: false,
                expected_kept: true,
            },
            SpanKeepCase {
                prev_total_chunks: 10,
                prior_chunks: &[],
                tx_chunks: 1,
                candidate: 0,
                slot_index: 1,
                persisted_own: false,
                expected_kept: true,
            },
            SpanKeepCase {
                prev_total_chunks: 0,
                prior_chunks: &[],
                tx_chunks: 1,
                candidate: 0,
                slot_index: 0,
                persisted_own: true,
                expected_kept: false,
            },
            SpanKeepCase {
                prev_total_chunks: 0,
                prior_chunks: &[],
                tx_chunks: 1,
                candidate: 5,
                slot_index: 0,
                persisted_own: false,
                expected_kept: false,
            },
            SpanKeepCase {
                prev_total_chunks: u64::MAX,
                prior_chunks: &[],
                tx_chunks: 2,
                candidate: 1,
                slot_index: 0,
                persisted_own: false,
                expected_kept: false,
            },
            SpanKeepCase {
                prev_total_chunks: u64::MAX - 1,
                prior_chunks: &[2],
                tx_chunks: 1,
                candidate: 0,
                slot_index: 0,
                persisted_own: false,
                expected_kept: false,
            },
            SpanKeepCase {
                prev_total_chunks: 4,
                prior_chunks: &[],
                tx_chunks: 1,
                candidate: 0,
                slot_index: overflow_slot,
                persisted_own: false,
                expected_kept: false,
            },
        ];
        for (i, case) in cases.iter().enumerate() {
            let config = Config::new_with_random_peer_id(NodeConfig::testing());
            let chunk_size = config.consensus.chunk_size;
            let (_tmp, db) = open_test_db()?;
            let cached = random_tx(case.tx_chunks * chunk_size, DataLedger::Submit);
            let data_key = testing_commitment(&cached);
            let mut tx_ids = Vec::with_capacity(case.prior_chunks.len() + 1);
            db.update(|wtx| {
                db.update_cache_eyre(|cache_tx| {
                    for &chunks in case.prior_chunks {
                        let prior = random_tx(chunks * chunk_size, DataLedger::Submit);
                        insert_tx_header(wtx, &prior)?;
                        tx_ids.push(prior.id);
                    }
                    database::cache_data_root(cache_tx, &cached, None, &Geometry::TESTING)?;
                    insert_tx_header(wtx, &cached)?;
                    set_included(wtx, &cached.id, 1)
                })
            })??;
            tx_ids.push(cached.id);
            install_migrated_submit_block_with_totals(
                &db,
                case.prev_total_chunks,
                case.prev_total_chunks,
                tx_ids,
            )?;

            let sm_dir = TempDirBuilder::new().build();
            let guard = if case.persisted_own {
                storage_modules_guard_with_durable(
                    sm_dir.path().to_path_buf(),
                    cached.data_root,
                    chunk_size,
                    &[0],
                )?
            } else {
                assigned_module(
                    sm_dir.path().to_path_buf(),
                    DataLedger::Submit,
                    case.slot_index,
                    None,
                )?
            };
            let sm = guard.read()[0].clone();
            let (task, _) = default_task(db, config, guard, ReplicaCustody::all_replicated());
            let start = task
                .block_ledger_walk(DataLedger::Submit, 1)?
                .and_then(|w| w.cursor)
                .expect("start");
            assert_eq!(*start, case.prev_total_chunks);
            let candidate = TxChunkOffset::from(case.candidate);
            let (views_before, visits_before) = (sm.index_view_count(), sm.interval_visit_count());
            let keep = task.assigned_unpersisted_offsets(
                data_key,
                &BTreeSet::from([candidate]),
                &task.storage_modules_guard.read(),
                10,
                &mut PruneSpanCache::default(),
            )?;
            assert_eq!(keep.contains(&candidate), case.expected_kept, "case {i}");
            assert_eq!(
                sm.index_view_count() - views_before,
                0,
                "case {i}: must be point read"
            );
            assert_eq!(
                sm.interval_visit_count() - visits_before,
                0,
                "case {i}: must not walk intervals"
            );
        }
        Ok(())
    }

    fn uncached_span(
        tx_ids: &[H256],
        counts: &HashMap<H256, u64>,
        start: u64,
        tx_id: H256,
    ) -> Option<(u64, u64)> {
        let mut cursor = LedgerChunkOffset::from(start);
        for id in tx_ids {
            let count = *counts.get(id)?;
            if *id == tx_id {
                return (count > 0).then_some((*cursor, count));
            }
            cursor = checked_ledger_offset(cursor, count)?;
        }
        None
    }

    proptest::proptest! {
        #[test]
        fn block_walk_matches_the_uncached_prefix_walk(
            block in proptest::collection::vec(0..8_u8, 0..12),
            chunk_counts in proptest::collection::vec(
                proptest::prop_oneof![
                    proptest::strategy::Just(None),
                    proptest::strategy::Just(Some(0)),
                    (1..4_u64).prop_map(Some),
                    (u64::MAX - 3..=u64::MAX).prop_map(Some),
                ],
                8
            ),
            start in proptest::prop_oneof![0..10_u64, u64::MAX - 8..=u64::MAX],
            lookups in proptest::collection::vec(0..10_u8, 0..20),
        ) {
            let tx_ids: Vec<H256> = block.iter().map(|id| H256::repeat_byte(*id)).collect();
            let counts: HashMap<H256, u64> = chunk_counts
                .iter()
                .zip(0_u8..)
                .filter_map(|(count, id)| count.map(|c| (H256::repeat_byte(id), c)))
                .collect();
            let mut walk = BlockLedgerWalk {
                tx_ids: tx_ids.clone(),
                spans: Vec::new(),
                cursor: Some(LedgerChunkOffset::from(start)),
            };
            let mut reads = 0_usize;
            for lookup in lookups {
                let tx_id = H256::repeat_byte(lookup);
                let span = walk
                    .span_of(tx_id, DataLedger::Submit, |id| {
                        reads += 1;
                        Ok(counts.get(id).copied())
                    })
                    .expect("in-memory counts never fail");
                proptest::prop_assert_eq!(
                    span.map(|s| (*s.start, s.chunk_count)),
                    uncached_span(&tx_ids, &counts, start, tx_id)
                );
            }
            proptest::prop_assert!(reads <= tx_ids.len());
        }
    }

    #[derive(Clone, Copy)]
    enum SlotLabel {
        ForeignData,
        ForeignUnpersisted,
        ClearedData,
        OwnData,
        OtherPlacement,
        OtherSlot,
        RefusedMapping,
    }

    /// Shifted slot onto a partition whose file still says `Data` for another root
    /// (or refused mapping / other placement hole) must keep the cached body.
    #[rstest::rstest]
    #[case::foreign_data(SlotLabel::ForeignData, true, true)]
    #[case::foreign_unpersisted(SlotLabel::ForeignUnpersisted, true, false)]
    #[case::cleared_data(SlotLabel::ClearedData, false, false)]
    #[case::own_data(SlotLabel::OwnData, false, false)]
    #[case::other_placement(SlotLabel::OtherPlacement, true, false)]
    #[case::other_slot(SlotLabel::OtherSlot, false, false)]
    #[case::refused_mapping(SlotLabel::RefusedMapping, true, false)]
    #[tokio::test]
    async fn capacity_prune_keeps_body_when_data_label_names_another_root(
        #[case] label: SlotLabel,
        #[case] expected_survives: bool,
        #[case] check_point_read: bool,
    ) -> eyre::Result<()> {
        const NUM_CHUNKS: u64 = 10;

        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let chunk_size = config.consensus.chunk_size;
        let local_address = config.irys_signer().address();
        let (_tmp, db) = open_test_db()?;
        let tx_header = add_aged_migrated_root(&db, chunk_size, true, None)?;
        let data_key = testing_commitment(&tx_header);
        if matches!(
            label,
            SlotLabel::OwnData | SlotLabel::OtherPlacement | SlotLabel::RefusedMapping
        ) {
            db.update_cache_eyre(|wtx| {
                irys_database::store_signer_chunk_root(
                    wtx,
                    data_key,
                    local_address,
                    TxChunkOffset::from(0_u32),
                    irys_types::generate_signer_chunk_root(
                        &Geometry::TESTING,
                        &[2_u8; 8],
                        local_address,
                    )?,
                )?;
                Ok(())
            })?;
        }
        install_migrated_submit_block_with_totals(
            &db,
            NUM_CHUNKS,
            NUM_CHUNKS + 1,
            vec![tx_header.id],
        )?;

        let module_slot = usize::from(!matches!(label, SlotLabel::OtherSlot));
        let fission = matches!(label, SlotLabel::RefusedMapping).then(|| Fission {
            activation_timestamp: UnixTimestamp::from_secs(0),
            partition_chunks: 4,
            recall_chunks: 1,
            target_ingress_bytes_per_second: 1,
            minimum_partition_ids: 0,
            entropy_packing_iterations: 1,
            activation_difficulty: None,
        });
        let sm_dir = TempDirBuilder::new().build();
        let guard = assigned_module(
            sm_dir.path().to_path_buf(),
            DataLedger::Submit,
            module_slot,
            fission,
        )?;
        let sm = guard.read()[0].clone();
        let p0 = PartitionChunkOffset::from(0_u32);

        match label {
            SlotLabel::ForeignData | SlotLabel::ForeignUnpersisted | SlotLabel::OtherSlot => {
                let ledger_at = if matches!(label, SlotLabel::OtherSlot) {
                    0
                } else {
                    NUM_CHUNKS
                };
                let signer = IrysSigner::random_signer(&sm.config.consensus);
                let old_tx = signer.sign_transaction(signer.create_transaction(
                    vec![4_u8; sm.config.consensus.chunk_size as usize],
                    H256::zero(),
                )?)?;
                index_test_placement(
                    &sm,
                    &old_tx.header,
                    LedgerChunkRange(ii(ledger_at.into(), ledger_at.into())),
                    0,
                )?;
            }
            SlotLabel::ClearedData
            | SlotLabel::OwnData
            | SlotLabel::OtherPlacement
            | SlotLabel::RefusedMapping => {
                let ledger_at = if matches!(label, SlotLabel::OtherPlacement) {
                    NUM_CHUNKS + 2
                } else {
                    NUM_CHUNKS
                };
                index_test_placement(
                    &sm,
                    &tx_header,
                    LedgerChunkRange(ii(ledger_at.into(), ledger_at.into())),
                    0,
                )?;
            }
        }
        if !matches!(label, SlotLabel::ForeignUnpersisted) {
            let offsets: &[u32] = match label {
                SlotLabel::ForeignData => &[0, 2, 4],
                SlotLabel::OtherPlacement => &[2],
                _ => &[0],
            };
            for &off in offsets {
                eyre::ensure!(sm.write_chunk(
                    off.into(),
                    vec![9_u8; sm.config.consensus.chunk_size as usize],
                    ChunkType::Data
                ));
            }
            sm.force_sync_pending_chunks()?;
        }
        if matches!(label, SlotLabel::ClearedData) {
            let (_, sub) = sm.get_submodule_for_offset(p0)?;
            sub.db
                .update(|tx| tx.add_tx_path_hash_to_offset_range(p0, p0, None))?;
        }
        if let Some(params) = fission {
            sm.set_partition_chunks(params.partition_chunks)?;
            sm.finalize_partition_resize(&PartitionResizeState {
                params,
                activation_height: sm.config.consensus.epoch.num_blocks_in_epoch,
                activation_hash: H256::repeat_byte(7),
                sampling_origin: 0,
                preserved_id_floor: 0,
                reference_partition_chunks: 10,
            })?;
            sm.set_partition_chunks(10)?;
            eyre::ensure!(sm.get_storage_module_ledger_offsets().is_err());
        }

        let (views_before, visits_before) = (sm.index_view_count(), sm.interval_visit_count());
        let (task, _) = default_task(db.clone(), config, guard, ReplicaCustody::all_replicated());
        task.prune_durably_migrated_chunk_bodies(10)?;

        assert_eq!(root_survives(&db, data_key)?, expected_survives);
        if check_point_read {
            assert_eq!(sm.index_view_count() - views_before, 0);
            assert_eq!(sm.interval_visit_count() - visits_before, 0);
        }
        Ok(())
    }

    // -------------------------------------------------------------------------
    // 7. Stale durability snapshot race, age cutoff, and capacity threshold
    // -------------------------------------------------------------------------

    #[derive(Clone, Copy)]
    enum PruneMutation {
        Reset,
        NewTransaction,
        NewPlacement,
    }

    #[rstest::rstest]
    #[case::storage_reset(PruneMutation::Reset)]
    #[case::new_transaction(PruneMutation::NewTransaction)]
    #[case::new_placement(PruneMutation::NewPlacement)]
    #[tokio::test]
    async fn keeps_cached_body_when_prune_snapshot_becomes_stale(
        #[case] mutation: PruneMutation,
    ) -> eyre::Result<()> {
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let local_address = config.irys_signer().address();
        let (_tmp, db) = open_test_db()?;
        let tx_header = mock_tx(
            H256::default(),
            DataRoot(H256::random()),
            32,
            DataLedger::Submit,
        );
        let commitment = testing_commitment(&tx_header);
        let bytes = vec![7_u8; 32];

        db.update_eyre(|tx| set_included(tx, &tx_header.id, 1))?;
        db.update_cache_eyre(|wtx| {
            database::cache_data_root(wtx, &tx_header, None, &Geometry::TESTING)?;
            database::cache_chunk(
                wtx,
                &UnpackedChunk {
                    data_root: tx_header.data_root,
                    data_size: 32,
                    data_path: Base64(vec![1]),
                    bytes: Base64(bytes.clone()),
                    tx_offset: TxChunkOffset::from(0_u32),
                },
                &Geometry::TESTING,
            )?;
            irys_database::store_signer_chunk_root(
                wtx,
                commitment,
                local_address,
                TxChunkOffset::from(0_u32),
                irys_types::generate_signer_chunk_root(&Geometry::TESTING, &bytes, local_address)?,
            )?;
            age_cached_chunks(wtx, commitment)
        })?;

        let sm_dir = TempDirBuilder::new().build();
        let guard = storage_modules_guard_with_durable(
            sm_dir.path().to_path_buf(),
            tx_header.data_root,
            32,
            &[0],
        )?;
        let sm = guard.read()[0].clone();
        let (task, _) = default_task(db.clone(), config, guard, ReplicaCustody::all_replicated());

        task.arm_prune_recheck_pause();
        let _release = PauseRelease(&task);
        let worker = task.clone();
        let handle =
            std::thread::spawn(move || worker.prune_durably_migrated_chunk_bodies(u64::MAX));
        eyre::ensure!(task.wait_for_prune_recheck_pause(Duration::from_secs(5)));

        match mutation {
            PruneMutation::Reset => {
                sm.reset()?;
                assert_eq!(
                    sm.get_chunk_type(&PartitionChunkOffset::from(0_u32)),
                    Some(ChunkType::Uninitialized)
                );
            }
            PruneMutation::NewTransaction => {
                let mut new_header = tx_header;
                new_header.id = H256::random();
                db.update_cache_eyre(|tx| {
                    database::cache_data_root(tx, &new_header, None, &Geometry::TESTING)?;
                    Ok(())
                })?;
            }
            PruneMutation::NewPlacement => {
                index_test_placement(&sm, &tx_header, LedgerChunkRange(ii(4.into(), 4.into())), 2)?;
                assert!(!sm.is_data_chunk_persisted_at(PartitionChunkOffset::from(4)));
            }
        }
        task.release_prune_recheck_pause();
        let tally = handle
            .join()
            .map_err(|_| eyre::eyre!("prune worker panicked"))??;
        assert_eq!(tally.deleted_durable, 0);
        assert!(root_survives(&db, commitment)?);
        Ok(())
    }

    /// Guard that releases `prune_pre_commit_pause` on drop so panics never deadlock.
    struct PreCommitPauseRelease<'a>(&'a InnerCacheTask);
    impl Drop for PreCommitPauseRelease<'_> {
        fn drop(&mut self) {
            self.0.release_prune_pre_commit_pause();
        }
    }

    #[derive(Clone, Copy)]
    enum PreCommitInvalidation {
        Reset,
        Rollback,
        LeaveSlot,
        CrcMismatch,
    }

    fn seed_single_durable_prune_fixture() -> eyre::Result<(
        irys_testing_utils::utils::tempfile::TempDir,
        irys_testing_utils::utils::tempfile::TempDir,
        DatabaseProvider,
        DataTransactionHeader,
        DataCommitment,
        Arc<StorageModule>,
        InnerCacheTask,
    )> {
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let local_address = config.irys_signer().address();
        let (db_tmp, db) = open_test_db()?;
        let tx_header = mock_tx(
            H256::default(),
            DataRoot(H256::random()),
            32,
            DataLedger::Submit,
        );
        let commitment = testing_commitment(&tx_header);
        let bytes = vec![7_u8; 32];

        db.update_eyre(|tx| set_included(tx, &tx_header.id, 1))?;
        db.update_cache_eyre(|wtx| {
            database::cache_data_root(wtx, &tx_header, None, &Geometry::TESTING)?;
            database::cache_chunk(
                wtx,
                &UnpackedChunk {
                    data_root: tx_header.data_root,
                    data_size: 32,
                    data_path: Base64(vec![1]),
                    bytes: Base64(bytes.clone()),
                    tx_offset: TxChunkOffset::from(0_u32),
                },
                &Geometry::TESTING,
            )?;
            irys_database::store_signer_chunk_root(
                wtx,
                commitment,
                local_address,
                TxChunkOffset::from(0_u32),
                irys_types::generate_signer_chunk_root(&Geometry::TESTING, &bytes, local_address)?,
            )?;
            age_cached_chunks(wtx, commitment)
        })?;

        let sm_dir = TempDirBuilder::new().build();
        let guard = storage_modules_guard_with_durable(
            sm_dir.path().to_path_buf(),
            tx_header.data_root,
            32,
            &[0],
        )?;
        let sm = guard.read()[0].clone();
        let (task, _) = default_task(db.clone(), config, guard, ReplicaCustody::all_replicated());
        Ok((db_tmp, sm_dir, db, tx_header, commitment, sm, task))
    }

    #[rstest::rstest]
    #[case::storage_reset(PreCommitInvalidation::Reset)]
    #[case::rollback(PreCommitInvalidation::Rollback)]
    #[case::leave_slot(PreCommitInvalidation::LeaveSlot)]
    #[case::crc_mismatch(PreCommitInvalidation::CrcMismatch)]
    #[tokio::test]
    async fn aborts_commit_when_invalidation_races_after_in_txn_recheck(
        #[case] kind: PreCommitInvalidation,
    ) -> eyre::Result<()> {
        let (_db_tmp, _sm_dir, db, _tx_header, commitment, sm, task) =
            seed_single_durable_prune_fixture()?;

        let epoch_before = sm.durability_invalidation_epoch();
        task.arm_prune_pre_commit_pause();
        let _release = PreCommitPauseRelease(&task);
        let worker = task.clone();
        let prune_handle =
            std::thread::spawn(move || worker.prune_durably_migrated_chunk_bodies(u64::MAX));
        eyre::ensure!(task.wait_for_prune_pre_commit_pause(Duration::from_secs(5)));

        // Start a real durability invalidation while the prune holds the shared
        // durability gate after its in-txn recheck + delete staging and before commit.
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let sm_race = Arc::clone(&sm);
        let race_handle = std::thread::spawn(move || -> eyre::Result<()> {
            let res = match kind {
                PreCommitInvalidation::Reset => sm_race.reset().map(|_| ()),
                PreCommitInvalidation::Rollback => sm_race.rollback_unassigned_range(
                    PartitionChunkOffset::from(0_u32),
                    PartitionChunkOffset::from(0_u32),
                    &[commitment],
                ),
                PreCommitInvalidation::LeaveSlot => {
                    let mut capacity = sm_race
                        .partition_assignment()
                        .ok_or_else(|| eyre::eyre!("expected assigned module"))?;
                    capacity.ledger_id = None;
                    capacity.slot_index = None;
                    sm_race
                        .hold(
                            irys_domain::drive_verdict::DriveAction::LeaveSlot(capacity),
                            2,
                            false,
                        )
                        .map(|_| ())
                        .map_err(|fault| eyre::eyre!("{fault}"))
                }
                PreCommitInvalidation::CrcMismatch => sm_race
                    .note_crc_mismatch_for_test(PartitionChunkOffset::from(0_u32), ChunkType::Data),
            };
            let _ = done_tx.send(());
            res
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        while sm.durability_invalidation_epoch() == epoch_before {
            eyre::ensure!(
                Instant::now() < deadline,
                "invalidation thread did not bump durability_invalidation_epoch"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        // The wipe must remain blocked on `durability_gate.write()` while the
        // prune still holds `durability_gate.read()`.
        eyre::ensure!(
            done_rx.try_recv().is_err(),
            "invalidation completed concurrently while prune held shared durability gate"
        );

        task.release_prune_pre_commit_pause();
        let tally = prune_handle
            .join()
            .map_err(|_| eyre::eyre!("prune worker panicked"))??;
        race_handle
            .join()
            .map_err(|_| eyre::eyre!("invalidation thread panicked"))??;

        assert_eq!(tally.deleted_durable, 0);
        assert_eq!(tally.not_durable, 1);
        assert_eq!(
            sm.get_chunk_type(&PartitionChunkOffset::from(0_u32)),
            Some(ChunkType::Uninitialized)
        );
        assert!(root_survives(&db, commitment)?);
        Ok(())
    }

    #[tokio::test]
    async fn aborts_commit_when_new_placement_races_after_in_txn_recheck() -> eyre::Result<()> {
        let (_db_tmp, _sm_dir, db, tx_header, commitment, sm, task) =
            seed_single_durable_prune_fixture()?;

        task.arm_prune_pre_commit_pause();
        let _release = PreCommitPauseRelease(&task);
        let worker = task.clone();
        let prune_handle =
            std::thread::spawn(move || worker.prune_durably_migrated_chunk_bodies(u64::MAX));
        eyre::ensure!(task.wait_for_prune_pre_commit_pause(Duration::from_secs(5)));

        index_test_placement(&sm, &tx_header, LedgerChunkRange(ii(4.into(), 4.into())), 2)?;
        assert!(!sm.is_data_chunk_persisted_at(PartitionChunkOffset::from(4_u32)));

        task.release_prune_pre_commit_pause();
        let tally = prune_handle
            .join()
            .map_err(|_| eyre::eyre!("prune worker panicked"))??;

        assert_eq!(tally.deleted_durable, 0);
        assert_eq!(tally.not_durable, 1);
        assert!(root_survives(&db, commitment)?);
        Ok(())
    }

    #[tokio::test]
    async fn defers_durable_prune_without_blocking_when_durability_gate_write_held()
    -> eyre::Result<()> {
        let (_db_tmp, _sm_dir, db, _tx_header, commitment, sm, task) =
            seed_single_durable_prune_fixture()?;

        let wipe_guard = sm.lock_durability_exclusive_for_test();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(task.prune_durably_migrated_chunk_bodies(u64::MAX));
        });
        let tally = rx.recv_timeout(Duration::from_secs(5)).map_err(|_| {
            eyre::eyre!("prune blocked instead of deferring on held durability gate")
        })??;
        drop(wipe_guard);

        assert_eq!(tally.deleted_durable, 0);
        assert_eq!(tally.not_durable, 1);
        assert!(root_survives(&db, commitment)?);
        Ok(())
    }

    #[tokio::test]
    async fn prunes_chunks_by_age_cutoff_and_capacity_threshold() -> eyre::Result<()> {
        initialize_tracing();
        // 1. Controlled timestamp cutoff: 0s pruned, 10s kept at cutoff 5s.
        {
            let (_tmp, db) = open_test_db()?;
            let tx_old = random_tx(64, DataLedger::Submit);
            let tx_new = random_tx(64, DataLedger::Submit);
            let (c_old, c_new) = (testing_commitment(&tx_old), testing_commitment(&tx_new));
            let address = IrysAddress::random();

            db.update_cache_eyre(|wtx| {
                for (tx, ts, byte) in [(&tx_old, 0_u64, 10_u8), (&tx_new, 10, 11)] {
                    database::cache_data_root(wtx, tx, None, &Geometry::TESTING)?;
                    let c = testing_commitment(tx);
                    let chunk = UnpackedChunk {
                        data_root: tx.data_root,
                        data_size: 64,
                        data_path: Base64(vec![]),
                        bytes: Base64(vec![byte; 8]),
                        tx_offset: TxChunkOffset::from(0_u32),
                    };
                    let key = irys_types::data_tree::chunk_key(c, chunk.tx_offset);
                    wtx.put::<CachedChunksIndex>(
                        c,
                        CachedChunkIndexEntry {
                            index: chunk.tx_offset,
                            meta: CachedChunkIndexMetadata {
                                chunk_key: key,
                                chunk_path_hash: chunk.chunk_path_hash(),
                                updated_at: UnixTimestamp::from_secs(ts),
                            },
                        },
                    )?;
                    wtx.put::<CachedChunks>(
                        key,
                        CachedChunk {
                            chunk: Some(chunk.bytes.clone()),
                            data_path: chunk.data_path,
                            data_commitment: c,
                            tx_offset: chunk.tx_offset,
                        },
                    )?;
                    if ts == 0 {
                        irys_database::store_signer_chunk_root(
                            wtx,
                            c,
                            address,
                            chunk.tx_offset,
                            irys_types::generate_signer_chunk_root(
                                &Geometry::TESTING,
                                &chunk.bytes.0,
                                address,
                            )?,
                        )?;
                    }
                }
                Ok(())
            })?;
            db.update_cache_eyre(|wtx| {
                let pruned = irys_database::delete_reclaimable_cached_chunks_older_than(
                    wtx,
                    c_old,
                    address,
                    &BTreeSet::from([TxChunkOffset::from(0)]),
                    UnixTimestamp::from_secs(5),
                )?;
                eyre::ensure!(pruned >= 1);
                Ok(())
            })?;
            assert!(!root_survives(&db, c_old)?);
            assert_eq!(cached_offsets(&db, c_new)?, vec![0]);
        }

        // 2. Capacity threshold (80%): 64B cache vs 96B max stays; vs 64B max prunes durable chunks.
        {
            let mut node_config = NodeConfig::testing();
            node_config.cache.max_cache_size_bytes = 96;
            let config_below = Config::new_with_random_peer_id(node_config.clone());
            let signer = config_below.irys_signer().address();
            let (_tmp, db) = open_test_db()?;
            let tx_header = random_tx(64, DataLedger::Submit);
            let commitment = testing_commitment(&tx_header);

            db.update_eyre(|tx| set_included(tx, &tx_header.id, 1))?;
            db.update_cache_eyre(|wtx| {
                database::cache_data_root(wtx, &tx_header, None, &Geometry::TESTING)?;
                cache_unpacked_chunks(wtx, tx_header.data_root, 64, 2, 7, &Geometry::TESTING)?;
                for off in 0..2 {
                    database::store_signer_chunk_root(
                        wtx,
                        commitment,
                        signer,
                        TxChunkOffset::from(off),
                        irys_types::generate_signer_chunk_root(
                            &Geometry::TESTING,
                            &[7_u8; 8],
                            signer,
                        )?,
                    )?;
                }
                age_cached_chunks(wtx, commitment)
            })?;

            let (task_below, _) = default_task(
                db.clone(),
                config_below,
                test_storage_modules_guard(),
                ReplicaCustody::all_replicated(),
            );
            task_below.prune_cache(1)?;
            assert_eq!(cached_offsets(&db, commitment)?, vec![0, 1]);

            let sm_dir = TempDirBuilder::new().build();
            node_config.cache.max_cache_size_bytes = 64;
            let config_above = Config::new_with_random_peer_id(node_config);
            let (task_above, _) = default_task(
                db.clone(),
                config_above,
                storage_modules_guard_with_durable(
                    sm_dir.path().to_path_buf(),
                    tx_header.data_root,
                    64,
                    &[0, 1],
                )?,
                ReplicaCustody::all_replicated(),
            );
            task_above.prune_cache(1)?;
            assert!(!root_survives(&db, commitment)?);
        }
        Ok(())
    }

    // -------------------------------------------------------------------------
    // 8. Ingress proof pruning (distinct signers, rotation, error isolation, capacity matrix)
    // -------------------------------------------------------------------------

    #[rstest::rstest]
    #[case::two_valid_one_expired(2, 1)]
    #[case::one_valid_two_expired(1, 2)]
    #[tokio::test]
    async fn prune_ingress_proofs_deletes_only_expired_signers(
        #[case] valid_count: usize,
        #[case] expired_count: usize,
    ) -> eyre::Result<()> {
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let (_tmp, db) = open_test_db()?;
        let data_root = DataRoot(H256::random());
        let txid = H256::random();
        let tx_header = mock_tx(txid, data_root, 64, DataLedger::Submit);
        let commitment = testing_commitment(&tx_header);

        let mut genesis = new_mock_signed_header();
        genesis.height = 0;
        genesis.previous_block_hash = H256::zero();
        genesis.cumulative_diff = 0.into();
        genesis.test_sign();
        let valid_addrs: Vec<_> = (0..valid_count).map(|_| IrysAddress::random()).collect();
        let expired_addrs: Vec<_> = (0..expired_count).map(|_| IrysAddress::random()).collect();

        db.update(|wtx| {
            db.update_cache_eyre(|cache_tx| {
                cache_tx.put::<CachedDataRoots>(
                    commitment,
                    CachedDataRoot {
                        data_size: 64,
                        txid_set: vec![txid],
                        block_set: vec![],
                        expiry_height: None,
                        cached_at: UnixTimestamp::now()?,
                        data_root,
                    },
                )?;
                insert_tx_header(wtx, &tx_header)?;
                let put_proof = |addr, anchor| -> eyre::Result<()> {
                    let mut p = test_ingress_proof(data_root, 64);
                    p.tx_id = txid;
                    p.anchor = anchor;
                    store_test_ingress_proof(cache_tx, &p, addr, &Geometry::TESTING)?;
                    Ok(())
                };
                for &addr in &valid_addrs {
                    put_proof(addr, genesis.block_hash)?;
                }
                for &addr in &expired_addrs {
                    put_proof(addr, H256::random())?;
                }
                Ok(())
            })
        })??;

        let tree = BlockTree::new(&genesis, config.consensus.clone());
        let (task, _, _) = build_task_with_broadcasts(
            db.clone(),
            config,
            tree,
            BlockIndex::new_for_testing(db.clone()),
            test_storage_modules_guard(),
            ReplicaCustody::all_replicated(),
        );
        task.prune_ingress_proofs()?;

        db.view_cache_eyre(|rtx| {
            let remaining = irys_database::ingress_proofs_by_tx(rtx, txid)?;
            assert_eq!(remaining.len(), valid_count);
            for &addr in &valid_addrs {
                assert!(!irys_database::ingress_proofs_by_tx_signer(rtx, txid, addr)?.is_empty());
            }
            for &addr in &expired_addrs {
                assert!(irys_database::ingress_proofs_by_tx_signer(rtx, txid, addr)?.is_empty());
            }
            Ok(())
        })?;
        Ok(())
    }

    #[tokio::test]
    async fn prune_ingress_proofs_rotates_seek_key_and_isolates_lookup_errors() -> eyre::Result<()>
    {
        // 1. Seeking high key with budget 1 deletes high and leaves low untouched.
        {
            let config = Config::new_with_random_peer_id(NodeConfig::testing());
            let (_tmp, db) = open_test_db()?;
            let mut roots = [
                DataRoot(H256::from([0x01; 32])),
                DataRoot(H256::from([0xFE; 32])),
            ]
            .map(|r| (compute_commitment(&Geometry::TESTING, r, 64), r));
            roots.sort_by_key(|(c, _)| *c);
            let [(low, _), (high, _)] = roots;

            db.update(|wtx| {
                db.update_cache_eyre(|cache_tx| {
                    for (c, r) in roots {
                        let tx_header = mock_tx(c.0, r, 64, DataLedger::Submit);
                        cache_tx.put::<CachedDataRoots>(
                            c,
                            CachedDataRoot {
                                data_size: 64,
                                txid_set: vec![c.0],
                                block_set: vec![],
                                expiry_height: None,
                                cached_at: UnixTimestamp::now()?,
                                data_root: r,
                            },
                        )?;
                        insert_tx_header(wtx, &tx_header)?;
                        let mut proof = test_ingress_proof(r, 64);
                        proof.tx_id = c.0;
                        proof.anchor = H256::random();
                        store_test_ingress_proof(
                            cache_tx,
                            &proof,
                            IrysAddress::random(),
                            &Geometry::TESTING,
                        )?;
                    }
                    Ok(())
                })
            })??;

            let (task, _) = default_task(
                db.clone(),
                config,
                test_storage_modules_guard(),
                ReplicaCustody::all_replicated(),
            );
            task.prune_ingress_proofs_deletion_only(high.0, 1)?;
            db.view_cache_eyre(|rtx| {
                assert_eq!(irys_database::ingress_proofs_by_tx(rtx, low.0)?.len(), 1);
                assert_eq!(irys_database::ingress_proofs_by_tx(rtx, high.0)?.len(), 0);
                Ok(())
            })?;
        }

        // 2. Cached-root lookup error keeps the failing root's proofs while pruning others.
        {
            let fixture = proof_fixture(AtCapacityCase::default())?;
            let geometry = fixture.task.config.data_tree_geometry();
            let failing_commitment = fixture.db.view_cache_eyre(|tx| {
                irys_database::ingress_proofs_by_tx(tx, H256::zero())?[0]
                    .1
                    .proof
                    .data_commitment(&geometry)
            })?;
            let deletable_tx = H256::repeat_byte(0x61);
            fixture.db.update_cache_eyre(|tx| {
                let mut proof = test_ingress_proof(DataRoot(H256::random()), 64);
                proof.tx_id = deletable_tx;
                proof.anchor = H256::random();
                let commitment = proof.data_commitment(&geometry)?;
                tx.put::<CachedDataRoots>(
                    commitment,
                    CachedDataRoot {
                        data_size: 64,
                        txid_set: vec![deletable_tx],
                        block_set: vec![],
                        expiry_height: None,
                        cached_at: UnixTimestamp::now()?,
                        data_root: proof.data_root,
                    },
                )?;
                store_test_ingress_proof(tx, &proof, IrysAddress::random(), &geometry)?;
                Ok(())
            })?;

            fixture
                .task
                .prune_ingress_proofs_deletion_only_with_cdr_lookup(
                    H256::zero(),
                    MAX_PROOF_CHECKS_PER_RUN,
                    |tx, commitment| {
                        if commitment == failing_commitment {
                            eyre::bail!("injected cached-root lookup failure");
                        }
                        Ok(tx.get::<CachedDataRoots>(commitment)?)
                    },
                )?;
            fixture.db.view_cache_eyre(|tx| {
                assert_eq!(
                    irys_database::ingress_proofs_by_tx(tx, H256::zero())?.len(),
                    2
                );
                assert!(irys_database::ingress_proofs_by_tx(tx, deletable_tx)?.is_empty());
                Ok(())
            })?;
        }
        Ok(())
    }

    #[derive(Clone, Copy, Debug)]
    struct StoredCopy {
        ledger: DataLedger,
        placement_size: u64,
        offsets: &'static [u32],
    }

    impl StoredCopy {
        const FULL_SUBMIT: Self = Self {
            ledger: DataLedger::Submit,
            placement_size: 64,
            offsets: &[0, 1],
        };
    }

    #[derive(Clone, Copy, Debug, Default)]
    enum AuthorProofAnchor {
        #[default]
        Unknown,
        ForkBlock,
        CanonicalGenesis,
    }

    #[derive(Clone, Copy, Debug, Default)]
    struct AtCapacityCase {
        module: Option<StoredCopy>,
        promoted: bool,
        canonical_promotion: bool,
        remote_author: bool,
        expire_submit_slot_0: bool,
        unstaked: bool,
        missing_leaf: bool,
        cached_body: bool,
        author_anchor: AuthorProofAnchor,
        under_capacity: bool,
        canonical_submit_start: Option<u64>,
        configured_assigned_copies: u8,
    }

    struct ProofFixture {
        task: InnerCacheTask,
        db: DatabaseProvider,
        author_addr: IrysAddress,
        author_anchor: H256,
        sibling_addr: IrysAddress,
        _db_dir: irys_testing_utils::utils::tempfile::TempDir,
        _sm_dir: irys_testing_utils::utils::tempfile::TempDir,
    }

    fn proof_fixture(case: AtCapacityCase) -> eyre::Result<ProofFixture> {
        let mut node_config = NodeConfig::testing();
        let consensus = node_config.consensus.get_mut();
        consensus.chunk_size = 32;
        consensus.num_chunks_in_partition = 10;
        consensus.num_chunks_in_recall_range = 2;
        consensus.block_tree_depth = 1;
        consensus.mempool.tx_anchor_expiry_depth = 1;
        consensus
            .hardforks
            .frontier
            .number_of_ingress_proofs_from_assignees = case.configured_assigned_copies;
        if !case.under_capacity {
            node_config.cache.max_cache_size_bytes = 0;
        }
        let config = Config::new_with_random_peer_id(node_config);
        let (_db_dir, db) = open_test_db()?;

        let data_size: u64 = 64;
        let chunk_count = config.data_tree_geometry().chunk_count(data_size)?;
        let data_root = DataRoot(H256::random());
        let data_commitment = compute_commitment(&Geometry::TESTING, data_root, data_size);
        let txid = H256::zero();
        let local_addr = config.irys_signer().address();
        let author_addr = if case.remote_author {
            IrysAddress::random()
        } else {
            local_addr
        };
        let sibling_addr = IrysAddress::random();

        let mut genesis = new_mock_signed_header();
        if let Some(start) = case.canonical_submit_start {
            genesis.data_ledgers[DataLedger::Submit].total_chunks = start;
            genesis.test_sign();
        }
        let valid_anchor = genesis.block_hash;
        let make_child = |diff: u64| {
            let mut h = new_mock_signed_header();
            h.height = genesis.height + 1;
            h.previous_block_hash = genesis.block_hash;
            h.cumulative_diff = genesis.cumulative_diff + U256::from(diff);
            h.test_sign();
            h
        };
        let fork_block = make_child(1);
        let mut tip_block = make_child(2);
        if let Some(start) = case.canonical_submit_start {
            tip_block.data_ledgers[DataLedger::Submit].tx_ids = H256List(vec![txid]);
            tip_block.data_ledgers[DataLedger::Submit].total_chunks =
                start + u64::from(chunk_count);
        }
        if case.canonical_promotion {
            tip_block.data_ledgers[DataLedger::Publish].tx_ids = H256List(vec![txid]);
            tip_block.data_ledgers[DataLedger::Publish].total_chunks = u64::from(chunk_count);
        }
        if case.canonical_submit_start.is_some() || case.canonical_promotion {
            tip_block.test_sign();
        }
        let author_anchor = match case.author_anchor {
            AuthorProofAnchor::Unknown => H256::random(),
            AuthorProofAnchor::ForkBlock => fork_block.block_hash,
            AuthorProofAnchor::CanonicalGenesis => valid_anchor,
        };

        db.update(|wtx| {
            db.update_cache_eyre(|cache_tx| {
                cache_tx.put::<CachedDataRoots>(
                    data_commitment,
                    CachedDataRoot {
                        data_size,
                        txid_set: vec![txid],
                        block_set: vec![valid_anchor],
                        expiry_height: None,
                        cached_at: UnixTimestamp::now()?,
                        data_root,
                    },
                )?;
                let tx_header = mock_tx(txid, data_root, data_size, DataLedger::Submit);
                insert_tx_header(wtx, &tx_header)?;
                if case.promoted {
                    set_included(wtx, &txid, 1)?;
                    set_promoted(wtx, &txid, 2)?;
                }
                for (anchor, addr) in [(author_anchor, author_addr), (valid_anchor, sibling_addr)] {
                    let mut p = test_ingress_proof(data_root, data_size);
                    p.anchor = anchor;
                    store_test_ingress_proof(cache_tx, &p, addr, &Geometry::TESTING)?;
                }
                let leaf_count = if case.missing_leaf { 1 } else { chunk_count };
                for offset in 0..leaf_count {
                    let (start, end) = irys_types::expected_chunk_byte_range(
                        TxChunkOffset::from(offset),
                        data_size,
                        config.consensus.chunk_size,
                    )?;
                    let chunk = vec![9_u8; usize::try_from(end - start)?];
                    irys_database::store_signer_chunk_root(
                        cache_tx,
                        data_commitment,
                        local_addr,
                        TxChunkOffset::from(offset),
                        irys_types::generate_signer_chunk_root(
                            &Geometry::TESTING,
                            &chunk,
                            local_addr,
                        )?,
                    )?;
                }
                if case.cached_body {
                    cache_unpacked_chunks(
                        cache_tx,
                        data_root,
                        data_size,
                        1,
                        7,
                        &Geometry::TESTING,
                    )?;
                }
                Ok(())
            })
        })??;

        let mut snapshot = if case.expire_submit_slot_0 {
            expired_submit_slot0_snapshot(config.consensus.num_chunks_in_partition)
        } else {
            let mut s = EpochSnapshot::default();
            s.ledgers[DataLedger::Submit].allocate_slots(1, 0);
            s
        };
        if !case.unstaked {
            snapshot.commitment_state.stake_commitments.insert(
                local_addr,
                irys_domain::StakeEntry {
                    id: H256::random(),
                    commitment_status: irys_types::CommitmentStatus::Active,
                    signer: local_addr,
                    amount: U256::from(10_000_u64),
                    reward_address: local_addr,
                },
            );
        }
        if let Some(submit_start) = case.canonical_submit_start {
            for slot_range in crate::ingress_proof_coverage::touched_slot_ranges(
                submit_start,
                chunk_count,
                snapshot.partition_chunks(),
            ) {
                let assignment = PartitionAssignment {
                    partition_hash: H256::random(),
                    miner_address: local_addr,
                    ledger_id: Some(DataLedger::Submit.into()),
                    slot_index: Some(usize::try_from(slot_range.slot_index)?),
                    packing: PartitionPacking::legacy(&ConsensusConfig::testing()),
                };
                snapshot
                    .partition_assignments
                    .data_partitions
                    .insert(assignment.partition_hash, assignment);
            }
        }
        let snapshot = Arc::new(snapshot);
        let mut tree = BlockTree::new(&genesis, config.consensus.clone());
        tree.blocks
            .get_mut(&genesis.block_hash)
            .expect("genesis")
            .epoch_snapshot = Arc::clone(&snapshot);
        push_block_to_tree(
            &mut tree,
            &fork_block,
            Arc::clone(&snapshot),
            ChainState::Validated(irys_domain::BlockState::ValidBlock),
            false,
        )?;
        push_block_to_tree(
            &mut tree,
            &tip_block,
            Arc::clone(&snapshot),
            ChainState::Onchain,
            true,
        )?;

        let _sm_dir = TempDirBuilder::new().build();
        let storage_modules_guard = match case.module {
            Some(copy) => storage_modules_guard_with_durable_on(
                _sm_dir.path().to_path_buf(),
                data_root,
                copy.placement_size,
                copy.offsets,
                copy.ledger,
            )?,
            None => test_storage_modules_guard(),
        };
        let (task, _, _) = build_task_with_broadcasts(
            db.clone(),
            config,
            tree,
            BlockIndex::new_for_testing(db.clone()),
            storage_modules_guard,
            ReplicaCustody::all_replicated(),
        );
        Ok(ProofFixture {
            task,
            db,
            author_addr,
            author_anchor,
            sibling_addr,
            _db_dir,
            _sm_dir,
        })
    }

    /// Covers every expired-proof retention/deletion condition (at capacity & below capacity,
    /// live Submit module backing, missing leaf, cached body, promotion, remote author, expired slot).
    #[rstest::rstest]
    #[case::at_cap_default_deletes(AtCapacityCase::default(), false)]
    #[case::at_cap_unplaced_with_cached_body_deletes(AtCapacityCase { cached_body: true, ..Default::default() }, false)]
    #[case::below_cap_promoted_deletes(AtCapacityCase { under_capacity: true, promoted: true, canonical_promotion: true, canonical_submit_start: Some(0), ..Default::default() }, false)]
    #[case::below_cap_unplaced_deletes(AtCapacityCase { under_capacity: true, ..Default::default() }, false)]
    #[case::below_cap_live_submit_keeps(AtCapacityCase { under_capacity: true, canonical_submit_start: Some(0), ..Default::default() }, true)]
    #[case::at_cap_stored_submit_copy_keeps(AtCapacityCase { module: Some(StoredCopy::FULL_SUBMIT), canonical_submit_start: Some(0), configured_assigned_copies: 1, ..Default::default() }, true)]
    #[case::at_cap_stored_submit_missing_leaf_keeps(AtCapacityCase { module: Some(StoredCopy::FULL_SUBMIT), canonical_submit_start: Some(0), configured_assigned_copies: 1, missing_leaf: true, ..Default::default() }, true)]
    #[case::at_cap_other_ledger_deletes(AtCapacityCase { module: Some(StoredCopy { ledger: DataLedger::OneYear, ..StoredCopy::FULL_SUBMIT }), canonical_submit_start: Some(0), configured_assigned_copies: 1, ..Default::default() }, false)]
    #[case::at_cap_partial_placement_deletes(AtCapacityCase { module: Some(StoredCopy { offsets: &[0], ..StoredCopy::FULL_SUBMIT }), canonical_submit_start: Some(0), configured_assigned_copies: 1, ..Default::default() }, false)]
    #[case::at_cap_every_tx_promoted_deletes(AtCapacityCase { module: Some(StoredCopy::FULL_SUBMIT), promoted: true, canonical_promotion: true, canonical_submit_start: Some(0), ..Default::default() }, false)]
    #[case::at_cap_remote_author_deletes(AtCapacityCase { module: Some(StoredCopy::FULL_SUBMIT), remote_author: true, canonical_submit_start: Some(0), ..Default::default() }, false)]
    #[case::at_cap_submit_slot_expired_deletes(AtCapacityCase { module: Some(StoredCopy::FULL_SUBMIT), expire_submit_slot_0: true, canonical_submit_start: Some(0), ..Default::default() }, false)]
    #[tokio::test]
    async fn prune_ingress_proofs_expired_retention_matrix(
        #[case] case: AtCapacityCase,
        #[case] author_survives: bool,
    ) -> eyre::Result<()> {
        let fixture = proof_fixture(case)?;
        fixture.task.prune_ingress_proofs()?;
        let rows = fixture
            .db
            .view_cache_eyre(|rtx| irys_database::ingress_proofs_by_tx(rtx, H256::zero()))?;
        let author_anchor = rows
            .iter()
            .find(|(_, p)| p.address == fixture.author_addr)
            .map(|(_, p)| p.proof.anchor);
        let mut remaining: Vec<_> = rows.into_iter().map(|(_, p)| p.address).collect();
        remaining.sort();

        let mut expected = vec![fixture.sibling_addr];
        if author_survives {
            expected.push(fixture.author_addr);
            expected.sort();
            assert_eq!(author_anchor, Some(fixture.author_anchor));
        }
        assert_eq!(remaining, expected);
        Ok(())
    }

    /// Live fork proofs and unexpired canonical proofs are never deleted or reanchored.
    #[rstest::rstest]
    #[case::fork_at_cap_no_module(AtCapacityCase { author_anchor: AuthorProofAnchor::ForkBlock, ..Default::default() })]
    #[case::fork_with_stored_submit(AtCapacityCase { author_anchor: AuthorProofAnchor::ForkBlock, module: Some(StoredCopy::FULL_SUBMIT), canonical_submit_start: Some(0), configured_assigned_copies: 1, ..Default::default() })]
    #[case::fork_unstaked_with_stored_submit(AtCapacityCase { author_anchor: AuthorProofAnchor::ForkBlock, module: Some(StoredCopy::FULL_SUBMIT), canonical_submit_start: Some(0), configured_assigned_copies: 1, unstaked: true, ..Default::default() })]
    #[case::fork_remote_author(AtCapacityCase { author_anchor: AuthorProofAnchor::ForkBlock, remote_author: true, ..Default::default() })]
    #[case::fork_every_tx_promoted(AtCapacityCase { author_anchor: AuthorProofAnchor::ForkBlock, promoted: true, ..Default::default() })]
    #[case::canonical_genesis_local(AtCapacityCase { author_anchor: AuthorProofAnchor::CanonicalGenesis, ..Default::default() })]
    #[tokio::test]
    async fn prune_ingress_proofs_leaves_unexpired_and_fork_proofs_unchanged(
        #[case] case: AtCapacityCase,
        #[values(false, true)] under_capacity: bool,
    ) -> eyre::Result<()> {
        let fixture = proof_fixture(AtCapacityCase {
            under_capacity,
            ..case
        })?;
        fixture.task.prune_ingress_proofs()?;
        let rows = fixture
            .db
            .view_cache_eyre(|rtx| irys_database::ingress_proofs_by_tx(rtx, H256::zero()))?;
        let author_anchor = rows
            .iter()
            .find(|(_, p)| p.address == fixture.author_addr)
            .map(|(_, p)| p.proof.anchor);
        let mut remaining: Vec<_> = rows.into_iter().map(|(_, p)| p.address).collect();
        remaining.sort();
        let mut expected = vec![fixture.author_addr, fixture.sibling_addr];
        expected.sort();
        assert_eq!(remaining, expected);
        assert_eq!(author_anchor, Some(fixture.author_anchor));
        Ok(())
    }

    // -------------------------------------------------------------------------
    // 9. HARDEN-2 / RISK-3 / P1-1 / P1-2 / P1-3 / Blocker-2 regressions
    // -------------------------------------------------------------------------

    /// Epoch prune height is capped at `migrated_tip` so unmigrated term-ledger roots survive.
    #[test]
    fn epoch_prune_keeps_unmigrated_root_above_migrated_tip() -> eyre::Result<()> {
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let (_tmp, db) = open_test_db()?;
        let chain = build_canonical_chain(
            &db,
            &config,
            4,
            Some(1),
            true,
            Arc::new(EpochSnapshot::default()),
            |_, _| {},
        )?;
        let (kept, evicted) = (
            DataCommitment(H256::random()),
            DataCommitment(H256::random()),
        );
        db.update_cache_eyre(|wtx| {
            for (c, expiry) in [(kept, 2), (evicted, 0)] {
                wtx.put::<CachedDataRoots>(
                    c,
                    CachedDataRoot {
                        data_size: 64,
                        txid_set: vec![H256::random()],
                        block_set: vec![],
                        expiry_height: Some(expiry),
                        cached_at: UnixTimestamp::now()?,
                        data_root: Default::default(),
                    },
                )?;
            }
            Ok(())
        })?;

        let (task, _, _) = build_task_with_broadcasts(
            db.clone(),
            config,
            chain.tree,
            chain.index,
            test_storage_modules_guard(),
            ReplicaCustody::all_replicated(),
        );
        task.on_epoch_processed(Arc::new(EpochSnapshot::default()))?;
        assert!(has_cdr(&db, kept)?);
        assert!(!has_cdr(&db, evicted)?);
        Ok(())
    }

    /// Regression (RISK-3 HIGH-1): a Publish-targeted tx included on Submit in an
    /// expiring slot and promoted in an unmigrated canonical block retains its CDR
    /// and cached chunks across ingress-proof pruning, epoch processing, and capacity
    /// pruning until the promoting block migrates.
    #[tokio::test]
    async fn epoch_and_capacity_prune_keep_unmigrated_publish_promotion_when_submit_slot_expires()
    -> eyre::Result<()> {
        let mut node_config = NodeConfig::testing();
        node_config
            .consensus
            .get_mut()
            .mempool
            .ingress_proof_anchor_expiry_depth = 1;
        let config = Config::new_with_random_peer_id(node_config);
        let chunk_size = config.consensus.chunk_size;
        let local_addr = config.irys_signer().address();
        let geometry = config.data_tree_geometry();
        let (_tmp, db) = open_test_db()?;

        let promoted_tx = random_tx(chunk_size, DataLedger::Publish);
        let expired_tx = random_tx(chunk_size, DataLedger::Publish);
        let promoted_c = promoted_tx.data_commitment(&geometry);
        let expired_c = expired_tx.data_commitment(&geometry);

        db.update(|wtx| {
            for tx in [&promoted_tx, &expired_tx] {
                insert_tx_header(wtx, tx)?;
                set_included(wtx, &tx.id, 1)?;
            }
            eyre::Ok(())
        })??;

        let epoch_snapshot = Arc::new(expired_submit_slot0_snapshot(
            config.consensus.num_chunks_in_partition,
        ));
        let chain = build_canonical_chain(
            &db,
            &config,
            4,
            Some(2),
            true,
            Arc::clone(&epoch_snapshot),
            |h, header| {
                if h >= 1 {
                    header.data_ledgers[DataLedger::Submit].total_chunks = 2;
                }
                if h == 1 {
                    header.data_ledgers[DataLedger::Submit].tx_ids =
                        H256List(vec![promoted_tx.id, expired_tx.id]);
                }
                if h == 3 {
                    header.data_ledgers[DataLedger::Publish].tx_ids =
                        H256List(vec![promoted_tx.id]);
                }
                if h >= 3 {
                    header.data_ledgers[DataLedger::Publish].total_chunks = 1;
                }
            },
        )?;
        let genesis_hash = chain.headers[0].block_hash;

        db.update_cache_eyre(|wtx| {
            for tx in [&promoted_tx, &expired_tx] {
                let c = tx.data_commitment(&geometry);
                database::cache_data_root(wtx, tx, None, &geometry)?;
                cache_unpacked_chunks(wtx, tx.data_root, tx.data_size, 1, 9, &geometry)?;
                age_cached_chunks(wtx, c)?;
            }
            let mut local_proof = test_ingress_proof(promoted_tx.data_root, promoted_tx.data_size);
            local_proof.tx_id = promoted_tx.id;
            local_proof.anchor = genesis_hash;
            store_test_ingress_proof(wtx, &local_proof, local_addr, &geometry)?;
            Ok(())
        })?;

        let (task, _, _) = build_task_with_broadcasts(
            db.clone(),
            config,
            chain.tree,
            chain.index,
            test_storage_modules_guard(),
            ReplicaCustody::all_replicated(),
        );

        // 1. Ingress proof pruning removes expired local proof once promoted in BlockTree.
        task.prune_ingress_proofs_deletion_only(H256::zero(), 100)?;
        assert!(db.view_cache_eyre(|tx| Ok(
            irys_database::ingress_proofs_by_tx(tx, promoted_tx.id)?.is_empty()
        ))?);

        // 2. Epoch processing evicts unpromoted tx in expired Submit slot 0, retains promoted tx.
        task.on_epoch_processed(epoch_snapshot)?;
        assert!(has_cdr(&db, promoted_c)? && has_chunk_offset(&db, promoted_c, 0)?);
        assert!(!has_cdr(&db, expired_c)?);

        // 3. Capacity pruning treats unmigrated Publish promotion as TxPending and retains body.
        task.prune_chunk_bodies(2, PassMode::Reclaim)?;
        assert!(has_chunk_offset(&db, promoted_c, 0)?);
        Ok(())
    }

    /// Regression (P1-1 / HARDEN-2 commit-held `tree_guard`): if a Publish promotion
    /// migrates OR lands in `BlockTree` between `prune_data_root_cache`'s scan and
    /// its write txn, write-time revalidation detects the change and defers eviction.
    #[rstest::rstest]
    #[case::migrated_promotion_before_write(true)]
    #[case::unmigrated_tree_promotion_before_write(false)]
    #[tokio::test]
    async fn prune_data_root_cache_revalidates_promotion_state_before_delete(
        #[case] migrate_promotion: bool,
    ) -> eyre::Result<()> {
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let geometry = config.data_tree_geometry();
        let (_tmp, db) = open_test_db()?;
        let tx_header = random_tx(config.consensus.chunk_size, DataLedger::Publish);
        let commitment = tx_header.data_commitment(&geometry);

        db.update(|wtx| {
            insert_tx_header(wtx, &tx_header)?;
            set_included(wtx, &tx_header.id, 1)
        })??;

        let chain = build_canonical_chain(
            &db,
            &config,
            2,
            Some(2),
            true,
            Arc::new(EpochSnapshot::default()),
            |h, header| {
                if h >= 1 {
                    header.data_ledgers[DataLedger::Submit].total_chunks = 1;
                }
                if h == 1 {
                    header.data_ledgers[DataLedger::Submit].tx_ids = H256List(vec![tx_header.id]);
                }
            },
        )?;
        let parent_hash = chain.headers[2].block_hash;

        db.update_cache_eyre(|wtx| {
            database::cache_data_root(wtx, &tx_header, None, &geometry)?;
            cache_unpacked_chunks(
                wtx,
                tx_header.data_root,
                tx_header.data_size,
                1,
                4,
                &geometry,
            )
        })?;

        let (task, tree_arc, _) = build_task_with_broadcasts(
            db.clone(),
            config,
            chain.tree,
            chain.index,
            test_storage_modules_guard(),
            ReplicaCustody::all_replicated(),
        );
        task.arm_prune_recheck_pause();
        let _release = PauseRelease(&task);
        let worker = task.clone();
        let handle = std::thread::spawn(move || {
            let live = |ledger: DataLedger, _slot: usize| ledger == DataLedger::Publish;
            worker.prune_data_root_cache(2, &live)
        });
        assert!(task.wait_for_prune_recheck_pause(Duration::from_secs(5)));

        let mut promo = new_mock_signed_header();
        promo.height = 3;
        promo.previous_block_hash = parent_hash;
        promo.cumulative_diff = 3_u64.into();
        for l in promo.data_ledgers.iter_mut() {
            l.total_chunks = 0;
        }
        promo.data_ledgers[DataLedger::Submit].total_chunks = 1;
        promo.data_ledgers[DataLedger::Publish].tx_ids = H256List(vec![tx_header.id]);
        promo.data_ledgers[DataLedger::Publish].total_chunks = 1;
        promo.test_sign();

        if migrate_promotion {
            persist_migrated_block(&db, None, &promo)?;
            db.update(|wtx| set_promoted(wtx, &tx_header.id, 3))??;
        } else {
            let mut tree = tree_arc.write().unwrap();
            push_block_to_tree(
                &mut tree,
                &promo,
                Arc::new(EpochSnapshot::default()),
                ChainState::Onchain,
                true,
            )?;
        }

        task.release_prune_recheck_pause();
        handle.join().expect("prune worker joined")?;
        assert!(has_cdr(&db, commitment)? && has_chunk_offset(&db, commitment, 0)?);
        Ok(())
    }

    /// Regression (P1-2): an unresolved Publish promotion (missing earlier sibling tx header)
    /// is retained unconditionally by both epoch and capacity pruning even when Publish slot 0
    /// is expired.
    #[tokio::test]
    async fn unresolved_publish_promotion_is_retained_when_publish_slot_0_is_expired()
    -> eyre::Result<()> {
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let partition_chunks = config.consensus.num_chunks_in_partition;
        let geometry = config.data_tree_geometry();
        let (_tmp, db) = open_test_db()?;

        let promoted_tx = random_tx(config.consensus.chunk_size, DataLedger::Publish);
        let commitment = promoted_tx.data_commitment(&geometry);
        let unmigrated_sibling_id = H256::random();

        db.update(|wtx| {
            insert_tx_header(wtx, &promoted_tx)?;
            set_included(wtx, &promoted_tx.id, 1)
        })??;

        let chain = build_canonical_chain(
            &db,
            &config,
            3,
            Some(2),
            true,
            Arc::new(EpochSnapshot::default()),
            |h, header| {
                if h >= 1 {
                    header.data_ledgers[DataLedger::Submit].total_chunks = 1;
                }
                if h == 1 {
                    header.data_ledgers[DataLedger::Submit].tx_ids = H256List(vec![promoted_tx.id]);
                }
                if h >= 2 {
                    header.data_ledgers[DataLedger::Publish].total_chunks = partition_chunks;
                }
                if h == 3 {
                    header.data_ledgers[DataLedger::Publish].tx_ids =
                        H256List(vec![unmigrated_sibling_id, promoted_tx.id]);
                    header.data_ledgers[DataLedger::Publish].total_chunks = partition_chunks + 2;
                }
            },
        )?;
        let tip_hash = chain.headers[3].block_hash;

        db.update_cache_eyre(|wtx| {
            database::cache_data_root(wtx, &promoted_tx, None, &geometry)?;
            cache_unpacked_chunks(
                wtx,
                promoted_tx.data_root,
                promoted_tx.data_size,
                1,
                5,
                &geometry,
            )?;
            age_cached_chunks(wtx, commitment)
        })?;

        let (task, _, _) = build_task_with_broadcasts(
            db.clone(),
            config,
            chain.tree,
            chain.index,
            test_storage_modules_guard(),
            ReplicaCustody::all_replicated(),
        );
        let live = |ledger: DataLedger, slot_index: usize| {
            ledger == DataLedger::Publish && slot_index >= 1
        };

        // 1. Epoch prune retains unresolved Publish promotion despite expired Publish slot 0.
        task.prune_data_root_cache(2, &live)?;
        assert!(has_cdr(&db, commitment)? && has_chunk_offset(&db, commitment, 0)?);

        // 2. Even after height 3 migrates with missing sibling header, capacity prune retains it.
        db.update(|wtx| {
            set_promoted(wtx, &promoted_tx.id, 3)?;
            wtx.put::<MigratedBlockHashes>(3, tip_hash)?;
            eyre::Ok(())
        })??;
        let tally = task.prune_chunk_bodies(3, PassMode::Reclaim)?;
        assert_eq!(tally.deleted_unplaced, 0);
        assert!(has_chunk_offset(&db, commitment, 0)?);
        Ok(())
    }

    /// Regression (P1-3 / HARDEN-2 rewind-tip bounding): a stale queued higher
    /// `migration_height` (10) after deep-reorg rewind of `MigratedBlockHashes` (to 7)
    /// and a replacement canonical Publish promotion at height 9 bounds protection by
    /// `migration_height.min(current_migrated_tip)` during BOTH initial scan and write recheck.
    #[tokio::test]
    async fn capacity_prune_bounds_stale_migration_height_after_block_index_rewind()
    -> eyre::Result<()> {
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let chunk_size = config.consensus.chunk_size;
        let geometry = config.data_tree_geometry();
        let (_tmp, db) = open_test_db()?;

        let tx_header = random_tx(chunk_size, DataLedger::Publish);
        let commitment = tx_header.data_commitment(&geometry);
        db.update(|wtx| {
            insert_tx_header(wtx, &tx_header)?;
            set_included(wtx, &tx_header.id, 1)
        })??;

        let (stale_height, rewound_tip) = (10_u64, 7_u64);
        let chain = build_canonical_chain(
            &db,
            &config,
            stale_height,
            Some(rewound_tip),
            false,
            Arc::new(EpochSnapshot::default()),
            |h, header| {
                if h >= 1 {
                    header.data_ledgers[DataLedger::Submit].total_chunks = 1;
                }
                if h == 1 {
                    header.data_ledgers[DataLedger::Submit].tx_ids = H256List(vec![tx_header.id]);
                }
                if h == 9 {
                    header.data_ledgers[DataLedger::Publish].tx_ids = H256List(vec![tx_header.id]);
                }
                if h >= 9 {
                    header.data_ledgers[DataLedger::Publish].total_chunks = 1;
                }
            },
        )?;

        db.update_cache_eyre(|wtx| {
            database::cache_data_root(wtx, &tx_header, None, &geometry)?;
            cache_unpacked_chunks(wtx, tx_header.data_root, chunk_size, 1, 6, &geometry)?;
            age_cached_chunks(wtx, commitment)
        })?;

        let (task, _, _) = build_task_with_broadcasts(
            db.clone(),
            config.clone(),
            chain.tree,
            chain.index,
            test_storage_modules_guard(),
            ReplicaCustody::all_replicated(),
        );

        // Phase 1: initial scan with stale migration_height=10 > rewound tip=7 retains body.
        let tally = task.prune_chunk_bodies(stale_height, PassMode::Reclaim)?;
        assert_eq!((tally.deleted_unplaced, tally.deleted_durable), (0, 0));
        assert!(has_chunk_offset(&db, commitment, 0)?);

        // Phase 2: write-time recheck catches rewind + replacement promotion landing after scan.
        let sm_dir = TempDirBuilder::new().build();
        let durable_guard = storage_modules_guard_with_durable(
            sm_dir.path().to_path_buf(),
            tx_header.data_root,
            chunk_size,
            &[0],
        )?;
        let local_address = config.irys_signer().address();
        db.update_cache_eyre(|wtx| {
            irys_database::store_signer_chunk_root(
                wtx,
                commitment,
                local_address,
                TxChunkOffset::from(0_u32),
                irys_types::generate_signer_chunk_root(&geometry, &[6_u8; 8], local_address)?,
            )?;
            Ok(())
        })?;

        let clean = build_canonical_chain(
            &db,
            &config,
            stale_height,
            Some(stale_height),
            false,
            Arc::new(EpochSnapshot::default()),
            |h, header| {
                if h >= 1 {
                    header.data_ledgers[DataLedger::Submit].total_chunks = 1;
                }
                if h == 1 {
                    header.data_ledgers[DataLedger::Submit].tx_ids = H256List(vec![tx_header.id]);
                }
            },
        )?;
        let height7_hash = clean.headers[rewound_tip as usize].block_hash;
        let (recheck_task, recheck_tree, _) = build_task_with_broadcasts(
            db.clone(),
            config,
            clean.tree,
            clean.index,
            durable_guard,
            ReplicaCustody::all_replicated(),
        );

        recheck_task.arm_prune_recheck_pause();
        let _release = PauseRelease(&recheck_task);
        let worker = recheck_task.clone();
        let handle =
            std::thread::spawn(move || worker.prune_chunk_bodies(stale_height, PassMode::Reclaim));
        assert!(recheck_task.wait_for_prune_recheck_pause(Duration::from_secs(5)));

        // Rewind MigratedBlockHashes to 7 and install replacement canonical fork 8..=10 promoting at 9.
        db.update(|wtx| {
            for h in (rewound_tip + 1)..=stale_height {
                wtx.delete::<MigratedBlockHashes>(h, None)?;
            }
            eyre::Ok(())
        })??;
        {
            let mut tree = recheck_tree.write().unwrap();
            let mut fork_parent = height7_hash;
            for h in (rewound_tip + 1)..=stale_height {
                let mut hdr = new_mock_signed_header();
                hdr.height = h;
                hdr.previous_block_hash = fork_parent;
                hdr.cumulative_diff = (h + 100).into();
                for l in hdr.data_ledgers.iter_mut() {
                    l.total_chunks = 0;
                }
                hdr.data_ledgers[DataLedger::Submit].total_chunks = 1;
                if h == 9 {
                    hdr.data_ledgers[DataLedger::Publish].tx_ids = H256List(vec![tx_header.id]);
                }
                if h >= 9 {
                    hdr.data_ledgers[DataLedger::Publish].total_chunks = 1;
                }
                hdr.test_sign();
                fork_parent = hdr.block_hash;
                push_block_to_tree(
                    &mut tree,
                    &hdr,
                    Arc::new(EpochSnapshot::default()),
                    ChainState::Onchain,
                    true,
                )?;
            }
        }

        recheck_task.release_prune_recheck_pause();
        let recheck_tally = handle.join().expect("recheck worker joined")?;
        assert_eq!(recheck_tally.deleted_durable, 0);
        assert!(has_chunk_offset(&db, commitment, 0)?);
        Ok(())
    }

    /// Regression (Blocker 2 / HARDEN-2 zero-module safety): under `CacheFull` pressure
    /// with zero assigned storage modules, an unresolved canonical Publish promotion stays
    /// excluded from `held` and is retained by both `prune_chunk_bodies` and direct
    /// `prune_unprotected_batches(&[], ...)`, while a normal held Submit body is evicted.
    #[tokio::test]
    async fn cache_full_pressure_retains_unresolved_publish_promotion_without_assigned_modules()
    -> eyre::Result<()> {
        let mut node_config = NodeConfig::testing();
        node_config.cache.max_cache_size_bytes = 1;
        let config = Config::new_with_random_peer_id(node_config);
        let chunk_size = config.consensus.chunk_size;
        let geometry = config.data_tree_geometry();
        let local_address = config.irys_signer().address();
        let (_tmp, db) = open_test_db()?;

        let unresolved_tx = random_tx(chunk_size, DataLedger::Publish);
        let normal_tx = random_tx(chunk_size, DataLedger::Submit);
        let unresolved_c = unresolved_tx.data_commitment(&geometry);
        let normal_c = normal_tx.data_commitment(&geometry);
        let missing_sibling_id = H256::random();

        db.update(|wtx| {
            insert_tx_header(wtx, &unresolved_tx)?;
            set_included(wtx, &unresolved_tx.id, 1)?;
            set_promoted(wtx, &unresolved_tx.id, 3)?;
            insert_tx_header(wtx, &normal_tx)?;
            set_included(wtx, &normal_tx.id, 1)
        })??;

        let chain = build_canonical_chain(
            &db,
            &config,
            3,
            Some(3),
            false,
            Arc::new(EpochSnapshot::default()),
            |h, header| {
                if h >= 1 {
                    header.data_ledgers[DataLedger::Submit].total_chunks = 2;
                }
                if h == 1 {
                    header.data_ledgers[DataLedger::Submit].tx_ids =
                        H256List(vec![unresolved_tx.id, normal_tx.id]);
                }
                if h == 3 {
                    header.data_ledgers[DataLedger::Publish].tx_ids =
                        H256List(vec![missing_sibling_id, unresolved_tx.id]);
                    header.data_ledgers[DataLedger::Publish].total_chunks = 2;
                }
            },
        )?;

        db.update_cache_eyre(|wtx| {
            for tx in [&unresolved_tx, &normal_tx] {
                let c = tx.data_commitment(&geometry);
                database::cache_data_root(wtx, tx, None, &geometry)?;
                cache_unpacked_chunks(wtx, tx.data_root, tx.data_size, 1, 8, &geometry)?;
                age_cached_chunks(wtx, c)?;
            }
            Ok(())
        })?;

        let (task, _, _) = build_task_with_broadcasts(
            db.clone(),
            config,
            chain.tree,
            chain.index,
            test_storage_modules_guard(),
            ReplicaCustody::new(Arc::new(replica_custody::stubs::ReleasedOnly::default())),
        );

        let tally = task.prune_chunk_bodies(3, PassMode::Reclaim)?;
        assert_eq!(tally.deleted_unplaced, 1);
        assert!(!has_chunk_offset(&db, normal_c, 0)?);
        assert!(has_chunk_offset(&db, unresolved_c, 0)?);

        // Direct pressure-batch invocation with zero storage modules must also refuse deletion.
        let (pruned, deleted) = task.prune_unprotected_batches(
            &[(unresolved_c, BTreeSet::from([TxChunkOffset::from(0_u32)]))],
            &[],
            3,
            local_address,
            UnixTimestamp::from_secs(u64::MAX),
            &mut PruneSpanCache::default(),
            &mut PruneTally::default(),
        )?;
        assert_eq!(pruned, 0);
        assert!(deleted.is_empty());
        assert!(has_chunk_offset(&db, unresolved_c, 0)?);
        Ok(())
    }

    // -------------------------------------------------------------------------
    // 10. Txid scrub (T1–T6): canonical tree, metadata, lock-wait race, deferral & retry
    // -------------------------------------------------------------------------

    fn task_with_canonical_txids(
        db: &DatabaseProvider,
        config: Config,
        submit_tx_ids: Vec<H256>,
        publish_tx_ids: Vec<H256>,
    ) -> InnerCacheTask {
        let mut epoch_snapshot = EpochSnapshot::default();
        epoch_snapshot.ledgers[DataLedger::Submit].allocate_slots(1, 0);
        let epoch_snapshot = Arc::new(epoch_snapshot);

        let total_chunks = |ids: &[H256]| -> u64 {
            db.view_eyre(|tx| {
                let mut total = 0_u64;
                for id in ids {
                    if let Some(h) = tx_header_by_txid(tx, id)? {
                        total =
                            total.saturating_add(h.data_size.div_ceil(config.consensus.chunk_size));
                    }
                }
                Ok(total)
            })
            .expect("read tx sizes")
        };

        let tip_height =
            u64::from(!submit_tx_ids.is_empty()) + u64::from(!publish_tx_ids.is_empty());
        let submit_chunks = total_chunks(&submit_tx_ids);
        let publish_chunks = total_chunks(&publish_tx_ids);
        let chain = build_canonical_chain(
            db,
            &config,
            tip_height,
            None,
            false,
            epoch_snapshot,
            |h, hdr| {
                if h == 1 && !submit_tx_ids.is_empty() {
                    let submit = hdr
                        .data_ledgers
                        .iter_mut()
                        .find(|l| l.ledger_id == DataLedger::Submit as u32)
                        .expect("Submit ledger");
                    submit.tx_ids = H256List(submit_tx_ids.clone());
                    submit.total_chunks = submit_chunks;
                } else if h == tip_height && !publish_tx_ids.is_empty() {
                    let publish = hdr
                        .data_ledgers
                        .iter_mut()
                        .find(|l| l.ledger_id == DataLedger::Publish as u32)
                        .expect("Publish ledger");
                    publish.tx_ids = H256List(publish_tx_ids.clone());
                    publish.total_chunks = publish_chunks;
                }
            },
        )
        .expect("build canonical txids chain");

        build_task_with_broadcasts(
            db.clone(),
            config,
            chain.tree,
            chain.index,
            test_storage_modules_guard(),
            ReplicaCustody::all_replicated(),
        )
        .0
    }

    fn seed_cdr(
        txids: Vec<H256>,
    ) -> eyre::Result<(
        irys_testing_utils::tempfile::TempDir,
        DatabaseProvider,
        Config,
        DataCommitment,
    )> {
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let (temp_dir, db) = open_test_db()?;
        let data_commitment = DataCommitment(H256::random());
        db.update_cache_eyre(|wtx| {
            wtx.put::<CachedDataRoots>(
                data_commitment,
                CachedDataRoot {
                    data_size: 64,
                    txid_set: txids,
                    block_set: vec![],
                    expiry_height: Some(100),
                    cached_at: UnixTimestamp::now()?,
                    data_root: Default::default(),
                },
            )?;
            Ok(())
        })?;
        Ok((temp_dir, db, config, data_commitment))
    }

    /// T1–T3: txid scrub retains txids present in canonical tree (unmigrated) or metadata
    /// (migrated), and removes stale txids absent from both.
    #[rstest::rstest]
    #[case::t1_in_canonical_tree_without_metadata(true, false, true)]
    #[case::t2_absent_from_tree_and_metadata(false, false, false)]
    #[case::t3_migrated_with_metadata_row(false, true, true)]
    #[tokio::test]
    async fn txid_scrub_retention_matrix(
        #[case] in_tree: bool,
        #[case] has_metadata: bool,
        #[case] expected_kept: bool,
    ) -> eyre::Result<()> {
        let tx_id = H256::random();
        let (_tmp, db, config, commitment) = seed_cdr(vec![tx_id])?;
        if has_metadata {
            db.update(|wtx| set_included(wtx, &tx_id, 5))??;
        }
        let tree_txids = if in_tree {
            vec![tx_id]
        } else if !has_metadata {
            vec![H256::random()]
        } else {
            vec![]
        };
        let task = task_with_canonical_txids(&db, config, tree_txids, vec![]);
        task.prune_txids_from_cached_data_roots(&HashMap::from([(commitment, vec![tx_id])]))?;

        let kept = db.view_cache_eyre(|rtx| {
            Ok(rtx
                .get::<CachedDataRoots>(commitment)?
                .expect("cdr")
                .txid_set
                .contains(&tx_id))
        })?;
        assert_eq!(kept, expected_kept);
        Ok(())
    }

    /// T4: tx confirmed while scrub waits on cache writer gate / MDBX writer lock is spared.
    #[test]
    fn spares_txid_confirmed_during_writer_lock_wait() -> eyre::Result<()> {
        let tx_x = H256::random();
        let (_tmp, db, config, commitment) = seed_cdr(vec![tx_x])?;
        let task = task_with_canonical_txids(&db, config, vec![], vec![]);
        let genesis_hash = task
            .block_tree_guard
            .read()
            .get_canonical_chain()
            .0
            .last()
            .expect("genesis")
            .block_hash();

        let gate = irys_database::db::lock_writer_gate(db.cache(), "test.spares_txid_blocker");
        let blocker = db.cache().tx_mut()?;
        let task_thread = task.clone();
        let by = HashMap::from([(commitment, vec![tx_x])]);
        let handle =
            std::thread::spawn(move || task_thread.prune_txids_from_cached_data_roots(&by));

        {
            let mut tree = task.block_tree_guard.write();
            let mut child = new_mock_signed_header();
            child.height = 1;
            child.previous_block_hash = genesis_hash;
            child.cumulative_diff = 1.into();
            child
                .data_ledgers
                .iter_mut()
                .find(|l| l.ledger_id == DataLedger::Submit as u32)
                .expect("Submit ledger")
                .tx_ids = H256List(vec![tx_x]);
            child.test_sign();
            push_block_to_tree(
                &mut tree,
                &child,
                Arc::new(EpochSnapshot::default()),
                ChainState::Onchain,
                true,
            )?;
        }

        drop(blocker);
        drop(gate);
        handle.join().expect("prune thread panicked")?;

        let kept = db.view_cache_eyre(|rtx| {
            Ok(rtx
                .get::<CachedDataRoots>(commitment)?
                .expect("cdr")
                .txid_set
                .contains(&tx_x))
        })?;
        assert!(kept, "tx confirmed during writer-lock wait must be kept");
        Ok(())
    }

    /// T5 & T6: `try_prune_txids_once` defers while the tree lock is write-held (no lock-order
    /// inversion), and `prune_txids_from_cached_data_roots` retries until the lock frees.
    #[test]
    fn txid_scrub_defers_while_tree_write_held_and_retries_until_free() -> eyre::Result<()> {
        // T5: single-attempt deferral then uncontended completion.
        {
            let tx_y = H256::random();
            let (_tmp, db, config, commitment) = seed_cdr(vec![tx_y])?;
            let task = task_with_canonical_txids(&db, config, vec![], vec![]);
            let by = HashMap::from([(commitment, vec![tx_y])]);
            {
                let _tree_write = task.block_tree_guard.write();
                assert_eq!(task.try_prune_txids_once(&by)?, TxidScrubAttempt::Deferred);
            }
            assert!(db.view_cache_eyre(|rtx| {
                Ok(rtx
                    .get::<CachedDataRoots>(commitment)?
                    .expect("cdr")
                    .txid_set
                    .contains(&tx_y))
            })?);
            assert_eq!(task.try_prune_txids_once(&by)?, TxidScrubAttempt::Done);
            assert!(!db.view_cache_eyre(|rtx| {
                Ok(rtx
                    .get::<CachedDataRoots>(commitment)?
                    .expect("cdr")
                    .txid_set
                    .contains(&tx_y))
            })?);
        }

        // T6: retrying wrapper completes once write lock drops.
        {
            let tx_z = H256::random();
            let (_tmp, db, config, commitment) = seed_cdr(vec![tx_z])?;
            let task = task_with_canonical_txids(&db, config, vec![], vec![]);
            let by = HashMap::from([(commitment, vec![tx_z])]);
            let tree_write = task.block_tree_guard.write();
            let worker = task.clone();
            let handle = std::thread::spawn(move || worker.prune_txids_from_cached_data_roots(&by));
            std::thread::sleep(Duration::from_millis(120));
            drop(tree_write);
            handle.join().expect("scrub thread panicked")?;
            assert!(!db.view_cache_eyre(|rtx| {
                Ok(rtx
                    .get::<CachedDataRoots>(commitment)?
                    .expect("cdr")
                    .txid_set
                    .contains(&tx_z))
            })?);
        }
        Ok(())
    }
}
