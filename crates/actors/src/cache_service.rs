use crate::anchor_validation::validate_ingress_proof_anchor_for_inclusion;
use crate::chunk_ingress_service::ChunkIngressServiceInner;
use crate::chunk_ingress_service::ingress_proofs::{
    IngressProofGenerationState, RegenAction, generate_and_store_ingress_proof,
    reanchor_and_store_ingress_proof,
};
use crate::metrics;
use eyre::WrapErr as _;
use irys_database::DatabaseProvider;
use irys_database::{
    StoreOutcome, cached_data_root_by_commitment, delete_ingress_proof_if_unchanged,
    delete_unprotected_cached_chunks_older_than, get_data_tx_metadata,
    reclaim_cached_chunks_older_than, tx_header_by_txid,
};
use irys_database::{
    db::{DatabaseProviderCacheExt as _, IrysDatabaseExt as _},
    delete_cached_chunks_by_data_root, get_cache_size,
    tables::{
        CachedChunks, CachedChunksIndex, CachedDataRoots, CompactCachedIngressProof, IngressProofs,
    },
};
use irys_domain::{
    BlockBoundsError, BlockIndexReadGuard, BlockTreeReadGuard, ChainState, ChunkPlacementStatus,
    EpochSnapshot, StorageModule, StorageModulesReadGuard,
};
use irys_types::ingress::CachedIngressProof;
#[cfg(test)]
use irys_types::v2::ChunkBroadcastMode;
use irys_types::v2::GossipBroadcastMessageV2;
use irys_types::{
    Config, DataCommitment, DataLedger, DataTransactionHeader, GIGABYTE, H256, IngressProof,
    IrysBlockHeader, LedgerChunkOffset, PartitionChunkOffset, SendTraced as _, TokioServiceHandle,
    Traced, TxChunkOffset, UnixTimestamp,
};
use reth::tasks::shutdown::Shutdown;
use reth_db::cursor::{DbCursorRO as _, DbDupCursorRO as _};
use reth_db::*;
use rust_decimal::prelude::ToPrimitive as _;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::Arc;
#[cfg(test)]
use std::sync::Condvar;
#[cfg(test)]
use std::sync::{Mutex, OnceLock};
use std::time::Instant;
use tokio::sync::{
    mpsc::{UnboundedReceiver, UnboundedSender},
    oneshot,
};
use tracing::{Instrument as _, debug, error, info, trace, warn};

#[cfg(test)]
static RESTORE_INGRESS_BODY_READS: OnceLock<Mutex<HashMap<DataCommitment, usize>>> =
    OnceLock::new();

#[cfg(test)]
fn record_restore_ingress_body_read(data_commitment: DataCommitment) {
    *RESTORE_INGRESS_BODY_READS
        .get_or_init(Default::default)
        .lock()
        .expect("restore ingress body-read counter lock")
        .entry(data_commitment)
        .or_default() += 1;
}

#[cfg(not(test))]
fn record_restore_ingress_body_read(_data_commitment: DataCommitment) {}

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

/// Whether every tx of a cached data root is migrated.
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
/// Maximum cached data roots the restore sweep checks per pruning invocation.
const MAX_RESTORE_CHECKS_PER_RUN: usize = 1_000;
/// Maximum ingress proofs the restore sweep tries to generate per pruning
/// invocation.
const MAX_RESTORES_PER_RUN: usize = 4;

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

/// One pause between the durability snapshot and the delete re-check.
///
/// A test marks an offset `Uninitialized` in that gap. The re-check must
/// then keep the cached body.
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
    pub ingress_proof_generation_state: IngressProofGenerationState,
    pub cache_sender: CacheServiceSender,
    /// Read access to local storage modules, used to answer "is this chunk
    /// body durably stored?" at prune time.
    pub storage_modules_guard: StorageModulesReadGuard,
    /// Replica attestations, the re-announce schedule and the pass cadence,
    /// shared by every clone of the task.
    pub replica_custody: ReplicaCustody,
    /// Shared by a cloned task so a test thread can release the prune thread.
    #[cfg(test)]
    prune_recheck_pause: Arc<PruneRecheckPause>,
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
    /// Processes epoch completion by pruning expired data roots.
    ///
    /// Determines the pruning horizon (one block before active submit ledger slots begin)
    /// and removes data roots from earlier blocks that are no longer needed for validation.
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
        let mut prune_height: Option<u64> = None;
        match self
            .block_index_guard
            .read()
            .get_block_bounds(ledger_id, LedgerChunkOffset::from(chunk_offset))
        {
            Ok(block_bounds) => {
                // Height 0 has no submit-ledger rows in the block index.
                prune_height = Some(block_bounds.height.saturating_sub(1));
            }
            // Nothing indexed at this offset (yet) — fall through to the
            // canonical-chain scan below.
            Err(
                BlockBoundsError::IndexEmpty
                | BlockBoundsError::LedgerInactive { .. }
                | BlockBoundsError::OffsetBeyondFrontier { .. },
            ) => {}
            Err(BlockBoundsError::Internal(e)) => {
                return Err(e.wrap_err("Failed to get block bounds for cache pruning"));
            }
        }

        if prune_height.is_none() {
            let (canonical, _) = self.block_tree_guard.read().get_canonical_chain();

            let found_block = canonical.iter().rev().find_map(|block_entry| {
                let block = block_entry.header();
                let ledger_total_chunks = block.data_ledgers[ledger_id].total_chunks;
                if ledger_total_chunks <= chunk_offset {
                    Some((block_entry.height(), ledger_total_chunks))
                } else {
                    None
                }
            });
            let (block_height, _ledger_max_offset) = found_block.ok_or_else(|| {
                eyre::eyre!(
                    "No block found in canonical chain with ledger_total_chunks <= {}. Chain may be incomplete or corrupted.",
                    chunk_offset
                )
            })?;
            // Height 0 has no submit-ledger rows on the canonical chain.
            prune_height = Some(block_height.saturating_sub(1));
        }

        let prune_height = prune_height.ok_or_else(|| {
            eyre::eyre!(
                "Unable to determine prune height. First unexpired slot: {}",
                first_unexpired_slot_index
            )
        })?;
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
        // First, prune ingress proofs to figure out what data roots are still in use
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

        // Last: the restore sweep must not delay the reclaim that frees space.
        // A failed sweep must not fail the pass: reclaim has already committed.
        if let Err(error) = self.restore_submit_ingress_proofs() {
            warn!(?error, "Ingress proof restore sweep failed");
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
        let mut proofs_cursor = tx.cursor_read::<IngressProofs>()?;
        let mut walker = proofs_cursor.walk(Some(data_commitment))?;
        while let Some((key, compact)) = walker.next().transpose()? {
            if key != data_commitment {
                break;
            }
            if compact.0.address == local_address {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether the root has at least one tx and every one is included at or
    /// below `migration_height`, and if not, why. Placements exist only after
    /// migration.
    fn root_migration<C: reth_db::transaction::DbTx, T: reth_db::transaction::DbTx>(
        tx: &C,
        consensus_tx: &T,
        data_commitment: DataCommitment,
        migration_height: u64,
    ) -> eyre::Result<RootMigration> {
        let Some(cached) = tx.get::<CachedDataRoots>(data_commitment)? else {
            return Ok(RootMigration::NoRecord);
        };
        if cached.txid_set.is_empty() {
            return Ok(RootMigration::NoTxids);
        }
        for tx_id in cached.txid_set.iter() {
            match get_data_tx_metadata(consensus_tx, tx_id)?.and_then(|m| m.included_height) {
                Some(height) if height <= migration_height => {}
                _ => return Ok(RootMigration::TxPending),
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
            match (inclusion_max_height, cached.expiry_height) {
                (Some(h), _) => Some(h),
                (None, Some(e)) => Some(e),
                (None, None) => None,
            }
        } else if cached.block_set.is_empty() {
            cached.expiry_height
        } else {
            None
        };
        let evictable = match (horizon, all_txs_confirmed) {
            (Some(max_height), _) => max_height < prune_height,
            (None, true) => true,
            (None, false) => false,
        };
        Ok(CdrEvictionState {
            inclusion_max_height,
            horizon,
            evictable,
        })
    }

    /// Capacity-prunes cached bodies older than the migration age.
    ///
    /// A body stays when this node holds a local ingress proof, a placement
    /// row, or a module assignment that has not persisted this chunk.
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
            let seek_key = DataCommitment(H256::random());
            let mut chunk_walk = chunk_cursor.walk(Some(seek_key))?;
            let mut wrapped = false;

            // Cap is on roots with old cached bodies collected in the read
            // phase, not on roots that ultimately yield a durable deletion.
            // The scan therefore starts at a
            // random key and wraps (same shape as `prune_data_root_cache`), so
            // a stable set of non-yielding candidates early in hash order
            // cannot consume the budget every run and starve later prunable
            // roots. The wrap stops at `seek_key` so no root is visited twice.
            loop {
                while let Some((data_commitment, entry)) = chunk_walk.next().transpose()? {
                    if wrapped && data_commitment >= seek_key {
                        break;
                    }
                    if entry.meta.updated_at >= delete_chunks_older_than {
                        tally.too_young += 1;
                        continue;
                    }
                    if candidates.len() >= MAX_EVICTIONS_PER_RUN
                        && !candidates.contains_key(&data_commitment)
                    {
                        warn!(
                            chunk.candidates = candidates.len(),
                            "Hit max eviction limit collecting prune candidates, will continue next cycle"
                        );
                        break;
                    }

                    candidates
                        .entry(data_commitment)
                        .or_default()
                        .insert(entry.index);
                    candidate_updated_at
                        .insert((data_commitment, entry.index), entry.meta.updated_at);
                }
                if wrapped || candidates.len() >= MAX_EVICTIONS_PER_RUN {
                    break;
                }
                wrapped = true;
                chunk_walk = chunk_cursor.walk(None)?;
            }
            drop(chunk_walk);
            drop(chunk_cursor);
            drop(tx);
        }

        let (proven_roots, root_migration) = self.db.view_cache_eyre(|tx| {
            let consensus_tx = self.db.tx()?;
            let mut proven = BTreeSet::new();
            let mut migration = HashMap::with_capacity(candidates.len());
            for root in candidates.keys() {
                if Self::has_local_ingress_proof(tx.inner(), *root, local_address)? {
                    proven.insert(*root);
                }
                migration.insert(
                    *root,
                    Self::root_migration(tx.inner(), &consensus_tx, *root, migration_height)?,
                );
            }
            Ok((proven, migration))
        })?;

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
            if proven_roots.contains(&root) {
                tally.not_durable += not_durable;
            } else {
                let mut unprotected: BTreeSet<TxChunkOffset> =
                    cached_offsets.difference(&placed).copied().collect();
                if !unprotected.is_empty() {
                    let keep = self.assigned_unpersisted_offsets(
                        root,
                        &unprotected,
                        &storage_modules,
                        migration_height,
                        &mut span_cache,
                    )?;
                    unprotected.retain(|offset| !keep.contains(offset));
                }
                // Placed here, or assigned here and not yet persisted `Data`.
                let unprotected_not_durable = u64::try_from(
                    unprotected
                        .iter()
                        .filter(|offset| !durable.contains(offset))
                        .count(),
                )?;
                tally.not_durable += not_durable - unprotected_not_durable;
                if !unprotected.is_empty() {
                    unprotected_by_root.push((root, unprotected));
                }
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
            migration_height,
            mode,
            pass_now,
            &mut span_cache,
        )?;
        let mut pruned_chunks = 0_u64;
        if mode == PassMode::HoldOnly {
            for (_, offsets) in durable_by_root.iter().chain(&released_by_root) {
                tally.hold_only += u64::try_from(offsets.len())?;
            }
            tally.kept_unreplicated += u64::try_from(held.len())?;
            tally.reannounced += self.reannounce_held(&held, pass_now)?;
        } else {
            // The snapshot above can go stale before this delete. A checksum
            // mismatch sets the live interval to Uninitialized. Re-read each
            // batch here, still outside the MDBX write: `is_data_chunk_persisted_at`
            // takes the interval-disk lock and must not hold the cache writer.
            #[cfg(test)]
            if !durable_by_root.is_empty() {
                self.wait_if_prune_recheck_paused();
            }
            for batch in durable_by_root.chunks(256) {
                let confirmed = self.recheck_durable_chunk_offsets(
                    &storage_modules,
                    batch,
                    migration_height,
                    &mut span_cache,
                );
                let offered: usize = batch.iter().map(|(_, offsets)| offsets.len()).sum();
                let still_durable: usize = confirmed.iter().map(|(_, offsets)| offsets.len()).sum();
                tally.not_durable += u64::try_from(offered.saturating_sub(still_durable))?;
                if confirmed.is_empty() {
                    continue;
                }
                let batch_counts = self
                    .db
                    .update_cache_eyre_at("cache_service.prune_chunks_batch", |write_tx| {
                        let consensus_tx = self.db.tx()?;
                        let mut batch_counts = irys_database::ReclaimCounts::default();
                        for (root, durable_tx_offsets) in &confirmed {
                            let migration = Self::root_migration(
                                write_tx.inner(),
                                &consensus_tx,
                                *root,
                                migration_height,
                            )?;
                            if migration != RootMigration::Migrated {
                                let count = u64::try_from(durable_tx_offsets.len())?;
                                tally.record_unmigrated(migration, count, count);
                                continue;
                            }
                            trace!(
                                chunk.data_commitment = ?root,
                                "Pruning durably stored cached chunk bodies"
                            );
                            let counts = reclaim_cached_chunks_older_than(
                                write_tx,
                                *root,
                                local_address,
                                durable_tx_offsets,
                                delete_chunks_older_than,
                            )?;
                            if counts.deleted > 0 {
                                debug!(chunk.data_commitment = ?root, chunk.pruned_chunks = counts.deleted, "Pruned durably stored cached chunk bodies");
                            }
                            batch_counts.deleted += counts.deleted;
                            batch_counts.too_young += counts.too_young;
                            batch_counts.no_ingress_hash += counts.no_ingress_hash;
                        }
                        Ok(batch_counts)
                    })?;
                // Count only deletes whose enclosing MDBX transaction committed.
                pruned_chunks = pruned_chunks.saturating_add(batch_counts.deleted);
                tally.deleted_durable += batch_counts.deleted;
                tally.too_young += batch_counts.too_young;
                tally.no_ingress_hash += batch_counts.no_ingress_hash;
            }

            for (_, offsets) in &released_by_root {
                tally.unplaced_attempted += u64::try_from(offsets.len())?;
            }
            let (batch_pruned, released_deleted) = self.prune_unprotected_batches(
                &released_by_root,
                &storage_modules,
                migration_height,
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
                    if current_cache_size < max_cache_size_bytes {
                        break;
                    }
                    let excess_bytes = current_cache_size.saturating_sub(max_cache_size_bytes);
                    let Some(excess_chunks) = excess_bytes.checked_div(chunk_size) else {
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
                    let pressure_batches: Vec<(DataCommitment, BTreeSet<TxChunkOffset>)> =
                        by_root.into_iter().collect();
                    let (step_pruned, step_deleted) = self.prune_unprotected_batches(
                        &pressure_batches,
                        &storage_modules,
                        migration_height,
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
            let mut to_announce: BTreeSet<(DataCommitment, TxChunkOffset)> =
                held.difference(&pressure_deleted).copied().collect();
            if !ttl_released.is_empty() {
                let released_deleted_set: BTreeSet<_> = released_deleted.into_iter().collect();
                for key in ttl_released {
                    if !released_deleted_set.contains(&key) {
                        to_announce.insert(key);
                    }
                }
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
                match storage_module.placed_tx_offsets_for_data_root(*root, offsets) {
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
            let still = Self::recheck_unplaced_chunk_offsets(storage_modules, batch);
            let mut deletable = Vec::with_capacity(still.len());
            for (root, offsets) in still {
                let keep = self.assigned_unpersisted_offsets(
                    root,
                    &offsets,
                    storage_modules,
                    migration_height,
                    span_cache,
                )?;
                let remaining: BTreeSet<TxChunkOffset> =
                    offsets.difference(&keep).copied().collect();
                if !remaining.is_empty() {
                    deletable.push((root, remaining));
                }
            }
            if deletable.is_empty() {
                continue;
            }
            let (batch_pruned, batch_deleted) = self.db.update_cache_eyre_at(
                "cache_service.prune_unprotected_chunks_batch",
                |write_tx| {
                    let consensus_tx = self.db.tx()?;
                    let mut batch_pruned = 0_u64;
                    let mut batch_deleted = Vec::new();
                    for (root, offsets) in &deletable {
                        let migration = Self::root_migration(
                            write_tx.inner(),
                            &consensus_tx,
                            *root,
                            migration_height,
                        )?;
                        if migration != RootMigration::Migrated {
                            let count = u64::try_from(offsets.len())?;
                            tally.record_unmigrated(migration, count, 0);
                            tally.unplaced_unmigrated += count;
                            continue;
                        }
                        // A proof generated since the scan protects the root.
                        if Self::has_local_ingress_proof(write_tx.inner(), *root, local_address)? {
                            continue;
                        }
                        let pruned = delete_unprotected_cached_chunks_older_than(
                            write_tx,
                            *root,
                            offsets,
                            delete_chunks_older_than,
                        )?;
                        if pruned > 0 {
                            batch_pruned = batch_pruned.saturating_add(pruned);
                            if pruned == u64::try_from(offsets.len())? {
                                batch_deleted
                                    .extend(offsets.iter().map(|offset| (*root, *offset)));
                            } else {
                                let mut cursor =
                                    write_tx.cursor_dup_read::<CachedChunksIndex>()?;
                                for &offset in offsets {
                                    let still_present = cursor
                                        .seek_by_key_subkey(*root, *offset)?
                                        .is_some_and(|entry| entry.index == offset);
                                    if !still_present {
                                        batch_deleted.push((*root, offset));
                                    }
                                }
                            }
                            debug!(chunk.data_commitment = ?root, chunk.pruned_chunks = pruned, "Pruned cached chunk bodies this node does not store");
                        }
                    }
                    Ok((batch_pruned, batch_deleted))
                },
            )?;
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
        for (root, offsets) in &unprotected_by_root {
            let spans = self.ledger_spans_for_root(*root, migration_height, span_cache)?;
            candidates.extend(offsets.iter().map(|tx_offset| CoverageCandidate {
                data_commitment: *root,
                tx_offset: *tx_offset,
                points: slot_points(&spans, *tx_offset, chunks_per_partition),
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

    /// Offsets whose every local placement is still persisted. An unreadable
    /// module keeps all bodies of that root until a later pass can check it.
    fn recheck_durable_chunk_offsets(
        &self,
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
                    let owed = self.assigned_unpersisted_offsets(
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
        let mut keep = BTreeSet::new();
        if candidates.is_empty()
            || storage_modules.iter().all(|sm| {
                sm.partition_assignment()
                    .is_none_or(|a| a.ledger_id.is_none() || a.slot_index.is_none())
            })
        {
            return Ok(keep);
        }
        let spans = self.ledger_spans_for_root(data_commitment, migration_height, span_cache)?;
        if spans.is_empty() {
            return Ok(keep);
        }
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
                    let Some(assignment) = sm.partition_assignment() else {
                        continue;
                    };
                    let (Some(ledger_id), Some(slot_index)) =
                        (assignment.ledger_id, assignment.slot_index)
                    else {
                        continue;
                    };
                    if ledger_id != u32::from(span.ledger) {
                        continue;
                    }
                    // `contains_offset` and the helper multiply `slot * num_chunks`
                    // in `u64`. Debug builds panic on overflow. Release builds wrap.
                    // A product that does not fit is not this slot.
                    if (slot_index as u64)
                        .checked_mul(sm.partition_chunks())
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
                    if indexed.is_some() && !names_this_chunk {
                        keep_offset = true;
                        break 'spans;
                    }
                    if !sm.is_data_chunk_persisted_at(partition_offset) {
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

    /// Ledger spans this root's txs occupy at or below `migration_height`.
    ///
    /// A Publish-targeted tx is included on Submit, so `included_height` is
    /// that Submit block. Promotion adds a separate Publish span.
    /// Term-ledger txs are placed on their own ledger at `included_height`.
    fn ledger_spans_for_root(
        &self,
        data_commitment: DataCommitment,
        migration_height: u64,
        span_cache: &mut PruneSpanCache,
    ) -> eyre::Result<Vec<TxLedgerSpan>> {
        let headers = self.db.view_cache_eyre(|tx| {
            let Some(cached) = tx.get::<CachedDataRoots>(data_commitment)? else {
                return Ok(Vec::new());
            };
            let consensus_tx = self.db.tx()?;
            let mut headers = Vec::with_capacity(cached.txid_set.len());
            for tx_id in &cached.txid_set {
                #[cfg(test)]
                prune_timing::record(prune_timing::Read::RootHeader);
                if let Some(header) = tx_header_by_txid(&consensus_tx, tx_id)? {
                    headers.push(header);
                }
            }
            Ok(headers)
        })?;
        let mut spans = Vec::new();
        for header in &headers {
            for (ledger, height) in Self::inclusion_placements(header, migration_height) {
                if let Some(span) = self.tx_span_in_block(header.id, ledger, height, span_cache)? {
                    spans.push(span);
                }
            }
        }
        Ok(spans)
    }

    /// `(ledger, height)` pairs whose chunk range this tx occupies.
    fn inclusion_placements(
        header: &DataTransactionHeader,
        migration_height: u64,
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
        if let Some(height) = header.promoted_height()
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
    fn block_ledger_walk(
        &self,
        ledger: DataLedger,
        height: u64,
    ) -> eyre::Result<Option<BlockLedgerWalk>> {
        let Some(block) = self.onchain_header_at_height(height)? else {
            return Ok(None);
        };
        let Some(start) = self.ledger_chunk_start(&block, ledger)? else {
            return Ok(None);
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

    /// Ledger offset where `block` starts appending to `ledger`.
    ///
    /// Height 0 starts at 0. A missing previous header is `None` (do not
    /// guess 0). A previous block that has no such ledger started it here.
    fn ledger_chunk_start(
        &self,
        block: &IrysBlockHeader,
        ledger: DataLedger,
    ) -> eyre::Result<Option<LedgerChunkOffset>> {
        if block.height == 0 {
            return Ok(Some(LedgerChunkOffset::from(0_u64)));
        }
        let Some(prev) = self.onchain_header_at_height(block.height - 1)? else {
            return Ok(None);
        };
        Ok(Some(LedgerChunkOffset::from(
            prev.ledger_total_chunks(ledger),
        )))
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

    #[cfg(test)]
    fn arm_prune_recheck_pause(&self) {
        let pause = &self.prune_recheck_pause;
        *pause.release.lock().unwrap() = false;
        *pause.arrived.lock().unwrap() = false;
        *pause.armed.lock().unwrap() = true;
    }

    #[cfg(test)]
    fn wait_for_prune_recheck_pause(&self, timeout: std::time::Duration) -> bool {
        let pause = &self.prune_recheck_pause;
        let guard = pause.arrived.lock().unwrap();
        let (guard, _) = pause
            .arrived_cv
            .wait_timeout_while(guard, timeout, |arrived| !*arrived)
            .unwrap();
        *guard
    }

    #[cfg(test)]
    fn release_prune_recheck_pause(&self) {
        let pause = &self.prune_recheck_pause;
        *pause.release.lock().unwrap() = true;
        pause.release_cv.notify_all();
    }

    #[cfg(test)]
    fn wait_if_prune_recheck_paused(&self) {
        let pause = &self.prune_recheck_pause;
        {
            let mut armed = pause.armed.lock().unwrap();
            if !*armed {
                return;
            }
            *armed = false;
        }
        {
            let mut arrived = pause.arrived.lock().unwrap();
            *arrived = true;
            pause.arrived_cv.notify_all();
        }
        let mut release = pause.release.lock().unwrap();
        while !*release {
            release = pause.release_cv.wait(release).unwrap();
        }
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

    #[tracing::instrument(level = "trace", skip_all, fields(prune_height))]
    fn prune_data_root_cache(
        &self,
        prune_height: u64,
        live: &dyn Fn(DataLedger, usize) -> bool,
    ) -> eyre::Result<()> {
        // Per-eviction observability state, buffered inside the write tx and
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

        let signer = self.config.irys_signer();
        let local_addr = signer.address();

        // Collect eviction candidates under a short RO txn (random seek + wraparound),
        // then apply deletes in gated write batches so the cache writer gate is
        // released between batches rather than held for the whole table scan.
        let mut candidates: Vec<EvictionRecord> = Vec::new();
        {
            let tx = self.db.cache().begin_ro()?;
            let consensus_tx = self.db.tx()?;
            let mut cursor = tx.cursor_read::<CachedDataRoots>()?;
            let seek_key = DataCommitment(H256::random());
            let mut walker = cursor.walk(Some(seek_key))?;
            let mut wrapped = false;
            loop {
                while let Some((data_commitment, cached)) = walker.next().transpose()? {
                    // The wrap stops at the seek key so no root is visited twice.
                    if wrapped && data_commitment >= seek_key {
                        break;
                    }
                    if candidates.len() >= MAX_EVICTIONS_PER_RUN {
                        warn!(
                            candidates = candidates.len(),
                            "Hit max eviction limit collecting prune_data_root_cache candidates, will continue next cycle"
                        );
                        break;
                    }

                    let state = Self::cdr_eviction_state(&consensus_tx, &cached, prune_height)?;
                    if !state.evictable {
                        continue;
                    }
                    if Self::has_local_ingress_proof(tx.inner(), data_commitment, local_addr)? {
                        continue;
                    }

                    candidates.push(EvictionRecord {
                        data_commitment,
                        block_set: cached.block_set,
                        txid_set_size: cached.txid_set.len(),
                        inclusion_max_height: state.inclusion_max_height,
                        expiry_height: cached.expiry_height,
                        horizon: state.horizon,
                    });
                }
                if wrapped || candidates.len() >= MAX_EVICTIONS_PER_RUN {
                    break;
                }
                wrapped = true;
                walker = cursor.walk(None)?;
            }
            drop(walker);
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
        let mut cleared: HashSet<DataCommitment> = HashSet::new();
        for rec in &candidates {
            if !self
                .db
                .view_cache_eyre(|tx| Self::has_cached_bodies(tx.inner(), rec.data_commitment))?
            {
                continue;
            }
            let spans =
                self.ledger_spans_for_root(rec.data_commitment, u64::MAX, &mut span_cache)?;
            if spans_touch_live_slot(&spans, chunks_per_partition, live) {
                debug!(data_commitment = %rec.data_commitment, "Deferring eviction of a root with cached bodies on a live slot");
            } else {
                cleared.insert(rec.data_commitment);
            }
        }

        let mut chunks_pruned: u64 = 0;
        let mut applied: Vec<EvictionRecord> = Vec::new();
        for batch in candidates.chunks(256) {
            let mut batch_applied: Vec<EvictionRecord> = Vec::new();
            let mut batch_chunks: u64 = 0;
            self.db
                .update_cache_eyre_at("cache_service.prune_data_root_cache", |write_tx| {
                    let consensus_tx = self.db.tx()?;
                    for rec in batch {
                        // Re-validate under the write txn: the root may have been
                        // re-cached, gained a local proof, or left its eviction
                        // horizon between the RO scan and this gated write.
                        let Some(cached) = write_tx.get::<CachedDataRoots>(rec.data_commitment)?
                        else {
                            continue;
                        };
                        let state = Self::cdr_eviction_state(&consensus_tx, &cached, prune_height)?;
                        if !state.evictable
                            || Self::has_local_ingress_proof(
                                write_tx.inner(),
                                rec.data_commitment,
                                local_addr,
                            )?
                        {
                            continue;
                        }
                        // Bodies arrived since the filter, or sit on a live
                        // slot: keep the root until a later epoch.
                        if !cleared.contains(&rec.data_commitment)
                            && Self::has_cached_bodies(write_tx.inner(), rec.data_commitment)?
                        {
                            continue;
                        }
                        write_tx.delete::<IngressProofs>(rec.data_commitment, None)?;
                        batch_chunks = batch_chunks.saturating_add(
                            delete_cached_chunks_by_data_root(write_tx, rec.data_commitment)?,
                        );
                        irys_database::delete_ingress_leaves_by_data_root(
                            write_tx,
                            rec.data_commitment,
                        )?;
                        write_tx.delete::<CachedDataRoots>(rec.data_commitment, None)?;
                        // Fresh values from the write txn, not the scan snapshot,
                        // so post-commit logging reflects what was actually deleted.
                        batch_applied.push(EvictionRecord {
                            data_commitment: rec.data_commitment,
                            block_set: cached.block_set,
                            txid_set_size: cached.txid_set.len(),
                            inclusion_max_height: state.inclusion_max_height,
                            expiry_height: cached.expiry_height,
                            horizon: state.horizon,
                        });
                    }
                    Ok(())
                })?;
            chunks_pruned = chunks_pruned.saturating_add(batch_chunks);
            applied.extend(batch_applied);
        }

        // Post-commit: only report what actually persisted in a committed write batch.
        for entry in &applied {
            info!(
                data_commitment = %entry.data_commitment,
                block_set_size = entry.block_set.len(),
                txid_set_size = entry.txid_set_size,
                last_inclusion_height = ?entry.inclusion_max_height,
                expiry_height = ?entry.expiry_height,
                horizon = ?entry.horizon,
                %prune_height,
                has_local_proof = false,
                "cached_data_root.evict"
            );
            debug!(
                data_commitment = %entry.data_commitment,
                block_set = ?entry.block_set,
                "cached_data_root.evict.block_set"
            );
            metrics::record_cached_data_root_evicted();
        }
        debug!(data_commitment.chunks_pruned = ?chunks_pruned, "Pruned chunks");

        Ok(())
    }

    /// Background scrub of `CachedDataRoot.txid_set` after mempool prune / reorg.
    /// Keeps any txid that is migrated (`IrysDataTxMetadata`) or still in the
    /// canonical tree window (confirmed but not yet migrated).
    fn spawn_prune_txids_task(&self, by_data_commitment: HashMap<DataCommitment, Vec<H256>>) {
        let clone = self.clone();
        std::thread::spawn(move || {
            // catch_unwind so a panic inside the body still drives a
            // `PruneTxidsCompleted` back to the actor; without it the
            // `txid_prune_running` flag stays `true` forever and the queue
            // jams permanently.  `AssertUnwindSafe` is sound here — the
            // captured `clone` is `Send + Clone`, and on the panic path we
            // immediately stop using it after the catch.
            let result: eyre::Result<()> =
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    clone.prune_txids_from_cached_data_roots(&by_data_commitment)
                })) {
                    Ok(r) => r,
                    Err(payload) => {
                        let msg = panic_payload_string(payload);
                        error!(custom.panic = %msg, "spawn_prune_txids_task body panicked");
                        Err(eyre::eyre!("spawn_prune_txids_task panicked: {msg}"))
                    }
                };

            let completion = match &result {
                Ok(_) => Ok(()),
                Err(e) => Err(eyre::eyre!(e.to_string())),
            };
            if let Err(e) = result {
                warn!("Failed to prune stale txids from CachedDataRoots: {}", e);
            }
            if let Err(e) = clone
                .cache_sender
                .send_traced(CacheServiceAction::PruneTxidsCompleted(completion))
            {
                warn!(custom.error = ?e, "Failed to notify PruneTxidsCompleted");
            }
        });
    }

    /// Retrying scrub body: one-shot batches must not be dropped on tree-lock
    /// deferral (stale `txid_set` entries would pin data roots).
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
            let tree_set: HashSet<H256> = {
                let tree = match self.block_tree_guard.try_read() {
                    Ok(tree) => tree,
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
                        return Err(eyre::eyre!(
                            "block tree lock poisoned during the txid scrub"
                        ));
                    }
                };
                let (canonical, _) = tree.get_canonical_chain();
                drop(tree);
                let mut set = HashSet::new();
                for entry in &canonical {
                    for tx_ids in entry.header().get_data_ledger_tx_ids()?.into_values() {
                        set.extend(tx_ids);
                    }
                }
                set
            };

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
                let mut removal_set: HashSet<H256> = HashSet::new();
                let mut raced_confirmed: usize = 0;
                for tx_id in txids_to_remove {
                    if get_data_tx_metadata(&consensus_tx, tx_id)?.is_some() || tree_set.contains(tx_id) {
                        raced_confirmed += 1;
                        continue;
                    }
                    removal_set.insert(*tx_id);
                }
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

    /// Scans ingress proofs with capacity-aware deletion and regeneration:
    /// - (a) Promoted + expired: delete
    /// - (b) Unpromoted + expired + at capacity: delete, except a proof this
    ///   node produced while a cached body for that root is still unpersisted,
    ///   or while a live Submit module here durably stores the full
    ///   placement. That proof is reanchored. The cap is for chunk bytes; the
    ///   proof row is what keeps those bytes servable. An expired Submit slot
    ///   fails the stored-copy check, so the proof stops once the cache
    ///   bodies are gone.
    /// - (c) Unpromoted + expired + under capacity + local author: regenerate
    /// - (d) Unpromoted + not expired + local author, anchored on a block in
    ///   the window that is not canonical: reanchor where (b) or (c) would
    ///   reanchor, never delete. A producer skips that anchor, so until the
    ///   reanchor the proof cannot promote the tx.
    ///
    /// [`Self::restore_submit_ingress_proofs`] recreates a local proof that is
    /// already gone; `prune_cache` runs it after chunk reclamation.
    #[tracing::instrument(level = "trace", skip_all)]
    fn prune_ingress_proofs(&self) -> eyre::Result<()> {
        // A stable prefix of still-valid proofs must not consume the budget
        // on every pass. Start at a random key and wrap once. The cap stays.
        self.prune_ingress_proofs_limited(DataCommitment(H256::random()), MAX_PROOF_CHECKS_PER_RUN)
    }

    /// Scan at most `max_checks` proofs, starting at `seek_key` and wrapping
    /// once. Every record counts, valid or not. The wrap stops at `seek_key`
    /// so a proof is not visited twice.
    fn prune_ingress_proofs_limited(
        &self,
        seek_key: DataCommitment,
        max_checks: usize,
    ) -> eyre::Result<()> {
        let signer = self.config.irys_signer();
        let local_addr = signer.address();
        let tx = self.db.cache().begin_ro()?;
        let consensus_tx = self.db.tx()?;
        let mut cursor = tx.cursor_read::<IngressProofs>()?;
        let mut walker = cursor.walk(Some(seek_key))?;
        let mut wrapped = false;
        // Carries the full proof content so the delete phase can compare before deleting
        // (closes the TOCTOU window: a fresh proof stored between the scan and the delete
        // will not match the scanned content and will be preserved). The bool flags an
        // orphan deletion (no `CachedDataRoots` entry at scan time); for those the delete
        // phase also re-checks the root is still absent, so a root re-cached between scan
        // and delete keeps its proof.
        let mut to_delete: Vec<(DataCommitment, CompactCachedIngressProof, bool)> = Vec::new();
        let mut to_reanchor: Vec<IngressProof> = Vec::new();
        let mut to_regen: Vec<IngressProof> = Vec::new();
        let mut processed = 0_usize;
        // Local unpromoted proofs whose cached bodies are already persisted
        // (or gone). Stored-copy IO runs after `tx` is dropped so a module
        // scan cannot pin MDBX free-page reclamation. The bool is true when
        // the anchor is expired: only then does a missing stored copy delete
        // the proof.
        let mut stored_copy_candidates: Vec<(
            DataCommitment,
            CompactCachedIngressProof,
            IngressProof,
            RegenAction,
            bool,
        )> = Vec::new();
        let max_cache_size_bytes = &self.config.node_config.cache.max_cache_size_bytes;

        // Determine if cache is at capacity based on the CachedChunks table
        let (chunk_count, chunk_cache_size) =
            get_cache_size::<CachedChunks, _>(tx.inner(), self.config.consensus.chunk_size)?;
        let at_capacity = chunk_cache_size >= *max_cache_size_bytes;
        debug!(
            "Cache is {} at capacity - capacity: {}B, size {}B ({} chunks)",
            if at_capacity { "" } else { "not" },
            &max_cache_size_bytes,
            chunk_cache_size,
            &chunk_count
        );

        loop {
            while let Some((data_commitment, compact)) = walker.next().transpose()? {
                if wrapped && data_commitment >= seek_key {
                    break;
                }
                if processed >= max_checks {
                    break;
                }
                processed += 1;
                let CachedIngressProof { address, proof } = compact.0.clone();

                // Associated txids
                let Some(cached_data_root) = cached_data_root_by_commitment(&tx, data_commitment)?
                else {
                    debug!(ingress_proof.data_commitment = ?data_commitment, "Proof has no cached data root; marking for deletion");
                    to_delete.push((data_commitment, compact, true));
                    continue;
                };

                let check_result = ChunkIngressServiceInner::is_ingress_proof_expired_static(
                    &self.block_tree_guard,
                    &self.db,
                    &self.config,
                    &proof,
                );
                let anchor_expired = check_result.expired_or_invalid;
                let is_locally_produced = address == local_addr;
                // The expiry check accepts an anchor on a fork block, because
                // that fork can still become canonical, so the proof is not
                // deleted. But a producer includes only a proof with a
                // canonical anchor, so this node reanchors its own proof.
                let local_anchor_off_canonical_chain = !anchor_expired
                    && is_locally_produced
                    && !self.anchor_is_canonical_in_window(&proof);
                if !anchor_expired && !local_anchor_off_canonical_chain {
                    continue;
                }
                let mut any_unpromoted = false;
                for txid in cached_data_root.txid_set.iter() {
                    if let Some(tx_header) = tx_header_by_txid(&consensus_tx, txid)?
                        && tx_header.promoted_height().is_none()
                    {
                        any_unpromoted = true;
                        debug!(ingress_proof.data_commitment = ?data_commitment, tx.id = ?tx_header.id, "Found unpromoted tx for data root");
                        break;
                    }
                }

                if local_anchor_off_canonical_chain {
                    // This node's proof, anchored inside the window but off
                    // the canonical chain. Reanchor it only where an expired
                    // proof would be reanchored; never delete it.
                    if !any_unpromoted {
                        continue;
                    }
                    if !at_capacity
                        || self.cached_body_still_unpersisted(tx.inner(), data_commitment)?
                    {
                        to_reanchor.push(proof);
                        debug!(ingress_proof.data_commitment = ?data_commitment, cache.at_capacity = at_capacity, "Marking local proof for reanchoring; its anchor is not on the canonical chain");
                    } else {
                        stored_copy_candidates.push((
                            data_commitment,
                            compact,
                            proof,
                            RegenAction::Reanchor,
                            false,
                        ));
                    }
                    continue;
                }

                if at_capacity {
                    // The cap is for chunk bytes. A local unpromoted proof
                    // stays while it fences cached bodies no module has
                    // persisted (deleting it would leave those bytes
                    // unprotected), or while live Submit modules here hold
                    // this miner's assigned ranges and this node is staked:
                    // that miner can still serve those chunks and re-sign.
                    if !(is_locally_produced && any_unpromoted) {
                        to_delete.push((data_commitment, compact, false));
                        debug!(ingress_proof.data_commitment = ?data_commitment, cache.at_capacity = true, "Marking expired proof for deletion (at capacity)");
                    } else if self.cached_body_still_unpersisted(tx.inner(), data_commitment)? {
                        match check_result.regeneration_action {
                            RegenAction::Reanchor => {
                                to_reanchor.push(proof);
                                debug!(ingress_proof.data_commitment = ?data_commitment, cache.at_capacity = true, "Marking expired local proof for reanchoring; cached bodies are unpersisted");
                            }
                            RegenAction::Regenerate => {
                                to_regen.push(proof);
                                debug!(ingress_proof.data_commitment = ?data_commitment, cache.at_capacity = true, "Marking expired local proof for full regeneration; cached bodies are unpersisted");
                            }
                            RegenAction::DoNotRegenerate => {
                                error!(
                                    "Cache is at capacity and the local proof for data root {} is expired with unpromoted txs (cached bodies are unpersisted), but it does not meet reanchoring or regeneration criteria. Leaving the proof in place.",
                                    &data_commitment
                                );
                            }
                        }
                    } else {
                        stored_copy_candidates.push((
                            data_commitment,
                            compact,
                            proof,
                            check_result.regeneration_action,
                            true,
                        ));
                    }
                } else if is_locally_produced && any_unpromoted {
                    match check_result.regeneration_action {
                        RegenAction::Reanchor => {
                            to_reanchor.push(proof);
                            debug!(ingress_proof.data_commitment = ?data_commitment, cache.at_capacity = false, "Marking expired local proof for reanchoring");
                        }
                        RegenAction::Regenerate => {
                            to_regen.push(proof);
                            debug!(ingress_proof.data_commitment = ?data_commitment, cache.at_capacity = false, "Marking expired local proof for full regeneration");
                        }
                        RegenAction::DoNotRegenerate => {
                            error!(
                                "We're under capacity, and the proof is expired and local with unpromoted txs, but proof with data root {} does not meet reanchoring or regeneration criteria. This should not happen.",
                                &data_commitment
                            );
                        }
                    }
                } else {
                    // Not local + expired: delete
                    to_delete.push((data_commitment, compact, false));
                    debug!(ingress_proof.data_commitment = ?data_commitment, cache.at_capacity = false, "Marking expired proof for deletion (remote or fully-promoted)");
                }
            }
            if wrapped || processed >= max_checks {
                break;
            }
            wrapped = true;
            walker = cursor.walk(None)?;
        }

        // Release the scan's read transaction (and its walker/cursor) before the
        // per-proof write-tx loop below. Holding a long-lived reader open across
        // up to MAX_PROOF_CHECKS_PER_RUN short write txns would pin the MVCC
        // snapshot and hold back MDBX free-page reclamation; nothing past the scan
        // reads from `tx` (stored-copy module IO and the delete/reanchor/regen
        // loops open their own txns).
        drop(walker);
        drop(cursor);
        drop(tx);
        drop(consensus_tx);

        if !stored_copy_candidates.is_empty() {
            let modules = self.proof_submit_modules();
            for (data_commitment, compact, proof, regen, anchor_expired) in stored_copy_candidates {
                if !anchor_expired {
                    if self.live_submit_modules_hold_assigned_ranges(
                        &modules,
                        data_commitment,
                        &proof,
                    ) {
                        to_reanchor.push(proof);
                        debug!(ingress_proof.data_commitment = ?data_commitment, cache.at_capacity = true, "Marking local proof for reanchoring; its anchor is not on the canonical chain and live Submit modules store its assigned ranges");
                    }
                    continue;
                }
                if self.live_submit_modules_hold_assigned_ranges(&modules, data_commitment, &proof)
                {
                    info!(
                        ingress_proof.data_commitment = ?data_commitment,
                        "Keeping expired local ingress proof at cache capacity: live Submit modules store its assigned ranges"
                    );
                    metrics::record_ingress_proof_kept_stored_copy();
                    match regen {
                        RegenAction::Reanchor => {
                            to_reanchor.push(proof);
                            debug!(ingress_proof.data_commitment = ?data_commitment, cache.at_capacity = true, "Marking expired local proof for reanchoring; live Submit modules store its assigned ranges");
                        }
                        RegenAction::Regenerate => {
                            to_regen.push(proof);
                            debug!(ingress_proof.data_commitment = ?data_commitment, cache.at_capacity = true, "Marking expired local proof for full regeneration; live Submit modules store its assigned ranges");
                        }
                        RegenAction::DoNotRegenerate => {
                            error!(
                                "Cache is at capacity and the local proof for data root {} is expired with unpromoted txs (live Submit modules store its assigned ranges), but it does not meet reanchoring or regeneration criteria. Leaving the proof in place.",
                                &data_commitment
                            );
                        }
                    }
                } else {
                    to_delete.push((data_commitment, compact, false));
                    debug!(ingress_proof.data_commitment = ?data_commitment, cache.at_capacity = true, "Marking expired proof for deletion (at capacity)");
                }
            }
        }

        // Delete expired proofs — per-signer to avoid wiping other signers' rows on the same
        // data_commitment. Content-aware delete closes the TOCTOU window: a fresh proof stored
        // between the scan and this delete will not match the scanned value and is preserved.
        if !to_delete.is_empty() {
            let mut deleted_count = 0_usize;
            for (root, scanned, is_orphan) in to_delete.iter() {
                match self.db.update_cache_eyre(|rw_tx| {
                    // Orphan deletions were scheduled because the data root had no
                    // `CachedDataRoots` entry at scan time. Re-check inside the write tx:
                    // if the root was re-cached since the scan, keep its proof.
                    if *is_orphan && rw_tx.get::<CachedDataRoots>(*root)?.is_some() {
                        return Ok(false);
                    }
                    delete_ingress_proof_if_unchanged(rw_tx, *root, scanned.clone())
                }) {
                    Ok(true) => deleted_count += 1,
                    Ok(false) => {
                        debug!(
                            ingress_proof.data_commitment = ?root,
                            "Skipping stale delete: proof was refreshed or data root re-cached since scan"
                        );
                    }
                    Err(e) => {
                        warn!(ingress_proof.data_commitment = ?root, "Failed to remove ingress proof: {e}");
                    }
                }
            }
            if deleted_count > 0 {
                info!(
                    proofs.deleted = deleted_count,
                    "Deleted expired ingress proofs"
                );
            }
        }

        // Regenerate local expired proofs (only when under capacity)
        for proof in to_reanchor.iter() {
            if let Err(error) = reanchor_and_store_ingress_proof(
                &self.block_tree_guard,
                &self.db,
                &self.config,
                &signer,
                proof,
                &self.gossip_broadcast,
                &self.ingress_proof_generation_state,
            ) {
                if error.is_benign() {
                    debug!(ingress_proof.data_commitment = ?proof, "Skipped ingress proof reanchoring: {error}");
                } else {
                    warn!(ingress_proof.data_commitment = ?proof, "Failed to regenerate ingress proof: {error}");
                }
            }
        }

        for proof in to_regen.iter() {
            let data_commitment = proof.data_commitment(&self.config.data_tree_geometry())?;
            if let Err(error) = generate_and_store_ingress_proof(
                &self.block_tree_guard,
                &self.db,
                &self.config,
                data_commitment,
                proof.chunk_start,
                proof.chunk_end,
                None,
                &self.gossip_broadcast,
                &self.ingress_proof_generation_state,
            ) {
                if error.is_benign() {
                    debug!(ingress_proof.data_commitment = ?data_commitment, "Skipped ingress proof regeneration: {error}");
                } else {
                    warn!(ingress_proof.data_commitment = ?data_commitment, "Failed to regenerate ingress proof: {error}");
                }
            }
        }

        if !to_reanchor.is_empty() {
            info!(
                proofs.regenerated = to_reanchor.len(),
                "Reanchored expired local ingress proofs"
            );
        }

        Ok(())
    }

    /// True when `proof`'s anchor is a canonical block inside the anchor
    /// window that [`ChunkIngressServiceInner::is_ingress_proof_expired_static`]
    /// uses. A producer includes only such a proof. A failed lookup counts as
    /// canonical, so it changes nothing.
    fn anchor_is_canonical_in_window(&self, proof: &IngressProof) -> bool {
        let Some(latest_height) = self.block_tree_guard.latest_canonical_block_height() else {
            return true;
        };
        let min_anchor_height = latest_height.saturating_sub(
            self.config
                .consensus
                .mempool
                .ingress_proof_anchor_expiry_depth as u64,
        );
        validate_ingress_proof_anchor_for_inclusion(
            &self.block_tree_guard,
            &self.db,
            min_anchor_height,
            proof,
        )
        .unwrap_or_else(|error| {
            warn!(ingress_proof.data_tree_root = ?proof.data_tree_root, "Failed to check the ingress proof anchor against the canonical chain: {error}");
            true
        })
    }

    /// Local modules whose stored copy keeps or restores this node's proof:
    /// those assigned to a live Submit slot. Empty while this node is not
    /// staked: it cannot re-sign, and peers reject an unstaked signer's proof,
    /// so no module read can help. Stake and slot liveness are copied out of
    /// the canonical epoch snapshot and the block-tree lock is dropped before
    /// the caller does any storage-module IO.
    fn proof_submit_modules(&self) -> Vec<Arc<StorageModule>> {
        let local_address = self.config.irys_signer().address();
        let slot_live: Vec<bool> = {
            let block_tree = self.block_tree_guard.read();
            let epoch_snapshot = block_tree.canonical_epoch_snapshot();
            if !epoch_snapshot.is_staked(local_address) {
                return Vec::new();
            }
            epoch_snapshot.ledgers[DataLedger::Submit]
                .get_slots()
                .iter()
                .map(|slot| !slot.is_expired)
                .collect()
        };
        let submit_ledger_id = u32::from(DataLedger::Submit);
        self.storage_modules_guard
            .read()
            .iter()
            .filter(|sm| {
                sm.partition_assignment().is_some_and(|assignment| {
                    assignment.ledger_id == Some(submit_ledger_id)
                        && assignment
                            .slot_index
                            .is_some_and(|slot_index| submit_slot_is_live(&slot_live, slot_index))
                })
            })
            .cloned()
            .collect()
    }

    /// True when live Submit modules persist every assigned slot range that
    /// this miner still owes for an unpromoted canonical placement. An
    /// unreadable placement counts as held so a read error cannot delete the
    /// local proof.
    fn live_submit_modules_hold_assigned_ranges(
        &self,
        modules: &[Arc<StorageModule>],
        data_commitment: DataCommitment,
        proof: &IngressProof,
    ) -> bool {
        if modules.is_empty() {
            return false;
        }
        let resolve = || -> eyre::Result<bool> {
            let (latest_hash, latest_height, latest_timestamp, epoch_snapshot) = {
                let block_tree = self.block_tree_guard.read();
                let latest = block_tree.get_latest_canonical_entry();
                (
                    latest.block_hash(),
                    latest.height(),
                    latest.header().timestamp.to_secs(),
                    block_tree.canonical_epoch_snapshot(),
                )
            };
            let Some(cached) = self.db.view_cache_eyre(|tx| {
                irys_database::cached_data_root_by_commitment(tx, data_commitment)
            })?
            else {
                return Ok(false);
            };
            let promoted =
                crate::block_producer::ledger_expiry::resolve_promotion_heights_on_branch(
                    &cached.txid_set,
                    latest_hash,
                    latest_height.saturating_add(1),
                    &self.config,
                    &self.block_tree_guard,
                    &self.db,
                )?;
            let consensus_tx = self.db.tx()?;
            let mut canonical_placements = Vec::new();
            for txid in cached.txid_set {
                if promoted.contains_key(&txid) {
                    continue;
                }
                let Some(header) = tx_header_by_txid(&consensus_tx, &txid)? else {
                    continue;
                };
                if let Some(range) = crate::tx_inclusion::find_canonical_ledger_range(
                    &txid,
                    latest_height,
                    self.config.consensus.block_migration_depth,
                    self.config.consensus.chunk_size,
                    &self.block_tree_guard,
                    &self.db,
                )? {
                    canonical_placements.push((
                        u64::from(range.start()),
                        self.config
                            .data_tree_geometry()
                            .chunk_count(header.data_size)?,
                    ));
                }
            }
            let assigned = crate::ingress_proof_coverage::assigned_slot_ranges_to_prove(
                &self.config,
                latest_timestamp,
                &epoch_snapshot,
                self.config.irys_signer().address(),
                &canonical_placements,
            );
            if assigned.is_empty() {
                return Ok(false);
            }
            for range in assigned {
                let mut held = false;
                for storage_module in modules {
                    if !storage_module
                        .partition_assignment()
                        .is_some_and(|assignment| {
                            assignment.slot_index == usize::try_from(range.slot_index).ok()
                        })
                    {
                        continue;
                    }
                    match storage_module.holds_persisted_range(
                        data_commitment,
                        proof.data_size,
                        range.chunk_start,
                        range.chunk_end,
                    ) {
                        Ok(true) => {
                            held = true;
                            break;
                        }
                        Ok(false) => {}
                        Err(error) => {
                            warn!(
                                chunk.data_commitment = ?data_commitment,
                                storage_module = %storage_module.id,
                                ?error,
                                "Keeping local ingress proof: storage metadata is unreadable"
                            );
                            return Ok(true);
                        }
                    }
                }
                if !held {
                    return Ok(false);
                }
            }
            Ok(true)
        };
        resolve().unwrap_or_else(|error| {
            warn!(
                chunk.data_commitment = ?data_commitment,
                ?error,
                "Keeping local ingress proof: assigned ranges are unreadable"
            );
            true
        })
    }

    /// Recreate this node's missing ingress-proof ranges for unpromoted txs.
    ///
    /// A miner that finished writing a body may have lost its proof to the
    /// cache cap, and generation does not wake again once every offset is
    /// `Data`. Generation reads the compact leaves, not chunk bodies; with
    /// incomplete leaves it returns `IncompleteLeaves` and a later pass tries
    /// again.
    fn restore_submit_ingress_proofs(&self) -> eyre::Result<()> {
        // Same rotation as the proof scan: a random start, wrapped once, so a
        // stable prefix of cached roots does not take the whole budget.
        self.restore_submit_ingress_proofs_limited(
            DataCommitment(H256::random()),
            MAX_RESTORE_CHECKS_PER_RUN,
            MAX_RESTORES_PER_RUN,
        )
        .map(|_| ())
    }

    /// Check at most `max_checks` cached data roots, starting at `seek_key`
    /// and wrapping once, and try at most `max_restores` generations.
    /// Returns the number of generations tried.
    ///
    /// A root is considered when this node is staked, its cached row has a
    /// non-empty `block_set`, and at least one tx is unpromoted. Assigned
    /// canonical slot ranges are tried without the unassigned skip policy and
    /// require a live Submit module to persist them. Otherwise the widest
    /// complete leaf range can be generated from durable compact leaves.
    /// Placement reads run after the database scan transaction is closed.
    fn restore_submit_ingress_proofs_limited(
        &self,
        seek_key: DataCommitment,
        max_checks: usize,
        max_restores: usize,
    ) -> eyre::Result<usize> {
        let modules = self.proof_submit_modules();
        let local_address = self.config.irys_signer().address();
        if max_restores == 0
            || !self
                .block_tree_guard
                .read()
                .canonical_epoch_snapshot()
                .is_staked(local_address)
        {
            return Ok(0);
        }

        let (latest_hash, latest_height, latest_timestamp, epoch_snapshot) = {
            let block_tree = self.block_tree_guard.read();
            let latest_entry = block_tree.get_latest_canonical_entry();
            (
                latest_entry.block_hash(),
                latest_entry.height(),
                latest_entry.header().timestamp.to_secs(),
                block_tree.canonical_epoch_snapshot(),
            )
        };
        let mut candidates: Vec<(DataCommitment, u64, Vec<DataTransactionHeader>)> = Vec::new();
        let mut candidate_txids = BTreeSet::new();
        {
            let tx = self.db.cache().begin_ro()?;
            let consensus_tx = self.db.tx()?;
            let mut cursor = tx.cursor_read::<CachedDataRoots>()?;
            let mut walker = cursor.walk(Some(seek_key))?;
            let mut wrapped = false;
            let mut checked = 0_usize;
            loop {
                while let Some((data_commitment, cached_data_root)) = walker.next().transpose()? {
                    if wrapped && data_commitment >= seek_key {
                        break;
                    }
                    if checked >= max_checks || candidate_txids.len() >= max_checks {
                        break;
                    }
                    checked += 1;
                    // Same CDR gate as ordinary generation
                    // (`should_skip_ingress_proof_generation`) and compact-leaf
                    // backfill. A live Submit copy does not replace it.
                    if cached_data_root.block_set.is_empty() {
                        continue;
                    }
                    let mut unpromoted_headers = Vec::new();
                    let transaction_count = cached_data_root.txid_set.len();
                    let rotation_seed = u64::from_be_bytes(
                        seek_key.0.0[..std::mem::size_of::<u64>()]
                            .try_into()
                            .expect("a data commitment has at least eight bytes"),
                    );
                    let transaction_start = if transaction_count == 0 {
                        0
                    } else {
                        let transaction_count_u64 =
                            u64::try_from(transaction_count).unwrap_or(u64::MAX);
                        usize::try_from(rotation_seed % transaction_count_u64).unwrap_or(0)
                    };
                    // The production caller supplies a fresh random seek key
                    // per pass. Rotate this root by the same key so a root
                    // larger than the transaction budget does not pin every
                    // later pass to the same transaction prefix.
                    for transaction_offset in 0..transaction_count {
                        if candidate_txids.len() >= max_checks {
                            break;
                        }
                        let txid = &cached_data_root.txid_set
                            [(transaction_start + transaction_offset) % transaction_count];
                        if let Some(tx_header) = tx_header_by_txid(&consensus_tx, txid)? {
                            candidate_txids.insert(tx_header.id);
                            unpromoted_headers.push(tx_header);
                        }
                    }
                    if !unpromoted_headers.is_empty() {
                        candidates.push((
                            data_commitment,
                            cached_data_root.data_size,
                            unpromoted_headers,
                        ));
                    }
                }
                if wrapped || checked >= max_checks || candidate_txids.len() >= max_checks {
                    break;
                }
                wrapped = true;
                walker = cursor.walk(None)?;
            }
        }

        // `promoted_height` is a node-local hint and can remain set by a
        // losing fork. Resolve the bounded pass in one current-ancestry walk
        // after closing the cache and consensus read transactions so a
        // reorged Submit transaction remains eligible for range re-signing.
        let candidate_txids = candidate_txids.into_iter().collect::<Vec<_>>();
        let promoted = crate::block_producer::ledger_expiry::resolve_promotion_heights_on_branch(
            &candidate_txids,
            latest_hash,
            latest_height.saturating_add(1),
            &self.config,
            &self.block_tree_guard,
            &self.db,
        )?;
        for (_, _, headers) in &mut candidates {
            headers.retain(|header| !promoted.contains_key(&header.id));
        }
        candidates.retain(|(_, _, headers)| !headers.is_empty());

        let mut attempted = 0_usize;
        'candidates: for (data_commitment, data_size, unpromoted_headers) in candidates {
            let mut canonical_placements = Vec::new();
            for tx_header in unpromoted_headers {
                let ledger_range = crate::tx_inclusion::find_canonical_ledger_range(
                    &tx_header.id,
                    latest_height,
                    self.config.consensus.block_migration_depth,
                    self.config.consensus.chunk_size,
                    &self.block_tree_guard,
                    &self.db,
                )?;
                let chunk_count = self
                    .config
                    .data_tree_geometry()
                    .chunk_count(tx_header.data_size)?;
                if let Some(ledger_range) = ledger_range {
                    canonical_placements.push((u64::from(ledger_range.start()), chunk_count));
                }
            }
            let assigned_needs = crate::ingress_proof_coverage::assigned_slot_ranges_to_prove(
                &self.config,
                latest_timestamp,
                &epoch_snapshot,
                local_address,
                &canonical_placements,
            );
            let local_proofs = self.db.view_cache_eyre(|tx| {
                irys_database::ingress_proofs_by_commitment_signer(
                    tx,
                    data_commitment,
                    local_address,
                )
            })?;
            let usable_own_proofs = local_proofs
                .into_iter()
                .filter(|compact| self.anchor_is_canonical_in_window(&compact.proof))
                .map(|compact| compact.proof.clone())
                .collect::<Vec<_>>();
            let held_leaves = crate::ingress_proof_coverage::held_ingress_leaves(
                &self.db,
                &modules,
                data_commitment,
                data_size,
                local_address,
                &canonical_placements,
                self.config.consensus.chunk_size,
                None,
                || record_restore_ingress_body_read(data_commitment),
            )?;
            let assigned = !assigned_needs.is_empty();
            let needs = assigned.then_some(assigned_needs.as_slice());
            let remaining_budget = (max_restores - attempted).min(usize::from(
                irys_database::MAX_STORED_INGRESS_PROOFS_PER_SIGNER,
            ));
            let mut restore_error = None;
            let generated = crate::ingress_proof_coverage::sign_held_ingress_proof_runs(
                held_leaves,
                needs,
                &usable_own_proofs,
                remaining_budget,
                |chunk_start, chunk_end, _, contains_assigned_range| {
                    if !contains_assigned_range {
                        match self.unassigned_restore_has_enough_covering_proofs(
                            data_commitment,
                            local_address,
                            chunk_start,
                            chunk_end,
                            latest_height,
                            &epoch_snapshot,
                        ) {
                            Ok(true) => return false,
                            Ok(false) => {}
                            Err(error) => {
                                restore_error = Some(error);
                                return false;
                            }
                        }
                    }
                    let Some(generation_lease) = self
                        .ingress_proof_generation_state
                        .try_acquire(data_commitment, chunk_start)
                    else {
                        metrics::record_ingress_proof_restore("skipped");
                        return true;
                    };
                    let selected_range = [(chunk_start, chunk_end)];
                    let loaded_leaves = match crate::ingress_proof_coverage::held_ingress_leaves(
                        &self.db,
                        &modules,
                        data_commitment,
                        data_size,
                        local_address,
                        &canonical_placements,
                        self.config.consensus.chunk_size,
                        Some(&selected_range),
                        || record_restore_ingress_body_read(data_commitment),
                    ) {
                        Ok(leaves) => leaves,
                        Err(error) => {
                            restore_error = Some(error);
                            return true;
                        }
                    };
                    let Some(leaves) = (chunk_start..chunk_end)
                        .map(|offset| loaded_leaves.get(&offset).copied())
                        .collect::<Option<Vec<_>>>()
                    else {
                        metrics::record_ingress_proof_restore("skipped");
                        return true;
                    };
                    match crate::chunk_ingress_service::ingress_proofs::generate_and_store_ingress_proof_from_leaves(
                        &self.block_tree_guard,
                        &self.db,
                        &self.config,
                        data_commitment,
                        chunk_start,
                        chunk_end,
                        None,
                        leaves,
                        &self.gossip_broadcast,
                        generation_lease,
                    ) {
                        Ok((_, StoreOutcome::Stored | StoreOutcome::Replaced)) => {
                            metrics::record_ingress_proof_restore("restored");
                            info!(
                                ingress_proof.data_commitment = ?data_commitment,
                                proof.chunk_start = chunk_start,
                                proof.chunk_end = chunk_end,
                                proof.assigned = assigned,
                                "Restored ingress proof run"
                            );
                        }
                        Ok(_) => {
                            metrics::record_ingress_proof_restore("skipped");
                        }
                        Err(error) if error.is_benign() => {
                            metrics::record_ingress_proof_restore("skipped");
                            debug!(ingress_proof.data_commitment = ?data_commitment, "Skipped ingress proof restore: {error}");
                        }
                        Err(error) => {
                            metrics::record_ingress_proof_restore("failed");
                            warn!(ingress_proof.data_commitment = ?data_commitment, "Failed to restore ingress proof: {error}");
                        }
                    }
                    true
                },
            );
            if let Some(error) = restore_error {
                return Err(error);
            }
            attempted += generated;
            if attempted >= max_restores {
                break 'candidates;
            }
        }
        Ok(attempted)
    }

    fn unassigned_restore_has_enough_covering_proofs(
        &self,
        data_commitment: DataCommitment,
        local_address: irys_types::IrysAddress,
        chunk_start: u32,
        chunk_end: u32,
        latest_height: u64,
        epoch_snapshot: &EpochSnapshot,
    ) -> eyre::Result<bool> {
        let minimum_anchor_height = latest_height.saturating_sub(
            u64::from(
                self.config
                    .consensus
                    .mempool
                    .ingress_proof_anchor_expiry_depth,
            ) / 2,
        );
        let proofs = self.db.view_cache_eyre(|tx| {
            irys_database::ingress_proofs_by_commitment(tx, data_commitment)
        })?;
        let mut signers = BTreeSet::new();
        for (_, compact) in proofs {
            if compact.address == local_address
                || !epoch_snapshot.is_staked(compact.address)
                || compact.proof.chunk_start > chunk_start
                || compact.proof.chunk_end < chunk_end
            {
                continue;
            }
            if crate::anchor_validation::get_anchor_height(
                &self.block_tree_guard,
                &self.db,
                compact.proof.anchor,
                true,
            )?
            .is_some_and(|height| height >= minimum_anchor_height)
            {
                signers.insert(compact.address);
            }
        }
        let timestamp = self
            .block_tree_guard
            .read()
            .get_latest_canonical_entry()
            .header()
            .timestamp
            .to_secs();
        Ok(signers.len()
            >= usize::from(crate::block_validation::required_ingress_proofs_total(
                &self.config.consensus.hardforks,
                timestamp,
                epoch_snapshot,
            )))
    }

    /// True when a cached body has no persisted placement or still has an
    /// unpersisted local placement. Unreadable metadata also keeps the proof.
    fn cached_body_still_unpersisted<T: reth_db::transaction::DbTx>(
        &self,
        tx: &T,
        data_commitment: DataCommitment,
    ) -> eyre::Result<bool> {
        use reth_db::cursor::DbDupCursorRO as _;

        let mut cursor = tx.cursor_dup_read::<CachedChunksIndex>()?;
        let mut walker = cursor.walk_dup(Some(data_commitment), None)?;
        let mut offsets = BTreeSet::new();
        while let Some((key, entry)) = walker.next().transpose()? {
            if key != data_commitment {
                break;
            }
            offsets.insert(entry.index);
        }
        drop(walker);
        drop(cursor);
        if offsets.is_empty() {
            return Ok(false);
        }

        // clone: do not hold the module-list lock while reading storage metadata.
        let modules = self.storage_modules_guard.read().clone();
        match Self::local_chunk_placement_status(&modules, data_commitment, &offsets) {
            Ok(status) => Ok(!status.unpersisted.is_empty()
                || offsets.iter().any(|offset| !status.placed.contains(offset))),
            Err(error) => {
                warn!(chunk.data_commitment = ?data_commitment, ?error, "Keeping local ingress proof: storage metadata is unreadable");
                Ok(true)
            }
        }
    }

    fn spawn_pruning_task(
        &self,
        migration_height: u64,
        response_senders: Vec<oneshot::Sender<eyre::Result<()>>>,
    ) {
        let clone = self.clone();
        std::thread::spawn(move || {
            // Same panic-survival rationale as `spawn_prune_txids_task`:
            // without `catch_unwind`, a panic anywhere in `prune_cache`
            // leaves `pruning_running = true` forever and waiters of
            // `response_senders` hang.
            let res: eyre::Result<()> =
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    clone.prune_cache(migration_height)
                })) {
                    Ok(r) => r,
                    Err(payload) => {
                        let msg = panic_payload_string(payload);
                        error!(custom.panic = %msg, "spawn_pruning_task body panicked");
                        Err(eyre::eyre!("spawn_pruning_task panicked: {msg}"))
                    }
                };
            let completion = match &res {
                Ok(_) => Ok(()),
                Err(e) => Err(eyre::eyre!(e.to_string())),
            };
            answer_prune_waiters(response_senders, res);
            // Notify service that pruning finished (drive the queue)
            if let Err(e) = clone
                .cache_sender
                .send_traced(CacheServiceAction::PruneCompleted(completion))
            {
                warn!(custom.error = ?e, "Failed to notify PruneCompleted");
            }
        });
    }

    fn spawn_epoch_processing(
        &self,
        epoch_snapshot: Arc<EpochSnapshot>,
        response_sender: Option<oneshot::Sender<eyre::Result<()>>>,
    ) {
        let clone = self.clone();
        std::thread::spawn(move || {
            // Mirror of `spawn_pruning_task`: panic survival so the
            // `epoch_running` flag is cleared and waiters resolve.
            let res: eyre::Result<()> =
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    clone.on_epoch_processed(epoch_snapshot)
                })) {
                    Ok(r) => r,
                    Err(payload) => {
                        let msg = panic_payload_string(payload);
                        error!(custom.panic = %msg, "spawn_epoch_processing body panicked");
                        Err(eyre::eyre!("spawn_epoch_processing panicked: {msg}"))
                    }
                };
            let completion = match &res {
                Ok(_) => Ok(()),
                Err(e) => {
                    warn!(custom.error = ?e, "Epoch cache processing failed");
                    Err(eyre::eyre!(e.to_string()))
                }
            };
            if let Some(sender) = response_sender
                && let Err(e) = sender.send(res)
            {
                warn!(custom.error = ?e, "Unable to send a response for OnEpochProcessed")
            }
            // Notify service that epoch processing finished (drive the queue)
            if let Err(e) = clone
                .cache_sender
                .send_traced(CacheServiceAction::EpochProcessingCompleted(completion))
            {
                warn!(custom.error = ?e, "Failed to notify EpochProcessingCompleted");
            }
        });
    }
}

/// `slot_live[i]` is `!is_expired` for Submit slot `i`. An empty list is
/// live: genesis has no slots, and expiry sets the flag without removing the
/// slot. An index past a non-empty list is not live.
fn submit_slot_is_live(slot_live: &[bool], slot_index: usize) -> bool {
    slot_live.is_empty() || slot_live.get(slot_index).copied().unwrap_or(false)
}

/// Extract a human-readable message from a `catch_unwind` payload.
/// `Box<dyn Any + Send>` panic payloads in practice carry either `&'static
/// str` or `String`; fall back to a generic label otherwise so the
/// resulting `eyre` chain is never empty.
fn panic_payload_string(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&'static str>() {
        (*s).to_owned()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "<non-string panic payload>".to_owned()
    }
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
    let mut waiters = waiters.into_iter();
    let last = waiters.next_back();
    for waiter in waiters {
        let copy = match &res {
            Ok(()) => Ok(()),
            Err(error) => Err(eyre::eyre!(error.to_string())),
        };
        if let Err(error) = waiter.send(copy) {
            warn!(custom.error = ?error, "RX failure for OnBlockMigrated");
        }
    }
    if let Some(waiter) = last
        && let Err(error) = waiter.send(res)
    {
        warn!(custom.error = ?error, "RX failure for OnBlockMigrated");
    }
}

#[derive(Debug)]
pub struct ChunkCacheService {
    pub msg_rx: UnboundedReceiver<Traced<CacheServiceAction>>,
    pub shutdown: Shutdown,
    pub cache_task: InnerCacheTask,
    // Serialized execution for each task type
    pruning_running: bool,
    pruning_queue: VecDeque<(u64, Option<oneshot::Sender<eyre::Result<()>>>)>,
    epoch_running: bool,
    epoch_queue: VecDeque<(
        Arc<EpochSnapshot>,
        Option<oneshot::Sender<eyre::Result<()>>>,
    )>,
    txid_prune_running: bool,
    txid_prune_queue: VecDeque<HashMap<DataCommitment, Vec<H256>>>,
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
        ingress_proof_generation_state: IngressProofGenerationState,
        runtime_handle: tokio::runtime::Handle,
    ) -> TokioServiceHandle {
        info!("Spawning chunk cache service");

        let (shutdown_tx, shutdown_rx) = reth::tasks::shutdown::signal();

        let handle = runtime_handle.spawn(async move {
            let cache_service = Self {
                shutdown: shutdown_rx,
                msg_rx: rx,
                cache_task: InnerCacheTask {
                    db,
                    block_tree_guard,
                    block_index_guard,
                    config,
                    gossip_broadcast,
                    ingress_proof_generation_state,
                    cache_sender,
                    storage_modules_guard,
                    replica_custody,
                    #[cfg(test)]
                    prune_recheck_pause: Arc::new(PruneRecheckPause::new()),
                },
                pruning_running: false,
                pruning_queue: VecDeque::new(),
                epoch_running: false,
                epoch_queue: VecDeque::new(),
                txid_prune_running: false,
                txid_prune_queue: VecDeque::new(),
            };
            cache_service
                .start()
                .in_current_span()
                .await
                .expect("Chunk cache service encountered an irrecoverable error")
        });

        TokioServiceHandle {
            name: "chunk_cache_service".to_string(),
            handle,
            shutdown_signal: shutdown_tx,
        }
    }

    #[tracing::instrument(name = "cache_service_start", level = "trace", skip_all)]
    async fn start(mut self) -> eyre::Result<()> {
        info!("Starting chunk cache service");

        loop {
            tokio::select! {
                biased;

                _ = &mut self.shutdown => {
                    info!("Shutdown signal received for chunk cache service");
                    break;
                }
                msg = self.msg_rx.recv() => {
                    match msg {
                        Some(traced) => {
                            let (msg, _entered) = traced.into_inner();
                            self.on_handle_message(msg);
                        }
                        None => {
                            warn!("Message channel closed unexpectedly");
                            break;
                        }
                    }
                }
            }
        }

        debug!(custom.amount_of_messages = ?self.msg_rx.len(), "processing last in-bound messages before shutdown");
        while let Ok(traced) = self.msg_rx.try_recv() {
            let (msg, _entered) = traced.into_inner();
            self.on_handle_message(msg);
        }

        info!("shutting down chunk cache service gracefully");
        Ok(())
    }

    /// Dispatches incoming cache service messages to appropriate handlers.
    ///
    /// Handles two message types:
    /// - `OnBlockMigrated`: Triggers cache pruning based on block height
    /// - `OnEpochProcessed`: Triggers pruning based on epoch slot expiry
    fn on_handle_message(&mut self, msg: CacheServiceAction) {
        debug!(
            queue.pruning_running = ?self.pruning_running,
            queue.pruning_queued = ?self.pruning_queue.len(),
            queue.epoch_running = ?self.epoch_running,
            queue.epoch_queued = ?self.epoch_queue.len(),
            "CacheService received message: {:?}", msg
        );
        match msg {
            CacheServiceAction::OnBlockMigrated(migration_height, sender) => {
                self.pruning_queue.push_back((migration_height, sender));
                if !self.pruning_running {
                    self.start_queued_prune();
                }
            }
            CacheServiceAction::OnEpochProcessed(epoch_snapshot, sender) => {
                // Enqueue epoch processing; start if idle
                self.epoch_queue.push_back((epoch_snapshot, sender));
                if !self.epoch_running
                    && let Some((e, s)) = self.epoch_queue.pop_front()
                {
                    self.epoch_running = true;
                    self.cache_task.spawn_epoch_processing(e, s);
                }
            }
            CacheServiceAction::PruneCompleted(_res) => {
                self.pruning_running = false;
                self.start_queued_prune();
            }
            CacheServiceAction::EpochProcessingCompleted(_res) => {
                // Mark epoch processing idle and kick next if queued
                self.epoch_running = false;
                if let Some((e, s)) = self.epoch_queue.pop_front() {
                    self.epoch_running = true;
                    self.cache_task.spawn_epoch_processing(e, s);
                }
            }
            CacheServiceAction::PruneTxidsFromCachedDataRoots(by_data_commitment) => {
                // Enqueue txid pruning; start if idle
                self.txid_prune_queue.push_back(by_data_commitment);
                if !self.txid_prune_running
                    && let Some(work) = self.txid_prune_queue.pop_front()
                {
                    self.txid_prune_running = true;
                    self.cache_task.spawn_prune_txids_task(work);
                }
            }
            CacheServiceAction::PruneTxidsCompleted(res) => {
                // Mark txid pruning idle and kick next if queued
                self.txid_prune_running = false;
                // Surface batch failure so the silent drop is observable.
                // The worker already `warn!`s on Err (see
                // `spawn_prune_txids_task`); we only want a stable counter
                // here so dashboards can alert on it.  Stale tombstones
                // self-heal on the next scrub trigger for that data_commitment
                // (mempool TTL eviction or another failed reorg
                // re-ingress), so we don't requeue.
                if let Err(e) = res {
                    debug!(
                        error = %e,
                        "PruneTxidsCompleted reported worker Err — recording metric and continuing"
                    );
                    metrics::record_cache_txid_scrub_failed();
                }
                if let Some(work) = self.txid_prune_queue.pop_front() {
                    self.txid_prune_running = true;
                    self.cache_task.spawn_prune_txids_task(work);
                }
            }
        }
    }

    /// Starts one pass for everything queued. A pass can wait on replica
    /// coverage for longer than a block interval, so prunes queued behind it
    /// merge into one pass instead of running one by one.
    fn start_queued_prune(&mut self) {
        if let Some((migration_height, waiters)) = coalesce_prunes(&mut self.pruning_queue) {
            self.pruning_running = true;
            self.cache_task
                .spawn_pruning_task(migration_height, waiters);
        }
    }
}

#[cfg(test)]
mod prune_timing;

#[cfg(test)]
mod tests {
    use irys_database::submodule::SubmoduleStore as _;
    use irys_types::{DataTreeRoot, IngressMerkleLeaf};
    use reth_db::transaction::DbTxMut as _;

    fn store_test_ingress_proof(
        tx: &irys_database::ScopedTxMut<irys_database::Cache>,
        proof: &IngressProof,
        address: irys_types::IrysAddress,
        geometry: &irys_types::data_tree::Geometry,
    ) -> eyre::Result<irys_database::StoreOutcome> {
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

    fn test_ingress_proof(data_tree_root: DataTreeRoot, data_size: u64) -> IngressProof {
        let mut proof = IngressProof::default();
        proof.data_tree_root = data_tree_root;
        proof.data_size = data_size;
        proof.chunk_start = 0;
        proof.chunk_end = irys_types::data_tree::Geometry::TESTING
            .chunk_count(data_size)
            .expect("test data size is valid");
        proof
    }

    /// Cache tests exercise pruning policy, not storage placement; an empty
    /// module set means "nothing is durably stored locally".
    fn test_storage_modules_guard() -> StorageModulesReadGuard {
        StorageModulesReadGuard::new(Arc::new(RwLock::new(Vec::new())))
    }

    fn index_test_placement(
        storage: &StorageModule,
        header: &DataTransactionHeader,
        range: LedgerChunkRange,
        block_height: u64,
    ) -> eyre::Result<()> {
        let (_, paths) = DataTransactionLedger::merklize_tx_root(std::slice::from_ref(header));
        storage.index_transaction_data(header, &paths[0].proof, range, block_height)
    }

    /// A guard holding one storage module that genuinely reports `offsets` of
    /// `data_root` as fsynced `Data` — indexed, written, and flushed the way the
    /// real write path does. Needed because reclamation is gated on the storage
    /// module's own interval state, so an empty guard can never evict.
    fn storage_modules_guard_with_durable(
        base_directory: std::path::PathBuf,
        data_root: DataCommitment,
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

    /// [`storage_modules_guard_with_durable`] with the module assigned to slot
    /// 0 of `ledger`.
    fn storage_modules_guard_with_durable_on(
        base_directory: std::path::PathBuf,
        data_root: DataCommitment,
        data_size: u64,
        offsets: &[u32],
        ledger: DataLedger,
    ) -> eyre::Result<StorageModulesReadGuard> {
        use irys_database::submodule::{
            SubmoduleStore as _,
            tables::{DataRootInfo, TxLeafBinding},
        };
        use irys_domain::{ChunkType, StorageModule, StorageModuleInfo};
        use irys_types::{
            ConsensusConfig, PartitionChunkOffset, RelativeChunkOffset,
            partition::PartitionAssignment, partition_chunk_offset_ie,
        };

        let num_chunks = 10_u64;
        let node_config = NodeConfig {
            consensus: irys_types::ConsensusOptions::Custom(ConsensusConfig {
                chunk_size: 32,
                num_chunks_in_partition: num_chunks,
                num_chunks_in_recall_range: 2,
                num_partitions_per_slot: irys_types::ReplicaCount::new(1),
                entropy_packing_iterations: 1,
                chain_id: 1,
                ..ConsensusConfig::testing()
            }),
            base_directory,
            ..NodeConfig::testing()
        };
        let sm_config = Config::new_with_random_peer_id(node_config);
        let info = StorageModuleInfo {
            id: 0,
            partition_assignment: Some(PartitionAssignment {
                ledger_id: Some(ledger.into()),
                slot_index: Some(0),
                miner_address: IrysAddress::random(),
                partition_hash: H256::random(),
            }),
            submodules: vec![(
                partition_chunk_offset_ie!(0, num_chunks as u32),
                "chunks".into(),
            )],
        };
        let sm = Arc::new(StorageModule::new(&info, &sm_config)?);
        let placement_end = u32::try_from(
            data_size
                .div_ceil(sm_config.consensus.chunk_size)
                .saturating_sub(1),
        )?;
        let tx_path_hash = H256::random();
        // Callers look this placement up by the commitment they pass. The
        // tree root is a different value, so a check that mixes the two fails.
        let data_commitment = data_root;
        let mut root_bytes = data_commitment.0.0;
        root_bytes[0] ^= 0xff;
        let data_tree_root = H256(root_bytes);
        let (_, submodule) = sm.get_submodule_for_offset(PartitionChunkOffset::from(0_u32))?;
        submodule.db.update(|tx| {
            tx.add_tx_leaf_binding(
                tx_path_hash,
                &TxLeafBinding {
                    data_root: data_tree_root,
                    prefix_hash: H256::zero(),
                    data_commitment,
                },
            )?;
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
                    data_tree_root: DataTreeRoot(data_tree_root),
                },
            )
        })?;
        for offset in offsets {
            sm.write_chunk(
                PartitionChunkOffset::from(*offset),
                vec![9_u8; 32],
                ChunkType::Data,
            );
        }
        sm.force_sync_pending_chunks()?;
        for offset in offsets {
            eyre::ensure!(
                sm.is_data_chunk_durable_at(PartitionChunkOffset::from(*offset)),
                "test fixture failed to make offset {offset} durable"
            );
        }
        Ok(StorageModulesReadGuard::new(Arc::new(RwLock::new(vec![
            sm,
        ]))))
    }

    fn storage_modules_guard_with_straddling_durable(
        base_directory: std::path::PathBuf,
        data_commitment: DataCommitment,
        data_tree_root: DataTreeRoot,
        data_size: u64,
        miner_address: IrysAddress,
    ) -> eyre::Result<StorageModulesReadGuard> {
        use irys_domain::{ChunkType, StorageModule, StorageModuleInfo};
        use irys_storage::ii;
        use irys_types::{
            ConsensusConfig, DataTransactionLedger, LedgerChunkRange, PartitionChunkOffset,
            partition::PartitionAssignment, partition_chunk_offset_ie,
        };

        let partition_chunks = 10_u64;
        let node_config = NodeConfig {
            consensus: irys_types::ConsensusOptions::Custom(ConsensusConfig {
                chunk_size: 32,
                num_chunks_in_partition: partition_chunks,
                num_chunks_in_recall_range: 2,
                num_partitions_per_slot: irys_types::ReplicaCount::new(1),
                entropy_packing_iterations: 1,
                chain_id: 1,
                ..ConsensusConfig::testing()
            }),
            base_directory,
            ..NodeConfig::testing()
        };
        let config = Config::new_with_random_peer_id(node_config);
        let tx_header = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1 {
                data_tree_root,
                data_size,
                ..Default::default()
            },
            metadata: DataTransactionMetadata::new(),
        });
        eyre::ensure!(
            tx_header.data_commitment(&config.data_tree_geometry()) == data_commitment,
            "straddling fixture commitment does not match its transaction"
        );
        let (_, tx_paths) =
            DataTransactionLedger::merklize_tx_root(std::slice::from_ref(&tx_header));
        let mut modules = Vec::new();
        for (id, slot_index, persisted_offset) in [(0, 0, 9_u32), (1, 1, 0_u32)] {
            let storage_module = Arc::new(StorageModule::new(
                &StorageModuleInfo {
                    id,
                    partition_assignment: Some(PartitionAssignment {
                        ledger_id: Some(DataLedger::Submit.into()),
                        slot_index: Some(slot_index),
                        miner_address,
                        partition_hash: H256::random(),
                    }),
                    submodules: vec![(
                        partition_chunk_offset_ie!(0, partition_chunks as u32),
                        format!("slot_{slot_index}/chunks").into(),
                    )],
                },
                &config,
            )?);
            storage_module.index_transaction_data(
                &tx_header,
                &tx_paths[0].proof,
                LedgerChunkRange(irys_types::ledger_chunk_offset_ii!(9, 10)),
                0,
            )?;
            let chunk_size = usize::try_from(config.consensus.chunk_size)?;
            let mut entropy = Vec::with_capacity(chunk_size);
            irys_packing::capacity_single::compute_entropy_chunk(
                config.node_config.miner_address(),
                u64::from(persisted_offset),
                storage_module
                    .partition_hash()
                    .expect("straddling module is assigned")
                    .0,
                config.consensus.entropy_packing_iterations,
                chunk_size,
                &mut entropy,
                config.consensus.chain_id,
            );
            assert!(storage_module.write_chunk(
                PartitionChunkOffset::from(persisted_offset),
                entropy,
                ChunkType::Entropy,
            ));
            storage_module.force_sync_pending_chunks()?;
            storage_module.write_data_chunk(&UnpackedChunk {
                data_tree_root,
                data_size,
                data_path: Base64(vec![u8::try_from(id)? + 1]),
                bytes: Base64(vec![
                    9_u8;
                    usize::try_from(
                        (data_size - u64::try_from(id)? * 32).min(32)
                    )?
                ]),
                tx_offset: TxChunkOffset::from(u32::try_from(id)?),
            })?;
            storage_module.force_sync_pending_chunks()?;
            modules.push(storage_module);
        }
        Ok(StorageModulesReadGuard::new(Arc::new(RwLock::new(modules))))
    }

    use super::*;
    use irys_database::DatabaseProvider;
    use irys_database::DatabaseProviderTestExt as _;
    use irys_database::{
        database,
        db_cache::CachedDataRoot,
        tables::{CachedChunks, CachedChunksIndex, CachedDataRoots},
    };
    use irys_domain::{BlockIndex, BlockTree, StorageModule};
    use irys_testing_utils::{
        IrysBlockHeaderTestExt as _, initialize_tracing, new_mock_signed_header,
    };
    use irys_types::{
        Base64, Config, DataTransactionHeader, DataTransactionHeaderV1,
        DataTransactionHeaderV1WithMetadata, DataTransactionLedger, DataTransactionMetadata,
        H256List, IrysAddress, LedgerChunkRange, NodeConfig, TxChunkOffset, UnpackedChunk,
    };
    use std::sync::{Arc, RwLock};

    /// `cache_data_root(_, _, None)` leaves expiry unset. Mempool ingress sets
    /// it, so the fixture writes `expiry_height` itself. `with_chunk` stores
    /// one body the way the unconfirmed-root test does.
    fn unconfirmed_cache(
        expiry_height: u64,
        with_chunk: bool,
    ) -> eyre::Result<(
        irys_testing_utils::utils::tempfile::TempDir,
        DatabaseProvider,
        DataCommitment,
        ChunkCacheService,
    )> {
        let node_config = NodeConfig::testing();
        let config = Config::new_with_random_peer_id(node_config);
        let temp_dir = irys_testing_utils::utils::TempDirBuilder::new().build();
        let db = DatabaseProvider::for_testing(temp_dir.path(), &temp_dir.path().join("cache"))?;
        let tx_header = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1 {
                data_size: 64,
                ..Default::default()
            },
            metadata: DataTransactionMetadata::new(),
        });
        db.update_cache(|wtx| {
            database::cache_data_root(
                wtx,
                &tx_header,
                None,
                &irys_types::data_tree::Geometry::TESTING,
            )?;
            eyre::Ok(())
        })??;
        db.update_cache(|wtx| {
            let mut cdr = wtx
                .get::<CachedDataRoots>(
                    tx_header.data_commitment(&irys_types::data_tree::Geometry::TESTING),
                )?
                .ok_or_else(|| eyre::eyre!("missing CachedDataRoots entry"))?;
            cdr.expiry_height = Some(expiry_height);
            wtx.put::<CachedDataRoots>(
                tx_header.data_commitment(&irys_types::data_tree::Geometry::TESTING),
                cdr,
            )?;
            eyre::Ok(())
        })??;
        if with_chunk {
            let chunk = UnpackedChunk {
                data_tree_root: tx_header.data_tree_root,
                data_size: tx_header.data_size,
                data_path: Base64(vec![]),
                bytes: Base64(vec![0_u8; 8]),
                tx_offset: TxChunkOffset::from(0_u32),
            };
            db.update_cache(|wtx| {
                database::cache_chunk(wtx, &chunk, &irys_types::data_tree::Geometry::TESTING)?;
                eyre::Ok(())
            })??;
        }
        let data_key = tx_header.data_commitment(&irys_types::data_tree::Geometry::TESTING);
        db.view_cache(|rtx| -> eyre::Result<()> {
            let has_root = rtx.get::<CachedDataRoots>(data_key)?.is_some();
            eyre::ensure!(has_root, "CachedDataRoots missing before prune");
            Ok(())
        })??;

        let genesis_block = new_mock_signed_header();
        let block_tree = BlockTree::new(&genesis_block, config.consensus.clone());
        let block_tree_guard =
            irys_domain::BlockTreeReadGuard::new(Arc::new(RwLock::new(block_tree)));
        let block_index = BlockIndex::new_for_testing(db.clone());
        let block_index_guard =
            irys_domain::block_index_guard::BlockIndexReadGuard::new(block_index);
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let (_shutdown_tx, shutdown_rx) = reth::tasks::shutdown::signal();
        let service = ChunkCacheService {
            msg_rx: rx,
            shutdown: shutdown_rx,
            cache_task: InnerCacheTask {
                db: db.clone(),
                block_tree_guard,
                block_index_guard,
                config,
                gossip_broadcast: tokio::sync::mpsc::unbounded_channel().0,
                ingress_proof_generation_state: IngressProofGenerationState::default(),
                cache_sender: tx,
                storage_modules_guard: test_storage_modules_guard(),
                replica_custody: ReplicaCustody::all_replicated(),
                #[cfg(test)]
                prune_recheck_pause: Arc::new(PruneRecheckPause::new()),
            },
            pruning_running: false,
            pruning_queue: VecDeque::new(),
            epoch_running: false,
            epoch_queue: VecDeque::new(),
            txid_prune_running: false,
            txid_prune_queue: VecDeque::new(),
        };
        Ok((temp_dir, db, data_key, service))
    }

    /// A mempool-only root (empty `block_set`, future expiry) must survive
    /// `prune_height > 0`.
    #[tokio::test]
    async fn does_not_prune_unconfirmed_data_roots() -> eyre::Result<()> {
        let (_temp_dir, db, data_root, service) = unconfirmed_cache(100, true)?;
        service
            .cache_task
            .prune_data_root_cache(1, &no_live_slots)?;
        db.view_cache(|rtx| -> eyre::Result<()> {
            let has_root = rtx.get::<CachedDataRoots>(data_root)?.is_some();
            eyre::ensure!(has_root, "CachedDataRoots was prematurely pruned");
            Ok(())
        })??;
        Ok(())
    }

    /// An expired, never-confirmed root is pruned once `prune_height` passes
    /// its expiry.
    #[tokio::test]
    async fn prunes_expired_never_confirmed_data_root() -> eyre::Result<()> {
        let (_temp_dir, db, data_root, service) = unconfirmed_cache(5, false)?;
        service
            .cache_task
            .prune_data_root_cache(6, &no_live_slots)?;
        db.view_cache(|rtx| -> eyre::Result<()> {
            let has_root = rtx.get::<CachedDataRoots>(data_root)?.is_some();
            eyre::ensure!(!has_root, "CachedDataRoots should have been pruned");
            Ok(())
        })??;
        Ok(())
    }

    /// Liveness for root-prune tests that predate custody: no slot is live,
    /// so nothing is deferred.
    fn no_live_slots(_: DataLedger, _: usize) -> bool {
        false
    }

    /// One evictable root, one tx on `ledger` included at height 1, and
    /// optionally one cached body. Returns the task and the root.
    fn root_prune_task(
        ledger: DataLedger,
        with_body: bool,
    ) -> eyre::Result<(
        irys_testing_utils::utils::tempfile::TempDir,
        InnerCacheTask,
        DataCommitment,
    )> {
        use irys_database::insert_tx_header;
        use irys_database::tables::{IrysBlockHeaders, MigratedBlockHashes};
        use irys_types::{DataTransactionLedger, IrysBlockHeader, U256};

        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let chunk_size = config.consensus.chunk_size;
        let temp_dir = irys_testing_utils::utils::TempDirBuilder::new().build();
        let db = DatabaseProvider::for_testing(temp_dir.path(), &temp_dir.path().join("cache"))?;
        let header = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1 {
                id: H256::random(),
                data_tree_root: DataTreeRoot(H256::random()),
                data_size: chunk_size,
                ledger_id: u32::from(ledger),
                ..Default::default()
            },
            metadata: DataTransactionMetadata::new(),
        });
        db.update(|wtx| {
            insert_tx_header(wtx, &header)?;
            irys_database::set_data_tx_included_height(wtx, &header.id, 1)
                .map_err(|e| eyre::eyre!("set_data_tx_included_height: {e:?}"))?;
            eyre::Ok(())
        })??;
        db.update_cache_eyre(|wtx| {
            database::cache_data_root(
                wtx,
                &header,
                None,
                &irys_types::data_tree::Geometry::TESTING,
            )?;
            if with_body {
                database::cache_chunk(
                    wtx,
                    &UnpackedChunk {
                        data_tree_root: header.data_tree_root,
                        data_size: header.data_size,
                        data_path: Base64(vec![]),
                        bytes: Base64(vec![3_u8; 8]),
                        tx_offset: TxChunkOffset::from(0_u32),
                    },
                    &irys_types::data_tree::Geometry::TESTING,
                )?;
            }
            eyre::Ok(())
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
        db.update(|wtx| {
            wtx.put::<IrysBlockHeaders>(genesis.block_hash, genesis.clone().into())?;
            wtx.put::<MigratedBlockHashes>(0, genesis.block_hash)?;
            wtx.put::<IrysBlockHeaders>(included.block_hash, included.clone().into())?;
            wtx.put::<MigratedBlockHashes>(1, included.block_hash)?;
            eyre::Ok(())
        })??;

        let genesis_block = new_mock_signed_header();
        let block_tree = BlockTree::new(&genesis_block, config.consensus.clone());
        let block_tree_guard =
            irys_domain::BlockTreeReadGuard::new(Arc::new(RwLock::new(block_tree)));
        let block_index = BlockIndex::new_for_testing(db.clone());
        let block_index_guard =
            irys_domain::block_index_guard::BlockIndexReadGuard::new(block_index);
        let (cache_sender, _cache_rx) = tokio::sync::mpsc::unbounded_channel();
        let task = InnerCacheTask {
            db,
            block_tree_guard,
            block_index_guard,
            config,
            gossip_broadcast: tokio::sync::mpsc::unbounded_channel().0,
            ingress_proof_generation_state: IngressProofGenerationState::default(),
            cache_sender,
            storage_modules_guard: test_storage_modules_guard(),
            replica_custody: ReplicaCustody::all_replicated(),
            #[cfg(test)]
            prune_recheck_pause: Arc::new(PruneRecheckPause::new()),
        };
        let data_commitment = header.data_commitment(&irys_types::data_tree::Geometry::TESTING);
        Ok((temp_dir, task, data_commitment))
    }

    /// Past the Submit horizon, a root keeps its row and bodies while one of
    /// its spans is on a live slot of its own ledger, and only then.
    #[rstest::rstest]
    #[case::thirty_day_slot_live(DataLedger::ThirtyDay, true, true)]
    #[case::thirty_day_slot_expired(DataLedger::ThirtyDay, false, false)]
    #[case::submit_root(DataLedger::Submit, true, false)]
    #[tokio::test]
    async fn root_prune_defers_bodies_on_a_live_slot(
        #[case] ledger: DataLedger,
        #[case] thirty_day_live: bool,
        #[case] survives: bool,
    ) -> eyre::Result<()> {
        let (_temp_dir, task, root) = root_prune_task(ledger, true)?;
        let live = |slot_ledger: DataLedger, _: usize| {
            thirty_day_live && slot_ledger == DataLedger::ThirtyDay
        };

        task.prune_data_root_cache(6, &live)?;

        let (row, body) = task.db.view_cache_eyre(|rtx| {
            Ok((
                rtx.get::<CachedDataRoots>(root)?.is_some(),
                irys_database::cached_chunk_meta_by_offset(rtx, root, TxChunkOffset::from(0_u32))?
                    .is_some(),
            ))
        })?;
        assert_eq!((row, body), (survives, survives));
        Ok(())
    }

    /// Deferral protects bodies, not metadata: a root with none left goes.
    #[tokio::test]
    async fn root_prune_evicts_a_bodiless_root_on_a_live_slot() -> eyre::Result<()> {
        let (_temp_dir, task, root) = root_prune_task(DataLedger::ThirtyDay, false)?;

        task.prune_data_root_cache(6, &|_, _| true)?;

        assert!(
            task.db
                .view_cache_eyre(|rtx| Ok(rtx.get::<CachedDataRoots>(root)?.is_none()))?
        );
        Ok(())
    }

    #[test]
    fn queued_prunes_merge_at_the_highest_height() {
        let mut queue = VecDeque::new();
        assert!(coalesce_prunes(&mut queue).is_none());
        let (first, _first_rx) = oneshot::channel();
        let (second, _second_rx) = oneshot::channel();
        queue.push_back((5, Some(first)));
        queue.push_back((9, None));
        queue.push_back((7, Some(second)));

        let (height, waiters) = coalesce_prunes(&mut queue).expect("queued prunes");

        assert_eq!(height, 9);
        assert_eq!(waiters.len(), 2);
        assert!(queue.is_empty());
    }

    #[test]
    fn every_waiter_hears_a_failed_pass() {
        let (first, mut first_rx) = oneshot::channel();
        let (second, mut second_rx) = oneshot::channel();

        answer_prune_waiters(vec![first, second], Err(eyre::eyre!("disk gone")));

        for rx in [&mut first_rx, &mut second_rx] {
            let error = rx
                .try_recv()
                .expect("answered")
                .expect_err("the pass failed");
            assert_eq!(error.to_string(), "disk gone");
        }
    }

    /// Prunes queued behind a running pass start as one pass, and every
    /// waiter hears its result.
    #[tokio::test]
    async fn queued_prunes_run_as_one_pass() -> eyre::Result<()> {
        let (_temp_dir, _db, _root, mut service) = unconfirmed_cache(100, true)?;
        service.pruning_running = true;
        let mut waiters = Vec::new();
        for height in [4, 9, 6] {
            let (waiter, answer) = oneshot::channel();
            service.on_handle_message(CacheServiceAction::OnBlockMigrated(height, Some(waiter)));
            waiters.push(answer);
        }
        assert_eq!(
            service.pruning_queue.len(),
            3,
            "a running pass holds the queue"
        );

        service.on_handle_message(CacheServiceAction::PruneCompleted(Ok(())));

        assert!(
            service.pruning_queue.is_empty(),
            "one pass takes every queued prune"
        );
        assert!(service.pruning_running);
        for answer in waiters {
            answer.await??;
        }
        Ok(())
    }

    #[rstest::rstest]
    #[case::same_module(0, false)]
    #[case::different_modules(1, false)]
    #[case::different_modules_reversed(1, true)]
    fn capacity_prune_keeps_reused_root_until_every_local_placement_is_persisted(
        #[case] new_slot: usize,
        #[case] reverse_modules: bool,
    ) -> eyre::Result<()> {
        use irys_domain::{ChunkType, StorageModule, StorageModuleInfo};
        use irys_types::{
            ConsensusConfig, ConsensusOptions, DataTransactionLedger, LedgerChunkRange,
            irys::IrysSigner, ledger_chunk_offset_ii, partition::PartitionAssignment,
            partition_chunk_offset_ii,
        };
        use nodit::interval::ii;

        let temp_dir = irys_testing_utils::utils::TempDirBuilder::new().build();
        let node_config = NodeConfig {
            base_directory: temp_dir.path().join("storage"),
            consensus: ConsensusOptions::Custom(ConsensusConfig {
                chunk_size: 32,
                num_chunks_in_partition: 8,
                num_chunks_in_recall_range: 2,
                num_partitions_per_slot: irys_types::ReplicaCount::new(1),
                entropy_packing_iterations: 1,
                ..ConsensusConfig::testing()
            }),
            ..NodeConfig::testing()
        };
        let config = Config::new_with_random_peer_id(node_config);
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
        let make_transaction = |anchor| -> eyre::Result<_> {
            let mut tx = signer.create_transaction(vec![9_u8; 32], anchor)?;
            tx.header.ledger_id = DataLedger::ThirtyDay.into();
            signer.sign_transaction(tx)
        };
        let old_tx = make_transaction(H256::repeat_byte(1))?;
        let new_tx = make_transaction(H256::repeat_byte(2))?;
        assert_ne!(old_tx.header.id, new_tx.header.id);
        assert_eq!(old_tx.header.data_tree_root, new_tx.header.data_tree_root);
        let chunk = old_tx
            .data_chunks()?
            .pop()
            .ok_or_else(|| eyre::eyre!("fixture transaction has no chunk"))?;
        let geometry = config.data_tree_geometry();
        let data_commitment = chunk.data_commitment(&geometry);
        let (_, old_paths) =
            DataTransactionLedger::merklize_tx_root(std::slice::from_ref(&old_tx.header));
        storage.index_transaction_data(
            &old_tx.header,
            &old_paths[0].proof,
            LedgerChunkRange(ledger_chunk_offset_ii!(0, 0)),
            1,
        )?;
        storage.write_data_chunk(&chunk)?;
        storage.force_sync_pending_chunks()?;
        let old_offset = PartitionChunkOffset::from(0);
        let new_offset = PartitionChunkOffset::from(4);
        assert!(storage.is_data_chunk_persisted_at(old_offset));

        let (_, new_paths) =
            DataTransactionLedger::merklize_tx_root(std::slice::from_ref(&new_tx.header));
        let new_ledger_offset = u64::try_from(new_slot)? * 8 + 4;
        new_storage.index_transaction_data(
            &new_tx.header,
            &new_paths[0].proof,
            LedgerChunkRange(ledger_chunk_offset_ii!(
                new_ledger_offset,
                new_ledger_offset
            )),
            2,
        )?;
        new_storage.sync_index_registrations()?;
        let placements = storage.collect_data_root_infos(data_commitment)?.0.len()
            + other_storage
                .collect_data_root_infos(data_commitment)?
                .0
                .len();
        assert_eq!(placements, 2);
        assert_eq!(
            new_storage.get_chunk_type(&new_offset),
            Some(ChunkType::Entropy)
        );
        assert!(!new_storage.is_data_chunk_persisted_at(new_offset));
        assert!(
            new_storage
                .pending_body_migrations()?
                .iter()
                .any(|(at, job)| {
                    *at == new_offset
                        && job.data_commitment == data_commitment
                        && job.block_height == 2
                })
        );

        db.update_eyre(|tx| {
            for (header, height) in [(&old_tx.header, 1), (&new_tx.header, 2)] {
                irys_database::insert_tx_header(tx, header)?;
                irys_database::set_data_tx_included_height(tx, &header.id, height)
                    .map_err(|error| eyre::eyre!("set included height: {error:?}"))?;
            }
            Ok(())
        })?;
        db.update_cache_eyre(|tx| {
            for (header, _) in [(&old_tx.header, 1), (&new_tx.header, 2)] {
                database::cache_data_root(tx, header, None, &geometry)?;
            }
            database::cache_chunk(tx, &chunk, &geometry)?;
            irys_database::store_ingress_data_hash(
                tx,
                data_commitment,
                local_address,
                chunk.tx_offset,
                irys_types::generate_ingress_data_hash(&chunk.bytes.0, local_address),
            )?;
            let mut cursor = tx.cursor_dup_write::<CachedChunksIndex>()?;
            let entry = cursor
                .seek_by_key_subkey(data_commitment, *chunk.tx_offset)?
                .ok_or_else(|| eyre::eyre!("fixture cached body has no index"))?;
            tx.delete::<CachedChunksIndex>(data_commitment, Some(entry.clone()))?;
            let mut aged = entry;
            // Persisted age makes pruning eligible without a wall-clock sleep.
            aged.meta.updated_at = UnixTimestamp::from_secs(0);
            tx.put::<CachedChunksIndex>(data_commitment, aged)?;
            Ok(())
        })?;
        let migration_height = 10;
        assert_eq!(
            db.view_cache_eyre(|tx| {
                let consensus_tx = db.tx()?;
                InnerCacheTask::root_migration(
                    tx.inner(),
                    &consensus_tx,
                    data_commitment,
                    migration_height,
                )
            })?,
            RootMigration::Migrated,
            "both transactions are migrated; that alone must not release an unwritten placement"
        );

        let genesis = new_mock_signed_header();
        let block_tree = BlockTree::new(&genesis, config.consensus.clone());
        let (cache_sender, _cache_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut modules = vec![Arc::clone(&storage), Arc::clone(&other_storage)];
        if reverse_modules {
            modules.reverse();
        }
        let task = InnerCacheTask {
            db: db.clone(),
            block_tree_guard: BlockTreeReadGuard::new(Arc::new(RwLock::new(block_tree))),
            block_index_guard: BlockIndexReadGuard::new(BlockIndex::new_for_testing(db.clone())),
            config,
            gossip_broadcast: tokio::sync::mpsc::unbounded_channel().0,
            ingress_proof_generation_state: IngressProofGenerationState::default(),
            cache_sender,
            storage_modules_guard: StorageModulesReadGuard::new(Arc::new(RwLock::new(modules))),
            replica_custody: ReplicaCustody::all_replicated(),
            prune_recheck_pause: Arc::new(PruneRecheckPause::new()),
        };
        let cached_body = || {
            db.view_cache_eyre(|tx| {
                database::cached_chunk_by_chunk_offset(tx, data_commitment, chunk.tx_offset)
            })
        };
        assert!(cached_body()?.is_some());
        assert!(db.view_cache_eyre(|tx| {
            task.cached_body_still_unpersisted(tx.inner(), data_commitment)
        })?);

        let tally = task.prune_durably_migrated_chunk_bodies(migration_height)?;

        assert!(
            cached_body()?.is_some(),
            "pruning reclaimed the reused-root body while placement 4 still needs it; \
             old placement is persisted, slot {new_slot} offset 4 is Entropy; {tally:?}"
        );
        assert_eq!(tally.deleted_durable, 0);

        new_storage.write_data_chunk(&chunk)?;
        new_storage.force_sync_pending_chunks()?;
        assert!(storage.is_data_chunk_persisted_at(old_offset));
        assert!(new_storage.is_data_chunk_persisted_at(new_offset));
        assert!(!db.view_cache_eyre(|tx| {
            task.cached_body_still_unpersisted(tx.inner(), data_commitment)
        })?);
        let completed = task.prune_durably_migrated_chunk_bodies(migration_height)?;
        assert_eq!(completed.deleted_durable, 1);
        assert!(cached_body()?.is_none());
        Ok(())
    }

    /// What one capacity-prune fixture body looks like on this node.
    #[derive(Clone, Copy, Default)]
    struct OldBody {
        local_proof: bool,
        assigned: bool,
        migrated: bool,
        /// The storage module holds offset 0 as persisted `Data`.
        durable: bool,
        /// This signer recorded the chunk's compact ingress hash.
        ingress_hash: bool,
        /// The root's `CachedDataRoots` row is gone, as for a body ingress
        /// cached with its data size taken from a storage-module index.
        no_root_record: bool,
    }

    /// One old cached body on a task built from an `OldBody`, ready for any
    /// number of passes. `broadcasts` receives everything the task gossips.
    struct OldBodyTask {
        _temp_dir: irys_testing_utils::utils::tempfile::TempDir,
        db: DatabaseProvider,
        data_commitment: DataCommitment,
        task: InnerCacheTask,
        broadcasts: tokio::sync::mpsc::UnboundedReceiver<Traced<GossipBroadcastMessageV2>>,
    }

    impl OldBodyTask {
        /// Whether the cached body is still indexed.
        fn survives(&self) -> eyre::Result<bool> {
            self.db.view_cache(|rtx| -> eyre::Result<bool> {
                let mut dup_cursor = rtx.cursor_dup_read::<CachedChunksIndex>()?;
                let mut walk = dup_cursor.walk(Some(self.data_commitment))?;
                Ok(walk
                    .next()
                    .transpose()?
                    .is_some_and(|(root, _)| root == self.data_commitment))
            })?
        }
    }

    fn old_body_task(body: OldBody, replica_custody: ReplicaCustody) -> eyre::Result<OldBodyTask> {
        let OldBody {
            local_proof,
            assigned,
            migrated,
            durable,
            ingress_hash,
            no_root_record,
        } = body;
        let node_config = NodeConfig::testing();
        let config = Config::new_with_random_peer_id(node_config);
        let _temp_dir = irys_testing_utils::utils::TempDirBuilder::new().build();
        let db = DatabaseProvider::for_testing(_temp_dir.path(), &_temp_dir.path().join("cache"))?;
        let tx_header = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1 {
                data_tree_root: DataTreeRoot(H256::random()),
                data_size: 64,
                ..Default::default()
            },
            metadata: DataTransactionMetadata::new(),
        });
        db.update(|wtx| {
            db.update_cache_eyre(|cache_tx| {
                database::cache_data_root(
                    cache_tx,
                    &tx_header,
                    None,
                    &irys_types::data_tree::Geometry::TESTING,
                )?;
                if migrated {
                    irys_database::set_data_tx_included_height(wtx, &tx_header.id, 1)
                        .map_err(|e| eyre::eyre!("set_data_tx_included_height: {e:?}"))?;
                }
                eyre::Ok(())
            })
        })??;
        let chunk = UnpackedChunk {
            data_tree_root: tx_header.data_tree_root,
            data_size: tx_header.data_size,
            data_path: Base64(vec![]),
            bytes: Base64(vec![2_u8; 8]),
            tx_offset: TxChunkOffset::from(0_u32),
        };
        db.update_cache(|wtx| {
            database::cache_chunk(wtx, &chunk, &irys_types::data_tree::Geometry::TESTING)?;
            // Mark the cached chunk as very old so it qualifies for age-based pruning
            let mut cur = wtx.cursor_dup_write::<CachedChunksIndex>()?;
            let mut walk = cur.walk_dup(
                Some(tx_header.data_commitment(&irys_types::data_tree::Geometry::TESTING)),
                None,
            )?;
            // Put the aged entries back after the walk: MDBX aborts when this table gets a
            // write while the walk deletes through its cursor (see
            // `put_during_delete_current_walk_aborts` in irys-database).
            let mut aged_entries = Vec::new();
            while let Some((_k, entry)) = walk.next().transpose()? {
                walk.delete_current()?;
                let mut updated = entry;
                updated.meta.updated_at = UnixTimestamp::from_secs(0);
                aged_entries.push(updated);
            }
            for updated in aged_entries {
                wtx.put::<CachedChunksIndex>(
                    tx_header.data_commitment(&irys_types::data_tree::Geometry::TESTING),
                    updated,
                )?;
            }
            eyre::Ok(())
        })??;

        let genesis_block = new_mock_signed_header();
        let block_tree = BlockTree::new(&genesis_block, config.consensus.clone());
        let block_tree_guard =
            irys_domain::BlockTreeReadGuard::new(Arc::new(RwLock::new(block_tree)));
        let block_index = BlockIndex::new_for_testing(db.clone());
        let block_index_guard =
            irys_domain::block_index_guard::BlockIndexReadGuard::new(block_index);
        if local_proof {
            db.update_cache(|wtx| {
                let ingress_proof =
                    test_ingress_proof(tx_header.data_tree_root, tx_header.data_size);
                store_test_ingress_proof(
                    wtx,
                    &ingress_proof,
                    config.irys_signer().address(),
                    &irys_types::data_tree::Geometry::TESTING,
                )?;
                eyre::Ok(())
            })??;
        }
        if no_root_record {
            db.update_cache(|wtx| {
                wtx.delete::<CachedDataRoots>(
                    tx_header.data_commitment(&irys_types::data_tree::Geometry::TESTING),
                    None,
                )?;
                eyre::Ok(())
            })??;
        }
        if ingress_hash {
            db.update_cache(|wtx| {
                irys_database::store_ingress_data_hash(
                    wtx,
                    tx_header.data_commitment(&irys_types::data_tree::Geometry::TESTING),
                    config.irys_signer().address(),
                    TxChunkOffset::from(0_u32),
                    H256::random(),
                )?;
                eyre::Ok(())
            })??;
        }
        let storage_modules_guard = if assigned || durable {
            // A placement for the chunk, persisted `Data` only when durable.
            let durable_offsets: &[u32] = if durable { &[0] } else { &[] };
            storage_modules_guard_with_durable(
                _temp_dir.path().join("sm"),
                tx_header.data_commitment(&irys_types::data_tree::Geometry::TESTING),
                tx_header.data_size,
                durable_offsets,
            )?
        } else {
            test_storage_modules_guard()
        };
        let (cache_sender, _cache_rx) = tokio::sync::mpsc::unbounded_channel();
        let (gossip_broadcast, broadcasts) = tokio::sync::mpsc::unbounded_channel();
        let task = InnerCacheTask {
            db: db.clone(),
            block_tree_guard,
            block_index_guard,
            config,
            gossip_broadcast,
            ingress_proof_generation_state: IngressProofGenerationState::default(),
            cache_sender,
            storage_modules_guard,
            replica_custody,
            #[cfg(test)]
            prune_recheck_pause: Arc::new(PruneRecheckPause::new()),
        };
        Ok(OldBodyTask {
            _temp_dir,
            db,
            data_commitment: tx_header.data_commitment(&irys_types::data_tree::Geometry::TESTING),
            task,
            broadcasts,
        })
    }

    /// Runs one capacity prune over an old cached body. Reports whether it is
    /// still cached, and the pass tally.
    fn old_body_capacity_prune(body: OldBody) -> eyre::Result<(bool, PruneTally)> {
        let fixture = old_body_task(body, ReplicaCustody::all_replicated())?;
        let tally = fixture.task.prune_durably_migrated_chunk_bodies(10)?;
        Ok((fixture.survives()?, tally))
    }

    /// A migrated body this node neither stores, proves nor owes stays until
    /// a replica attests it, and coverage is offered exactly that body.
    #[tokio::test]
    async fn an_unattested_unplaced_body_survives_reclaim() -> eyre::Result<()> {
        let coverage = Arc::new(replica_custody::stubs::ReleasedOnly::default());
        let fixture = old_body_task(
            OldBody {
                migrated: true,
                ..Default::default()
            },
            ReplicaCustody::new(coverage.clone()),
        )?;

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
        let offered: Vec<_> = calls[0]
            .iter()
            .map(|candidate| (candidate.data_commitment, candidate.tx_offset))
            .collect();
        assert_eq!(
            offered,
            vec![(fixture.data_commitment, TxChunkOffset::from(0_u32))]
        );
        Ok(())
    }

    #[tokio::test]
    async fn an_attested_unplaced_body_is_deleted() -> eyre::Result<()> {
        let coverage = Arc::new(replica_custody::stubs::ReleasedOnly::default());
        let fixture = old_body_task(
            OldBody {
                migrated: true,
                ..Default::default()
            },
            ReplicaCustody::new(coverage.clone()),
        )?;
        coverage
            .keys
            .lock()
            .unwrap()
            .insert((fixture.data_commitment, TxChunkOffset::from(0_u32)));

        let tally = fixture.task.prune_durably_migrated_chunk_bodies(10)?;

        assert!(!fixture.survives()?);
        assert_eq!(
            tally,
            PruneTally {
                candidates: 1,
                deleted_unplaced: 1,
                unplaced_attempted: 1,
                ..Default::default()
            }
        );
        Ok(())
    }

    /// A `HoldOnly` pass keeps bodies a `Reclaim` pass deletes, and counts
    /// them as held rather than in no outcome.
    #[rstest::rstest]
    #[case::durable(
        OldBody { migrated: true, durable: true, ingress_hash: true, ..Default::default() },
        PruneTally { candidates: 1, deleted_durable: 1, ..Default::default() },
    )]
    #[case::released_unplaced(
        OldBody { migrated: true, ..Default::default() },
        PruneTally { candidates: 1, deleted_unplaced: 1, unplaced_attempted: 1, ..Default::default() },
    )]
    #[tokio::test]
    async fn a_hold_only_pass_deletes_nothing(
        #[case] body: OldBody,
        #[case] reclaimed: PruneTally,
    ) -> eyre::Result<()> {
        let fixture = old_body_task(body, ReplicaCustody::all_replicated())?;

        let held = fixture.task.prune_chunk_bodies(10, PassMode::HoldOnly)?;

        assert!(fixture.survives()?);
        assert_eq!(
            held,
            PruneTally {
                candidates: 1,
                hold_only: 1,
                ..Default::default()
            }
        );
        let tally = fixture.task.prune_chunk_bodies(10, PassMode::Reclaim)?;
        assert!(!fixture.survives()?, "the same body is reclaimable");
        assert_eq!(tally, reclaimed);
        Ok(())
    }

    /// Below the threshold the pass runs, so held bodies are offered to
    /// coverage, but at most once per `HOLD_ONLY_INTERVAL`.
    #[tokio::test]
    async fn below_the_threshold_the_pass_holds_at_most_every_interval() -> eyre::Result<()> {
        let coverage = Arc::new(replica_custody::stubs::ReleasedOnly::default());
        let fixture = old_body_task(
            OldBody {
                migrated: true,
                ..Default::default()
            },
            ReplicaCustody::new(coverage.clone()),
        )?;

        // One cached chunk against the 10 GiB testing maximum.
        fixture.task.prune_cache(10)?;
        fixture.task.prune_cache(10)?;

        assert!(fixture.survives()?);
        assert_eq!(
            coverage.calls.lock().unwrap().len(),
            1,
            "the second pass falls within HOLD_ONLY_INTERVAL"
        );
        Ok(())
    }

    /// The offsets announced through the task's gossip sender since the last
    /// call, each checked to be a metadata-only `AnnounceOnly` message.
    fn announced(fixture: &mut OldBodyTask) -> Vec<(DataCommitment, TxChunkOffset)> {
        let mut announced = Vec::new();
        while let Ok(message) = fixture.broadcasts.try_recv() {
            let (message, _span) = message.into_parts();
            assert_eq!(message.chunk_mode, ChunkBroadcastMode::AnnounceOnly);
            let irys_types::v2::GossipBroadcastDataV2::ChunkAnnouncement(ann) = &message.data
            else {
                panic!("expected metadata-only chunk announcement broadcast");
            };
            announced.push((
                irys_types::data_tree::data_commitment(
                    &fixture.task.config.data_tree_geometry(),
                    ann.data_tree_root,
                    ann.data_size,
                ),
                ann.tx_offset,
            ));
        }
        announced
    }

    fn root_survives(db: &DatabaseProvider, data_commitment: DataCommitment) -> eyre::Result<bool> {
        db.view_cache_eyre(|tx| {
            let mut dup_cursor = tx.cursor_dup_read::<CachedChunksIndex>()?;
            let mut walk = dup_cursor.walk(Some(data_commitment))?;
            Ok(walk
                .next()
                .transpose()?
                .is_some_and(|(root, _)| root == data_commitment))
        })
    }

    fn testing_data_commitment(tx_header: &DataTransactionHeader) -> DataCommitment {
        tx_header.data_commitment(&irys_types::data_tree::Geometry::TESTING)
    }

    /// Inserts an aged, migrated single-chunk root into `db`.
    /// When `with_header` is true, also stores the tx header so it can be
    /// linked into a canonical block for known placement; otherwise it has
    /// unknown placement (no resolvable span).
    fn add_aged_migrated_root(
        db: &DatabaseProvider,
        chunk_size: u64,
        with_header: bool,
        local_proof_signer: Option<irys_types::IrysAddress>,
    ) -> eyre::Result<DataTransactionHeader> {
        let tx_header = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1 {
                id: H256::random(),
                data_tree_root: DataTreeRoot(H256::random()),
                data_size: chunk_size,
                ledger_id: DataLedger::Submit as u32,
                ..Default::default()
            },
            metadata: DataTransactionMetadata::new(),
        });
        let data_commitment = testing_data_commitment(&tx_header);
        db.update(|wtx| {
            db.update_cache_eyre(|cache_tx| {
                database::cache_data_root(
                    cache_tx,
                    &tx_header,
                    None,
                    &irys_types::data_tree::Geometry::TESTING,
                )?;
                if with_header {
                    irys_database::insert_tx_header(wtx, &tx_header)?;
                }
                irys_database::set_data_tx_included_height(wtx, &tx_header.id, 1)
                    .map_err(|e| eyre::eyre!("set_data_tx_included_height: {e:?}"))?;
                let chunk = UnpackedChunk {
                    data_tree_root: tx_header.data_tree_root,
                    data_size: tx_header.data_size,
                    // Unique path per root so each chunk has its own `CachedChunks` row.
                    data_path: Base64(tx_header.data_tree_root.0.as_bytes().to_vec()),
                    bytes: Base64(vec![2_u8; 8]),
                    tx_offset: TxChunkOffset::from(0_u32),
                };
                database::cache_chunk(cache_tx, &chunk, &irys_types::data_tree::Geometry::TESTING)?;
                let mut cur = cache_tx.cursor_dup_write::<CachedChunksIndex>()?;
                let mut walk = cur.walk_dup(Some(data_commitment), None)?;
                let mut aged_entries = Vec::new();
                while let Some((_k, entry)) = walk.next().transpose()? {
                    walk.delete_current()?;
                    let mut updated = entry;
                    updated.meta.updated_at = UnixTimestamp::from_secs(0);
                    aged_entries.push(updated);
                }
                for updated in aged_entries {
                    cache_tx.put::<CachedChunksIndex>(data_commitment, updated)?;
                }
                if let Some(signer) = local_proof_signer {
                    let ingress_proof =
                        test_ingress_proof(tx_header.data_tree_root, tx_header.data_size);
                    store_test_ingress_proof(
                        cache_tx,
                        &ingress_proof,
                        signer,
                        &irys_types::data_tree::Geometry::TESTING,
                    )?;
                }
                eyre::Ok(())
            })
        })??;
        Ok(tx_header)
    }

    /// Writes genesis (height 0) and a migrated Submit block (height 1)
    /// containing `tx_ids` so `ledger_spans_for_root` resolves real spans for
    /// those transactions.
    fn install_migrated_submit_block(db: &DatabaseProvider, tx_ids: Vec<H256>) -> eyre::Result<()> {
        use irys_database::tables::{IrysBlockHeaders, MigratedBlockHashes};
        use irys_types::U256;

        let mut genesis = IrysBlockHeader::new_mock_header();
        genesis.height = 0;
        genesis.previous_block_hash = H256::zero();
        genesis.data_ledgers[DataLedger::Submit].total_chunks = 0;
        genesis.test_sign();

        let mut included = IrysBlockHeader::new_mock_header();
        included.height = 1;
        included.previous_block_hash = genesis.block_hash;
        included.cumulative_diff = U256::from(2_u64);
        included.data_ledgers[DataLedger::Submit].total_chunks = u64::try_from(tx_ids.len())?;
        included.data_ledgers[DataLedger::Submit].tx_ids = H256List(tx_ids);
        included.test_sign();

        db.update(|wtx| {
            wtx.put::<IrysBlockHeaders>(genesis.block_hash, genesis.clone().into())?;
            wtx.put::<MigratedBlockHashes>(0, genesis.block_hash)?;
            wtx.put::<IrysBlockHeaders>(included.block_hash, included.clone().into())?;
            wtx.put::<MigratedBlockHashes>(1, included.block_hash)?;
            eyre::Ok(())
        })??;
        Ok(())
    }

    /// Builds an empty `OldBodyTask` (no pre-seeded root) so tests can compose
    /// exact mixtures of known-placement, unknown-placement, and proven roots.
    fn empty_cache_task(replica_custody: ReplicaCustody) -> eyre::Result<OldBodyTask> {
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let _temp_dir = irys_testing_utils::utils::TempDirBuilder::new().build();
        let db = DatabaseProvider::for_testing(_temp_dir.path(), &_temp_dir.path().join("cache"))?;
        let genesis_block = new_mock_signed_header();
        let block_tree = BlockTree::new(&genesis_block, config.consensus.clone());
        let block_tree_guard =
            irys_domain::BlockTreeReadGuard::new(Arc::new(RwLock::new(block_tree)));
        let block_index = BlockIndex::new_for_testing(db.clone());
        let block_index_guard =
            irys_domain::block_index_guard::BlockIndexReadGuard::new(block_index);
        let (cache_sender, _cache_rx) = tokio::sync::mpsc::unbounded_channel();
        let (gossip_broadcast, broadcasts) = tokio::sync::mpsc::unbounded_channel();
        let task = InnerCacheTask {
            db: db.clone(),
            block_tree_guard,
            block_index_guard,
            config,
            gossip_broadcast,
            ingress_proof_generation_state: IngressProofGenerationState::default(),
            cache_sender,
            storage_modules_guard: test_storage_modules_guard(),
            replica_custody,
            #[cfg(test)]
            prune_recheck_pause: Arc::new(PruneRecheckPause::new()),
        };
        Ok(OldBodyTask {
            _temp_dir,
            db,
            data_commitment: DataCommitment(H256::zero()),
            task,
            broadcasts,
        })
    }

    /// A held unplaced body of known placement is released once the bounded
    /// custody hold TTL elapses during `Reclaim`, while a `HoldOnly` pass still
    /// keeps and re-announces it without resetting its hold timer.
    #[tokio::test]
    async fn bounded_custody_ttl_releases_held_unplaced_body() -> eyre::Result<()> {
        let custody =
            ReplicaCustody::new(Arc::new(replica_custody::stubs::ReleasedOnly::default()))
                .with_max_custody_hold(std::time::Duration::ZERO);
        let mut fixture = empty_cache_task(custody)?;
        let chunk_size = fixture.task.config.consensus.chunk_size;
        let tx = add_aged_migrated_root(&fixture.db, chunk_size, true, None)?;
        install_migrated_submit_block(&fixture.db, vec![tx.id])?;
        fixture.data_commitment = testing_data_commitment(&tx);

        let hold_only = fixture.task.prune_chunk_bodies(10, PassMode::HoldOnly)?;
        assert_eq!(hold_only.kept_unreplicated, 1);
        assert_eq!(hold_only.reannounced, 1);
        assert_eq!(
            announced(&mut fixture),
            vec![(fixture.data_commitment, TxChunkOffset::from(0_u32))]
        );
        assert!(fixture.survives()?);

        let tally = fixture.task.prune_chunk_bodies(10, PassMode::Reclaim)?;
        assert_eq!(tally.deleted_unplaced, 1);
        assert_eq!(tally.kept_unreplicated, 0);
        assert_eq!(tally.reannounced, 0);
        assert!(announced(&mut fixture).is_empty());
        assert!(!fixture.survives()?, "TTL-expired body should be evicted");
        Ok(())
    }

    /// A body whose placement cannot be computed (no resolvable span) is exempt
    /// from the custody hold TTL in `Reclaim` and continues to be announced.
    #[tokio::test]
    async fn unknown_placement_body_outlives_custody_ttl_in_reclaim() -> eyre::Result<()> {
        let custody =
            ReplicaCustody::new(Arc::new(replica_custody::stubs::ReleasedOnly::default()))
                .with_max_custody_hold(std::time::Duration::ZERO);
        let mut fixture = old_body_task(
            OldBody {
                migrated: true,
                ..Default::default()
            },
            custody,
        )?;

        let tally = fixture.task.prune_chunk_bodies(10, PassMode::Reclaim)?;
        assert_eq!(tally.deleted_unplaced, 0);
        assert_eq!(tally.kept_unreplicated, 1);
        assert_eq!(tally.reannounced, 1);
        assert_eq!(
            announced(&mut fixture),
            vec![(fixture.data_commitment, TxChunkOffset::from(0_u32))]
        );
        assert!(
            fixture.survives()?,
            "unknown-placement body must outlive the custody hold TTL"
        );
        Ok(())
    }

    /// `HoldOnly` cadence and `ReannounceSchedule` share one pass `Instant`, so
    /// a `HoldOnly` pass exactly `HOLD_ONLY_INTERVAL` after the first is both
    /// admitted and announces held keys again without slipping to 2x interval.
    #[tokio::test]
    async fn hold_only_and_reannounce_share_pass_clock() -> eyre::Result<()> {
        let mut fixture = old_body_task(
            OldBody {
                migrated: true,
                ..Default::default()
            },
            ReplicaCustody::new(Arc::new(replica_custody::stubs::ReleasedOnly::default())),
        )?;
        let t0 = Instant::now();

        fixture.task.prune_cache_at(10, t0)?;
        assert_eq!(
            announced(&mut fixture),
            vec![(fixture.data_commitment, TxChunkOffset::from(0_u32))]
        );

        // One second early: HoldOnly pass is skipped.
        fixture
            .task
            .prune_cache_at(10, t0 + std::time::Duration::from_secs(299))?;
        assert!(announced(&mut fixture).is_empty());

        // Exactly at HOLD_ONLY_INTERVAL (300s): admitted and due for re-announce.
        fixture
            .task
            .prune_cache_at(10, t0 + std::time::Duration::from_secs(300))?;
        assert_eq!(
            announced(&mut fixture),
            vec![(fixture.data_commitment, TxChunkOffset::from(0_u32))]
        );
        Ok(())
    }

    /// Under `CacheFull` pressure, `Reclaim` evicts only the needed budget:
    /// known-placement bodies oldest-first before unknown-placement bodies,
    /// never evicts locally proven bodies, and never announces a body it
    /// deletes in the same pass.
    #[tokio::test]
    async fn cache_full_pressure_releases_held_unplaced_body() -> eyre::Result<()> {
        let custody =
            ReplicaCustody::new(Arc::new(replica_custody::stubs::ReleasedOnly::default()));
        let mut fixture = empty_cache_task(custody)?;
        let chunk_size = fixture.task.config.consensus.chunk_size;
        let signer = fixture.task.config.irys_signer().address();
        let t0 = Instant::now();

        // 1. Seed an unknown-placement body first so it has the oldest hold clock,
        //    plus a locally proven body that must never be evicted.
        let unknown_older = add_aged_migrated_root(&fixture.db, chunk_size, false, None)?;
        let proven = add_aged_migrated_root(&fixture.db, chunk_size, true, Some(signer))?;
        fixture
            .task
            .prune_chunk_bodies_at(10, PassMode::HoldOnly, t0)?;
        let _ = announced(&mut fixture);

        // 2. Seed `known_older` at t0 + 10s, then `known_newer` at t0 + 20s.
        let known_older = add_aged_migrated_root(&fixture.db, chunk_size, true, None)?;
        install_migrated_submit_block(&fixture.db, vec![proven.id, known_older.id])?;
        fixture.task.prune_chunk_bodies_at(
            10,
            PassMode::HoldOnly,
            t0 + std::time::Duration::from_secs(10),
        )?;
        let _ = announced(&mut fixture);

        let known_newer = add_aged_migrated_root(&fixture.db, chunk_size, true, None)?;
        install_migrated_submit_block(
            &fixture.db,
            vec![proven.id, known_older.id, known_newer.id],
        )?;
        fixture.task.prune_chunk_bodies_at(
            10,
            PassMode::HoldOnly,
            t0 + std::time::Duration::from_secs(20),
        )?;
        let _ = announced(&mut fixture);

        // Pass 1 (at t0 + 400s so all surviving bodies are due to announce):
        // 4 chunks in cache, max = 4 * chunk_size -> budget = 1.
        // Must delete `known_older` (not `unknown_older`, even though unknown is older).
        let mut node_config = fixture.task.config.node_config.clone();
        node_config.cache.max_cache_size_bytes = 4 * chunk_size;
        fixture.task.config = Config::new(node_config, fixture.task.config.peer_id);

        let tally1 = fixture.task.prune_chunk_bodies_at(
            10,
            PassMode::Reclaim,
            t0 + std::time::Duration::from_secs(400),
        )?;
        assert_eq!(tally1.deleted_unplaced, 1);
        assert_eq!(tally1.unplaced_attempted, 1);
        assert_eq!(tally1.unplaced_kept(), 0);
        assert_eq!(tally1.kept_unreplicated, 2);
        assert!(!root_survives(
            &fixture.db,
            testing_data_commitment(&known_older)
        )?);
        assert!(root_survives(
            &fixture.db,
            testing_data_commitment(&known_newer)
        )?);
        assert!(root_survives(
            &fixture.db,
            testing_data_commitment(&unknown_older)
        )?);
        assert!(root_survives(
            &fixture.db,
            testing_data_commitment(&proven)
        )?);
        let ann1 = announced(&mut fixture);
        assert!(
            !ann1.contains(&(
                testing_data_commitment(&known_older),
                TxChunkOffset::from(0_u32)
            )),
            "pressure-evicted body must not be announced in the same pass"
        );
        assert!(ann1.contains(&(
            testing_data_commitment(&known_newer),
            TxChunkOffset::from(0_u32)
        )));
        assert!(ann1.contains(&(
            testing_data_commitment(&unknown_older),
            TxChunkOffset::from(0_u32)
        )));

        // Pass 2: 3 chunks left, max = 3 * chunk_size -> budget = 1.
        // Must delete `known_newer` before `unknown_older`.
        let mut node_config = fixture.task.config.node_config.clone();
        node_config.cache.max_cache_size_bytes = 3 * chunk_size;
        fixture.task.config = Config::new(node_config, fixture.task.config.peer_id);
        let tally2 = fixture.task.prune_chunk_bodies_at(
            10,
            PassMode::Reclaim,
            t0 + std::time::Duration::from_secs(800),
        )?;
        assert_eq!(tally2.deleted_unplaced, 1);
        assert_eq!(tally2.kept_unreplicated, 1);
        assert!(!root_survives(
            &fixture.db,
            testing_data_commitment(&known_newer)
        )?);
        assert!(root_survives(
            &fixture.db,
            testing_data_commitment(&unknown_older)
        )?);
        assert!(root_survives(
            &fixture.db,
            testing_data_commitment(&proven)
        )?);

        // Pass 3: 2 chunks left, max = 2 * chunk_size -> budget = 1.
        // Now no known-placement held body remains, so `unknown_older` is evicted
        // while `proven` remains protected.
        let mut node_config = fixture.task.config.node_config.clone();
        node_config.cache.max_cache_size_bytes = 2 * chunk_size;
        fixture.task.config = Config::new(node_config, fixture.task.config.peer_id);
        let tally3 = fixture.task.prune_chunk_bodies_at(
            10,
            PassMode::Reclaim,
            t0 + std::time::Duration::from_secs(1200),
        )?;
        assert_eq!(tally3.deleted_unplaced, 1);
        assert_eq!(tally3.kept_unreplicated, 0);
        assert!(!root_survives(
            &fixture.db,
            testing_data_commitment(&unknown_older)
        )?);
        assert!(
            root_survives(&fixture.db, testing_data_commitment(&proven))?,
            "locally proven body must never be evicted under CacheFull pressure"
        );
        Ok(())
    }

    /// Test coverage hook that stores a local ingress proof for a target root
    /// after the scan phase (inside `ReplicaCoverage::released`), simulating a
    /// body that becomes locally protected before the delete phase runs.
    #[derive(Debug)]
    struct ProofOnCoverageHook {
        db: DatabaseProvider,
        signer: irys_types::IrysAddress,
        protect_tx: Mutex<Option<DataTransactionHeader>>,
    }

    impl replica_custody::ReplicaCoverage for ProofOnCoverageHook {
        fn released(
            &self,
            _candidates: &[CoverageCandidate],
        ) -> BTreeSet<(DataCommitment, TxChunkOffset)> {
            if let Some(protected) = self.protect_tx.lock().unwrap().take() {
                let proof = test_ingress_proof(protected.data_tree_root, protected.data_size);
                self.db
                    .update_cache_eyre(|tx| {
                        store_test_ingress_proof(
                            tx,
                            &proof,
                            self.signer,
                            &irys_types::data_tree::Geometry::TESTING,
                        )?;
                        Ok(())
                    })
                    .expect("insert local ingress proof in hook");
            }
            BTreeSet::new()
        }
    }

    /// When the write path skips the oldest pressure candidate (because a local
    /// proof arrived since the scan), pressure eviction continues to the
    /// next-oldest candidate instead of wasting its budget, and does not
    /// double-count the skipped candidate in `kept_unreplicated`.
    #[tokio::test]
    async fn pressure_eviction_skips_newly_protected_body_without_wasting_budget_or_double_counting()
    -> eyre::Result<()> {
        let mut fixture = empty_cache_task(ReplicaCustody::all_replicated())?;
        let chunk_size = fixture.task.config.consensus.chunk_size;
        let signer = fixture.task.config.irys_signer().address();
        let hook = Arc::new(ProofOnCoverageHook {
            db: fixture.db.clone(),
            signer,
            protect_tx: Mutex::new(None),
        });
        fixture.task.replica_custody = ReplicaCustody::new(hook.clone());
        let t0 = Instant::now();

        let older = add_aged_migrated_root(&fixture.db, chunk_size, true, None)?;
        install_migrated_submit_block(&fixture.db, vec![older.id])?;
        fixture
            .task
            .prune_chunk_bodies_at(10, PassMode::HoldOnly, t0)?;

        let newer = add_aged_migrated_root(&fixture.db, chunk_size, true, None)?;
        install_migrated_submit_block(&fixture.db, vec![older.id, newer.id])?;
        fixture.task.prune_chunk_bodies_at(
            10,
            PassMode::HoldOnly,
            t0 + std::time::Duration::from_secs(10),
        )?;
        let _ = announced(&mut fixture);

        // Arm the hook so `older` gets a local proof right before deletion.
        *hook.protect_tx.lock().unwrap() = Some(older.clone());
        let mut node_config = fixture.task.config.node_config.clone();
        node_config.cache.max_cache_size_bytes = 2 * chunk_size;
        fixture.task.config = Config::new(node_config, fixture.task.config.peer_id);

        let tally = fixture.task.prune_chunk_bodies_at(
            10,
            PassMode::Reclaim,
            t0 + std::time::Duration::from_secs(400),
        )?;
        assert!(
            root_survives(&fixture.db, testing_data_commitment(&older))?,
            "newly proven older body must be skipped"
        );
        assert!(
            !root_survives(&fixture.db, testing_data_commitment(&newer))?,
            "budget must continue to the next-oldest held body"
        );
        assert_eq!(tally.unplaced_attempted, 2);
        assert_eq!(tally.deleted_unplaced, 1);
        assert_eq!(tally.unplaced_kept(), 1);
        assert_eq!(
            tally.kept_unreplicated, 0,
            "skipped pressure candidate must not be counted in both unplaced_kept and kept_unreplicated"
        );
        assert!(
            !announced(&mut fixture)
                .contains(&(testing_data_commitment(&newer), TxChunkOffset::from(0_u32))),
            "deleted body must not be announced in the same pass"
        );
        Ok(())
    }

    /// A TTL-expired key whose delete is skipped by the write path still gets
    /// announced in that pass instead of being dropped from the announce set
    /// before its delete outcome is known.
    #[tokio::test]
    async fn ttl_expired_body_whose_delete_is_skipped_is_still_announced() -> eyre::Result<()> {
        let mut fixture = empty_cache_task(ReplicaCustody::all_replicated())?;
        let chunk_size = fixture.task.config.consensus.chunk_size;
        let signer = fixture.task.config.irys_signer().address();
        let hook = Arc::new(ProofOnCoverageHook {
            db: fixture.db.clone(),
            signer,
            protect_tx: Mutex::new(None),
        });
        fixture.task.replica_custody =
            ReplicaCustody::new(hook.clone()).with_max_custody_hold(std::time::Duration::ZERO);

        let tx = add_aged_migrated_root(&fixture.db, chunk_size, true, None)?;
        install_migrated_submit_block(&fixture.db, vec![tx.id])?;
        *hook.protect_tx.lock().unwrap() = Some(tx.clone());

        let tally = fixture.task.prune_chunk_bodies(10, PassMode::Reclaim)?;
        assert!(root_survives(&fixture.db, testing_data_commitment(&tx))?);
        assert_eq!(tally.deleted_unplaced, 0);
        assert_eq!(tally.unplaced_attempted, 1);
        assert_eq!(tally.reannounced, 1);
        assert_eq!(
            announced(&mut fixture),
            vec![(testing_data_commitment(&tx), TxChunkOffset::from(0_u32))]
        );
        Ok(())
    }

    /// Test coverage hook that removes `CachedDataRoots` for a target root
    /// between the scan and write phases so `prune_unprotected_batches` skips
    /// it via the write-time migration check.
    #[derive(Debug)]
    struct UnmigrateOnCoverageHook {
        db: DatabaseProvider,
        target_root: Mutex<Option<DataCommitment>>,
    }

    impl replica_custody::ReplicaCoverage for UnmigrateOnCoverageHook {
        fn released(
            &self,
            candidates: &[CoverageCandidate],
        ) -> BTreeSet<(DataCommitment, TxChunkOffset)> {
            if let Some(root) = self.target_root.lock().unwrap().take() {
                self.db
                    .update_cache_eyre(|tx| {
                        tx.delete::<CachedDataRoots>(root, None)?;
                        Ok(())
                    })
                    .expect("remove CachedDataRoots in hook");
            }
            candidates
                .iter()
                .map(|c| (c.data_commitment, c.tx_offset))
                .collect()
        }
    }

    /// An unplaced candidate skipped at write time because its root lost
    /// migrated status is counted in `root_not_migrated` and excluded from
    /// `unplaced_kept()`.
    #[tokio::test]
    async fn migration_skipped_unplaced_candidate_is_not_double_counted_in_unplaced_kept()
    -> eyre::Result<()> {
        let mut fixture = empty_cache_task(ReplicaCustody::all_replicated())?;
        let chunk_size = fixture.task.config.consensus.chunk_size;
        let hook = Arc::new(UnmigrateOnCoverageHook {
            db: fixture.db.clone(),
            target_root: Mutex::new(None),
        });
        fixture.task.replica_custody = ReplicaCustody::new(hook.clone());

        let tx = add_aged_migrated_root(&fixture.db, chunk_size, true, None)?;
        install_migrated_submit_block(&fixture.db, vec![tx.id])?;
        *hook.target_root.lock().unwrap() = Some(testing_data_commitment(&tx));

        let tally = fixture.task.prune_chunk_bodies(10, PassMode::Reclaim)?;
        assert!(root_survives(&fixture.db, testing_data_commitment(&tx))?);
        assert_eq!(tally.deleted_unplaced, 0);
        assert_eq!(tally.root_not_migrated, 1);
        assert_eq!(tally.unplaced_unmigrated, 1);
        assert_eq!(
            tally.unplaced_kept(),
            0,
            "migration-skipped unplaced candidate must not also count in unplaced_kept"
        );
        Ok(())
    }

    /// A held body is announced by a pass in either mode, and not again
    /// within the re-announce interval.
    #[tokio::test]
    async fn a_held_body_is_announced_once_per_interval() -> eyre::Result<()> {
        let mut fixture = old_body_task(
            OldBody {
                migrated: true,
                ..Default::default()
            },
            ReplicaCustody::new(Arc::new(replica_custody::stubs::ReleasedOnly::default())),
        )?;

        let first = fixture.task.prune_chunk_bodies(10, PassMode::HoldOnly)?;
        assert_eq!(first.reannounced, 1);
        assert_eq!(
            announced(&mut fixture),
            vec![(fixture.data_commitment, TxChunkOffset::from(0_u32))]
        );

        let second = fixture.task.prune_chunk_bodies(10, PassMode::Reclaim)?;
        assert_eq!(second.reannounced, 0);
        assert!(announced(&mut fixture).is_empty());
        assert!(fixture.survives()?, "a held body is kept");
        Ok(())
    }

    /// Bodies replicas have released, and bodies this node stores, are not
    /// this node's to announce, even when a `HoldOnly` pass keeps them.
    #[rstest::rstest]
    #[case::released_unplaced(OldBody { migrated: true, ..Default::default() })]
    #[case::durable(OldBody { migrated: true, durable: true, ingress_hash: true, ..Default::default() })]
    #[tokio::test]
    async fn only_held_bodies_are_announced(#[case] body: OldBody) -> eyre::Result<()> {
        let mut fixture = old_body_task(body, ReplicaCustody::all_replicated())?;

        let tally = fixture.task.prune_chunk_bodies(10, PassMode::HoldOnly)?;

        assert_eq!(tally.reannounced, 0);
        assert!(announced(&mut fixture).is_empty());
        Ok(())
    }

    fn old_body_survives_capacity_prune(
        local_proof: bool,
        assigned: bool,
        migrated: bool,
    ) -> eyre::Result<bool> {
        old_body_capacity_prune(OldBody {
            local_proof,
            assigned,
            migrated,
            ..Default::default()
        })
        .map(|(survives, _)| survives)
    }

    /// Every body a pass collects lands in exactly one outcome.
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
            let (survives, tally) = old_body_capacity_prune(body)?;
            assert_eq!(survives, !deleted, "case {index}");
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

    // Only bodies this node stores or proves wait for local durability.
    #[tokio::test]
    async fn capacity_prune_protects_only_stored_or_proven_bodies() -> eyre::Result<()> {
        assert!(
            !old_body_survives_capacity_prune(false, false, true)?,
            "a migrated body this node neither stores nor proves is reclaimed on age"
        );
        assert!(
            old_body_survives_capacity_prune(false, false, false)?,
            "before migration no node has a placement, so the body must stay"
        );
        assert!(
            old_body_survives_capacity_prune(true, false, true)?,
            "a body under a local ingress proof stays until durable"
        );
        assert!(
            old_body_survives_capacity_prune(false, true, true)?,
            "a body this node is assigned to store stays until durable"
        );
        assert!(old_body_survives_capacity_prune(true, true, true)?);
        Ok(())
    }

    /// At the hard cap, an expired local proof is the only fence for a cached
    /// body this node has not persisted. `prune_cache` must keep both.
    #[tokio::test]
    async fn capacity_prune_keeps_unpersisted_body_behind_expired_local_proof() -> eyre::Result<()>
    {
        let (proofs, chunks) = prune_cache_expired_proof(0, true, false, 1, None)?;
        assert_eq!(
            proofs, 1,
            "an expired local proof must stay while a cached body is unpersisted"
        );
        assert_eq!(chunks, 1, "the unpersisted body must stay with that proof");
        Ok(())
    }

    /// One persisted offset does not release the proof while another cached
    /// offset of the same root is still unpersisted.
    #[tokio::test]
    async fn capacity_prune_keeps_local_proof_while_any_cached_body_is_unpersisted()
    -> eyre::Result<()> {
        let (proofs, chunks) = prune_cache_expired_proof(0, true, false, 2, Some(&[0]))?;
        assert_eq!(
            proofs, 1,
            "an unpersisted sibling still needs the local proof"
        );
        assert_eq!(
            chunks, 2,
            "neither cached body is deleted with the proof in place"
        );
        Ok(())
    }

    /// Orders the cap must still allow: no cached body, every cached body
    /// persisted on an unstaked node, a remote proof, a fully promoted local
    /// proof, and a cache that is under the hard cap. A staked miner whose
    /// live Submit modules hold its assigned ranges keeps its proof; see
    /// `prune_ingress_proofs_at_capacity_keeps_local_proof_for_stored_submit_copy`.
    #[tokio::test]
    async fn capacity_prune_still_drops_proofs_that_do_not_fence_unpersisted_bodies()
    -> eyre::Result<()> {
        let (proofs, chunks) = prune_cache_expired_proof(0, true, false, 0, None)?;
        assert_eq!(
            proofs, 0,
            "no cached body: the expired local proof is deleted"
        );
        assert_eq!(chunks, 0);

        let (proofs, chunks) = prune_cache_expired_proof(0, true, false, 1, Some(&[0]))?;
        assert_eq!(
            proofs, 0,
            "persisted Data on an unstaked node: the expired local proof is deleted"
        );
        assert_eq!(
            chunks, 1,
            "the durable reclaim still needs the ingress hash"
        );

        let (proofs, chunks) = prune_cache_expired_proof(0, false, false, 1, None)?;
        assert_eq!(proofs, 0, "a remote proof is not a local fence");
        assert_eq!(
            chunks, 0,
            "the migrated body this node does not store is reclaimed"
        );

        let (proofs, chunks) = prune_cache_expired_proof(0, true, true, 1, None)?;
        assert_eq!(
            proofs, 0,
            "a fully promoted local proof still expires at capacity"
        );
        assert_eq!(chunks, 0, "promotion removes the unpromoted fence");

        let (proofs, chunks) = prune_cache_expired_proof(10_000, true, false, 1, None)?;
        assert_eq!(
            proofs, 1,
            "under the hard cap the local proof is not deleted"
        );
        assert_eq!(
            chunks, 1,
            "under the prune threshold the body is not scanned"
        );
        Ok(())
    }

    /// One `prune_cache` over an expired proof and `chunk_count` old migrated
    /// bodies. Returns `(proof rows left, cached chunk index rows left)`.
    ///
    /// `persisted_offsets` of `Some` installs one module that reports those
    /// partition offsets as persisted `Data`. `None` installs no module.
    fn prune_cache_expired_proof(
        max_cache_size_bytes: u64,
        local_proof: bool,
        promoted: bool,
        chunk_count: u32,
        persisted_offsets: Option<&[u32]>,
    ) -> eyre::Result<(usize, usize)> {
        let mut node_config = NodeConfig::testing();
        node_config.cache.max_cache_size_bytes = max_cache_size_bytes;
        let config = Config::new_with_random_peer_id(node_config);
        let _temp_dir = irys_testing_utils::utils::TempDirBuilder::new().build();
        let db = DatabaseProvider::for_testing(_temp_dir.path(), &_temp_dir.path().join("cache"))?;
        let data_size = 32_u64.saturating_mul(u64::from(chunk_count.max(1)));
        let tx_header = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1 {
                data_tree_root: DataTreeRoot(H256::random()),
                data_size,
                ..Default::default()
            },
            metadata: DataTransactionMetadata::new(),
        });
        let data_root = tx_header.data_tree_root;
        let data_key = tx_header.data_commitment(&irys_types::data_tree::Geometry::TESTING);
        db.update(|wtx| {
            db.update_cache_eyre(|cache_tx| {
                database::cache_data_root(
                    cache_tx,
                    &tx_header,
                    None,
                    &irys_types::data_tree::Geometry::TESTING,
                )?;
                database::insert_tx_header(wtx, &tx_header)?;
                irys_database::set_data_tx_included_height(wtx, &tx_header.id, 1)
                    .map_err(|e| eyre::eyre!("set_data_tx_included_height: {e:?}"))?;
                if promoted {
                    irys_database::set_data_tx_promoted_height(wtx, &tx_header.id, 2)
                        .map_err(|e| eyre::eyre!("set_data_tx_promoted_height: {e:?}"))?;
                }
                for offset in 0..chunk_count {
                    let chunk = UnpackedChunk {
                        data_tree_root: data_root,
                        data_size,
                        data_path: Base64(vec![offset as u8]),
                        bytes: Base64(vec![2_u8; 8]),
                        tx_offset: TxChunkOffset::from(offset),
                    };
                    database::cache_chunk(
                        cache_tx,
                        &chunk,
                        &irys_types::data_tree::Geometry::TESTING,
                    )?;
                }
                if chunk_count > 0 {
                    let mut cur = cache_tx.cursor_dup_write::<CachedChunksIndex>()?;
                    let mut walk = cur.walk_dup(Some(data_key), None)?;
                    // Put the aged entries back after the walk: MDBX aborts when this table gets a
                    // write while the walk deletes through its cursor (see
                    // `put_during_delete_current_walk_aborts` in irys-database).
                    let mut aged_entries = Vec::new();
                    while let Some((_k, entry)) = walk.next().transpose()? {
                        walk.delete_current()?;
                        let mut updated = entry;
                        updated.meta.updated_at = UnixTimestamp::from_secs(0);
                        aged_entries.push(updated);
                    }
                    for updated in aged_entries {
                        cache_tx.put::<CachedChunksIndex>(data_key, updated)?;
                    }
                }
                let mut proof = test_ingress_proof(tx_header.data_tree_root, tx_header.data_size);
                proof.anchor = H256::random();
                let address = if local_proof {
                    config.irys_signer().address()
                } else {
                    IrysAddress::random()
                };
                store_test_ingress_proof(
                    cache_tx,
                    &proof,
                    address,
                    &irys_types::data_tree::Geometry::TESTING,
                )?;
                eyre::Ok(())
            })
        })??;

        let sm_dir = irys_testing_utils::utils::TempDirBuilder::new().build();
        let storage_modules_guard = match persisted_offsets {
            Some(offsets) => storage_modules_guard_with_durable(
                sm_dir.path().to_path_buf(),
                data_key,
                data_size,
                offsets,
            )?,
            None => test_storage_modules_guard(),
        };
        let genesis_block = new_mock_signed_header();
        let block_tree = BlockTree::new(&genesis_block, config.consensus.clone());
        let block_tree_guard =
            irys_domain::BlockTreeReadGuard::new(Arc::new(RwLock::new(block_tree)));
        let block_index = BlockIndex::new_for_testing(db.clone());
        let block_index_guard =
            irys_domain::block_index_guard::BlockIndexReadGuard::new(block_index);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let service_task = InnerCacheTask {
            db: db.clone(),
            block_tree_guard,
            block_index_guard,
            config,
            gossip_broadcast: tokio::sync::mpsc::unbounded_channel().0,
            ingress_proof_generation_state: IngressProofGenerationState::default(),
            cache_sender: tx,
            storage_modules_guard,
            replica_custody: ReplicaCustody::all_replicated(),
            #[cfg(test)]
            prune_recheck_pause: Arc::new(PruneRecheckPause::new()),
        };
        service_task.prune_cache(10)?;

        let proofs = db.view_cache_eyre(|rtx| {
            Ok(irys_database::ingress_proofs_by_commitment(rtx, data_key)?.len())
        })?;
        let chunks = db.view_cache_eyre(|rtx| {
            let mut cursor = rtx.cursor_dup_read::<CachedChunksIndex>()?;
            let walker = cursor.walk_dup(Some(data_key), None)?;
            let rows = walker.collect::<Result<Vec<_>, _>>()?;
            Ok(rows.len())
        })?;
        Ok((proofs, chunks))
    }

    /// After open drops a placement, capacity prune must keep the replica's
    /// cached body while the assigned interval is not persisted `Data`.
    ///
    /// The ledger offset is slot 0. A module on another slot is not the
    /// custodian. Persisted `Data` ends the crash window, so that copy can go.
    #[tokio::test]
    async fn capacity_prune_keeps_replica_cache_after_placement_drop() -> eyre::Result<()> {
        assert!(
            replica_body_survives_capacity_prune(0, false)?,
            "assigned slot with an unpersisted interval must keep the cache after the placement row is gone"
        );
        assert!(
            !replica_body_survives_capacity_prune(1, false)?,
            "a module assigned a different slot does not keep this chunk"
        );
        assert!(
            !replica_body_survives_capacity_prune(0, true)?,
            "persisted Data ends the crash window; the cache copy can go"
        );
        Ok(())
    }

    /// One old migrated body, no local proof, no placement row.
    ///
    /// `persist_data` writes partition offset 0 as `Data`, then deletes the
    /// data-root row so the index looks like the open-time drop while the
    /// file still says `Data`.
    fn replica_body_survives_capacity_prune(
        slot_index: usize,
        persist_data: bool,
    ) -> eyre::Result<bool> {
        use irys_database::insert_tx_header;
        use irys_database::tables::{IrysBlockHeaders, MigratedBlockHashes};
        use irys_types::{H256List, IrysBlockHeader, PartitionChunkOffset, U256};

        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let chunk_size = config.consensus.chunk_size;
        let _temp_dir = irys_testing_utils::utils::TempDirBuilder::new().build();
        let db = DatabaseProvider::for_testing(_temp_dir.path(), &_temp_dir.path().join("cache"))?;
        let tx_header = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1 {
                data_tree_root: DataTreeRoot(H256::random()),
                data_size: chunk_size,
                ledger_id: DataLedger::Submit as u32,
                ..Default::default()
            },
            metadata: DataTransactionMetadata::new(),
        });
        let data_root = tx_header.data_tree_root;
        let data_key = tx_header.data_commitment(&irys_types::data_tree::Geometry::TESTING);
        db.update(|wtx| {
            db.update_cache_eyre(|cache_tx| {
                database::cache_data_root(
                    cache_tx,
                    &tx_header,
                    None,
                    &irys_types::data_tree::Geometry::TESTING,
                )?;
                insert_tx_header(wtx, &tx_header)?;
                irys_database::set_data_tx_included_height(wtx, &tx_header.id, 1)
                    .map_err(|e| eyre::eyre!("set_data_tx_included_height: {e:?}"))?;
                eyre::Ok(())
            })
        })??;
        let chunk = UnpackedChunk {
            data_tree_root: data_root,
            data_size: chunk_size,
            data_path: Base64(vec![]),
            bytes: Base64(vec![2_u8; 8]),
            tx_offset: TxChunkOffset::from(0_u32),
        };
        db.update_cache(|wtx| {
            database::cache_chunk(wtx, &chunk, &irys_types::data_tree::Geometry::TESTING)?;
            let mut cur = wtx.cursor_dup_write::<CachedChunksIndex>()?;
            let mut walk = cur.walk_dup(Some(data_key), None)?;
            // Put the aged entries back after the walk: MDBX aborts when this table gets a
            // write while the walk deletes through its cursor (see
            // `put_during_delete_current_walk_aborts` in irys-database).
            let mut aged_entries = Vec::new();
            while let Some((_k, entry)) = walk.next().transpose()? {
                walk.delete_current()?;
                let mut updated = entry;
                updated.meta.updated_at = UnixTimestamp::from_secs(0);
                aged_entries.push(updated);
            }
            for updated in aged_entries {
                wtx.put::<CachedChunksIndex>(data_key, updated)?;
            }
            eyre::Ok(())
        })??;

        let mut genesis = IrysBlockHeader::new_mock_header();
        genesis.height = 0;
        genesis.previous_block_hash = H256::zero();
        genesis.data_ledgers[DataLedger::Submit].total_chunks = 0;
        genesis.test_sign();
        let mut included = IrysBlockHeader::new_mock_header();
        included.height = 1;
        included.previous_block_hash = genesis.block_hash;
        included.cumulative_diff = U256::from(2_u64);
        let submit = &mut included.data_ledgers[DataLedger::Submit];
        submit.total_chunks = 1;
        submit.tx_ids = H256List(vec![tx_header.id]);
        included.test_sign();
        db.update(|wtx| {
            wtx.put::<IrysBlockHeaders>(genesis.block_hash, genesis.clone().into())?;
            wtx.put::<MigratedBlockHashes>(0, genesis.block_hash)?;
            wtx.put::<IrysBlockHeaders>(included.block_hash, included.clone().into())?;
            wtx.put::<MigratedBlockHashes>(1, included.block_hash)?;
            eyre::Ok(())
        })??;

        let sm_dir = irys_testing_utils::utils::TempDirBuilder::new().build();
        let storage_modules_guard = if persist_data {
            let guard = storage_modules_guard_with_durable(
                sm_dir.path().to_path_buf(),
                data_key,
                chunk_size,
                &[0],
            )?;
            let sm = guard.read()[0].clone();
            let (_, submodule) = sm.get_submodule_for_offset(PartitionChunkOffset::from(0))?;
            submodule.db.update(|tx| {
                tx.add_tx_path_hash_to_offset_range(
                    PartitionChunkOffset::from(0),
                    PartitionChunkOffset::from(0),
                    None,
                )
            })?;
            sm.clear_data_root_infos_in_range(
                PartitionChunkOffset::from(0),
                PartitionChunkOffset::from(0),
                &[data_key],
            )?;
            eyre::ensure!(
                sm.is_data_chunk_persisted_at(PartitionChunkOffset::from(0)),
                "fixture did not persist Data"
            );
            guard
        } else {
            assigned_module_without_placement(sm_dir.path().to_path_buf(), slot_index)?
        };
        {
            let sm = storage_modules_guard.read()[0].clone();
            let placed = sm.placed_tx_offsets_for_data_root(
                data_key,
                &BTreeSet::from([TxChunkOffset::from(0)]),
            )?;
            eyre::ensure!(placed.is_empty(), "fixture still has a placement row");
            if !persist_data {
                eyre::ensure!(
                    !sm.is_data_chunk_persisted_at(PartitionChunkOffset::from(0)),
                    "unpersisted fixture is already Data"
                );
            }
        }

        let genesis_block = new_mock_signed_header();
        let block_tree = BlockTree::new(&genesis_block, config.consensus.clone());
        let block_tree_guard =
            irys_domain::BlockTreeReadGuard::new(Arc::new(RwLock::new(block_tree)));
        let block_index = BlockIndex::new_for_testing(db.clone());
        let block_index_guard =
            irys_domain::block_index_guard::BlockIndexReadGuard::new(block_index);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let service_task = InnerCacheTask {
            db: db.clone(),
            block_tree_guard,
            block_index_guard,
            config,
            gossip_broadcast: tokio::sync::mpsc::unbounded_channel().0,
            ingress_proof_generation_state: IngressProofGenerationState::default(),
            cache_sender: tx,
            storage_modules_guard,
            replica_custody: ReplicaCustody::all_replicated(),
            #[cfg(test)]
            prune_recheck_pause: Arc::new(PruneRecheckPause::new()),
        };
        service_task.prune_durably_migrated_chunk_bodies(10)?;
        db.view_cache(|rtx| -> eyre::Result<bool> {
            let mut dup_cursor = rtx.cursor_dup_read::<CachedChunksIndex>()?;
            let mut walk = dup_cursor.walk(Some(data_key))?;
            Ok(walk
                .next()
                .transpose()?
                .is_some_and(|(root, _)| root == data_key))
        })?
    }

    /// Ledger-assigned module with an empty index. Intervals stay `Uninitialized`.
    fn assigned_module_without_placement(
        base_directory: std::path::PathBuf,
        slot_index: usize,
    ) -> eyre::Result<StorageModulesReadGuard> {
        assigned_module_with_fission(base_directory, slot_index, None)
    }

    /// [`assigned_module_without_placement`] with an optional Fission resize
    /// geometry, so a test can finalize a resize on the module.
    fn assigned_module_with_fission(
        base_directory: std::path::PathBuf,
        slot_index: usize,
        fission: Option<irys_types::hardfork_config::Fission>,
    ) -> eyre::Result<StorageModulesReadGuard> {
        use irys_domain::{StorageModule, StorageModuleInfo};
        use irys_types::{
            ConsensusConfig, PartitionChunkOffset, partition::PartitionAssignment,
            partition_chunk_offset_ie,
        };

        let num_chunks = 10_u64;
        let mut consensus = ConsensusConfig {
            chunk_size: 32,
            num_chunks_in_partition: num_chunks,
            num_chunks_in_recall_range: 2,
            num_partitions_per_slot: irys_types::ReplicaCount::new(1),
            entropy_packing_iterations: 1,
            chain_id: 1,
            ..ConsensusConfig::testing()
        };
        consensus.hardforks.fission = fission;
        let node_config = NodeConfig {
            consensus: irys_types::ConsensusOptions::Custom(consensus),
            base_directory,
            ..NodeConfig::testing()
        };
        let sm_config = Config::new_with_random_peer_id(node_config);
        let info = StorageModuleInfo {
            id: 0,
            partition_assignment: Some(PartitionAssignment {
                ledger_id: Some(DataLedger::Submit.into()),
                slot_index: Some(slot_index),
                miner_address: IrysAddress::random(),
                partition_hash: H256::random(),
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

    /// One assigned span. `persisted_own` writes this root as `Data` at partition 0.
    ///
    /// The fixture partition is 10 chunks. Returns `(kept, index span views, interval visits)`
    /// for the single candidate.
    fn span_keep(case: SpanKeepCase) -> eyre::Result<(bool, u64, u64)> {
        use irys_database::insert_tx_header;
        use irys_database::tables::{IrysBlockHeaders, MigratedBlockHashes};
        use irys_types::{H256, IrysBlockHeader, U256};

        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let chunk_size = config.consensus.chunk_size;
        let _temp_dir = irys_testing_utils::utils::TempDirBuilder::new().build();
        let db = DatabaseProvider::for_testing(_temp_dir.path(), &_temp_dir.path().join("cache"))?;

        let cached = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1 {
                id: H256::random(),
                data_tree_root: DataTreeRoot(H256::random()),
                data_size: case.tx_chunks * chunk_size,
                ledger_id: DataLedger::Submit as u32,
                ..Default::default()
            },
            metadata: DataTransactionMetadata::new(),
        });
        let data_key = cached.data_commitment(&irys_types::data_tree::Geometry::TESTING);
        let mut tx_ids = Vec::with_capacity(case.prior_chunks.len() + 1);
        db.update(|wtx| {
            db.update_cache_eyre(|cache_tx| {
                for chunks in case.prior_chunks {
                    let prior = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
                        tx: DataTransactionHeaderV1 {
                            id: H256::random(),
                            data_tree_root: DataTreeRoot(H256::random()),
                            data_size: chunks * chunk_size,
                            ledger_id: DataLedger::Submit.into(),
                            ..Default::default()
                        },
                        metadata: DataTransactionMetadata::new(),
                    });
                    insert_tx_header(wtx, &prior)?;
                    tx_ids.push(prior.id);
                }
                database::cache_data_root(
                    cache_tx,
                    &cached,
                    None,
                    &irys_types::data_tree::Geometry::TESTING,
                )?;
                insert_tx_header(wtx, &cached)?;
                irys_database::set_data_tx_included_height(wtx, &cached.id, 1)
                    .map_err(|e| eyre::eyre!("set_data_tx_included_height: {e:?}"))?;
                eyre::Ok(())
            })
        })??;
        tx_ids.push(cached.id);

        let mut genesis = IrysBlockHeader::new_mock_header();
        genesis.height = 0;
        genesis.previous_block_hash = H256::zero();
        genesis.data_ledgers[DataLedger::Submit].total_chunks = case.prev_total_chunks;
        genesis.test_sign();
        let mut included = IrysBlockHeader::new_mock_header();
        included.height = 1;
        included.previous_block_hash = genesis.block_hash;
        included.cumulative_diff = U256::from(2_u64);
        let submit = &mut included.data_ledgers[DataLedger::Submit];
        submit.total_chunks = case.prev_total_chunks;
        submit.tx_ids = H256List(tx_ids);
        included.test_sign();
        db.update(|wtx| {
            wtx.put::<IrysBlockHeaders>(genesis.block_hash, genesis.clone().into())?;
            wtx.put::<MigratedBlockHashes>(0, genesis.block_hash)?;
            wtx.put::<IrysBlockHeaders>(included.block_hash, included.clone().into())?;
            wtx.put::<MigratedBlockHashes>(1, included.block_hash)?;
            eyre::Ok(())
        })??;

        let sm_dir = irys_testing_utils::utils::TempDirBuilder::new().build();
        let storage_modules_guard = if case.persisted_own {
            storage_modules_guard_with_durable(
                sm_dir.path().to_path_buf(),
                data_key,
                chunk_size,
                &[0],
            )?
        } else {
            assigned_module_without_placement(sm_dir.path().to_path_buf(), case.slot_index)?
        };
        let sm = storage_modules_guard.read()[0].clone();
        eyre::ensure!(
            sm.config.consensus.num_chunks_in_partition == 10,
            "span_keep assumes a 10-chunk partition"
        );

        let genesis_block = new_mock_signed_header();
        let block_tree = BlockTree::new(&genesis_block, config.consensus.clone());
        let block_tree_guard =
            irys_domain::BlockTreeReadGuard::new(Arc::new(RwLock::new(block_tree)));
        let block_index = BlockIndex::new_for_testing(db.clone());
        let block_index_guard =
            irys_domain::block_index_guard::BlockIndexReadGuard::new(block_index);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let task = InnerCacheTask {
            db,
            block_tree_guard,
            block_index_guard,
            config,
            gossip_broadcast: tokio::sync::mpsc::unbounded_channel().0,
            ingress_proof_generation_state: IngressProofGenerationState::default(),
            cache_sender: tx,
            storage_modules_guard,
            replica_custody: ReplicaCustody::all_replicated(),
            #[cfg(test)]
            prune_recheck_pause: Arc::new(PruneRecheckPause::new()),
        };
        let start = task
            .ledger_chunk_start(&included, DataLedger::Submit)?
            .expect("previous block names the ledger start");
        assert_eq!(*start, case.prev_total_chunks);
        let candidate = TxChunkOffset::from(case.candidate);
        let views_before = sm.index_view_count();
        let visits_before = sm.interval_visit_count();
        let keep = task.assigned_unpersisted_offsets(
            data_key,
            &BTreeSet::from([candidate]),
            &task.storage_modules_guard.read(),
            10,
            &mut PruneSpanCache::default(),
        )?;
        let views = sm.index_view_count().saturating_sub(views_before);
        let visits = sm.interval_visit_count().saturating_sub(visits_before);
        Ok((keep.contains(&candidate), views, visits))
    }

    /// A fitting assigned chunk is kept. An offset that does not fit is skipped.
    ///
    /// One candidate is one point read: a span index view or an interval walk
    /// would count above zero.
    #[tokio::test]
    async fn ledger_span_keeps_a_fitting_offset_and_skips_one_that_does_not_fit() -> eyre::Result<()>
    {
        let (kept, views, visits) = span_keep(SpanKeepCase {
            prev_total_chunks: 0,
            prior_chunks: &[],
            tx_chunks: 1,
            candidate: 0,
            slot_index: 0,
            persisted_own: false,
        })?;
        assert!(kept, "an assigned unpersisted chunk stays in the cache");
        assert_eq!(views, 0, "one candidate must not open a span index view");
        assert_eq!(visits, 0, "one candidate must not walk the interval map");

        let (kept, views, visits) = span_keep(SpanKeepCase {
            prev_total_chunks: 10,
            prior_chunks: &[],
            tx_chunks: 1,
            candidate: 0,
            slot_index: 1,
            persisted_own: false,
        })?;
        assert!(
            kept,
            "a chunk at the start of slot 1 is still kept while it is unpersisted"
        );
        assert_eq!(views, 0, "one candidate must not open a span index view");
        assert_eq!(visits, 0, "one candidate must not walk the interval map");

        let (kept, _, _) = span_keep(SpanKeepCase {
            prev_total_chunks: 0,
            prior_chunks: &[],
            tx_chunks: 1,
            candidate: 0,
            slot_index: 0,
            persisted_own: true,
        })?;
        assert!(
            !kept,
            "persisted Data for this chunk still releases the cache"
        );

        let (kept, _, _) = span_keep(SpanKeepCase {
            prev_total_chunks: 0,
            prior_chunks: &[],
            tx_chunks: 1,
            candidate: 5,
            slot_index: 0,
            persisted_own: false,
        })?;
        assert!(
            !kept,
            "a candidate past the transaction is not part of the span"
        );

        // Tx offset 1 sits one past u64::MAX. Wrapping that sum lands on slot 0.
        let (kept, _, _) = span_keep(SpanKeepCase {
            prev_total_chunks: u64::MAX,
            prior_chunks: &[],
            tx_chunks: 2,
            candidate: 1,
            slot_index: 0,
            persisted_own: false,
        })?;
        assert!(!kept, "a ledger offset that does not fit is skipped");

        // The prior transaction's 2 chunks push the cursor past u64::MAX.
        // Wrapping would place this transaction at ledger offset 0.
        let (kept, _, _) = span_keep(SpanKeepCase {
            prev_total_chunks: u64::MAX - 1,
            prior_chunks: &[2],
            tx_chunks: 1,
            candidate: 0,
            slot_index: 0,
            persisted_own: false,
        })?;
        assert!(
            !kept,
            "a cursor that does not fit does not invent a span at offset 0"
        );

        // 10 chunks per partition. This slot product wraps to ledger offset 4.
        let slot = usize::try_from(u64::MAX / 10 + 1).expect("slot index fits usize");
        let (kept, views, visits) = span_keep(SpanKeepCase {
            prev_total_chunks: 4,
            prior_chunks: &[],
            tx_chunks: 1,
            candidate: 0,
            slot_index: slot,
            persisted_own: false,
        })?;
        assert!(!kept, "a slot product that does not fit is skipped");
        assert_eq!(views, 0, "an unfit slot must not open an index view");
        assert_eq!(visits, 0, "an unfit slot must not walk the interval map");
        Ok(())
    }

    struct SpanKeepCase {
        prev_total_chunks: u64,
        prior_chunks: &'static [u64],
        tx_chunks: u64,
        candidate: u32,
        slot_index: usize,
        persisted_own: bool,
    }

    /// The per-tx prefix walk that `BlockLedgerWalk` replaced. Chunk counts
    /// stand in for headers; an absent count is a missing header.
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

    fn walk_chunk_count() -> impl proptest::strategy::Strategy<Value = Option<u64>> {
        use proptest::prelude::*;
        prop_oneof![
            Just(None),
            Just(Some(0)),
            (1..4_u64).prop_map(Some),
            (u64::MAX - 3..=u64::MAX).prop_map(Some),
        ]
    }

    fn walk_start() -> impl proptest::strategy::Strategy<Value = u64> {
        use proptest::prelude::*;
        prop_oneof![0..10_u64, u64::MAX - 8..=u64::MAX]
    }

    proptest::proptest! {
        /// Lookups in any order, including repeated ids, missing headers,
        /// zero-chunk txs and overflowing starts, give the uncached answer.
        /// Each block position is read at most once.
        #[test]
        fn block_walk_matches_the_uncached_prefix_walk(
            block in proptest::collection::vec(0..8_u8, 0..12),
            chunk_counts in proptest::collection::vec(walk_chunk_count(), 8),
            start in walk_start(),
            lookups in proptest::collection::vec(0..10_u8, 0..20),
        ) {
            let tx_ids: Vec<H256> = block.iter().map(|id| H256::repeat_byte(*id)).collect();
            let counts: HashMap<H256, u64> = chunk_counts
                .iter()
                .zip(0_u8..)
                .filter_map(|(count, id)| count.map(|count| (H256::repeat_byte(id), count)))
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
                    span.map(|span| (*span.start, span.chunk_count)),
                    uncached_span(&tx_ids, &counts, start, tx_id)
                );
            }
            proptest::prop_assert!(reads <= tx_ids.len());
        }
    }

    /// The slot that holds the cached body moved onto a partition whose file
    /// still says `Data` for a previous root. Capacity prune must keep that
    /// body. A `Data` label with no index row, a placement of this root, and
    /// a module on another slot still release the body.
    #[tokio::test]
    async fn capacity_prune_keeps_body_when_data_label_names_another_root() -> eyre::Result<()> {
        let (survived, views, visits) = shifted_slot_body_survives(SlotLabel::ForeignData)?;
        assert!(
            survived,
            "a Data label that names another root is not this chunk; the cache stays"
        );
        assert_eq!(views, 0, "one candidate must not open a span index view");
        assert_eq!(visits, 0, "one candidate must not walk the interval map");
        assert!(
            shifted_slot_body_survives(SlotLabel::ForeignUnpersisted)?.0,
            "an assigned span that is not Data still keeps the cache"
        );
        assert!(
            !shifted_slot_body_survives(SlotLabel::ClearedData)?.0,
            "persisted Data with no index row still ends the crash window"
        );
        assert!(
            !shifted_slot_body_survives(SlotLabel::OwnData)?.0,
            "a placement of this root and persisted Data still delete the cache"
        );
        assert!(
            shifted_slot_body_survives(SlotLabel::OtherPlacement)?.0,
            "another persisted placement must not hide an assigned hole whose index row was dropped"
        );
        assert!(
            !shifted_slot_body_survives(SlotLabel::OtherSlot)?.0,
            "a module on another slot does not keep this chunk"
        );
        assert!(
            shifted_slot_body_survives(SlotLabel::RefusedMapping)?.0,
            "a module whose ledger mapping is refused may still hold the only copy"
        );
        Ok(())
    }

    /// What the partition index says about the offset the new slot maps onto.
    #[derive(Clone, Copy)]
    enum SlotLabel {
        /// Full placement of another root, and the file says `Data`.
        ForeignData,
        /// Full placement of another root, interval still uninitialized.
        ForeignUnpersisted,
        /// This root was written as `Data`, then its placement row was removed.
        ClearedData,
        /// This root's placement row is present and the file says `Data`.
        OwnData,
        /// This root is persisted elsewhere; the assigned offset has no row or body.
        OtherPlacement,
        /// The module's slot does not cover the cached span.
        OtherSlot,
        /// `OwnData`, then a finalized resize clamps the module below the
        /// width the chain sets, so its ledger mapping is refused.
        RefusedMapping,
    }

    /// One old migrated body at the start of slot 1. `num_chunks` is 10, so
    /// the span's ledger offset is 10 and slot 1 maps it to partition offset 0.
    ///
    /// Returns `(body still cached, index span views during prune, interval
    /// visits during prune)`.
    fn shifted_slot_body_survives(label: SlotLabel) -> eyre::Result<(bool, u64, u64)> {
        use irys_database::insert_tx_header;
        use irys_database::tables::{IrysBlockHeaders, MigratedBlockHashes};
        use irys_domain::ChunkType;
        use irys_types::{
            DataTransactionLedger, H256, IrysBlockHeader, LedgerChunkOffset, LedgerChunkRange,
            PartitionChunkOffset, U256, irys::IrysSigner,
        };
        use nodit::interval::ii;

        const NUM_CHUNKS: u64 = 10;

        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let chunk_size = config.consensus.chunk_size;
        let _temp_dir = irys_testing_utils::utils::TempDirBuilder::new().build();
        let db = DatabaseProvider::for_testing(_temp_dir.path(), &_temp_dir.path().join("cache"))?;
        let tx_header = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1 {
                data_tree_root: DataTreeRoot(H256::random()),
                data_size: chunk_size,
                ledger_id: DataLedger::Submit as u32,
                ..Default::default()
            },
            metadata: DataTransactionMetadata::new(),
        });
        let data_root = tx_header.data_tree_root;
        let data_key = tx_header.data_commitment(&irys_types::data_tree::Geometry::TESTING);
        let local_address = config.irys_signer().address();
        db.update(|wtx| {
            db.update_cache_eyre(|cache_tx| {
                database::cache_data_root(
                    cache_tx,
                    &tx_header,
                    None,
                    &irys_types::data_tree::Geometry::TESTING,
                )?;
                insert_tx_header(wtx, &tx_header)?;
                irys_database::set_data_tx_included_height(wtx, &tx_header.id, 1)
                    .map_err(|e| eyre::eyre!("set_data_tx_included_height: {e:?}"))?;
                eyre::Ok(())
            })
        })??;
        let chunk = UnpackedChunk {
            data_tree_root: data_root,
            data_size: chunk_size,
            data_path: Base64(vec![]),
            bytes: Base64(vec![2_u8; 8]),
            tx_offset: TxChunkOffset::from(0_u32),
        };
        db.update_cache(|wtx| {
            database::cache_chunk(wtx, &chunk, &irys_types::data_tree::Geometry::TESTING)?;
            let mut cur = wtx.cursor_dup_write::<CachedChunksIndex>()?;
            let mut walk = cur.walk_dup(Some(data_key), None)?;
            // Put the aged entries back after the walk: MDBX aborts when this table gets a
            // write while the walk deletes through its cursor (see
            // `put_during_delete_current_walk_aborts` in irys-database).
            let mut aged_entries = Vec::new();
            while let Some((_k, entry)) = walk.next().transpose()? {
                walk.delete_current()?;
                let mut updated = entry;
                updated.meta.updated_at = UnixTimestamp::from_secs(0);
                aged_entries.push(updated);
            }
            for updated in aged_entries {
                wtx.put::<CachedChunksIndex>(data_key, updated)?;
            }
            if matches!(
                label,
                SlotLabel::OwnData | SlotLabel::OtherPlacement | SlotLabel::RefusedMapping
            ) {
                irys_database::store_ingress_data_hash(
                    wtx,
                    data_key,
                    local_address,
                    chunk.tx_offset,
                    irys_types::generate_ingress_data_hash(&chunk.bytes.0, local_address),
                )?;
            }
            eyre::Ok(())
        })??;

        let mut genesis = IrysBlockHeader::new_mock_header();
        genesis.height = 0;
        genesis.previous_block_hash = H256::zero();
        genesis.data_ledgers[DataLedger::Submit].total_chunks = NUM_CHUNKS;
        genesis.test_sign();
        let mut included = IrysBlockHeader::new_mock_header();
        included.height = 1;
        included.previous_block_hash = genesis.block_hash;
        included.cumulative_diff = U256::from(2_u64);
        let submit = &mut included.data_ledgers[DataLedger::Submit];
        submit.total_chunks = NUM_CHUNKS + 1;
        submit.tx_ids = H256List(vec![tx_header.id]);
        included.test_sign();
        db.update(|wtx| {
            wtx.put::<IrysBlockHeaders>(genesis.block_hash, genesis.clone().into())?;
            wtx.put::<MigratedBlockHashes>(0, genesis.block_hash)?;
            wtx.put::<IrysBlockHeaders>(included.block_hash, included.clone().into())?;
            wtx.put::<MigratedBlockHashes>(1, included.block_hash)?;
            eyre::Ok(())
        })??;

        let module_slot = match label {
            SlotLabel::OtherSlot => 0,
            _ => 1,
        };
        let fission = matches!(label, SlotLabel::RefusedMapping).then(|| {
            irys_types::hardfork_config::Fission {
                activation_timestamp: irys_types::UnixTimestamp::from_secs(0),
                partition_chunks: 4,
                recall_chunks: 1,
                target_ingress_bytes_per_second: 1,
                minimum_partition_ids: 0,
            }
        });
        let sm_dir = irys_testing_utils::utils::TempDirBuilder::new().build();
        let storage_modules_guard =
            assigned_module_with_fission(sm_dir.path().to_path_buf(), module_slot, fission)?;
        let sm = storage_modules_guard.read()[0].clone();
        let partition_zero = PartitionChunkOffset::from(0_u32);
        match label {
            SlotLabel::ForeignData | SlotLabel::ForeignUnpersisted | SlotLabel::OtherSlot => {
                let ledger_at = if matches!(label, SlotLabel::OtherSlot) {
                    0
                } else {
                    NUM_CHUNKS
                };
                let signer = IrysSigner::random_signer(&sm.config.consensus);
                let bytes = vec![4_u8; sm.config.consensus.chunk_size as usize];
                let old_tx = signer
                    .create_transaction(bytes, H256::zero())
                    .expect("old tx");
                let old_tx = signer.sign_transaction(old_tx).expect("sign old tx");
                eyre::ensure!(
                    old_tx.header.data_tree_root != data_root,
                    "fixture old root collided with the cached root"
                );
                let (_tx_root, proofs) =
                    DataTransactionLedger::merklize_tx_root(std::slice::from_ref(&old_tx.header));
                sm.index_transaction_data(
                    &old_tx.header,
                    &proofs[0].proof,
                    LedgerChunkRange(ii(
                        LedgerChunkOffset::from(ledger_at),
                        LedgerChunkOffset::from(ledger_at),
                    )),
                    0,
                )?;
                let named = sm
                    .data_root_and_tx_offset_at(partition_zero)?
                    .map(|(_, root, _)| root);
                eyre::ensure!(
                    named == Some(old_tx.header.data_tree_root),
                    "fixture index does not name the old root at partition offset 0, got {named:?}"
                );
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
                    LedgerChunkRange(ii(
                        LedgerChunkOffset::from(ledger_at),
                        LedgerChunkOffset::from(ledger_at),
                    )),
                    0,
                )?;
            }
        }
        let write_data = !matches!(label, SlotLabel::ForeignUnpersisted);
        if write_data {
            let offsets: &[u32] = if matches!(label, SlotLabel::ForeignData) {
                &[0, 2, 4]
            } else if matches!(label, SlotLabel::OtherPlacement) {
                &[2]
            } else {
                &[0]
            };
            for offset in offsets {
                eyre::ensure!(
                    sm.write_chunk(
                        PartitionChunkOffset::from(*offset),
                        vec![9_u8; sm.config.consensus.chunk_size as usize],
                        ChunkType::Data,
                    ),
                    "fixture failed to queue offset {offset}"
                );
            }
            sm.force_sync_pending_chunks()?;
            let persisted = if matches!(label, SlotLabel::OtherPlacement) {
                assert!(!sm.is_data_chunk_persisted_at(partition_zero));
                PartitionChunkOffset::from(2)
            } else {
                partition_zero
            };
            assert!(sm.is_data_chunk_persisted_at(persisted));
        } else {
            eyre::ensure!(
                !sm.is_data_chunk_persisted_at(partition_zero),
                "unpersisted fixture is already Data"
            );
        }
        if matches!(label, SlotLabel::ForeignData) {
            eyre::ensure!(
                sm.get_chunk_type(&PartitionChunkOffset::from(1_u32)) != Some(ChunkType::Data),
                "offsets 0 and 2 collapsed into one Data run"
            );
        }
        if matches!(label, SlotLabel::ClearedData) {
            let (_, submodule) = sm.get_submodule_for_offset(partition_zero)?;
            submodule.db.update(|tx| {
                tx.add_tx_path_hash_to_offset_range(partition_zero, partition_zero, None)
            })?;
            sm.clear_data_root_infos_in_range(partition_zero, partition_zero, &[data_key])?;
            eyre::ensure!(
                sm.is_data_chunk_persisted_at(partition_zero),
                "clearing the placement row cleared the Data label"
            );
        }
        if let Some(params) = fission {
            // The drive keeps the first 4 chunks; the chain view is back to 10.
            sm.finalize_partition_resize(&irys_types::partition_resize::PartitionResizeState {
                params,
                activation_height: sm.config.consensus.epoch.num_blocks_in_epoch,
                activation_hash: H256::repeat_byte(7),
                sampling_origin: 0,
                preserved_id_floor: 0,
                reference_partition_chunks: 10,
            })?;
            sm.set_partition_chunks(10)?;
            eyre::ensure!(
                sm.get_storage_module_ledger_offsets().is_err(),
                "fixture did not refuse the ledger mapping"
            );
            eyre::ensure!(
                sm.is_data_chunk_persisted_at(partition_zero),
                "the resize dropped the persisted body"
            );
        }
        let placed = sm
            .placed_tx_offsets_for_data_root(data_key, &BTreeSet::from([TxChunkOffset::from(0)]))?;
        match label {
            SlotLabel::OwnData | SlotLabel::OtherPlacement | SlotLabel::RefusedMapping => {
                eyre::ensure!(!placed.is_empty(), "own placement row is missing");
            }
            _ => {
                eyre::ensure!(placed.is_empty(), "fixture still places the cached root");
            }
        }

        let views_before = sm.index_view_count();
        let visits_before = sm.interval_visit_count();
        let genesis_block = new_mock_signed_header();
        let block_tree = BlockTree::new(&genesis_block, config.consensus.clone());
        let block_tree_guard =
            irys_domain::BlockTreeReadGuard::new(Arc::new(RwLock::new(block_tree)));
        let block_index = BlockIndex::new_for_testing(db.clone());
        let block_index_guard =
            irys_domain::block_index_guard::BlockIndexReadGuard::new(block_index);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let service_task = InnerCacheTask {
            db: db.clone(),
            block_tree_guard,
            block_index_guard,
            config,
            gossip_broadcast: tokio::sync::mpsc::unbounded_channel().0,
            ingress_proof_generation_state: IngressProofGenerationState::default(),
            cache_sender: tx,
            storage_modules_guard,
            replica_custody: ReplicaCustody::all_replicated(),
            #[cfg(test)]
            prune_recheck_pause: Arc::new(PruneRecheckPause::new()),
        };
        service_task.prune_durably_migrated_chunk_bodies(10)?;
        let views = sm.index_view_count().saturating_sub(views_before);
        let visits = sm.interval_visit_count().saturating_sub(visits_before);
        let survived = db.view_cache(|rtx| -> eyre::Result<bool> {
            let mut dup_cursor = rtx.cursor_dup_read::<CachedChunksIndex>()?;
            let mut walk = dup_cursor.walk(Some(data_key))?;
            Ok(walk
                .next()
                .transpose()?
                .is_some_and(|(root, _)| root == data_key))
        })??;
        Ok((survived, views, visits))
    }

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
        use irys_domain::{ChunkType, StorageModule};
        use irys_types::{LedgerChunkOffset, PartitionChunkOffset};
        use nodit::interval::ii;

        let node_config = NodeConfig::testing();
        let config = Config::new_with_random_peer_id(node_config);
        let local_address = config.irys_signer().address();
        let _temp_dir = irys_testing_utils::utils::TempDirBuilder::new().build();
        let db = DatabaseProvider::for_testing(_temp_dir.path(), &_temp_dir.path().join("cache"))?;
        let data_root = H256::random();
        let tx_header = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1 {
                data_size: 32,
                data_tree_root: DataTreeRoot(data_root),
                ..Default::default()
            },
            metadata: DataTransactionMetadata::new(),
        });
        let chunk = UnpackedChunk {
            data_tree_root: DataTreeRoot(data_root),
            data_size: 32,
            data_path: Base64(vec![1]),
            bytes: Base64(vec![7_u8; 32]),
            tx_offset: TxChunkOffset::from(0_u32),
        };
        db.update_eyre(|tx| {
            irys_database::set_data_tx_included_height(tx, &tx_header.id, 1)
                .map_err(|error| eyre::eyre!("set included height: {error:?}"))
        })?;
        db.update_cache(|wtx| {
            database::cache_data_root(
                wtx,
                &tx_header,
                None,
                &irys_types::data_tree::Geometry::TESTING,
            )?;
            database::cache_chunk(wtx, &chunk, &irys_types::data_tree::Geometry::TESTING)?;
            irys_database::store_ingress_data_hash(
                wtx,
                tx_header.data_commitment(&irys_types::data_tree::Geometry::TESTING),
                local_address,
                chunk.tx_offset,
                irys_types::generate_ingress_data_hash(&chunk.bytes.0, local_address),
            )?;
            let mut cur = wtx.cursor_dup_write::<CachedChunksIndex>()?;
            let mut walk = cur.walk_dup(
                Some(tx_header.data_commitment(&irys_types::data_tree::Geometry::TESTING)),
                None,
            )?;
            // Put the aged entries back after the walk: MDBX aborts when this table gets a
            // write while the walk deletes through its cursor (see
            // `put_during_delete_current_walk_aborts` in irys-database).
            let mut aged_entries = Vec::new();
            while let Some((_k, entry)) = walk.next().transpose()? {
                walk.delete_current()?;
                let mut updated = entry;
                updated.meta.updated_at = irys_types::UnixTimestamp::from_secs(0);
                aged_entries.push(updated);
            }
            for updated in aged_entries {
                wtx.put::<CachedChunksIndex>(
                    tx_header.data_commitment(&irys_types::data_tree::Geometry::TESTING),
                    updated,
                )?;
            }
            eyre::Ok(())
        })??;

        let sm_dir = irys_testing_utils::utils::TempDirBuilder::new().build();
        let storage_modules_guard = storage_modules_guard_with_durable(
            sm_dir.path().to_path_buf(),
            tx_header.data_commitment(&irys_types::data_tree::Geometry::TESTING),
            32,
            &[0],
        )?;
        let sm: Arc<StorageModule> = storage_modules_guard.read()[0].clone();
        let offset = PartitionChunkOffset::from(0_u32);
        eyre::ensure!(
            sm.is_data_chunk_persisted_at(offset),
            "fixture offset is not persisted"
        );

        let genesis_block = new_mock_signed_header();
        let block_tree = BlockTree::new(&genesis_block, config.consensus.clone());
        let block_tree_guard =
            irys_domain::BlockTreeReadGuard::new(Arc::new(RwLock::new(block_tree)));
        let block_index = BlockIndex::new_for_testing(db.clone());
        let block_index_guard =
            irys_domain::block_index_guard::BlockIndexReadGuard::new(block_index);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let task = InnerCacheTask {
            db: db.clone(),
            block_tree_guard,
            block_index_guard,
            config,
            gossip_broadcast: tokio::sync::mpsc::unbounded_channel().0,
            ingress_proof_generation_state: IngressProofGenerationState::default(),
            cache_sender: tx,
            storage_modules_guard,
            replica_custody: ReplicaCustody::all_replicated(),
            prune_recheck_pause: Arc::new(PruneRecheckPause::new()),
        };
        task.arm_prune_recheck_pause();
        struct Release<'a>(&'a InnerCacheTask);
        impl Drop for Release<'_> {
            fn drop(&mut self) {
                self.0.release_prune_recheck_pause();
            }
        }
        let _release = Release(&task);
        let worker = task.clone();
        let handle =
            std::thread::spawn(move || worker.prune_durably_migrated_chunk_bodies(u64::MAX));
        eyre::ensure!(
            task.wait_for_prune_recheck_pause(std::time::Duration::from_secs(5)),
            "prune did not reach the durability re-check"
        );
        match mutation {
            PruneMutation::Reset => {
                sm.reset()?;
                assert_eq!(sm.get_chunk_type(&offset), Some(ChunkType::Uninitialized));
                assert!(!sm.is_data_chunk_persisted_at(offset));
            }
            PruneMutation::NewTransaction => {
                let mut new_header = tx_header.clone();
                new_header.id = H256::random();
                db.update_cache_eyre(|tx| {
                    database::cache_data_root(
                        tx,
                        &new_header,
                        None,
                        &irys_types::data_tree::Geometry::TESTING,
                    )?;
                    Ok(())
                })?;
            }
            PruneMutation::NewPlacement => {
                index_test_placement(
                    &sm,
                    &tx_header,
                    LedgerChunkRange(ii(LedgerChunkOffset::from(4), LedgerChunkOffset::from(4))),
                    2,
                )?;
                assert!(!sm.is_data_chunk_persisted_at(PartitionChunkOffset::from(4)));
            }
        }
        task.release_prune_recheck_pause();
        let tally = handle
            .join()
            .map_err(|_| eyre::eyre!("prune worker panicked"))??;
        assert_eq!(tally.deleted_durable, 0);

        db.view_cache(|rtx| -> eyre::Result<()> {
            let mut dup_cursor = rtx.cursor_dup_read::<CachedChunksIndex>()?;
            let mut walk = dup_cursor.walk(Some(
                tx_header.data_commitment(&irys_types::data_tree::Geometry::TESTING),
            ))?;
            eyre::ensure!(
                walk.next().transpose()?.is_some(),
                "cached body was deleted after the prune snapshot became stale"
            );
            Ok(())
        })??;
        Ok(())
    }

    // Chunks older than threshold should be deleted while newer ones should remain.
    #[tokio::test]
    async fn prunes_only_migrated_chunks_older_than_threshold() -> eyre::Result<()> {
        let _temp_dir = irys_testing_utils::utils::TempDirBuilder::new().build();
        let db = DatabaseProvider::for_testing(_temp_dir.path(), &_temp_dir.path().join("cache"))?;

        // Create two data roots: one "old" and one "new"
        let tx_header_old = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1 {
                data_size: 64,
                data_tree_root: DataTreeRoot(H256::random()),
                ..Default::default()
            },
            metadata: DataTransactionMetadata::new(),
        });
        let tx_header_new = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1 {
                data_size: 64,
                data_tree_root: DataTreeRoot(H256::random()),
                ..Default::default()
            },
            metadata: DataTransactionMetadata::new(),
        });
        let address = IrysAddress::random();
        db.update_cache(|wtx| {
            database::cache_data_root(
                wtx,
                &tx_header_old,
                None,
                &irys_types::data_tree::Geometry::TESTING,
            )?;
            database::cache_data_root(
                wtx,
                &tx_header_new,
                None,
                &irys_types::data_tree::Geometry::TESTING,
            )?;
            eyre::Ok(())
        })??;

        let mk_chunk = |data_root: irys_types::H256, offset: u32, byte: u8| UnpackedChunk {
            data_tree_root: DataTreeRoot(data_root),
            data_size: 64,
            data_path: Base64(vec![]),
            bytes: Base64(vec![byte; 8]),
            tx_offset: TxChunkOffset::from(offset),
        };

        db.update_cache(|wtx| {
            // Manually insert index and chunk entries with controlled timestamps
            let chunk_old = mk_chunk(tx_header_old.data_tree_root.0, 0, 10);
            let hash_old = irys_types::data_tree::chunk_key(
                tx_header_old.data_commitment(&irys_types::data_tree::Geometry::TESTING),
                chunk_old.tx_offset,
            );
            let idx_old = irys_database::db_cache::CachedChunkIndexEntry {
                index: chunk_old.tx_offset,
                meta: irys_database::db_cache::CachedChunkIndexMetadata {
                    chunk_key: hash_old,
                    updated_at: UnixTimestamp::from_secs(0),
                },
            };
            wtx.put::<CachedChunksIndex>(
                tx_header_old.data_commitment(&irys_types::data_tree::Geometry::TESTING),
                idx_old,
            )?;
            wtx.put::<CachedChunks>(
                hash_old,
                irys_database::db_cache::CachedChunk {
                    chunk: Some(chunk_old.bytes.clone()),
                    data_path: chunk_old.data_path.clone(),
                    data_commitment: tx_header_old
                        .data_commitment(&irys_types::data_tree::Geometry::TESTING),
                    tx_offset: chunk_old.tx_offset,
                },
            )?;
            irys_database::store_ingress_data_hash(
                wtx,
                tx_header_old.data_commitment(&irys_types::data_tree::Geometry::TESTING),
                address,
                chunk_old.tx_offset,
                irys_types::generate_ingress_data_hash(&chunk_old.bytes.0, address),
            )?;
            let chunk_new = mk_chunk(tx_header_new.data_tree_root.0, 0, 11);
            let hash_new = irys_types::data_tree::chunk_key(
                tx_header_new.data_commitment(&irys_types::data_tree::Geometry::TESTING),
                chunk_new.tx_offset,
            );
            let idx_new = irys_database::db_cache::CachedChunkIndexEntry {
                index: chunk_new.tx_offset,
                meta: irys_database::db_cache::CachedChunkIndexMetadata {
                    chunk_key: hash_new,
                    updated_at: UnixTimestamp::from_secs(10),
                },
            };
            wtx.put::<CachedChunksIndex>(
                tx_header_new.data_commitment(&irys_types::data_tree::Geometry::TESTING),
                idx_new,
            )?;
            wtx.put::<CachedChunks>(
                hash_new,
                irys_database::db_cache::CachedChunk {
                    chunk: Some(chunk_new.bytes.clone()),
                    data_path: chunk_new.data_path.clone(),
                    data_commitment: tx_header_new
                        .data_commitment(&irys_types::data_tree::Geometry::TESTING),
                    tx_offset: chunk_new.tx_offset,
                },
            )?;

            eyre::Ok(())
        })??;

        // Directly exercise the DB helper with a controlled cutoff time.
        // Use cutoff=5s so 0s is pruned and 10s is retained.
        db.view_cache(|rtx| -> eyre::Result<()> {
            let mut cur_old = rtx.cursor_dup_read::<CachedChunksIndex>()?;
            let mut walk_old = cur_old.walk_dup(
                Some(tx_header_old.data_commitment(&irys_types::data_tree::Geometry::TESTING)),
                None,
            )?;
            let mut eligible = 0;
            while let Some((_k, entry)) = walk_old.next().transpose()? {
                if entry.meta.updated_at < UnixTimestamp::from_secs(5) {
                    eligible += 1;
                }
            }
            eyre::ensure!(
                eligible == 1,
                "Expected exactly one eligible old entry, found {}",
                eligible
            );
            Ok(())
        })??;

        db.update_cache(|wtx| {
            let pruned = irys_database::delete_reclaimable_cached_chunks_older_than(
                wtx,
                tx_header_old.data_commitment(&irys_types::data_tree::Geometry::TESTING),
                address,
                &BTreeSet::from([TxChunkOffset::from(0)]),
                UnixTimestamp::from_secs(5),
            )?;
            eyre::ensure!(pruned >= 1, "Expected old root chunk to be pruned");
            eyre::Ok(())
        })??;

        db.view_cache(|rtx| -> eyre::Result<()> {
            // Old root should have no entries
            let mut cur_old = rtx.cursor_dup_read::<CachedChunksIndex>()?;
            let mut walk_old = cur_old.walk_dup(
                Some(tx_header_old.data_commitment(&irys_types::data_tree::Geometry::TESTING)),
                None,
            )?;
            eyre::ensure!(
                walk_old.next().transpose()?.is_none(),
                "Old root entries still present"
            );

            // New root should still have its entry
            let mut cur_new = rtx.cursor_dup_read::<CachedChunksIndex>()?;
            let walk_new = cur_new.walk_dup(
                Some(tx_header_new.data_commitment(&irys_types::data_tree::Geometry::TESTING)),
                None,
            )?;
            let remaining_new: Vec<_> = walk_new.collect::<Result<Vec<_>, _>>()?;
            eyre::ensure!(
                remaining_new.len() == 1,
                "New root entry missing after prune"
            );
            let (_k, entry) = &remaining_new[0];
            eyre::ensure!(
                entry.meta.updated_at.as_secs() >= 5,
                "New root entry should be newer than cutoff"
            );
            Ok(())
        })??;

        Ok(())
    }

    // Ensure prune runs only when cache > 80% capacity.
    #[tokio::test]
    async fn runs_chunk_prune_only_above_capacity_threshold() -> eyre::Result<()> {
        initialize_tracing();
        // Set a small max cache size so 2 chunks (32B each in testing config) reach threshold
        let mut node_config = NodeConfig::testing();
        // First run: below 80% (set to 96B; 64B cache < 76.8B threshold)
        node_config.cache.max_cache_size_bytes = 96;
        let config_below = Config::new_with_random_peer_id(node_config.clone());
        let ingress_address = config_below.irys_signer().address();

        let _temp_dir = irys_testing_utils::utils::TempDirBuilder::new().build();
        let db = DatabaseProvider::for_testing(_temp_dir.path(), &_temp_dir.path().join("cache"))?;

        // Create one data root with two chunks and mark them old to be eligible
        let tx_header = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1 {
                data_size: 64,
                data_tree_root: DataTreeRoot(H256::random()),
                ..Default::default()
            },
            metadata: DataTransactionMetadata::new(),
        });
        db.update_eyre(|tx| {
            irys_database::set_data_tx_included_height(tx, &tx_header.id, 1)
                .map_err(|error| eyre::eyre!("set included height: {error:?}"))
        })?;
        db.update_cache(|wtx| {
            database::cache_data_root(
                wtx,
                &tx_header,
                None,
                &irys_types::data_tree::Geometry::TESTING,
            )?;
            let c0 = UnpackedChunk {
                data_tree_root: tx_header.data_tree_root,
                data_size: tx_header.data_size,
                data_path: Base64(vec![1]),
                bytes: Base64(vec![7_u8; 8]),
                tx_offset: TxChunkOffset::from(0_u32),
            };
            let c1 = UnpackedChunk {
                data_tree_root: tx_header.data_tree_root,
                data_size: tx_header.data_size,
                data_path: Base64(vec![2]),
                bytes: Base64(vec![8_u8; 8]),
                tx_offset: TxChunkOffset::from(1_u32),
            };
            database::cache_chunk(wtx, &c0, &irys_types::data_tree::Geometry::TESTING)?;
            database::cache_chunk(wtx, &c1, &irys_types::data_tree::Geometry::TESTING)?;
            database::store_ingress_data_hash(
                wtx,
                tx_header.data_commitment(&irys_types::data_tree::Geometry::TESTING),
                ingress_address,
                c0.tx_offset,
                irys_types::generate_ingress_data_hash(&c0.bytes.0, ingress_address),
            )?;
            database::store_ingress_data_hash(
                wtx,
                tx_header.data_commitment(&irys_types::data_tree::Geometry::TESTING),
                ingress_address,
                c1.tx_offset,
                irys_types::generate_ingress_data_hash(&c1.bytes.0, ingress_address),
            )?;

            // Mark both chunks as very old
            let mut cur = wtx.cursor_dup_write::<CachedChunksIndex>()?;
            let mut walk = cur.walk_dup(
                Some(tx_header.data_commitment(&irys_types::data_tree::Geometry::TESTING)),
                None,
            )?;
            // Put the aged entries back after the walk: MDBX aborts when this table gets a
            // write while the walk deletes through its cursor (see
            // `put_during_delete_current_walk_aborts` in irys-database).
            let mut aged_entries = Vec::new();
            while let Some((_k, entry)) = walk.next().transpose()? {
                walk.delete_current()?;
                let mut updated = entry;
                updated.meta.updated_at = UnixTimestamp::from_secs(0);
                aged_entries.push(updated);
            }
            for updated in aged_entries {
                wtx.put::<CachedChunksIndex>(
                    tx_header.data_commitment(&irys_types::data_tree::Geometry::TESTING),
                    updated,
                )?;
            }
            eyre::Ok(())
        })??;

        // Minimal service context
        let genesis_block = new_mock_signed_header();
        let block_tree = BlockTree::new(&genesis_block, config_below.consensus.clone());
        let block_tree_guard =
            irys_domain::BlockTreeReadGuard::new(Arc::new(RwLock::new(block_tree)));
        let block_index = BlockIndex::new_for_testing(db.clone());
        let block_index_guard =
            irys_domain::block_index_guard::BlockIndexReadGuard::new(block_index);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();

        // Below-capacity prune: should NOT remove chunks
        let task_below = InnerCacheTask {
            db: db.clone(),
            block_tree_guard: block_tree_guard.clone(),
            block_index_guard: block_index_guard.clone(),
            config: config_below,
            gossip_broadcast: tokio::sync::mpsc::unbounded_channel().0,
            ingress_proof_generation_state: IngressProofGenerationState::default(),
            cache_sender: tx.clone(),
            storage_modules_guard: test_storage_modules_guard(),
            replica_custody: ReplicaCustody::all_replicated(),
            #[cfg(test)]
            prune_recheck_pause: Arc::new(PruneRecheckPause::new()),
        };
        task_below.prune_cache(1)?;

        db.view_cache(|rtx| -> eyre::Result<()> {
            // Expect both indices still present
            let m0 = irys_database::cached_chunk_meta_by_offset(
                rtx,
                tx_header.data_commitment(&irys_types::data_tree::Geometry::TESTING),
                TxChunkOffset::from(0_u32),
            )?;
            let m1 = irys_database::cached_chunk_meta_by_offset(
                rtx,
                tx_header.data_commitment(&irys_types::data_tree::Geometry::TESTING),
                TxChunkOffset::from(1_u32),
            )?;
            eyre::ensure!(
                m0.is_some() && m1.is_some(),
                "Chunks pruned below capacity threshold"
            );
            Ok(())
        })??;

        // Above-capacity prune: set max to 64B so 64B cache > 51.2B threshold.
        // Both offsets are durably stored, so the pass may reclaim them.
        let sm_dir = irys_testing_utils::utils::TempDirBuilder::new().build();
        let mut node_config2 = node_config;
        node_config2.cache.max_cache_size_bytes = 64;
        let config_above = Config::new_with_random_peer_id(node_config2);
        let task_above = InnerCacheTask {
            db: db.clone(),
            block_tree_guard,
            block_index_guard,
            config: config_above,
            gossip_broadcast: tokio::sync::mpsc::unbounded_channel().0,
            ingress_proof_generation_state: IngressProofGenerationState::default(),
            cache_sender: tx,
            storage_modules_guard: storage_modules_guard_with_durable(
                sm_dir.path().to_path_buf(),
                tx_header.data_commitment(&irys_types::data_tree::Geometry::TESTING),
                tx_header.data_size,
                &[0, 1],
            )?,
            replica_custody: ReplicaCustody::all_replicated(),
            #[cfg(test)]
            prune_recheck_pause: Arc::new(PruneRecheckPause::new()),
        };
        task_above.prune_cache(1)?;

        db.view_cache(|rtx| -> eyre::Result<()> {
            let mut cur = rtx.cursor_dup_read::<CachedChunksIndex>()?;
            let mut walk = cur.walk(Some(
                tx_header.data_commitment(&irys_types::data_tree::Geometry::TESTING),
            ))?;
            eyre::ensure!(
                walk.next().transpose()?.is_none(),
                "Chunks not pruned above capacity threshold"
            );
            Ok(())
        })??;

        Ok(())
    }

    #[tokio::test]
    async fn does_not_prune_data_root_with_local_ingress_proof() -> eyre::Result<()> {
        let node_config = NodeConfig::testing();
        let config = Config::new_with_random_peer_id(node_config);
        let _temp_dir = irys_testing_utils::utils::TempDirBuilder::new().build();
        let db = DatabaseProvider::for_testing(_temp_dir.path(), &_temp_dir.path().join("cache"))?;

        // Create a data root cached via mempool path
        let tx_header = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1 {
                data_size: 64,
                ..Default::default()
            },
            metadata: DataTransactionMetadata::new(),
        });
        db.update_cache(|wtx| {
            database::cache_data_root(
                wtx,
                &tx_header,
                None,
                &irys_types::data_tree::Geometry::TESTING,
            )?;
            eyre::Ok(())
        })??;

        // Set expiry_height to 5 so prune_height > expiry would trigger deletion
        db.update_cache(|wtx| {
            let mut cdr = wtx
                .get::<CachedDataRoots>(
                    tx_header.data_commitment(&irys_types::data_tree::Geometry::TESTING),
                )?
                .ok_or_else(|| eyre::eyre!("missing CachedDataRoots entry"))?;
            cdr.expiry_height = Some(5);
            wtx.put::<CachedDataRoots>(
                tx_header.data_commitment(&irys_types::data_tree::Geometry::TESTING),
                cdr,
            )?;
            eyre::Ok(())
        })??;

        // Add a LOCAL ingress proof
        let signer = config.irys_signer();
        let local_addr = signer.address();

        db.update_cache(|wtx| {
            let ingress_proof = test_ingress_proof(tx_header.data_tree_root, tx_header.data_size);
            store_test_ingress_proof(
                wtx,
                &ingress_proof,
                local_addr, // Local address
                &irys_types::data_tree::Geometry::TESTING,
            )?;
            eyre::Ok(())
        })??;

        let genesis_block = new_mock_signed_header();
        let block_tree = BlockTree::new(&genesis_block, config.consensus.clone());
        let block_tree_guard =
            irys_domain::BlockTreeReadGuard::new(Arc::new(RwLock::new(block_tree)));
        let block_index = BlockIndex::new_for_testing(db.clone());
        let block_index_guard =
            irys_domain::block_index_guard::BlockIndexReadGuard::new(block_index);

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let service_task = InnerCacheTask {
            db: db.clone(),
            block_tree_guard,
            block_index_guard,
            config,
            gossip_broadcast: tokio::sync::mpsc::unbounded_channel().0,
            ingress_proof_generation_state: IngressProofGenerationState::default(),
            cache_sender: tx,
            storage_modules_guard: test_storage_modules_guard(),
            replica_custody: ReplicaCustody::all_replicated(),
            #[cfg(test)]
            prune_recheck_pause: Arc::new(PruneRecheckPause::new()),
        };

        // Prune with prune_height greater than expiry (6 > 5).
        // Normally this would delete the data root, but because of the local proof, it should stay.
        service_task.prune_data_root_cache(6, &no_live_slots)?;

        // Verify it was NOT pruned
        db.view_cache(|rtx| -> eyre::Result<()> {
            let has_root = rtx
                .get::<CachedDataRoots>(
                    tx_header.data_commitment(&irys_types::data_tree::Geometry::TESTING),
                )?
                .is_some();
            eyre::ensure!(
                has_root,
                "CachedDataRoots should NOT have been pruned due to local proof"
            );
            Ok(())
        })??;

        Ok(())
    }

    /// Truly anomalous `(None, None)` state: empty `txid_set`, no
    /// `expiry_height`, no local ingress proof. Under the lifetime model
    /// this entry has no remaining tenants and no bound, so the next prune
    /// evicts it. A non-empty `txid_set` keeps the root
    /// (`does_not_prune_cdr_with_pending_sibling_tx`).
    #[tokio::test]
    async fn prunes_truly_anomalous_empty_txid_set() -> eyre::Result<()> {
        let node_config = NodeConfig::testing();
        let config = Config::new_with_random_peer_id(node_config);
        let _temp_dir = irys_testing_utils::utils::TempDirBuilder::new().build();
        let db = DatabaseProvider::for_testing(_temp_dir.path(), &_temp_dir.path().join("cache"))?;

        // Construct a CDR with empty txid_set directly — the only state
        // reachable by `(horizon=None, all_txs_confirmed=true)` after the
        // pending-tx guard.
        let data_tree_root = DataTreeRoot::default();
        let data_root = irys_types::data_tree::data_commitment(
            &irys_types::data_tree::Geometry::TESTING,
            data_tree_root,
            64,
        );
        let cdr = CachedDataRoot {
            data_size: 64,
            txid_set: vec![],
            block_set: vec![],
            expiry_height: None,
            cached_at: irys_types::UnixTimestamp::now()?,
            data_tree_root,
        };
        db.update_cache(|wtx| -> eyre::Result<()> {
            wtx.put::<CachedDataRoots>(data_root, cdr)?;
            Ok(())
        })??;

        let genesis_block = new_mock_signed_header();
        let block_tree = BlockTree::new(&genesis_block, config.consensus.clone());
        let block_tree_guard =
            irys_domain::BlockTreeReadGuard::new(Arc::new(RwLock::new(block_tree)));
        let block_index = BlockIndex::new_for_testing(db.clone());
        let block_index_guard =
            irys_domain::block_index_guard::BlockIndexReadGuard::new(block_index);

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let service_task = InnerCacheTask {
            db: db.clone(),
            block_tree_guard,
            block_index_guard,
            config,
            gossip_broadcast: tokio::sync::mpsc::unbounded_channel().0,
            ingress_proof_generation_state: IngressProofGenerationState::default(),
            cache_sender: tx,
            storage_modules_guard: test_storage_modules_guard(),
            replica_custody: ReplicaCustody::all_replicated(),
            #[cfg(test)]
            prune_recheck_pause: Arc::new(PruneRecheckPause::new()),
        };

        service_task.prune_data_root_cache(1, &no_live_slots)?;

        db.view_cache(|rtx| -> eyre::Result<()> {
            let has_root = rtx.get::<CachedDataRoots>(data_root)?.is_some();
            eyre::ensure!(
                !has_root,
                "truly-anomalous CachedDataRoots entry (empty txid_set, no bounds) should be pruned"
            );
            Ok(())
        })??;

        Ok(())
    }

    /// `(None, None)` anomalous-state arm with local-proof exemption:
    /// `all_txs_confirmed == true` (only reachable with empty `txid_set`,
    /// since any non-confirmed tx flips the flag false) combined with
    /// `inclusion_max_height == None` and `expiry_height == None`.  Under
    /// the eviction-candidate rule this fires the `(None, true)` arm and
    /// would evict — except the local-proof check at the bottom of the arm
    /// preserves any entry that still carries a useful commitment.  This
    /// test exercises that exact path: clearing `txid_set` to reach
    /// `all_txs_confirmed = true` without metadata, then asserting survival.
    #[tokio::test]
    async fn does_not_prune_anomalous_none_none_state_with_local_proof() -> eyre::Result<()> {
        let node_config = NodeConfig::testing();
        let config = Config::new_with_random_peer_id(node_config);
        let _temp_dir = irys_testing_utils::utils::TempDirBuilder::new().build();
        let db = DatabaseProvider::for_testing(_temp_dir.path(), &_temp_dir.path().join("cache"))?;

        let tx_header = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1 {
                data_size: 64,
                ..Default::default()
            },
            metadata: DataTransactionMetadata::new(),
        });
        // Seed the CDR via the normal path, then clear `txid_set` and
        // `expiry_height` to reach the `(None, None)` + `all_txs_confirmed`
        // state.  An empty `txid_set` is the only way to get
        // `all_txs_confirmed = true` together with `inclusion_max_height = None`:
        // every other path through the prune loop flips the flag to false
        // whenever metadata is missing.
        db.update_cache(|wtx| {
            database::cache_data_root(
                wtx,
                &tx_header,
                None,
                &irys_types::data_tree::Geometry::TESTING,
            )?;
            let mut cdr = wtx
                .get::<CachedDataRoots>(
                    tx_header.data_commitment(&irys_types::data_tree::Geometry::TESTING),
                )?
                .ok_or_else(|| eyre::eyre!("missing CachedDataRoots entry after seed"))?;
            cdr.txid_set.clear();
            cdr.expiry_height = None;
            wtx.put::<CachedDataRoots>(
                tx_header.data_commitment(&irys_types::data_tree::Geometry::TESTING),
                cdr,
            )?;
            eyre::Ok(())
        })??;

        // Add a local ingress proof for this data_root.
        let signer = config.irys_signer();
        let local_addr = signer.address();
        db.update_cache(|wtx| {
            let ingress_proof = test_ingress_proof(tx_header.data_tree_root, tx_header.data_size);
            store_test_ingress_proof(
                wtx,
                &ingress_proof,
                local_addr,
                &irys_types::data_tree::Geometry::TESTING,
            )?;
            eyre::Ok(())
        })??;

        let genesis_block = new_mock_signed_header();
        let block_tree = BlockTree::new(&genesis_block, config.consensus.clone());
        let block_tree_guard =
            irys_domain::BlockTreeReadGuard::new(Arc::new(RwLock::new(block_tree)));
        let block_index = BlockIndex::new_for_testing(db.clone());
        let block_index_guard =
            irys_domain::block_index_guard::BlockIndexReadGuard::new(block_index);

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let service_task = InnerCacheTask {
            db: db.clone(),
            block_tree_guard,
            block_index_guard,
            config,
            gossip_broadcast: tokio::sync::mpsc::unbounded_channel().0,
            ingress_proof_generation_state: IngressProofGenerationState::default(),
            cache_sender: tx,
            storage_modules_guard: test_storage_modules_guard(),
            replica_custody: ReplicaCustody::all_replicated(),
            #[cfg(test)]
            prune_recheck_pause: Arc::new(PruneRecheckPause::new()),
        };

        // Without the local-proof exemption the (None, None) state would be
        // evicted; with it the entry must survive.
        service_task.prune_data_root_cache(1, &no_live_slots)?;

        db.view_cache(|rtx| -> eyre::Result<()> {
            let has_root = rtx
                .get::<CachedDataRoots>(
                    tx_header.data_commitment(&irys_types::data_tree::Geometry::TESTING),
                )?
                .is_some();
            eyre::ensure!(
                has_root,
                "CachedDataRoots in (None, None) state with local proof should NOT have been pruned"
            );
            Ok(())
        })??;

        Ok(())
    }

    /// Cross-ledger same-`data_root` regression: when two txs share a
    /// `data_root` and one is confirmed (has `included_height`) while the
    /// other is still pending (no metadata row), the CDR must NOT be evicted
    /// on the confirmed tx's height alone — the pending tx still needs the
    /// chunks.  Without the `all_txs_confirmed` guard, `inclusion_max_height`
    /// derived from the confirmed sibling would shadow the now-cleared
    /// `expiry_height` and the CDR would be pruned prematurely, breaking
    /// Publish-promotion liveness when two ledgers reference the same data.
    #[tokio::test]
    async fn does_not_prune_cdr_with_pending_sibling_tx() -> eyre::Result<()> {
        let node_config = NodeConfig::testing();
        let config = Config::new_with_random_peer_id(node_config);
        let _temp_dir = irys_testing_utils::utils::TempDirBuilder::new().build();
        let db = DatabaseProvider::for_testing(_temp_dir.path(), &_temp_dir.path().join("cache"))?;

        let data_root = H256::random();
        let confirmed_tx_id = H256::random();
        let pending_tx_id = H256::random();
        let make_tx = |id: H256| {
            DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
                tx: DataTransactionHeaderV1 {
                    id,
                    data_tree_root: DataTreeRoot(data_root),
                    data_size: 64,
                    ..Default::default()
                },
                metadata: DataTransactionMetadata::new(),
            })
        };
        let confirmed_tx = make_tx(confirmed_tx_id);
        let pending_tx = make_tx(pending_tx_id);

        db.update(|wtx| -> eyre::Result<()> {
            db.update_cache_eyre(|cache_tx| {
                // Both txs land in the same CDR.txid_set via the shared data_root.
                database::cache_data_root(
                    cache_tx,
                    &confirmed_tx,
                    None,
                    &irys_types::data_tree::Geometry::TESTING,
                )?;
                database::cache_data_root(
                    cache_tx,
                    &pending_tx,
                    None,
                    &irys_types::data_tree::Geometry::TESTING,
                )?;
                // The confirmed sibling gets an inclusion height (term-ledger
                // confirmation); the pending tx remains without a metadata row.
                irys_database::set_data_tx_included_height(wtx, &confirmed_tx_id, 5)
                    .map_err(|e| eyre::eyre!("set_data_tx_included_height: {:?}", e))?;
                Ok(())
            })
        })??;

        let genesis_block = new_mock_signed_header();
        let block_tree = BlockTree::new(&genesis_block, config.consensus.clone());
        let block_tree_guard =
            irys_domain::BlockTreeReadGuard::new(Arc::new(RwLock::new(block_tree)));
        let block_index = BlockIndex::new_for_testing(db.clone());
        let block_index_guard =
            irys_domain::block_index_guard::BlockIndexReadGuard::new(block_index);

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let service_task = InnerCacheTask {
            db: db.clone(),
            block_tree_guard,
            block_index_guard,
            config,
            gossip_broadcast: tokio::sync::mpsc::unbounded_channel().0,
            ingress_proof_generation_state: IngressProofGenerationState::default(),
            cache_sender: tx,
            storage_modules_guard: test_storage_modules_guard(),
            replica_custody: ReplicaCustody::all_replicated(),
            #[cfg(test)]
            prune_recheck_pause: Arc::new(PruneRecheckPause::new()),
        };

        // `prune_height = 100` is well past the confirmed tx's `included_height`
        // = 5.  Without the pending-tx guard the CDR would be evicted on
        // inclusion alone.
        service_task.prune_data_root_cache(100, &no_live_slots)?;

        db.view_cache(|rtx| -> eyre::Result<()> {
            let has_root = rtx
                .get::<CachedDataRoots>(
                    confirmed_tx.data_commitment(&irys_types::data_tree::Geometry::TESTING),
                )?
                .is_some();
            eyre::ensure!(
                has_root,
                "CDR with pending sibling tx (no included_height) must NOT be pruned"
            );
            Ok(())
        })??;

        Ok(())
    }

    /// Regression: `prune_ingress_proofs` must delete only the expired signer's
    /// row, not all proofs for the same `data_root`.
    ///
    /// Sets up three distinct-signer proofs for one `data_root`:
    /// - `signer_a` / `signer_b`: valid anchors (genesis block hash) → not expired
    /// - `signer_c` (not local): invalid anchor (random unknown hash) → expired
    ///
    /// After one pass of `prune_ingress_proofs` the expired proof must be gone
    /// and the two valid ones must still be present.
    #[tokio::test]
    async fn prune_ingress_proofs_preserves_valid_distinct_signer_proofs() -> eyre::Result<()> {
        let node_config = NodeConfig::testing();
        let config = Config::new_with_random_peer_id(node_config);
        let _temp_dir = irys_testing_utils::utils::TempDirBuilder::new().build();
        let db = DatabaseProvider::for_testing(_temp_dir.path(), &_temp_dir.path().join("cache"))?;

        // A shared data_root for all three proofs.
        let data_tree_root = DataTreeRoot(H256::random());
        let data_root = irys_types::data_tree::data_commitment(
            &irys_types::data_tree::Geometry::TESTING,
            data_tree_root,
            64,
        );
        // A txid that will live in the CDR's txid_set and remain unpromoted.
        let txid = H256::random();

        // Three distinct signer addresses.
        let addr_a = IrysAddress::random();
        let addr_b = IrysAddress::random();
        let addr_c = IrysAddress::random(); // this one will have an expired proof

        // Build the genesis block; its hash is a valid anchor.
        let genesis_block = new_mock_signed_header();
        let valid_anchor = genesis_block.block_hash;
        // A random hash not in the block tree → InvalidAnchor → expired.
        let invalid_anchor = H256::random();

        // Persist CDR + unpromoted tx header + three ingress-proof rows.
        db.update(|wtx| -> eyre::Result<()> {
            db.update_cache_eyre(|cache_tx| {
                // CachedDataRoot with one pending txid (any_unpromoted = true).
                let cdr = CachedDataRoot {
                    data_size: 64,
                    txid_set: vec![txid],
                    block_set: vec![],
                    expiry_height: None,
                    cached_at: irys_types::UnixTimestamp::now()?,
                    data_tree_root,
                };
                cache_tx.put::<CachedDataRoots>(data_root, cdr)?;

                // Tx header for the pending txid; promoted_height = None (default).
                let tx_header = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
                    tx: DataTransactionHeaderV1 {
                        id: txid,
                        data_tree_root,
                        data_size: 64,
                        ..Default::default()
                    },
                    metadata: DataTransactionMetadata::new(),
                });
                database::insert_tx_header(wtx, &tx_header)?;

                // Two valid proofs (known anchor → not expired).
                let make_proof = |anchor: H256| {
                    let mut p = test_ingress_proof(data_tree_root, 64);
                    p.anchor = anchor;
                    p
                };
                store_test_ingress_proof(
                    cache_tx,
                    &make_proof(valid_anchor),
                    addr_a,
                    &irys_types::data_tree::Geometry::TESTING,
                )?;
                store_test_ingress_proof(
                    cache_tx,
                    &make_proof(valid_anchor),
                    addr_b,
                    &irys_types::data_tree::Geometry::TESTING,
                )?;
                // One expired proof (unknown anchor).
                store_test_ingress_proof(
                    cache_tx,
                    &make_proof(invalid_anchor),
                    addr_c,
                    &irys_types::data_tree::Geometry::TESTING,
                )?;

                Ok(())
            })
        })??;

        // Sanity: three proofs inserted.
        let initial_count = db.view_cache_eyre(|rtx| {
            Ok(irys_database::ingress_proofs_by_commitment(rtx, data_root)?.len())
        })?;
        assert_eq!(initial_count, 3, "expected 3 proofs before pruning");

        let block_tree = BlockTree::new(&genesis_block, config.consensus.clone());
        let block_tree_guard =
            irys_domain::BlockTreeReadGuard::new(Arc::new(RwLock::new(block_tree)));
        let block_index = BlockIndex::new_for_testing(db.clone());
        let block_index_guard =
            irys_domain::block_index_guard::BlockIndexReadGuard::new(block_index);

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let service_task = InnerCacheTask {
            db: db.clone(),
            block_tree_guard,
            block_index_guard,
            config,
            gossip_broadcast: tokio::sync::mpsc::unbounded_channel().0,
            ingress_proof_generation_state: IngressProofGenerationState::default(),
            cache_sender: tx,
            storage_modules_guard: test_storage_modules_guard(),
            replica_custody: ReplicaCustody::all_replicated(),
            #[cfg(test)]
            prune_recheck_pause: Arc::new(PruneRecheckPause::new()),
        };

        service_task.prune_ingress_proofs()?;

        db.view_cache(|rtx| -> eyre::Result<()> {
            let remaining = irys_database::ingress_proofs_by_commitment(rtx, data_root)?;
            assert_eq!(
                remaining.len(),
                2,
                "two valid proofs must survive; got {}",
                remaining.len()
            );
            let addrs: Vec<IrysAddress> = remaining.iter().map(|(_, c)| c.address).collect();
            assert!(addrs.contains(&addr_a), "proof for addr_a must survive");
            assert!(addrs.contains(&addr_b), "proof for addr_b must survive");
            assert!(
                !addrs.contains(&addr_c),
                "expired proof for addr_c must be deleted"
            );
            Ok(())
        })??;

        Ok(())
    }

    /// A full budget spent on the lowest keys must not be the only keys a
    /// later pass can see. Seeking the high key with a budget of one deletes
    /// that proof and leaves the lower one.
    #[tokio::test]
    async fn prune_ingress_proofs_rotates_past_the_lowest_key() -> eyre::Result<()> {
        let node_config = NodeConfig::testing();
        let config = Config::new_with_random_peer_id(node_config);
        let _temp_dir = irys_testing_utils::utils::TempDirBuilder::new().build();
        let db = DatabaseProvider::for_testing(_temp_dir.path(), &_temp_dir.path().join("cache"))?;

        let geometry = irys_types::data_tree::Geometry::TESTING;
        let mut roots = [
            DataTreeRoot(H256::from([0x01; 32])),
            DataTreeRoot(H256::from([0xFE; 32])),
        ]
        .map(|data_tree_root| {
            (
                irys_types::data_tree::data_commitment(&geometry, data_tree_root, 64),
                data_tree_root,
            )
        });
        roots.sort_by_key(|(data_root, _)| *data_root);
        let [(low, _), (high, _)] = roots;
        let remote = IrysAddress::random();
        let invalid_anchor = H256::random();

        db.update(|wtx| -> eyre::Result<()> {
            db.update_cache_eyre(|cache_tx| {
                for (data_root, data_tree_root) in roots {
                    let txid = H256::random();
                    cache_tx.put::<CachedDataRoots>(
                        data_root,
                        CachedDataRoot {
                            data_size: 64,
                            txid_set: vec![txid],
                            block_set: vec![],
                            expiry_height: None,
                            cached_at: irys_types::UnixTimestamp::now()?,
                            data_tree_root,
                        },
                    )?;
                    database::insert_tx_header(
                        wtx,
                        &DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
                            tx: DataTransactionHeaderV1 {
                                id: txid,
                                data_tree_root,
                                data_size: 64,
                                ..Default::default()
                            },
                            metadata: DataTransactionMetadata::new(),
                        }),
                    )?;
                    let mut proof = test_ingress_proof(data_tree_root, 64);
                    proof.anchor = invalid_anchor;
                    store_test_ingress_proof(
                        cache_tx,
                        &proof,
                        remote,
                        &irys_types::data_tree::Geometry::TESTING,
                    )?;
                }
                Ok(())
            })
        })??;

        let genesis_block = new_mock_signed_header();
        let block_tree = BlockTree::new(&genesis_block, config.consensus.clone());
        let block_tree_guard =
            irys_domain::BlockTreeReadGuard::new(Arc::new(RwLock::new(block_tree)));
        let block_index = BlockIndex::new_for_testing(db.clone());
        let block_index_guard =
            irys_domain::block_index_guard::BlockIndexReadGuard::new(block_index);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let service_task = InnerCacheTask {
            db: db.clone(),
            block_tree_guard,
            block_index_guard,
            config,
            gossip_broadcast: tokio::sync::mpsc::unbounded_channel().0,
            ingress_proof_generation_state: IngressProofGenerationState::default(),
            cache_sender: tx,
            storage_modules_guard: test_storage_modules_guard(),
            replica_custody: ReplicaCustody::all_replicated(),
            #[cfg(test)]
            prune_recheck_pause: Arc::new(PruneRecheckPause::new()),
        };

        service_task.prune_ingress_proofs_limited(high, 1)?;

        db.view_cache(|rtx| -> eyre::Result<()> {
            let low_left = irys_database::ingress_proofs_by_commitment(rtx, low)?.len();
            let high_left = irys_database::ingress_proofs_by_commitment(rtx, high)?.len();
            assert_eq!(low_left, 1, "the lower proof is outside this pass");
            assert_eq!(high_left, 0, "the seek key's proof is the one checked");
            Ok(())
        })??;
        Ok(())
    }

    /// Regression: when the cache is at capacity and this root has no cached
    /// chunk body, a locally-produced expired proof with unpromoted txs must
    /// be deleted (not regenerated). The content-checked delete path
    /// (`delete_ingress_proof_if_unchanged`) must be used so a
    /// concurrently-refreshed proof is preserved. A cached unpersisted body
    /// is a different case: that proof is reanchored.
    ///
    /// Setup:
    /// - `max_cache_size_bytes = 0` → `at_capacity = true` (0 >= 0)
    /// - Local proof (config's signer address) for a data_root that has one
    ///   unpromoted tx; anchor = random hash → expired
    /// - Sibling proof (distinct address) for the same data_root; anchor =
    ///   genesis block hash → NOT expired → must survive
    ///
    /// After one pass of `prune_ingress_proofs`:
    /// - local (expired + at-capacity) proof is deleted
    /// - sibling (valid anchor) proof is preserved
    #[tokio::test]
    async fn prune_ingress_proofs_at_capacity_deletes_local_proof() -> eyre::Result<()> {
        let pass = at_capacity_expired_proof_pass(AtCapacityCase::default())?;
        assert_eq!(
            pass.remaining,
            vec![pass.sibling_addr],
            "only the sibling proof should survive; the local expired proof is deleted at capacity"
        );
        Ok(())
    }

    /// At capacity with no cached body, live Submit modules that durably hold
    /// every assigned range keep the local proof, and the staked node
    /// reanchors it to the tip.
    #[tokio::test]
    async fn prune_ingress_proofs_at_capacity_keeps_local_proof_for_stored_submit_copy()
    -> eyre::Result<()> {
        let pass = at_capacity_expired_proof_pass(AtCapacityCase {
            module: Some(StoredCopy::FULL_SUBMIT),
            canonical_submit_start: Some(0),
            configured_assigned_copies: 1,
            ..AtCapacityCase::default()
        })?;
        let mut expected = vec![pass.author_addr, pass.sibling_addr];
        expected.sort();
        assert_eq!(
            pass.remaining, expected,
            "the local proof must survive while live Submit modules hold its assigned ranges"
        );
        assert_eq!(
            pass.author_anchor,
            Some(pass.tip_hash),
            "the kept proof is reanchored to the tip"
        );
        Ok(())
    }

    /// The reanchor checks the leaf count, not the leaves. One missing leaf
    /// still fails it; the kept row stays as it was, expired, for a later
    /// pass.
    #[tokio::test]
    async fn prune_ingress_proofs_at_capacity_reanchor_needs_every_leaf() -> eyre::Result<()> {
        let pass = at_capacity_expired_proof_pass(AtCapacityCase {
            module: Some(StoredCopy::FULL_SUBMIT),
            canonical_submit_start: Some(0),
            configured_assigned_copies: 1,
            missing_leaf: true,
            ..AtCapacityCase::default()
        })?;
        assert!(pass.remaining.contains(&pass.author_addr));
        let anchor = pass.author_anchor.expect("the local proof is kept");
        assert_ne!(anchor, pass.tip_hash, "the reanchor did not run");
        Ok(())
    }

    /// Stored Submit chunks keep the local proof only when they durably hold
    /// every assigned range on live slots, and the proof is this node's with
    /// an unpromoted tx. Every other case is deleted at capacity.
    #[rstest::rstest]
    #[case::module_on_another_ledger(AtCapacityCase {
        module: Some(StoredCopy { ledger: DataLedger::OneYear, ..StoredCopy::FULL_SUBMIT }),
        canonical_submit_start: Some(0),
        configured_assigned_copies: 1,
        ..AtCapacityCase::default()
    })]
    #[case::partial_placement(AtCapacityCase {
        module: Some(StoredCopy { offsets: &[0], ..StoredCopy::FULL_SUBMIT }),
        canonical_submit_start: Some(0),
        configured_assigned_copies: 1,
        ..AtCapacityCase::default()
    })]
    #[case::placement_size_differs_from_cached_root(AtCapacityCase {
        module: Some(StoredCopy { placement_size: 96, offsets: &[0, 1, 2], ..StoredCopy::FULL_SUBMIT }),
        canonical_submit_start: Some(0),
        configured_assigned_copies: 1,
        ..AtCapacityCase::default()
    })]
    #[case::every_tx_promoted(AtCapacityCase {
        module: Some(StoredCopy::FULL_SUBMIT),
        promoted: true,
        ..AtCapacityCase::default()
    })]
    #[case::remote_author(AtCapacityCase {
        module: Some(StoredCopy::FULL_SUBMIT),
        remote_author: true,
        ..AtCapacityCase::default()
    })]
    #[case::submit_slot_expired(AtCapacityCase {
        module: Some(StoredCopy::FULL_SUBMIT),
        expire_submit_slot_0: true,
        ..AtCapacityCase::default()
    })]
    #[case::node_unstaked(AtCapacityCase {
        module: Some(StoredCopy::FULL_SUBMIT),
        unstaked: true,
        ..AtCapacityCase::default()
    })]
    #[tokio::test]
    async fn prune_ingress_proofs_at_capacity_deletes_proof_without_live_assigned_ranges(
        #[case] case: AtCapacityCase,
    ) -> eyre::Result<()> {
        let pass = at_capacity_expired_proof_pass(case)?;
        assert_eq!(
            pass.remaining,
            vec![pass.sibling_addr],
            "the expired proof must be deleted; only the sibling survives"
        );
        Ok(())
    }

    /// After a reorg, this node's proof can keep an anchor on a fork block
    /// inside the window. Producers skip it, so the pass reanchors it to the
    /// canonical tip while its tx is unpromoted. At capacity the existing
    /// keep rules still apply: with no cached body and no stored copy, the
    /// proof stays as it is until it expires.
    #[rstest::rstest]
    #[case::under_capacity(
        AtCapacityCase { under_capacity: true, ..AtCapacityCase::default() },
        true
    )]
    #[case::at_capacity_with_stored_submit_copy(
        AtCapacityCase {
            module: Some(StoredCopy::FULL_SUBMIT),
            canonical_submit_start: Some(0),
            configured_assigned_copies: 1,
            ..AtCapacityCase::default()
        },
        true
    )]
    #[case::at_capacity_without_stored_copy(AtCapacityCase::default(), false)]
    #[tokio::test]
    async fn prune_ingress_proofs_reanchors_local_proof_anchored_off_canonical_chain(
        #[case] case: AtCapacityCase,
        #[case] expect_reanchor: bool,
    ) -> eyre::Result<()> {
        let pass = at_capacity_expired_proof_pass(AtCapacityCase {
            author_anchor: AuthorProofAnchor::ForkBlock,
            ..case
        })?;
        let mut expected = vec![pass.author_addr, pass.sibling_addr];
        expected.sort();
        assert_eq!(pass.remaining, expected, "no proof is deleted");
        let expected_anchor = if expect_reanchor {
            pass.tip_hash
        } else {
            pass.author_anchor_before_pass
        };
        assert_eq!(pass.author_anchor, Some(expected_anchor));
        Ok(())
    }

    /// A proof anchored inside the window is neither deleted nor reanchored
    /// when it is another signer's, its anchor is canonical, or every tx is
    /// promoted. A fork anchor alone does not make it expire.
    #[rstest::rstest]
    #[case::remote_author_on_fork_block(AtCapacityCase {
        remote_author: true,
        author_anchor: AuthorProofAnchor::ForkBlock,
        ..AtCapacityCase::default()
    })]
    #[case::local_author_on_canonical_genesis(AtCapacityCase {
        author_anchor: AuthorProofAnchor::CanonicalGenesis,
        ..AtCapacityCase::default()
    })]
    #[case::local_author_on_fork_block_every_tx_promoted(AtCapacityCase {
        promoted: true,
        author_anchor: AuthorProofAnchor::ForkBlock,
        ..AtCapacityCase::default()
    })]
    #[tokio::test]
    async fn prune_ingress_proofs_leaves_unexpired_proof_unchanged(
        #[case] case: AtCapacityCase,
        #[values(false, true)] under_capacity: bool,
    ) -> eyre::Result<()> {
        let pass = at_capacity_expired_proof_pass(AtCapacityCase {
            under_capacity,
            ..case
        })?;
        let mut expected = vec![pass.author_addr, pass.sibling_addr];
        expected.sort();
        assert_eq!(pass.remaining, expected, "no proof is deleted");
        assert_eq!(pass.author_anchor, Some(pass.author_anchor_before_pass));
        Ok(())
    }

    /// The restore sweep requires persisted Submit data for assigned ranges,
    /// but can re-anchor an unassigned range from complete durable leaves.
    #[rstest::rstest]
    #[case::stored_without_a_local_proof(
        AtCapacityCase { module: Some(StoredCopy::FULL_SUBMIT), ..AtCapacityCase::RESTORE },
        1
    )]
    #[case::usable_local_proof_present(
        AtCapacityCase {
            module: Some(StoredCopy::FULL_SUBMIT),
            author_anchor: AuthorProofAnchor::CanonicalGenesis,
            ..AtCapacityCase::default()
        },
        0
    )]
    #[case::no_module(AtCapacityCase::RESTORE, 1)]
    #[case::module_on_another_ledger(
        AtCapacityCase {
            module: Some(StoredCopy { ledger: DataLedger::OneYear, ..StoredCopy::FULL_SUBMIT }),
            ..AtCapacityCase::RESTORE
        },
        1
    )]
    #[case::partial_placement(
        AtCapacityCase {
            module: Some(StoredCopy { offsets: &[0], ..StoredCopy::FULL_SUBMIT }),
            ..AtCapacityCase::RESTORE
        },
        1
    )]
    #[case::placement_size_differs_from_cached_root(
        AtCapacityCase {
            module: Some(StoredCopy { placement_size: 96, offsets: &[0, 1, 2], ..StoredCopy::FULL_SUBMIT }),
            ..AtCapacityCase::RESTORE
        },
        1
    )]
    #[case::every_tx_promoted(
        AtCapacityCase {
            module: Some(StoredCopy::FULL_SUBMIT),
            promoted: true,
            canonical_promotion: true,
            ..AtCapacityCase::RESTORE
        },
        0
    )]
    #[case::submit_slot_expired(
        AtCapacityCase {
            module: Some(StoredCopy::FULL_SUBMIT),
            expire_submit_slot_0: true,
            ..AtCapacityCase::RESTORE
        },
        1
    )]
    #[case::node_unstaked(
        AtCapacityCase { module: Some(StoredCopy::FULL_SUBMIT), unstaked: true, ..AtCapacityCase::RESTORE },
        0
    )]
    #[case::missing_leaf(
        AtCapacityCase { module: Some(StoredCopy::FULL_SUBMIT), missing_leaf: true, ..AtCapacityCase::RESTORE },
        1
    )]
    #[case::empty_block_set(
        AtCapacityCase {
            module: Some(StoredCopy::FULL_SUBMIT),
            empty_block_set: true,
            ..AtCapacityCase::RESTORE
        },
        0
    )]
    #[tokio::test]
    async fn restore_uses_modules_for_assigned_ranges_and_leaves_for_unassigned_ranges(
        #[case] case: AtCapacityCase,
        #[case] expected_attempts: usize,
    ) -> eyre::Result<()> {
        let fixture = proof_fixture(case)?;
        let attempts = fixture.task.restore_submit_ingress_proofs_limited(
            fixture.data_root,
            MAX_RESTORE_CHECKS_PER_RUN,
            MAX_RESTORES_PER_RUN,
        )?;
        assert_eq!(attempts, expected_attempts);
        Ok(())
    }

    /// A staked miner whose live Submit module stores the root, with every
    /// leaf and no proof row, gets the row back anchored to the tip.
    #[tokio::test]
    async fn restore_regenerates_a_missing_local_proof() -> eyre::Result<()> {
        let fixture = proof_fixture(AtCapacityCase {
            module: Some(StoredCopy::FULL_SUBMIT),
            ..AtCapacityCase::RESTORE
        })?;
        let local_address = fixture.task.config.irys_signer().address();
        let local_anchor = |db: &DatabaseProvider| {
            db.view_cache_eyre(|rtx| {
                Ok(irys_database::ingress_proofs_by_commitment_signer(
                    rtx,
                    fixture.data_root,
                    local_address,
                )?
                .first()
                .map(|compact| compact.0.proof.anchor))
            })
        };
        assert_eq!(local_anchor(&fixture.db)?, None);

        fixture.task.restore_submit_ingress_proofs()?;
        assert_eq!(local_anchor(&fixture.db)?, Some(fixture.tip_hash));
        Ok(())
    }

    #[tokio::test]
    async fn satisfied_restore_does_not_read_submit_module_bodies() -> eyre::Result<()> {
        let fixture = proof_fixture(AtCapacityCase {
            module: Some(StoredCopy::FULL_SUBMIT),
            author_anchor: AuthorProofAnchor::CanonicalGenesis,
            missing_leaf: true,
            canonical_submit_start: Some(0),
            configured_assigned_copies: 1,
            ..AtCapacityCase::default()
        })?;
        RESTORE_INGRESS_BODY_READS
            .get_or_init(Default::default)
            .lock()
            .expect("restore ingress body-read counter lock")
            .remove(&fixture.data_root);

        assert_eq!(
            fixture.task.restore_submit_ingress_proofs_limited(
                fixture.data_root,
                MAX_RESTORE_CHECKS_PER_RUN,
                MAX_RESTORES_PER_RUN,
            )?,
            0
        );
        assert_eq!(
            RESTORE_INGRESS_BODY_READS
                .get_or_init(Default::default)
                .lock()
                .expect("restore ingress body-read counter lock")
                .get(&fixture.data_root)
                .copied()
                .unwrap_or_default(),
            0,
            "a fully satisfied restore must not materialize Submit module bodies"
        );
        Ok(())
    }

    #[tokio::test]
    async fn skip_policy_ignores_pending_stake_signers() -> eyre::Result<()> {
        let fixture = proof_fixture(AtCapacityCase {
            no_sibling_proof: false,
            ..AtCapacityCase::RESTORE
        })?;
        assert_eq!(
            fixture.task.restore_submit_ingress_proofs_limited(
                fixture.data_root,
                MAX_RESTORE_CHECKS_PER_RUN,
                MAX_RESTORES_PER_RUN,
            )?,
            1,
            "a signer outside the active epoch stake snapshot cannot suppress generation"
        );
        let local_address = fixture.task.config.irys_signer().address();
        assert_eq!(
            fixture.db.view_cache_eyre(|tx| {
                Ok(irys_database::ingress_proofs_by_commitment_signer(
                    tx,
                    fixture.data_root,
                    local_address,
                )?
                .len())
            })?,
            1
        );
        Ok(())
    }

    #[tokio::test]
    async fn assigned_miner_never_skips() -> eyre::Result<()> {
        let fixture = proof_fixture(AtCapacityCase {
            module: Some(StoredCopy::FULL_SUBMIT),
            no_sibling_proof: false,
            canonical_submit_start: Some(0),
            configured_assigned_copies: 1,
            ..AtCapacityCase::RESTORE
        })?;
        assert_eq!(
            fixture.task.restore_submit_ingress_proofs_limited(
                fixture.data_root,
                MAX_RESTORE_CHECKS_PER_RUN,
                MAX_RESTORES_PER_RUN,
            )?,
            1,
            "the covering sibling proof does not suppress an assigned proof"
        );
        let local_address = fixture.task.config.irys_signer().address();
        let ranges = fixture.db.view_cache_eyre(|tx| {
            Ok(irys_database::ingress_proofs_by_commitment_signer(
                tx,
                fixture.data_root,
                local_address,
            )?
            .into_iter()
            .map(|compact| (compact.proof.chunk_start, compact.proof.chunk_end))
            .collect::<Vec<_>>())
        })?;
        assert_eq!(ranges, vec![(0, 2)]);
        Ok(())
    }

    fn test_held_leaves(chunk_count: u32) -> BTreeMap<u32, IngressMerkleLeaf> {
        (0..chunk_count)
            .map(|offset| {
                (
                    offset,
                    IngressMerkleLeaf {
                        id: H256::from_low_u64_be(u64::from(offset) + 1),
                        max_byte_range: u64::from(offset + 1) * 32,
                    },
                )
            })
            .collect()
    }

    #[test]
    fn assigned_miner_of_two_placements_signs_one_containing_proof() {
        let mut node_config = NodeConfig::testing();
        node_config.consensus.get_mut().num_chunks_in_partition = 10;
        node_config
            .consensus
            .get_mut()
            .hardforks
            .frontier
            .number_of_ingress_proofs_from_assignees = 1;
        let config = Config::new_with_random_peer_id(node_config);
        let local_address = config.irys_signer().address();
        let mut epoch_snapshot = EpochSnapshot::default();
        for (slot_index, miner_address) in [(2, IrysAddress::random()), (3, local_address)] {
            let assignment = irys_types::partition::PartitionAssignment {
                partition_hash: H256::random(),
                miner_address,
                ledger_id: Some(DataLedger::Submit.into()),
                slot_index: Some(slot_index),
            };
            epoch_snapshot
                .partition_assignments
                .data_partitions
                .insert(assignment.partition_hash, assignment);
        }

        let needs = crate::ingress_proof_coverage::assigned_slot_ranges_to_prove(
            &config,
            UnixTimestamp::from(0),
            &epoch_snapshot,
            local_address,
            &[(25, 10), (30, 10)],
        );
        assert_eq!(
            needs
                .iter()
                .map(|range| (range.chunk_start, range.chunk_end))
                .collect::<Vec<_>>(),
            vec![(5, 10), (0, 10)]
        );

        let mut signed = Vec::new();
        crate::ingress_proof_coverage::sign_held_ingress_proof_runs(
            test_held_leaves(10),
            Some(&needs),
            &[],
            8,
            |chunk_start, chunk_end, _, _| {
                signed.push((chunk_start, chunk_end));
                true
            },
        );
        assert_eq!(signed, vec![(0, 10)]);
    }

    #[test]
    fn run_signer_reorg_resigns_only_when_the_new_need_is_not_contained() {
        let need = [crate::ingress_proof_coverage::SlotRange {
            slot_index: 0,
            chunk_start: 0,
            chunk_end: 5,
        }];
        let mut containing = test_ingress_proof(DataTreeRoot::default(), 320);
        containing.chunk_start = 0;
        containing.chunk_end = 10;
        let mut signed = Vec::new();
        crate::ingress_proof_coverage::sign_held_ingress_proof_runs(
            test_held_leaves(10),
            Some(&need),
            &[containing],
            8,
            |chunk_start, chunk_end, _, _| {
                signed.push((chunk_start, chunk_end));
                true
            },
        );
        assert!(
            signed.is_empty(),
            "the stored [0,10) proof contains the moved need"
        );

        let mut old_slot = test_ingress_proof(DataTreeRoot::default(), 320);
        old_slot.chunk_start = 5;
        old_slot.chunk_end = 10;
        crate::ingress_proof_coverage::sign_held_ingress_proof_runs(
            test_held_leaves(10),
            Some(&need),
            &[old_slot],
            8,
            |chunk_start, chunk_end, _, _| {
                signed.push((chunk_start, chunk_end));
                true
            },
        );
        assert_eq!(signed, vec![(0, 10)]);
    }

    #[tokio::test]
    async fn reorg_moving_placement_resigns_only_when_not_contained() -> eyre::Result<()> {
        let fixture = proof_fixture(AtCapacityCase {
            no_expired_proof: false,
            no_sibling_proof: true,
            author_anchor: AuthorProofAnchor::CanonicalGenesis,
            canonical_submit_start: Some(9),
            straddling_modules: true,
            configured_assigned_copies: 1,
            ..AtCapacityCase::RESTORE
        })?;
        assert_eq!(
            fixture.task.restore_submit_ingress_proofs_limited(
                fixture.data_root,
                MAX_RESTORE_CHECKS_PER_RUN,
                MAX_RESTORES_PER_RUN,
            )?,
            0,
            "the stored whole-run proof contains both moved slot needs"
        );

        let local_address = fixture.task.config.irys_signer().address();
        let stored = fixture.db.view_cache_eyre(|tx| {
            Ok(irys_database::ingress_proofs_by_commitment_signer(
                tx,
                fixture.data_root,
                local_address,
            )?
            .into_iter()
            .next()
            .expect("fixture local proof"))
        })?;
        fixture.db.update_cache_eyre(|tx| {
            delete_ingress_proof_if_unchanged(tx, fixture.data_root, stored.clone())?;
            let mut old_slot = test_ingress_proof(fixture.data_tree_root, 63);
            old_slot.chunk_start = 1;
            old_slot.anchor =
                fixture.task.block_tree_guard.read().get_canonical_chain().0[0].block_hash();
            store_test_ingress_proof(
                tx,
                &old_slot,
                local_address,
                &fixture.task.config.data_tree_geometry(),
            )?;
            Ok(())
        })?;

        assert_eq!(
            fixture.task.restore_submit_ingress_proofs_limited(
                fixture.data_root,
                MAX_RESTORE_CHECKS_PER_RUN,
                MAX_RESTORES_PER_RUN,
            )?,
            1,
            "the stored later-slot proof does not contain the moved earlier-slot need"
        );
        let ranges = fixture.db.view_cache_eyre(|tx| {
            Ok(irys_database::ingress_proofs_by_commitment_signer(
                tx,
                fixture.data_root,
                local_address,
            )?
            .into_iter()
            .map(|compact| (compact.proof.chunk_start, compact.proof.chunk_end))
            .collect::<Vec<_>>())
        })?;
        assert_eq!(ranges, vec![(0, 2)]);
        Ok(())
    }

    #[test]
    fn assigned_need_with_held_neighbours_signs_the_whole_run() {
        let need = [crate::ingress_proof_coverage::SlotRange {
            slot_index: 0,
            chunk_start: 2,
            chunk_end: 4,
        }];
        let mut signed = Vec::new();
        crate::ingress_proof_coverage::sign_held_ingress_proof_runs(
            test_held_leaves(6),
            Some(&need),
            &[],
            8,
            |chunk_start, chunk_end, _, _| {
                signed.push((chunk_start, chunk_end));
                true
            },
        );
        assert_eq!(signed, vec![(0, 6)]);
    }

    #[test]
    fn assigned_miner_signs_an_unmet_slot_run_and_a_disjoint_held_run() {
        let need = [crate::ingress_proof_coverage::SlotRange {
            slot_index: 0,
            chunk_start: 0,
            chunk_end: 10,
        }];
        let mut leaves = test_held_leaves(20);
        leaves.remove(&10);
        leaves.remove(&11);
        let mut signed = Vec::new();
        crate::ingress_proof_coverage::sign_held_ingress_proof_runs(
            leaves.clone(),
            Some(&need),
            &[],
            1,
            |chunk_start, chunk_end, _, _| {
                signed.push((chunk_start, chunk_end));
                true
            },
        );

        let mut assigned_proof = test_ingress_proof(DataTreeRoot::default(), 4096);
        assigned_proof.chunk_start = 0;
        assigned_proof.chunk_end = 10;
        crate::ingress_proof_coverage::sign_held_ingress_proof_runs(
            leaves,
            Some(&need),
            &[assigned_proof],
            1,
            |chunk_start, chunk_end, _, _| {
                signed.push((chunk_start, chunk_end));
                true
            },
        );
        assert_eq!(signed, vec![(0, 10), (12, 20)]);
    }

    #[test]
    fn run_signer_keeps_the_widest_eight_as_its_stable_desired_set() {
        let mut leaves = BTreeMap::new();
        let mut start = 0_u32;
        let mut expected = Vec::new();
        for width in (1_u32..=9).rev() {
            for offset in start..start + width {
                leaves.insert(
                    offset,
                    IngressMerkleLeaf {
                        id: H256::from_low_u64_be(u64::from(offset) + 1),
                        max_byte_range: u64::from(offset + 1) * 32,
                    },
                );
            }
            if expected.len() < usize::from(irys_database::MAX_STORED_INGRESS_PROOFS_PER_SIGNER) {
                expected.push((start, start + width));
            }
            start += width + 1;
        }

        let mut first_sweep = Vec::new();
        crate::ingress_proof_coverage::sign_held_ingress_proof_runs(
            leaves.clone(),
            None,
            &[],
            usize::from(irys_database::MAX_STORED_INGRESS_PROOFS_PER_SIGNER),
            |chunk_start, chunk_end, _, _| {
                first_sweep.push((chunk_start, chunk_end));
                true
            },
        );
        assert_eq!(first_sweep, expected);

        let mut stored = first_sweep
            .iter()
            .map(|&(chunk_start, chunk_end)| {
                let mut proof = test_ingress_proof(DataTreeRoot::default(), 4096);
                proof.chunk_start = chunk_start;
                proof.chunk_end = chunk_end;
                proof
            })
            .collect::<Vec<_>>();
        for _advanced_anchor_height in 1..=3 {
            for proof in &mut stored {
                proof.anchor = H256::from_low_u64_be(_advanced_anchor_height);
            }
            let mut later_sweep = Vec::new();
            crate::ingress_proof_coverage::sign_held_ingress_proof_runs(
                leaves.clone(),
                None,
                &stored,
                usize::from(irys_database::MAX_STORED_INGRESS_PROOFS_PER_SIGNER),
                |chunk_start, chunk_end, _, _| {
                    later_sweep.push((chunk_start, chunk_end));
                    true
                },
            );
            assert!(
                later_sweep.is_empty(),
                "a narrower ninth run must not displace the stable widest set"
            );
        }
    }

    #[test]
    fn run_signer_keeps_assigned_run_in_stable_desired_set_after_need_is_met() {
        let mut leaves = BTreeMap::new();
        let mut runs = Vec::new();
        let mut start = 0_u32;
        for width in 1_u32..=9 {
            for offset in start..start + width {
                leaves.insert(
                    offset,
                    IngressMerkleLeaf {
                        id: H256::from_low_u64_be(u64::from(offset) + 1),
                        max_byte_range: u64::from(offset + 1) * 32,
                    },
                );
            }
            runs.push((start, start + width));
            start += width + 1;
        }
        let assigned_run = runs[0];
        let assigned_need = [crate::ingress_proof_coverage::SlotRange {
            slot_index: 0,
            chunk_start: assigned_run.0,
            chunk_end: assigned_run.1,
        }];
        let expected = std::iter::once(assigned_run)
            .chain(runs[2..].iter().rev().copied())
            .collect::<Vec<_>>();

        let mut first_sweep = Vec::new();
        crate::ingress_proof_coverage::sign_held_ingress_proof_runs(
            leaves.clone(),
            Some(&assigned_need),
            &[],
            usize::from(irys_database::MAX_STORED_INGRESS_PROOFS_PER_SIGNER),
            |chunk_start, chunk_end, _, _| {
                first_sweep.push((chunk_start, chunk_end));
                true
            },
        );
        assert_eq!(first_sweep, expected);

        let mut stored = first_sweep
            .iter()
            .map(|&(chunk_start, chunk_end)| {
                let mut proof = test_ingress_proof(DataTreeRoot::default(), 4096);
                proof.chunk_start = chunk_start;
                proof.chunk_end = chunk_end;
                proof
            })
            .collect::<Vec<_>>();
        for advanced_anchor_height in 1..=3 {
            for proof in &mut stored {
                proof.anchor = H256::from_low_u64_be(advanced_anchor_height);
            }
            let mut later_sweep = Vec::new();
            crate::ingress_proof_coverage::sign_held_ingress_proof_runs(
                leaves.clone(),
                Some(&assigned_need),
                &stored,
                usize::from(irys_database::MAX_STORED_INGRESS_PROOFS_PER_SIGNER),
                |chunk_start, chunk_end, _, _| {
                    later_sweep.push((chunk_start, chunk_end));
                    true
                },
            );
            assert!(
                later_sweep.is_empty(),
                "a met assigned need must not let the ninth run enter the desired set"
            );
            assert!(
                stored
                    .iter()
                    .any(|proof| { (proof.chunk_start, proof.chunk_end) == assigned_run })
            );
        }
    }

    /// Small, so a test reaches proof expiry, and with it a re-anchor, in a
    /// few blocks.
    const STABILITY_ANCHOR_EXPIRY_DEPTH: u16 = 4;

    /// Nine disjoint held runs of widths 1..=9, each followed by one missing
    /// leaf, on one canonical Submit placement of an unpromoted tx. Only the
    /// width-1 run's slot range is assigned to this staked miner. Storage,
    /// the prune pass and the restore pass are the production code; only the
    /// chain is a mock that grows one canonical block at a time.
    struct GenerationStabilityFixture {
        task: InnerCacheTask,
        db: DatabaseProvider,
        block_tree: Arc<RwLock<BlockTree>>,
        epoch_snapshot: Arc<EpochSnapshot>,
        data_root: DataCommitment,
        data_size: u64,
        /// Held runs, narrowest first. `runs[0]` is the assigned run.
        runs: Vec<(u32, u32)>,
        _db_dir: irys_testing_utils::utils::tempfile::TempDir,
    }

    impl GenerationStabilityFixture {
        fn new() -> eyre::Result<Self> {
            let mut node_config = NodeConfig::testing();
            let consensus = node_config.consensus.get_mut();
            consensus.chunk_size = 32;
            // Every test block stays in the canonical chain cache and in the
            // migration window, so anchors and the placement resolve from the tree.
            consensus.block_tree_depth = 64;
            consensus.block_migration_depth = 64;
            consensus.mempool.ingress_proof_anchor_expiry_depth = STABILITY_ANCHOR_EXPIRY_DEPTH;
            consensus
                .hardforks
                .frontier
                .number_of_ingress_proofs_from_assignees = 1;
            let config = Config::new_with_random_peer_id(node_config);
            let local_address = config.irys_signer().address();
            let db_dir = irys_testing_utils::utils::TempDirBuilder::new().build();
            let db = DatabaseProvider::for_testing(db_dir.path(), &db_dir.path().join("cache"))?;

            let mut runs = Vec::new();
            let mut run_start = 0_u32;
            for width in 1_u32..=9 {
                runs.push((run_start, run_start + width));
                run_start += width + 1;
            }
            let chunk_count = runs.last().expect("nine runs").1;
            let data_size = u64::from(chunk_count) * config.consensus.chunk_size;
            let data_tree_root = DataTreeRoot(H256::random());
            let data_root = irys_types::data_tree::data_commitment(
                &config.data_tree_geometry(),
                data_tree_root,
                data_size,
            );
            let txid = H256::random();

            let mut snapshot = EpochSnapshot::default();
            snapshot.commitment_state.stake_commitments.insert(
                local_address,
                irys_domain::StakeEntry {
                    id: H256::random(),
                    commitment_status: irys_types::CommitmentStatus::Active,
                    signer: local_address,
                    amount: irys_types::U256::from(10_000_u64),
                    reward_address: local_address,
                },
            );
            // The placement starts on the last chunk of slot 0, so slot 0
            // holds only tx chunk 0: the width-1 run.
            let partition_chunks = snapshot.partition_chunks();
            let submit_start = partition_chunks - 1;
            let slot_ranges = crate::ingress_proof_coverage::touched_slot_ranges(
                submit_start,
                chunk_count,
                partition_chunks,
            );
            assert_eq!(
                (slot_ranges[0].chunk_start, slot_ranges[0].chunk_end),
                runs[0]
            );
            snapshot.ledgers[DataLedger::Submit]
                .allocate_slots(u64::try_from(slot_ranges.len())?, 0);
            let assignment = irys_types::partition::PartitionAssignment {
                partition_hash: H256::random(),
                miner_address: local_address,
                ledger_id: Some(DataLedger::Submit.into()),
                slot_index: Some(0),
            };
            snapshot
                .partition_assignments
                .data_partitions
                .insert(assignment.partition_hash, assignment);
            let epoch_snapshot = Arc::new(snapshot);

            // Height 0 ends every ancestor walk at this block.
            let mut genesis_block = new_mock_signed_header();
            genesis_block.height = 0;
            genesis_block.data_ledgers[DataLedger::Submit].total_chunks = submit_start;
            genesis_block.test_sign();
            let mut placement_block = new_mock_signed_header();
            placement_block.height = genesis_block.height + 1;
            placement_block.previous_block_hash = genesis_block.block_hash;
            placement_block.cumulative_diff =
                genesis_block.cumulative_diff + irys_types::U256::from(1_u64);
            placement_block.data_ledgers[DataLedger::Submit].tx_ids = H256List(vec![txid]);
            placement_block.data_ledgers[DataLedger::Submit].total_chunks =
                submit_start + u64::from(chunk_count);
            placement_block.test_sign();

            db.update(|wtx| -> eyre::Result<()> {
                database::insert_tx_header(
                    wtx,
                    &DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
                        tx: DataTransactionHeaderV1 {
                            id: txid,
                            data_tree_root,
                            data_size,
                            ..Default::default()
                        },
                        metadata: DataTransactionMetadata::new(),
                    }),
                )?;
                Ok(())
            })??;
            db.update_cache_eyre(|cache_tx| {
                cache_tx.put::<CachedDataRoots>(
                    data_root,
                    CachedDataRoot {
                        data_size,
                        txid_set: vec![txid],
                        block_set: vec![placement_block.block_hash],
                        expiry_height: None,
                        cached_at: irys_types::UnixTimestamp::now()?,
                        data_tree_root,
                    },
                )?;
                for &(start, end) in &runs {
                    for offset in start..end {
                        let (byte_start, byte_end) = irys_types::expected_chunk_byte_range(
                            TxChunkOffset::from(offset),
                            data_size,
                            config.consensus.chunk_size,
                        )?;
                        let chunk = vec![offset as u8; usize::try_from(byte_end - byte_start)?];
                        irys_database::store_ingress_data_hash(
                            cache_tx,
                            data_root,
                            local_address,
                            TxChunkOffset::from(offset),
                            irys_types::generate_ingress_data_hash(&chunk, local_address),
                        )?;
                    }
                }
                Ok(())
            })?;

            let mut block_tree = BlockTree::new(&genesis_block, config.consensus.clone());
            block_tree
                .blocks
                .get_mut(&genesis_block.block_hash)
                .expect("genesis entry")
                .epoch_snapshot = Arc::clone(&epoch_snapshot);
            let block_tree = Arc::new(RwLock::new(block_tree));
            let task = InnerCacheTask {
                db: db.clone(),
                block_tree_guard: irys_domain::BlockTreeReadGuard::new(Arc::clone(&block_tree)),
                block_index_guard: irys_domain::block_index_guard::BlockIndexReadGuard::new(
                    BlockIndex::new_for_testing(db.clone()),
                ),
                config,
                gossip_broadcast: tokio::sync::mpsc::unbounded_channel().0,
                ingress_proof_generation_state: IngressProofGenerationState::default(),
                cache_sender: tokio::sync::mpsc::unbounded_channel().0,
                storage_modules_guard: test_storage_modules_guard(),
                replica_custody: ReplicaCustody::all_replicated(),
                #[cfg(test)]
                prune_recheck_pause: Arc::new(PruneRecheckPause::new()),
            };
            let fixture = Self {
                task,
                db,
                block_tree,
                epoch_snapshot,
                data_root,
                data_size,
                runs,
                _db_dir: db_dir,
            };
            fixture.add_canonical_block(&placement_block)?;
            Ok(fixture)
        }

        fn add_canonical_block(&self, header: &IrysBlockHeader) -> eyre::Result<()> {
            let sealed = Arc::new(irys_types::SealedBlock::new_unchecked(
                Arc::new(header.clone()),
                irys_types::BlockTransactions::default(),
            ));
            let mut block_tree = self.block_tree.write().expect("block tree lock");
            block_tree.add_common(
                header.block_hash,
                &sealed,
                Arc::new(irys_domain::CommitmentSnapshot::default()),
                Arc::clone(&self.epoch_snapshot),
                irys_domain::dummy_ema_snapshot(),
                irys_domain::ChainState::Onchain,
            )?;
            block_tree.mark_tip(&header.block_hash)?;
            Ok(())
        }

        /// Adds one canonical block, so the next proof anchor is one higher.
        fn advance_tip(&self) -> eyre::Result<()> {
            let tip = self
                .block_tree
                .read()
                .expect("block tree lock")
                .get_latest_canonical_entry()
                .header()
                .clone();
            let mut block = new_mock_signed_header();
            block.height = tip.height + 1;
            block.previous_block_hash = tip.block_hash;
            block.cumulative_diff = tip.cumulative_diff + irys_types::U256::from(1_u64);
            block.data_ledgers[DataLedger::Submit].total_chunks =
                tip.data_ledgers[DataLedger::Submit].total_chunks;
            block.test_sign();
            self.add_canonical_block(&block)
        }

        /// One production cache pass: the prune pass re-anchors expired
        /// local proofs, then the restore pass generates with the production
        /// budgets. Returns the generations restore tried.
        fn sweep(&self) -> eyre::Result<usize> {
            self.task.prune_ingress_proofs()?;
            self.task.restore_submit_ingress_proofs_limited(
                DataCommitment(H256::random()),
                MAX_RESTORE_CHECKS_PER_RUN,
                MAX_RESTORES_PER_RUN,
            )
        }

        /// Signs `run` at the canonical tip through the production generator
        /// and store rule.
        fn generate_at_tip(&self, run: (u32, u32)) -> eyre::Result<StoreOutcome> {
            let loaded = crate::ingress_proof_coverage::held_ingress_leaves(
                &self.db,
                &[],
                self.data_root,
                self.data_size,
                self.task.config.irys_signer().address(),
                &[],
                self.task.config.consensus.chunk_size,
                Some(&[run]),
                || {},
            )?;
            let leaves = (run.0..run.1)
                .map(|offset| loaded.get(&offset).copied())
                .collect::<Option<Vec<_>>>()
                .ok_or_else(|| eyre::eyre!("run {run:?} is not held"))?;
            let lease = self
                .task
                .ingress_proof_generation_state
                .try_acquire(self.data_root, run.0)
                .ok_or_else(|| eyre::eyre!("generation lease for {run:?} is taken"))?;
            let (_, outcome) =
                crate::chunk_ingress_service::ingress_proofs::generate_and_store_ingress_proof_from_leaves(
                    &self.task.block_tree_guard,
                    &self.db,
                    &self.task.config,
                    self.data_root,
                    run.0,
                    run.1,
                    None,
                    leaves,
                    &self.task.gossip_broadcast,
                    lease,
                )
                .map_err(|error| eyre::eyre!("generate {run:?}: {error}"))?;
            Ok(outcome)
        }

        /// This node's stored proofs: range to anchor.
        fn stored_runs(&self) -> eyre::Result<BTreeMap<(u32, u32), H256>> {
            let local_address = self.task.config.irys_signer().address();
            self.db.view_cache_eyre(|tx| {
                Ok(irys_database::ingress_proofs_by_commitment_signer(
                    tx,
                    self.data_root,
                    local_address,
                )?
                .into_iter()
                .map(|compact| {
                    (
                        (compact.proof.chunk_start, compact.proof.chunk_end),
                        compact.proof.anchor,
                    )
                })
                .collect())
            })
        }

        /// The assigned run and the seven widest others: widths 1 and 3..=9.
        fn desired_runs(&self) -> BTreeSet<(u32, u32)> {
            std::iter::once(self.runs[0])
                .chain(self.runs[2..].iter().copied())
                .collect()
        }
    }

    /// From an empty store, the production restore budget signs the assigned
    /// run first, then the widest runs, and fills the store to the desired
    /// set in two passes. Later passes, through two anchor-expiry windows,
    /// only re-anchor that set: no pass signs a new run or evicts the
    /// assigned proof.
    #[tokio::test]
    async fn restore_fills_an_empty_store_to_the_desired_set_and_then_only_reanchors()
    -> eyre::Result<()> {
        let fixture = GenerationStabilityFixture::new()?;
        let runs = fixture.runs.clone();
        let desired = fixture.desired_runs();

        fixture.advance_tip()?;
        assert_eq!(fixture.sweep()?, MAX_RESTORES_PER_RUN);
        assert_eq!(
            fixture.stored_runs()?.into_keys().collect::<BTreeSet<_>>(),
            BTreeSet::from([runs[0], runs[8], runs[7], runs[6]]),
            "the first pass signs the assigned run, then the widest runs"
        );
        fixture.advance_tip()?;
        assert_eq!(fixture.sweep()?, MAX_RESTORES_PER_RUN);
        let converged = fixture.stored_runs()?;
        assert_eq!(converged.keys().copied().collect::<BTreeSet<_>>(), desired);

        let mut stored = converged.clone();
        for pass in 3..=2 + 2 * (usize::from(STABILITY_ANCHOR_EXPIRY_DEPTH) + 1) {
            fixture.advance_tip()?;
            assert_eq!(
                fixture.sweep()?,
                0,
                "pass {pass}: a converged set needs no new proof"
            );
            stored = fixture.stored_runs()?;
            assert_eq!(
                stored.keys().copied().collect::<BTreeSet<_>>(),
                desired,
                "pass {pass}: the stored set must stay the desired set"
            );
        }
        for (run, anchor) in &stored {
            assert_ne!(
                Some(anchor),
                converged.get(run),
                "run {run:?} must have been re-anchored after its anchor expired"
            );
        }
        Ok(())
    }

    /// A full store that holds an undesired run (width 2) and misses a
    /// desired one (width 9) converges to the desired set and then stays
    /// there through two anchor-expiry windows. Each pass adds the one
    /// missing desired run, and the store limit evicts the live proof with
    /// the oldest anchor, lowest start first. So the first pass evicts the
    /// assigned width-1 proof, and the second pass signs it again and evicts
    /// width 2. When every stored anchor has expired before the first pass,
    /// its prune pass re-anchors all eight to the tip first; width 9 at that
    /// same tip is not strictly newer and is rejected, which adds one pass.
    #[rstest::rstest]
    #[case::live_anchors(0, 2)]
    #[case::anchors_expired_before_the_first_pass(u64::from(STABILITY_ANCHOR_EXPIRY_DEPTH), 3)]
    #[tokio::test]
    async fn restore_converges_a_full_store_that_holds_an_undesired_run(
        #[case] blocks_before_first_pass: u64,
        #[case] expected_converged_pass: usize,
    ) -> eyre::Result<()> {
        let fixture = GenerationStabilityFixture::new()?;
        for &run in &fixture.runs[..8] {
            assert_eq!(fixture.generate_at_tip(run)?, StoreOutcome::Stored);
        }
        let desired = fixture.desired_runs();
        for _ in 0..blocks_before_first_pass {
            fixture.advance_tip()?;
        }

        let mut converged_pass = None;
        let passes = expected_converged_pass + 2 * (usize::from(STABILITY_ANCHOR_EXPIRY_DEPTH) + 1);
        for pass in 1..=passes {
            fixture.advance_tip()?;
            fixture.sweep()?;
            let stored = fixture.stored_runs()?.into_keys().collect::<BTreeSet<_>>();
            assert_eq!(
                stored.len(),
                usize::from(irys_database::MAX_STORED_INGRESS_PROOFS_PER_SIGNER),
                "pass {pass}: the store stays full"
            );
            match converged_pass {
                Some(converged) => assert_eq!(
                    stored, desired,
                    "pass {pass}: the set converged at pass {converged} and must stay"
                ),
                None if stored == desired => converged_pass = Some(pass),
                None => {}
            }
        }
        assert_eq!(converged_pass, Some(expected_converged_pass));
        Ok(())
    }

    #[test]
    fn run_signer_moves_to_the_second_disjoint_run_on_the_next_sweep() {
        let mut leaves = test_held_leaves(10);
        leaves.remove(&6);
        let mut first_sweep = Vec::new();
        crate::ingress_proof_coverage::sign_held_ingress_proof_runs(
            leaves.clone(),
            None,
            &[],
            1,
            |chunk_start, chunk_end, _, _| {
                first_sweep.push((chunk_start, chunk_end));
                true
            },
        );
        assert_eq!(first_sweep, vec![(0, 6)]);

        let mut first_proof = test_ingress_proof(DataTreeRoot::default(), 320);
        first_proof.chunk_start = 0;
        first_proof.chunk_end = 6;
        let mut second_sweep = Vec::new();
        crate::ingress_proof_coverage::sign_held_ingress_proof_runs(
            leaves,
            None,
            &[first_proof],
            1,
            |chunk_start, chunk_end, _, _| {
                second_sweep.push((chunk_start, chunk_end));
                true
            },
        );
        assert_eq!(second_sweep, vec![(7, 10)]);
    }

    #[tokio::test]
    async fn two_disjoint_held_runs_are_both_signed_across_sweeps() -> eyre::Result<()> {
        let fixture = proof_fixture(AtCapacityCase {
            large_unassigned_runs: true,
            ..AtCapacityCase::RESTORE
        })?;
        assert_eq!(
            fixture
                .task
                .restore_submit_ingress_proofs_limited(fixture.data_root, 1, 1)?,
            1
        );
        assert_eq!(
            fixture
                .task
                .restore_submit_ingress_proofs_limited(fixture.data_root, 1, 1)?,
            1
        );
        let local_address = fixture.task.config.irys_signer().address();
        let ranges = fixture.db.view_cache_eyre(|tx| {
            Ok(irys_database::ingress_proofs_by_commitment_signer(
                tx,
                fixture.data_root,
                local_address,
            )?
            .into_iter()
            .map(|compact| (compact.proof.chunk_start, compact.proof.chunk_end))
            .collect::<Vec<_>>())
        })?;
        assert_eq!(ranges, vec![(0, 6), (7, 10)]);
        Ok(())
    }

    #[tokio::test]
    async fn unavailable_assigned_range_stops_only_its_placement() -> eyre::Result<()> {
        let fixture = proof_fixture(AtCapacityCase {
            module: Some(StoredCopy {
                offsets: &[0],
                ..StoredCopy::FULL_SUBMIT
            }),
            canonical_submit_start: Some(9),
            assign_only_last_slot: true,
            configured_assigned_copies: 1,
            separated_submit_placements: true,
            missing_leaf: true,
            ..AtCapacityCase::RESTORE
        })?;

        assert_eq!(
            fixture.task.restore_submit_ingress_proofs_limited(
                fixture.data_root,
                MAX_RESTORE_CHECKS_PER_RUN,
                MAX_RESTORES_PER_RUN,
            )?,
            1,
            "the unavailable [1,2) range must not block the later placement's stored [0,1) range"
        );
        let local_address = fixture.task.config.irys_signer().address();
        let ranges = fixture.db.view_cache_eyre(|tx| {
            Ok(irys_database::ingress_proofs_by_commitment_signer(
                tx,
                fixture.data_root,
                local_address,
            )?
            .into_iter()
            .map(|compact| (compact.proof.chunk_start, compact.proof.chunk_end))
            .collect::<Vec<_>>())
        })?;
        assert_eq!(ranges, vec![(0, 1)]);
        Ok(())
    }

    #[tokio::test]
    async fn assigned_miner_signs_one_proof_per_held_run_after_canonical_submit_inclusion()
    -> eyre::Result<()> {
        let fixture = proof_fixture(AtCapacityCase {
            canonical_submit_start: Some(9),
            straddling_modules: true,
            configured_assigned_copies: 1,
            ..AtCapacityCase::RESTORE
        })?;
        assert_eq!(
            fixture.task.restore_submit_ingress_proofs_limited(
                fixture.data_root,
                MAX_RESTORE_CHECKS_PER_RUN,
                MAX_RESTORES_PER_RUN,
            )?,
            1
        );
        let local_address = fixture.task.config.irys_signer().address();
        let ranges = fixture.db.view_cache_eyre(|tx| {
            Ok(irys_database::ingress_proofs_by_commitment_signer(
                tx,
                fixture.data_root,
                local_address,
            )?
            .into_iter()
            .map(|compact| (compact.proof.chunk_start, compact.proof.chunk_end))
            .collect::<Vec<_>>())
        })?;
        assert_eq!(ranges, vec![(0, 2)]);
        Ok(())
    }

    #[tokio::test]
    async fn assigned_need_builds_a_missing_leaf_from_its_submit_module() -> eyre::Result<()> {
        let fixture = proof_fixture(AtCapacityCase {
            canonical_submit_start: Some(9),
            straddling_modules: true,
            configured_assigned_copies: 1,
            missing_leaf: true,
            ..AtCapacityCase::RESTORE
        })?;
        assert_eq!(
            fixture.task.restore_submit_ingress_proofs_limited(
                fixture.data_root,
                MAX_RESTORE_CHECKS_PER_RUN,
                MAX_RESTORES_PER_RUN,
            )?,
            1
        );
        let local_address = fixture.task.config.irys_signer().address();
        let proof = fixture.db.view_cache_eyre(|tx| {
            Ok(irys_database::ingress_proofs_by_commitment_signer(
                tx,
                fixture.data_root,
                local_address,
            )?
            .into_iter()
            .next()
            .expect("restore stores the local proof")
            .proof
            .clone())
        })?;
        assert_eq!((proof.chunk_start, proof.chunk_end), (0, 2));
        let original_chunks = vec![vec![9_u8; 32], vec![9_u8; 31]];
        assert_eq!(
            irys_types::ingress::verify_ingress_proof_range(
                &proof,
                &original_chunks,
                fixture.task.config.consensus.chain_id,
                fixture.task.config.consensus.chunk_size,
            )?,
            local_address
        );
        Ok(())
    }

    #[tokio::test]
    async fn assigned_need_accepts_a_provisional_containing_proof() -> eyre::Result<()> {
        let fixture = proof_fixture(AtCapacityCase {
            no_expired_proof: false,
            no_sibling_proof: true,
            author_anchor: AuthorProofAnchor::CanonicalGenesis,
            canonical_submit_start: Some(9),
            straddling_modules: true,
            assign_only_last_slot: true,
            configured_assigned_copies: 1,
            ..AtCapacityCase::RESTORE
        })?;
        assert_eq!(
            fixture.task.restore_submit_ingress_proofs_limited(
                fixture.data_root,
                MAX_RESTORE_CHECKS_PER_RUN,
                MAX_RESTORES_PER_RUN,
            )?,
            0
        );
        let local_address = fixture.task.config.irys_signer().address();
        let ranges = fixture.db.view_cache_eyre(|tx| {
            Ok(irys_database::ingress_proofs_by_commitment_signer(
                tx,
                fixture.data_root,
                local_address,
            )?
            .into_iter()
            .map(|compact| (compact.proof.chunk_start, compact.proof.chunk_end))
            .collect::<Vec<_>>())
        })?;
        assert_eq!(ranges, vec![(0, 2)]);
        Ok(())
    }

    #[rstest::rstest]
    #[case::configured_zero(AtCapacityCase {
        configured_assigned_copies: 0,
        ..AtCapacityCase::RESTORE
    })]
    #[case::clamped_to_zero(AtCapacityCase {
        configured_assigned_copies: 1,
        slot_without_assignees: true,
        ..AtCapacityCase::RESTORE
    })]
    #[tokio::test]
    async fn restore_keeps_widest_proof_when_assigned_copies_are_not_required(
        #[case] case: AtCapacityCase,
    ) -> eyre::Result<()> {
        let fixture = proof_fixture(AtCapacityCase {
            no_expired_proof: false,
            no_sibling_proof: true,
            author_anchor: AuthorProofAnchor::CanonicalGenesis,
            canonical_submit_start: Some(9),
            straddling_modules: true,
            ..case
        })?;
        assert_eq!(
            fixture.task.restore_submit_ingress_proofs_limited(
                fixture.data_root,
                MAX_RESTORE_CHECKS_PER_RUN,
                MAX_RESTORES_PER_RUN,
            )?,
            0
        );
        let local_address = fixture.task.config.irys_signer().address();
        let ranges = fixture.db.view_cache_eyre(|tx| {
            Ok(irys_database::ingress_proofs_by_commitment_signer(
                tx,
                fixture.data_root,
                local_address,
            )?
            .into_iter()
            .map(|compact| (compact.proof.chunk_start, compact.proof.chunk_end))
            .collect::<Vec<_>>())
        })?;
        assert_eq!(ranges, vec![(0, 2)]);
        Ok(())
    }

    #[tokio::test]
    async fn restore_reuses_a_containing_proof_after_a_reorg_moves_the_submit_offset()
    -> eyre::Result<()> {
        let fixture = proof_fixture(AtCapacityCase {
            promoted: true,
            canonical_submit_start: Some(9),
            straddling_modules: true,
            configured_assigned_copies: 1,
            ..AtCapacityCase::RESTORE
        })?;
        let local_address = fixture.task.config.irys_signer().address();
        let mut old_proof = test_ingress_proof(fixture.data_tree_root, 63);
        old_proof.anchor =
            fixture.task.block_tree_guard.read().get_canonical_chain().0[0].block_hash();
        fixture.db.update_cache_eyre(|tx| {
            store_test_ingress_proof(
                tx,
                &old_proof,
                local_address,
                &fixture.task.config.data_tree_geometry(),
            )?;
            Ok(())
        })?;

        assert_eq!(
            fixture.task.restore_submit_ingress_proofs_limited(
                fixture.data_root,
                MAX_RESTORE_CHECKS_PER_RUN,
                MAX_RESTORES_PER_RUN,
            )?,
            0
        );
        let mut ranges = fixture.db.view_cache_eyre(|tx| {
            Ok(irys_database::ingress_proofs_by_commitment_signer(
                tx,
                fixture.data_root,
                local_address,
            )?
            .into_iter()
            .map(|compact| (compact.proof.chunk_start, compact.proof.chunk_end))
            .collect::<Vec<_>>())
        })?;
        ranges.sort_unstable();
        assert_eq!(ranges, vec![(0, 2)]);
        Ok(())
    }

    /// Both budgets hold. A root that takes a check but is not a candidate
    /// still uses one; a zero generation budget tries nothing.
    #[tokio::test]
    async fn restore_stops_at_its_check_and_generation_budgets() -> eyre::Result<()> {
        let fixture = proof_fixture(AtCapacityCase {
            module: Some(StoredCopy::FULL_SUBMIT),
            ..AtCapacityCase::RESTORE
        })?;
        // A cached root with no txs sorts first: the walk from zero checks it
        // before the stored root.
        let first = DataCommitment(H256::zero());
        assert!(first < fixture.data_root);
        fixture.db.update_cache(|wtx| {
            wtx.put::<CachedDataRoots>(
                first,
                irys_database::db_cache::CachedDataRoot {
                    data_size: 32,
                    txid_set: vec![],
                    block_set: vec![],
                    expiry_height: None,
                    cached_at: irys_types::UnixTimestamp::now()?,
                    data_tree_root: Default::default(),
                },
            )?;
            eyre::Ok(())
        })??;

        // A successful try stores the proof, so the root stops being a
        // candidate: the passes that must try nothing go first.
        let task = &fixture.task;
        assert_eq!(task.restore_submit_ingress_proofs_limited(first, 1, 4)?, 0);
        assert_eq!(task.restore_submit_ingress_proofs_limited(first, 2, 0)?, 0);
        let last = DataCommitment(H256::repeat_byte(0xff));
        assert!(fixture.data_root < last);
        assert_eq!(
            task.restore_submit_ingress_proofs_limited(last, 2, 4)?,
            1,
            "a start past every root wraps to both"
        );
        assert_eq!(
            task.restore_submit_ingress_proofs_limited(first, 2, 4)?,
            0,
            "the restored root has a proof now"
        );
        Ok(())
    }

    #[test]
    fn submit_slot_is_live_reads_the_expiry_flags() {
        assert!(submit_slot_is_live(&[], 0), "no slots is live");
        assert!(submit_slot_is_live(&[true, false], 0));
        assert!(!submit_slot_is_live(&[true, false], 1), "expired slot");
        assert!(!submit_slot_is_live(&[true], 3), "index past the slot list");
    }

    /// A module holding a durable placement of the test data root, on slot 0
    /// of `ledger`. The cached data root is 64 bytes (two 32-byte chunks).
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
    struct AtCapacityCase {
        /// `None` installs no storage module.
        module: Option<StoredCopy>,
        /// The root's only tx is promoted.
        promoted: bool,
        /// The promotion is present on the canonical Publish ledger, rather
        /// than only in the branch-variant metadata hint.
        canonical_promotion: bool,
        /// The expired proof is signed by another address, not this node.
        remote_author: bool,
        /// No expired proof is stored, as on a node that already lost it.
        no_expired_proof: bool,
        /// No other signer has a covering proof.
        no_sibling_proof: bool,
        /// The canonical epoch snapshot has two Submit slots, slot 0 expired.
        expire_submit_slot_0: bool,
        /// This node has no active stake in the canonical epoch snapshot.
        unstaked: bool,
        /// This node has the leaf for chunk 0 but not chunk 1.
        missing_leaf: bool,
        /// CDR `block_set` is empty (restore skip).
        empty_block_set: bool,
        /// Anchor of the author's proof.
        author_anchor: AuthorProofAnchor,
        /// The cache has room, so the pass runs under capacity.
        under_capacity: bool,
        /// Canonical Submit offset for the fixture tx.
        canonical_submit_start: Option<u64>,
        /// Install the two live Submit modules that hold a slot-boundary straddle.
        straddling_modules: bool,
        /// Assign this miner only to the later slot of that straddle.
        assign_only_last_slot: bool,
        /// Leave the earlier slot without any assignee, clamping the required
        /// assigned-copy count to zero.
        slot_without_assignees: bool,
        /// Raw configured assigned-copy count before per-transaction clamping.
        configured_assigned_copies: u8,
        /// Add a later placement of the same commitment whose first assigned
        /// slot range has the same start and a different end.
        colliding_submit_placements: bool,
        /// Add a later placement whose selected range is disjoint from the
        /// earlier placement's selected range.
        separated_submit_placements: bool,
        /// Add a later placement whose assigned range strictly contains the
        /// earlier placement's assigned range.
        containing_submit_placements: bool,
        /// Use a ten-chunk unassigned root with compact leaves [0,6) and
        /// [7,10).
        large_unassigned_runs: bool,
    }

    /// The block tree is genesis with two children: the canonical tip and a
    /// fork block that is not on the canonical chain.
    #[derive(Clone, Copy, Debug, Default)]
    enum AuthorProofAnchor {
        /// An unknown block: the proof is expired.
        #[default]
        Unknown,
        /// The fork block, inside the anchor window.
        ForkBlock,
        /// Genesis: canonical, inside the anchor window, and not the tip.
        CanonicalGenesis,
    }

    impl AtCapacityCase {
        /// This node's proof is already gone; only the sibling's remains.
        const RESTORE: Self = Self {
            module: None,
            promoted: false,
            canonical_promotion: false,
            remote_author: false,
            no_expired_proof: true,
            no_sibling_proof: true,
            expire_submit_slot_0: false,
            unstaked: false,
            missing_leaf: false,
            empty_block_set: false,
            author_anchor: AuthorProofAnchor::Unknown,
            under_capacity: false,
            canonical_submit_start: None,
            straddling_modules: false,
            assign_only_last_slot: false,
            slot_without_assignees: false,
            configured_assigned_copies: 0,
            colliding_submit_placements: false,
            separated_submit_placements: false,
            containing_submit_placements: false,
            large_unassigned_runs: false,
        };
    }

    struct AtCapacityProofPass {
        /// Signer addresses still holding a proof for the root, sorted.
        remaining: Vec<IrysAddress>,
        author_addr: IrysAddress,
        /// Anchor of the author's proof after the pass, if it is still there.
        author_anchor: Option<H256>,
        /// Anchor of the author's proof before the pass.
        author_anchor_before_pass: H256,
        sibling_addr: IrysAddress,
        /// Canonical tip, the anchor a reanchor or restore signs.
        tip_hash: H256,
    }

    /// One `prune_ingress_proofs` pass at capacity with no cached body.
    fn at_capacity_expired_proof_pass(case: AtCapacityCase) -> eyre::Result<AtCapacityProofPass> {
        let fixture = proof_fixture(case)?;
        fixture.task.prune_ingress_proofs()?;
        let rows = fixture.db.view_cache_eyre(|rtx| {
            irys_database::ingress_proofs_by_commitment(rtx, fixture.data_root)
        })?;
        let author_anchor = rows
            .iter()
            .find(|(_, proof)| proof.address == fixture.author_addr)
            .map(|(_, proof)| proof.proof.anchor);
        let mut remaining: Vec<IrysAddress> =
            rows.into_iter().map(|(_, proof)| proof.address).collect();
        remaining.sort();
        Ok(AtCapacityProofPass {
            remaining,
            author_addr: fixture.author_addr,
            author_anchor,
            author_anchor_before_pass: fixture.author_anchor,
            sibling_addr: fixture.sibling_addr,
            tip_hash: fixture.tip_hash,
        })
    }

    struct ProofFixture {
        task: InnerCacheTask,
        db: DatabaseProvider,
        data_root: DataCommitment,
        data_tree_root: DataTreeRoot,
        author_addr: IrysAddress,
        /// Anchor of the author's proof as stored.
        author_anchor: H256,
        sibling_addr: IrysAddress,
        tip_hash: H256,
        _db_dir: irys_testing_utils::utils::tempfile::TempDir,
        _sm_dir: irys_testing_utils::utils::tempfile::TempDir,
    }

    /// A cache at capacity (unless `under_capacity`) with no cached body: one
    /// Cached data root with one tx (or two selected placements), the
    /// author's proof (this node's
    /// unless `remote_author`, expired unless `author_anchor` says otherwise,
    /// and absent with `no_expired_proof`), and a sibling proof anchored to
    /// genesis that never expires. This node is staked and holds both leaves
    /// unless `unstaked` or `missing_leaf` says otherwise.
    fn proof_fixture(case: AtCapacityCase) -> eyre::Result<ProofFixture> {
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
            .number_of_ingress_proofs_from_assignees = case.configured_assigned_copies;
        if !case.under_capacity {
            // Force at_capacity = true: chunk_cache_size (0) >= 0.
            node_config.cache.max_cache_size_bytes = 0;
        }
        let config = Config::new_with_random_peer_id(node_config);
        let _temp_dir = irys_testing_utils::utils::TempDirBuilder::new().build();
        let db = DatabaseProvider::for_testing(_temp_dir.path(), &_temp_dir.path().join("cache"))?;

        let data_size: u64 = if case.containing_submit_placements || case.large_unassigned_runs {
            320
        } else if case.straddling_modules {
            63
        } else {
            64
        };
        let chunk_count = config.data_tree_geometry().chunk_count(data_size)?;
        let filler_data_size: u64 = if case.containing_submit_placements {
            96
        } else if case.separated_submit_placements {
            256
        } else {
            224
        };
        let data_tree_root = DataTreeRoot(H256::random());
        let data_root = irys_types::data_tree::data_commitment(
            &irys_types::data_tree::Geometry::TESTING,
            data_tree_root,
            data_size,
        );
        let txid = H256::random();
        let later_txid = H256::random();
        let filler_txid = H256::random();
        eyre::ensure!(
            !case.colliding_submit_placements || case.canonical_submit_start == Some(0),
            "colliding placements require the fixture Submit ledger to start at zero"
        );
        eyre::ensure!(
            !case.separated_submit_placements || case.canonical_submit_start == Some(9),
            "separated placements require the fixture Submit ledger to start at nine"
        );
        eyre::ensure!(
            !case.containing_submit_placements || case.canonical_submit_start == Some(7),
            "containing placements require the fixture Submit ledger to start at seven"
        );

        // The local signer (derived from NodeConfig::testing()'s fixed key).
        let local_addr = config.irys_signer().address();
        // The expired proof's author: this node, or a remote address.
        let author_addr = if case.remote_author {
            IrysAddress::random()
        } else {
            local_addr
        };
        // A different address for the sibling proof.
        let sibling_addr = IrysAddress::random();

        // Build the genesis block; its hash is a valid anchor (not expired).
        let mut genesis_block = new_mock_signed_header();
        if let Some(submit_start) = case.canonical_submit_start {
            genesis_block.data_ledgers[DataLedger::Submit].total_chunks = submit_start;
            genesis_block.test_sign();
        }
        let valid_anchor = genesis_block.block_hash;
        // Two children of genesis: the canonical tip, and a fork block that is
        // in the tree but not on the canonical chain.
        let child_block = |cumulative_diff: u64| {
            let mut header = new_mock_signed_header();
            header.height = genesis_block.height + 1;
            header.previous_block_hash = genesis_block.block_hash;
            header.cumulative_diff =
                genesis_block.cumulative_diff + irys_types::U256::from(cumulative_diff);
            header.test_sign();
            header
        };
        let fork_block = child_block(1);
        let mut tip_block = child_block(2);
        if let Some(submit_start) = case.canonical_submit_start {
            if case.colliding_submit_placements
                || case.separated_submit_placements
                || case.containing_submit_placements
            {
                tip_block.data_ledgers[DataLedger::Submit].tx_ids =
                    H256List(vec![txid, filler_txid, later_txid]);
                tip_block.data_ledgers[DataLedger::Submit].total_chunks = submit_start
                    + u64::from(chunk_count) * 2
                    + filler_data_size.div_ceil(config.consensus.chunk_size);
            } else {
                tip_block.data_ledgers[DataLedger::Submit].tx_ids = H256List(vec![txid]);
                tip_block.data_ledgers[DataLedger::Submit].total_chunks =
                    submit_start + u64::from(chunk_count);
            }
        }
        if case.canonical_promotion {
            // Restore eligibility is branch-correct: the metadata height is
            // only a hint, so a promoted fixture must put the tx on the
            // canonical Publish ledger as production does.
            tip_block.data_ledgers[DataLedger::Publish].tx_ids = H256List(vec![txid]);
            tip_block.data_ledgers[DataLedger::Publish].total_chunks = u64::from(chunk_count);
        }
        if case.canonical_submit_start.is_some() || case.canonical_promotion {
            tip_block.test_sign();
        }
        let author_anchor = match case.author_anchor {
            // Unknown anchor → expired.
            AuthorProofAnchor::Unknown => H256::random(),
            AuthorProofAnchor::ForkBlock => fork_block.block_hash,
            AuthorProofAnchor::CanonicalGenesis => valid_anchor,
        };

        db.update(|wtx| -> eyre::Result<()> {
            db.update_cache_eyre(|cache_tx| {
                // CachedDataRoot with one pending (unpromoted) txid.
                let cdr = irys_database::db_cache::CachedDataRoot {
                    data_size,
                    txid_set: if case.colliding_submit_placements
                        || case.separated_submit_placements
                        || case.containing_submit_placements
                    {
                        vec![txid, later_txid]
                    } else {
                        vec![txid]
                    },
                    block_set: if case.empty_block_set {
                        vec![]
                    } else {
                        vec![valid_anchor]
                    },
                    expiry_height: None,
                    cached_at: irys_types::UnixTimestamp::now()?,
                    data_tree_root,
                };
                cache_tx.put::<CachedDataRoots>(data_root, cdr)?;

                // Unpromoted tx header (promoted_height = None by default).
                let tx_header = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
                    tx: DataTransactionHeaderV1 {
                        id: txid,
                        data_tree_root,
                        data_size,
                        ..Default::default()
                    },
                    metadata: DataTransactionMetadata::new(),
                });
                database::insert_tx_header(wtx, &tx_header)?;
                if case.colliding_submit_placements
                    || case.separated_submit_placements
                    || case.containing_submit_placements
                {
                    let filler_header =
                        DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
                            tx: DataTransactionHeaderV1 {
                                id: filler_txid,
                                data_tree_root: DataTreeRoot(H256::random()),
                                data_size: filler_data_size,
                                ..Default::default()
                            },
                            metadata: DataTransactionMetadata::new(),
                        });
                    let later_header =
                        DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
                            tx: DataTransactionHeaderV1 {
                                id: later_txid,
                                data_tree_root,
                                data_size,
                                ..Default::default()
                            },
                            metadata: DataTransactionMetadata::new(),
                        });
                    database::insert_tx_header(wtx, &filler_header)?;
                    database::insert_tx_header(wtx, &later_header)?;
                    irys_database::set_data_tx_included_height(wtx, &txid, tip_block.height)
                        .map_err(|error| eyre::eyre!("set first included height: {error:?}"))?;
                    irys_database::set_data_tx_included_height(wtx, &later_txid, tip_block.height)
                        .map_err(|error| eyre::eyre!("set later included height: {error:?}"))?;
                    irys_database::insert_block_header(wtx, &genesis_block)?;
                    irys_database::insert_block_header(wtx, &tip_block)?;
                    wtx.put::<irys_database::tables::MigratedBlockHashes>(
                        genesis_block.height,
                        genesis_block.block_hash,
                    )?;
                    wtx.put::<irys_database::tables::MigratedBlockHashes>(
                        tip_block.height,
                        tip_block.block_hash,
                    )?;
                }
                if case.promoted {
                    irys_database::set_data_tx_included_height(wtx, &txid, 1)
                        .map_err(|e| eyre::eyre!("set_data_tx_included_height: {e:?}"))?;
                    irys_database::set_data_tx_promoted_height(wtx, &txid, 2)
                        .map_err(|e| eyre::eyre!("set_data_tx_promoted_height: {e:?}"))?;
                }

                // The author's proof.
                if !case.no_expired_proof {
                    let mut author_proof = test_ingress_proof(data_tree_root, data_size);
                    author_proof.anchor = author_anchor;
                    store_test_ingress_proof(
                        cache_tx,
                        &author_proof,
                        author_addr,
                        &irys_types::data_tree::Geometry::TESTING,
                    )?;
                }

                if !case.no_sibling_proof {
                    // Sibling proof with valid anchor → not expired → survives.
                    let mut sibling_proof = test_ingress_proof(data_tree_root, data_size);
                    sibling_proof.anchor = valid_anchor;
                    store_test_ingress_proof(
                        cache_tx,
                        &sibling_proof,
                        sibling_addr,
                        &irys_types::data_tree::Geometry::TESTING,
                    )?;
                }

                // This node's compact leaves for the two chunks.
                let leaf_count: u32 = if case.missing_leaf { 1 } else { chunk_count };
                for offset in 0..leaf_count {
                    if case.large_unassigned_runs && offset == 6 {
                        continue;
                    }
                    let (byte_start, byte_end) = irys_types::expected_chunk_byte_range(
                        TxChunkOffset::from(offset),
                        data_size,
                        config.consensus.chunk_size,
                    )?;
                    let original_chunk = vec![9_u8; usize::try_from(byte_end - byte_start)?];
                    irys_database::store_ingress_data_hash(
                        cache_tx,
                        data_root,
                        local_addr,
                        TxChunkOffset::from(offset),
                        irys_types::generate_ingress_data_hash(&original_chunk, local_addr),
                    )?;
                }

                Ok(())
            })
        })??;

        let initial_count = db.view_cache_eyre(|rtx| {
            Ok(irys_database::ingress_proofs_by_commitment(rtx, data_root)?.len())
        })?;
        assert_eq!(
            initial_count,
            usize::from(!case.no_expired_proof) + usize::from(!case.no_sibling_proof),
            "proofs before pruning"
        );

        let mut block_tree = BlockTree::new(&genesis_block, config.consensus.clone());
        let mut snapshot = EpochSnapshot::default();
        if !case.unstaked {
            snapshot.commitment_state.stake_commitments.insert(
                local_addr,
                irys_domain::StakeEntry {
                    id: H256::random(),
                    commitment_status: irys_types::CommitmentStatus::Active,
                    signer: local_addr,
                    amount: irys_types::U256::from(10_000_u64),
                    reward_address: local_addr,
                },
            );
        }
        if case.expire_submit_slot_0 {
            snapshot.ledgers[DataLedger::Submit].allocate_slots(2, 0);
            // Pre-Cascade expiry: slot 0 is old enough, the last slot never expires.
            snapshot.ledgers.expire_partitions(
                1_000_000,
                irys_types::hardfork_config::ForBlock::inactive(),
                |_| 0,
                config.consensus.num_chunks_in_partition,
            );
            let slots = snapshot.ledgers.get_slots(DataLedger::Submit);
            assert!(slots[0].is_expired && !slots[1].is_expired);
        } else {
            let slot_count = if case.canonical_submit_start == Some(9)
                || case.colliding_submit_placements
                || case.separated_submit_placements
                || case.containing_submit_placements
            {
                if case.separated_submit_placements || case.containing_submit_placements {
                    3
                } else {
                    2
                }
            } else {
                1
            };
            snapshot.ledgers[DataLedger::Submit].allocate_slots(slot_count, 0);
            let slots = snapshot.ledgers.get_slots(DataLedger::Submit);
            assert!(
                !slots.is_empty() && !slots[0].is_expired,
                "keep/restore happy path uses a live Submit slot"
            );
        }
        if let Some(submit_start) = case.canonical_submit_start {
            let slot_ranges = crate::ingress_proof_coverage::touched_slot_ranges(
                submit_start,
                chunk_count,
                snapshot.partition_chunks(),
            );
            let last_slot_index = slot_ranges.last().map(|range| range.slot_index);
            for slot_range in slot_ranges {
                if Some(slot_range.slot_index) != last_slot_index
                    && (case.assign_only_last_slot || case.slot_without_assignees)
                {
                    if case.assign_only_last_slot {
                        let assignment = irys_types::partition::PartitionAssignment {
                            partition_hash: H256::random(),
                            miner_address: IrysAddress::random(),
                            ledger_id: Some(DataLedger::Submit.into()),
                            slot_index: Some(usize::try_from(slot_range.slot_index)?),
                        };
                        snapshot
                            .partition_assignments
                            .data_partitions
                            .insert(assignment.partition_hash, assignment);
                    }
                    continue;
                }
                let assignment = irys_types::partition::PartitionAssignment {
                    partition_hash: H256::random(),
                    miner_address: local_addr,
                    ledger_id: Some(DataLedger::Submit.into()),
                    slot_index: Some(usize::try_from(slot_range.slot_index)?),
                };
                snapshot
                    .partition_assignments
                    .data_partitions
                    .insert(assignment.partition_hash, assignment);
            }
            if case.colliding_submit_placements {
                let assignment = irys_types::partition::PartitionAssignment {
                    partition_hash: H256::random(),
                    miner_address: IrysAddress::random(),
                    ledger_id: Some(DataLedger::Submit.into()),
                    slot_index: Some(1),
                };
                snapshot
                    .partition_assignments
                    .data_partitions
                    .insert(assignment.partition_hash, assignment);
            }
            if case.separated_submit_placements {
                let assignment = irys_types::partition::PartitionAssignment {
                    partition_hash: H256::random(),
                    miner_address: IrysAddress::random(),
                    ledger_id: Some(DataLedger::Submit.into()),
                    slot_index: Some(2),
                };
                snapshot
                    .partition_assignments
                    .data_partitions
                    .insert(assignment.partition_hash, assignment);
            }
            if case.containing_submit_placements {
                let assignment = irys_types::partition::PartitionAssignment {
                    partition_hash: H256::random(),
                    miner_address: local_addr,
                    ledger_id: Some(DataLedger::Submit.into()),
                    slot_index: Some(2),
                };
                snapshot
                    .partition_assignments
                    .data_partitions
                    .insert(assignment.partition_hash, assignment);
            }
        }
        let snapshot = Arc::new(snapshot);
        block_tree
            .blocks
            .get_mut(&genesis_block.block_hash)
            .expect("genesis entry")
            .epoch_snapshot = Arc::clone(&snapshot);
        for (child, chain_state) in [
            (
                &fork_block,
                irys_domain::ChainState::Validated(irys_domain::BlockState::ValidBlock),
            ),
            (&tip_block, irys_domain::ChainState::Onchain),
        ] {
            let sealed = Arc::new(irys_types::SealedBlock::new_unchecked(
                Arc::new(child.clone()),
                irys_types::BlockTransactions::default(),
            ));
            block_tree.add_common(
                child.block_hash,
                &sealed,
                Arc::new(irys_domain::CommitmentSnapshot::default()),
                Arc::clone(&snapshot),
                irys_domain::dummy_ema_snapshot(),
                chain_state,
            )?;
        }
        block_tree.mark_tip(&tip_block.block_hash)?;
        let block_tree_guard =
            irys_domain::BlockTreeReadGuard::new(Arc::new(RwLock::new(block_tree)));
        let block_index = BlockIndex::new_for_testing(db.clone());
        let block_index_guard =
            irys_domain::block_index_guard::BlockIndexReadGuard::new(block_index);

        let sm_dir = irys_testing_utils::utils::TempDirBuilder::new().build();
        let storage_modules_guard = if case.straddling_modules {
            storage_modules_guard_with_straddling_durable(
                sm_dir.path().to_path_buf(),
                data_root,
                data_tree_root,
                data_size,
                local_addr,
            )?
        } else {
            match case.module {
                Some(copy) => storage_modules_guard_with_durable_on(
                    sm_dir.path().to_path_buf(),
                    data_root,
                    copy.placement_size,
                    copy.offsets,
                    copy.ledger,
                )?,
                None => test_storage_modules_guard(),
            }
        };

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let service_task = InnerCacheTask {
            db: db.clone(),
            block_tree_guard,
            block_index_guard,
            config,
            gossip_broadcast: tokio::sync::mpsc::unbounded_channel().0,
            ingress_proof_generation_state: IngressProofGenerationState::default(),
            cache_sender: tx,
            storage_modules_guard,
            replica_custody: ReplicaCustody::all_replicated(),
            #[cfg(test)]
            prune_recheck_pause: Arc::new(PruneRecheckPause::new()),
        };

        Ok(ProofFixture {
            task: service_task,
            db,
            data_root,
            data_tree_root,
            author_addr,
            author_anchor,
            sibling_addr,
            tip_hash: tip_block.block_hash,
            _db_dir: _temp_dir,
            _sm_dir: sm_dir,
        })
    }

    /// `prune_ingress_proofs` must handle ≥2 expired signers for the same data_root in
    /// one pass: both their rows must be deleted while the surviving signer's row is kept.
    ///
    /// Setup — three distinct remote signers for one `data_root`:
    /// - `addr_a`: valid anchor (genesis block hash) → NOT expired → must survive
    /// - `addr_b`: invalid anchor (random unknown hash) → expired → must be deleted
    /// - `addr_c`: invalid anchor (different random hash) → expired → must be deleted
    ///
    /// After one pass of `prune_ingress_proofs`:
    /// - addr_b and addr_c proofs are gone
    /// - addr_a proof is still present
    #[tokio::test]
    async fn prune_ingress_proofs_deletes_two_expired_signers_preserves_one() -> eyre::Result<()> {
        let node_config = NodeConfig::testing();
        let config = Config::new_with_random_peer_id(node_config);
        let _temp_dir = irys_testing_utils::utils::TempDirBuilder::new().build();
        let db = DatabaseProvider::for_testing(_temp_dir.path(), &_temp_dir.path().join("cache"))?;

        // Shared data_root for all three proofs.
        let data_tree_root = DataTreeRoot(H256::random());
        let data_root = irys_types::data_tree::data_commitment(
            &irys_types::data_tree::Geometry::TESTING,
            data_tree_root,
            64,
        );
        // A txid present in the CDR's txid_set; promoted_height = None → any_unpromoted = true.
        let txid = H256::random();

        // Three distinct remote signer addresses (none is the local node's address).
        let addr_a = IrysAddress::random();
        let addr_b = IrysAddress::random();
        let addr_c = IrysAddress::random();

        // Genesis block provides the valid anchor.
        let genesis_block = new_mock_signed_header();
        let valid_anchor = genesis_block.block_hash;
        // Two distinct unknown hashes → both proofs expired.
        let expired_anchor_b = H256::random();
        let expired_anchor_c = H256::random();

        db.update(|wtx| -> eyre::Result<()> {
            db.update_cache_eyre(|cache_tx| {
                // CDR with one pending (unpromoted) txid.
                let cdr = CachedDataRoot {
                    data_size: 64,
                    txid_set: vec![txid],
                    block_set: vec![],
                    expiry_height: None,
                    cached_at: irys_types::UnixTimestamp::now()?,
                    data_tree_root,
                };
                cache_tx.put::<CachedDataRoots>(data_root, cdr)?;

                // Unpromoted tx header (promoted_height = None by default).
                let tx_header = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
                    tx: DataTransactionHeaderV1 {
                        id: txid,
                        data_tree_root,
                        data_size: 64,
                        ..Default::default()
                    },
                    metadata: DataTransactionMetadata::new(),
                });
                database::insert_tx_header(wtx, &tx_header)?;

                let make_proof = |anchor: H256| {
                    let mut p = test_ingress_proof(data_tree_root, 64);
                    p.anchor = anchor;
                    p
                };

                // addr_a: valid anchor → not expired → survives.
                store_test_ingress_proof(
                    cache_tx,
                    &make_proof(valid_anchor),
                    addr_a,
                    &irys_types::data_tree::Geometry::TESTING,
                )?;
                // addr_b and addr_c: expired anchors → will be pruned.
                store_test_ingress_proof(
                    cache_tx,
                    &make_proof(expired_anchor_b),
                    addr_b,
                    &irys_types::data_tree::Geometry::TESTING,
                )?;
                store_test_ingress_proof(
                    cache_tx,
                    &make_proof(expired_anchor_c),
                    addr_c,
                    &irys_types::data_tree::Geometry::TESTING,
                )?;

                Ok(())
            })
        })??;

        // Sanity: three proofs inserted.
        let initial_count = db.view_cache_eyre(|rtx| {
            Ok(irys_database::ingress_proofs_by_commitment(rtx, data_root)?.len())
        })?;
        assert_eq!(initial_count, 3, "expected 3 proofs before pruning");

        let block_tree = BlockTree::new(&genesis_block, config.consensus.clone());
        let block_tree_guard =
            irys_domain::BlockTreeReadGuard::new(Arc::new(RwLock::new(block_tree)));
        let block_index = BlockIndex::new_for_testing(db.clone());
        let block_index_guard =
            irys_domain::block_index_guard::BlockIndexReadGuard::new(block_index);

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let service_task = InnerCacheTask {
            db: db.clone(),
            block_tree_guard,
            block_index_guard,
            config,
            gossip_broadcast: tokio::sync::mpsc::unbounded_channel().0,
            ingress_proof_generation_state: IngressProofGenerationState::default(),
            cache_sender: tx,
            storage_modules_guard: test_storage_modules_guard(),
            replica_custody: ReplicaCustody::all_replicated(),
            #[cfg(test)]
            prune_recheck_pause: Arc::new(PruneRecheckPause::new()),
        };

        service_task.prune_ingress_proofs()?;

        db.view_cache(|rtx| -> eyre::Result<()> {
            // Exactly one proof must remain — addr_a's.
            let remaining = irys_database::ingress_proofs_by_commitment(rtx, data_root)?;
            assert_eq!(
                remaining.len(),
                1,
                "only addr_a's proof should survive; got {}",
                remaining.len()
            );
            assert_eq!(
                remaining[0].1.address, addr_a,
                "surviving proof must belong to addr_a"
            );

            // Per-key checks using ingress_proofs_by_commitment_signer.
            assert!(
                !irys_database::ingress_proofs_by_commitment_signer(rtx, data_root, addr_a)?
                    .is_empty(),
                "addr_a proof must survive"
            );
            assert!(
                irys_database::ingress_proofs_by_commitment_signer(rtx, data_root, addr_b)?
                    .is_empty(),
                "addr_b expired proof must be deleted"
            );
            assert!(
                irys_database::ingress_proofs_by_commitment_signer(rtx, data_root, addr_c)?
                    .is_empty(),
                "addr_c expired proof must be deleted"
            );
            Ok(())
        })??;

        Ok(())
    }

    /// With an empty Submit ledger the epoch prune height comes from the canonical tip. A
    /// term-ledger root included above the migrated tip has no `block_set` yet, so only the
    /// cap at the migrated tip keeps it.
    #[test]
    fn epoch_prune_keeps_unmigrated_root_above_migrated_tip() -> eyre::Result<()> {
        use irys_domain::{ChainState, CommitmentSnapshot, EpochSnapshot, dummy_ema_snapshot};
        use irys_types::{BlockIndexItem, BlockTransactions, LedgerIndexItem, SealedBlock};

        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let temp_dir = irys_testing_utils::utils::TempDirBuilder::new().build();
        let db = DatabaseProvider::for_testing(temp_dir.path(), &temp_dir.path().join("cache"))?;

        // Canonical chain 0..=4, all ledgers empty; heights 0..=1 are migrated.
        let migrated_tip = 1;
        let canonical_tip = 4;
        let block_index = BlockIndex::new_for_testing(db.clone());
        let mut block_tree: Option<BlockTree> = None;
        let mut parent_hash = H256::zero();
        for height in 0..=canonical_tip {
            let mut header = new_mock_signed_header();
            header.height = height;
            header.previous_block_hash = parent_hash;
            header.cumulative_diff = height.into();
            for ledger in header.data_ledgers.iter_mut() {
                ledger.total_chunks = 0;
            }
            header.test_sign();
            parent_hash = header.block_hash;
            if height <= migrated_tip {
                let ledgers = header
                    .data_ledgers
                    .iter()
                    .map(|ledger| LedgerIndexItem {
                        total_chunks: 0,
                        tx_root: ledger.tx_root,
                        ledger: DataLedger::try_from(ledger.ledger_id).expect("known ledger"),
                    })
                    .collect::<Vec<_>>();
                let item = BlockIndexItem {
                    block_hash: header.block_hash,
                    num_ledgers: ledgers.len() as u8,
                    ledgers,
                };
                block_index.push_item(&item, height)?;
            }
            let Some(tree) = block_tree.as_mut() else {
                block_tree = Some(BlockTree::new(&header, config.consensus.clone()));
                continue;
            };
            let sealed = Arc::new(SealedBlock::new_unchecked(
                Arc::new(header.clone()),
                BlockTransactions::default(),
            ));
            tree.add_common(
                header.block_hash,
                &sealed,
                Arc::new(CommitmentSnapshot::default()),
                Arc::new(EpochSnapshot::default()),
                dummy_ema_snapshot(),
                ChainState::Onchain,
            )?;
            tree.mark_tip(&header.block_hash)?;
        }

        // `kept`: tx included at height 2, above the migrated tip; expiry 2 is below the
        // uncapped prune height (canonical tip - 1). `evicted`: expiry below the migrated tip.
        let kept = DataCommitment(H256::random());
        let evicted = DataCommitment(H256::random());
        db.update_cache(|wtx| -> eyre::Result<()> {
            for (data_commitment, expiry_height) in [(kept, 2), (evicted, 0)] {
                let cdr = CachedDataRoot {
                    data_size: 64,
                    txid_set: vec![H256::random()],
                    block_set: vec![],
                    expiry_height: Some(expiry_height),
                    cached_at: irys_types::UnixTimestamp::now()?,
                    data_tree_root: Default::default(),
                };
                wtx.put::<CachedDataRoots>(data_commitment, cdr)?;
            }
            Ok(())
        })??;

        let task = InnerCacheTask {
            db: db.clone(),
            block_tree_guard: irys_domain::BlockTreeReadGuard::new(Arc::new(RwLock::new(
                block_tree.expect("genesis"),
            ))),
            block_index_guard: irys_domain::block_index_guard::BlockIndexReadGuard::new(
                block_index,
            ),
            config,
            gossip_broadcast: tokio::sync::mpsc::unbounded_channel().0,
            ingress_proof_generation_state: IngressProofGenerationState::default(),
            cache_sender: tokio::sync::mpsc::unbounded_channel().0,
            storage_modules_guard: test_storage_modules_guard(),
            replica_custody: ReplicaCustody::all_replicated(),
            prune_recheck_pause: Arc::new(PruneRecheckPause::new()),
        };
        task.on_epoch_processed(Arc::new(EpochSnapshot::default()))?;

        db.view_cache_eyre(|tx| {
            assert!(
                tx.get::<CachedDataRoots>(kept)?.is_some(),
                "a root included above the migrated tip must stay until migration"
            );
            assert!(
                tx.get::<CachedDataRoots>(evicted)?.is_none(),
                "a root expired below the migrated tip is pruned"
            );
            Ok(())
        })?;
        Ok(())
    }

    // Builds an `InnerCacheTask` whose canonical block-tree window carries
    // `submit_tx_ids` in the Submit ledger of a canonical block, so those txids
    // appear in the tree snapshot the scrub reads. The scrub reads only
    // headers, so the child is sealed with `new_unchecked` and an empty body
    // (as in the `tx_inclusion` test tree builder) rather than fabricating
    // signed matching txs. With no ids, the window is just an empty genesis.
    // Returns the task so tests can drive the scrub directly.
    fn task_with_canonical_submit_txids(
        db: &DatabaseProvider,
        config: Config,
        submit_tx_ids: Vec<H256>,
    ) -> InnerCacheTask {
        use irys_domain::{ChainState, CommitmentSnapshot, EpochSnapshot, dummy_ema_snapshot};
        use irys_types::{BlockTransactions, SealedBlock};

        let mut genesis_block = new_mock_signed_header();
        genesis_block.height = 0;
        genesis_block.cumulative_diff = 0.into();
        genesis_block.test_sign();
        let mut block_tree = BlockTree::new(&genesis_block, config.consensus.clone());

        if !submit_tx_ids.is_empty() {
            let mut child = new_mock_signed_header();
            child.height = 1;
            child.previous_block_hash = genesis_block.block_hash;
            // Above genesis' 0, so `mark_tip` accepts the child.
            child.cumulative_diff = 1.into();
            // new_mock_header's data_ledgers layout is not guaranteed; target
            // the Submit ledger by id rather than assuming the index.
            let submit = child
                .data_ledgers
                .iter_mut()
                .find(|l| l.ledger_id == DataLedger::Submit as u32)
                .expect("mock header must carry a Submit ledger");
            submit.tx_ids = H256List(submit_tx_ids);
            child.test_sign();

            let sealed = Arc::new(SealedBlock::new_unchecked(
                Arc::new(child.clone()),
                BlockTransactions::default(),
            ));
            block_tree
                .add_common(
                    child.block_hash,
                    &sealed,
                    Arc::new(CommitmentSnapshot::default()),
                    Arc::new(EpochSnapshot::default()),
                    dummy_ema_snapshot(),
                    ChainState::Onchain,
                )
                .expect("add canonical child");
            block_tree
                .mark_tip(&child.block_hash)
                .expect("mark canonical child as tip");
        }

        let block_tree_guard =
            irys_domain::BlockTreeReadGuard::new(Arc::new(RwLock::new(block_tree)));
        let block_index = BlockIndex::new_for_testing(db.clone());
        let block_index_guard =
            irys_domain::block_index_guard::BlockIndexReadGuard::new(block_index);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        InnerCacheTask {
            db: db.clone(),
            block_tree_guard,
            block_index_guard,
            config,
            gossip_broadcast: tokio::sync::mpsc::unbounded_channel().0,
            ingress_proof_generation_state: IngressProofGenerationState::default(),
            cache_sender: tx,
            storage_modules_guard: test_storage_modules_guard(),
            replica_custody: ReplicaCustody::all_replicated(),
            #[cfg(test)]
            prune_recheck_pause: Arc::new(PruneRecheckPause::new()),
        }
    }

    /// Shared scaffold for the txid-scrub tests: a fresh test DB seeded with
    /// one `CachedDataRoot` carrying `txids` (and no metadata rows). The
    /// `TempDir` guard is part of the return — dropping it deletes the
    /// directory under the open environment.
    fn seed_cdr(
        txids: Vec<H256>,
    ) -> eyre::Result<(
        irys_testing_utils::tempfile::TempDir,
        DatabaseProvider,
        Config,
        DataCommitment,
    )> {
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let temp_dir = irys_testing_utils::utils::TempDirBuilder::new().build();
        let db = DatabaseProvider::for_testing(temp_dir.path(), &temp_dir.path().join("cache"))?;

        let data_root = DataCommitment(H256::random());
        let cdr = CachedDataRoot {
            data_size: 64,
            txid_set: txids,
            block_set: vec![],
            expiry_height: Some(100),
            cached_at: irys_types::UnixTimestamp::now()?,
            data_tree_root: Default::default(),
        };
        db.update_cache(|wtx| -> eyre::Result<()> {
            wtx.put::<CachedDataRoots>(data_root, cdr)?;
            Ok(())
        })??;
        Ok((temp_dir, db, config, data_root))
    }

    /// TOCTOU pin for the prune write phases: the shared predicate helpers must veto a delete
    /// when state changed between the RO scan and the gated write — a local proof landing, or
    /// the horizon reopening — because both phases re-evaluate exactly these helpers.
    #[tokio::test]
    async fn prune_recheck_predicate_vetoes_stale_candidates() -> eyre::Result<()> {
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let local_addr = config.irys_signer().address();
        let temp_dir = irys_testing_utils::utils::TempDirBuilder::new().build();
        let db = DatabaseProvider::for_testing(temp_dir.path(), &temp_dir.path().join("cache"))?;

        let data_tree_root = DataTreeRoot::default();
        let data_root = irys_types::data_tree::data_commitment(
            &irys_types::data_tree::Geometry::TESTING,
            data_tree_root,
            64,
        );
        let cdr = CachedDataRoot {
            data_size: 64,
            txid_set: vec![],
            block_set: vec![],
            expiry_height: Some(1),
            cached_at: irys_types::UnixTimestamp::now()?,
            data_tree_root,
        };
        db.update_cache(|wtx| -> eyre::Result<()> {
            wtx.put::<CachedDataRoots>(data_root, cdr)?;
            Ok(())
        })??;

        // Scan-time view: past its horizon, no local proof → evictable.
        db.view_cache_eyre(|tx| {
            let cached = tx.get::<CachedDataRoots>(data_root)?.expect("cdr");
            let consensus_tx = db.tx()?;
            let state = InnerCacheTask::cdr_eviction_state(&consensus_tx, &cached, 100)?;
            assert!(state.evictable, "expired unprotected CDR is evictable");
            assert!(!InnerCacheTask::has_local_ingress_proof(
                tx.inner(),
                data_root,
                local_addr
            )?);
            Ok(())
        })?;

        // A local proof lands after the scan; the write-phase re-check must veto.
        db.update_cache(|wtx| -> eyre::Result<()> {
            let proof = test_ingress_proof(data_tree_root, 64);
            store_test_ingress_proof(
                wtx,
                &proof,
                local_addr,
                &irys_types::data_tree::Geometry::TESTING,
            )?;
            Ok(())
        })??;
        db.view_cache_eyre(|tx| {
            assert!(InnerCacheTask::has_local_ingress_proof(
                tx.inner(),
                data_root,
                local_addr
            )?);
            Ok(())
        })?;

        // The horizon can also reopen (root re-cached with a future expiry): re-evaluated
        // under the write txn, the predicate stops the delete.
        db.update_cache(|wtx| -> eyre::Result<()> {
            let mut cached = wtx.get::<CachedDataRoots>(data_root)?.expect("cdr");
            cached.expiry_height = Some(1_000);
            wtx.put::<CachedDataRoots>(data_root, cached)?;
            Ok(())
        })??;
        db.view_cache_eyre(|tx| {
            let cached = tx.get::<CachedDataRoots>(data_root)?.expect("cdr");
            let consensus_tx = db.tx()?;
            let state = InnerCacheTask::cdr_eviction_state(&consensus_tx, &cached, 100)?;
            assert!(!state.evictable, "revived expiry must veto eviction");
            Ok(())
        })?;
        Ok(())
    }

    #[tokio::test]
    async fn unmigrated_confirmed_cdr_is_not_evicted_on_expiry_height() -> eyre::Result<()> {
        let temp_dir = irys_testing_utils::utils::TempDirBuilder::new().build();
        let db = DatabaseProvider::for_testing(temp_dir.path(), &temp_dir.path().join("cache"))?;

        let data_root = DataCommitment(H256::random());
        let cdr = CachedDataRoot {
            data_size: 64,
            txid_set: vec![H256::random()],
            block_set: vec![H256::random()],
            expiry_height: Some(1),
            cached_at: irys_types::UnixTimestamp::now()?,
            data_tree_root: Default::default(),
        };
        db.update_cache(|wtx| -> eyre::Result<()> {
            wtx.put::<CachedDataRoots>(data_root, cdr)?;
            Ok(())
        })??;

        db.view_cache_eyre(|tx| {
            let cached = tx.get::<CachedDataRoots>(data_root)?.expect("cdr");
            let consensus_tx = db.tx()?;
            let state = InnerCacheTask::cdr_eviction_state(&consensus_tx, &cached, 100)?;
            assert!(
                !state.evictable,
                "confirmed-but-unmigrated CDR must not evict on expiry_height"
            );
            Ok(())
        })?;
        Ok(())
    }

    // T1 (regression pin): a tx re-confirmed in a canonical-but-unmigrated
    // block (present in the tree's Submit ledger, NO metadata row) must NOT be
    // scrubbed from txid_set. Before the tree-snapshot recheck, the scrub only
    // consulted the migration-time metadata row and would wrongly drop it.
    #[tokio::test]
    async fn keeps_txid_confirmed_in_canonical_tree_without_metadata() -> eyre::Result<()> {
        // CDR whose txid_set carries tx_a; no metadata row is written for it.
        let tx_a = H256::random();
        let (_temp_dir, db, config, data_root) = seed_cdr(vec![tx_a])?;

        // tx_a lives in a canonical tree block's Submit ledger.
        let task = task_with_canonical_submit_txids(&db, config, vec![tx_a]);

        // Queue tx_a for removal; the tree snapshot must keep it.
        let mut by_data_root: HashMap<DataCommitment, Vec<H256>> = HashMap::new();
        by_data_root.insert(data_root, vec![tx_a]);
        task.prune_txids_from_cached_data_roots(&by_data_root)?;

        db.view_cache(|rtx| -> eyre::Result<()> {
            let cached = rtx
                .get::<CachedDataRoots>(data_root)?
                .expect("CDR must still exist");
            eyre::ensure!(
                cached.txid_set.contains(&tx_a),
                "tx re-confirmed in the canonical (unmigrated) tree must be kept in txid_set"
            );
            Ok(())
        })??;

        Ok(())
    }

    // T2 (still removes stale): a tx in neither the canonical tree window nor
    // the metadata table is genuinely stale and must be scrubbed.
    #[tokio::test]
    async fn removes_txid_absent_from_tree_and_metadata() -> eyre::Result<()> {
        let tx_b = H256::random();
        let (_temp_dir, db, config, data_root) = seed_cdr(vec![tx_b])?;

        // The canonical window carries only an unrelated txid, so tx_b is absent.
        let task = task_with_canonical_submit_txids(&db, config, vec![H256::random()]);

        let mut by_data_root: HashMap<DataCommitment, Vec<H256>> = HashMap::new();
        by_data_root.insert(data_root, vec![tx_b]);
        task.prune_txids_from_cached_data_roots(&by_data_root)?;

        db.view_cache(|rtx| -> eyre::Result<()> {
            let cached = rtx
                .get::<CachedDataRoots>(data_root)?
                .expect("CDR must still exist");
            eyre::ensure!(
                !cached.txid_set.contains(&tx_b),
                "stale tx (not in tree, not migrated) must be scrubbed from txid_set"
            );
            Ok(())
        })??;

        Ok(())
    }

    // T3 (migrated still kept): a tx with a metadata row (migration state) and
    // absent from the tree window must be kept — the pre-existing recheck arm.
    #[tokio::test]
    async fn keeps_migrated_txid_with_metadata_row() -> eyre::Result<()> {
        let tx_c = H256::random();
        let (_temp_dir, db, config, data_root) = seed_cdr(vec![tx_c])?;
        // Migration-time metadata row for tx_c.
        db.update(|wtx| -> eyre::Result<()> {
            irys_database::set_data_tx_included_height(wtx, &tx_c, 5)
                .map_err(|e| eyre::eyre!("set_data_tx_included_height: {:?}", e))?;
            Ok(())
        })??;

        // The canonical window does NOT carry tx_c; only the metadata row keeps it.
        let task = task_with_canonical_submit_txids(&db, config, vec![]);

        let mut by_data_root: HashMap<DataCommitment, Vec<H256>> = HashMap::new();
        by_data_root.insert(data_root, vec![tx_c]);
        task.prune_txids_from_cached_data_roots(&by_data_root)?;

        db.view_cache(|rtx| -> eyre::Result<()> {
            let cached = rtx
                .get::<CachedDataRoots>(data_root)?
                .expect("CDR must still exist");
            eyre::ensure!(
                cached.txid_set.contains(&tx_c),
                "migrated tx (metadata row present) must be kept in txid_set"
            );
            Ok(())
        })??;

        Ok(())
    }

    // T4: tx confirmed while scrub waits on MDBX writer lock must be kept.
    #[test]
    fn spares_txid_confirmed_during_writer_lock_wait() -> eyre::Result<()> {
        use irys_domain::{ChainState, CommitmentSnapshot, EpochSnapshot, dummy_ema_snapshot};
        use irys_types::{BlockTransactions, SealedBlock};

        // CDR whose txid_set carries tx_x; no metadata row is written for it.
        let tx_x = H256::random();
        let (_temp_dir, db, config, data_root) = seed_cdr(vec![tx_x])?;

        // Empty canonical window: tx_x is NOT confirmed when the scrub is queued.
        let task = task_with_canonical_submit_txids(&db, config, vec![]);

        // Genesis hash, so the confirmation block chains onto it below.
        let genesis_hash = {
            let tree = task.block_tree_guard.read();
            tree.get_canonical_chain()
                .0
                .last()
                .expect("canonical chain carries at least genesis")
                .block_hash()
        };

        // Hold the cache writer gate + MDBX RW tx so the scrub parks inside
        // `update_cache_eyre` (on the gate, then the env lock) before it can read the tree.
        // Locals drop in reverse order: MDBX first, then the gate.
        let gate = irys_database::db::lock_writer_gate(db.cache(), "test.spares_txid_blocker");
        let blocker = db.cache().tx_mut()?;

        // Queue tx_x for removal and run the scrub on another thread; with the
        // fix it parks on the writer path this thread holds, ahead of the tree read.
        let task_thread = task.clone();
        let by: HashMap<DataCommitment, Vec<H256>> = HashMap::from([(data_root, vec![tx_x])]);
        let handle =
            std::thread::spawn(move || task_thread.prune_txids_from_cached_data_roots(&by));

        // The confirmation lands during the writer-lock wait: a canonical child
        // carrying tx_x in its Submit ledger (mirrors task_with_canonical_submit_txids).
        {
            let mut tree = task.block_tree_guard.write();
            let mut child = new_mock_signed_header();
            child.height = 1;
            child.previous_block_hash = genesis_hash;
            // Above genesis' 0, so `mark_tip` accepts the child.
            child.cumulative_diff = 1.into();
            // new_mock_header's data_ledgers layout is not guaranteed; target
            // the Submit ledger by id rather than assuming the index.
            let submit = child
                .data_ledgers
                .iter_mut()
                .find(|l| l.ledger_id == DataLedger::Submit as u32)
                .expect("mock header must carry a Submit ledger");
            submit.tx_ids = H256List(vec![tx_x]);
            child.test_sign();

            let sealed = Arc::new(SealedBlock::new_unchecked(
                Arc::new(child.clone()),
                BlockTransactions::default(),
            ));
            tree.add_common(
                child.block_hash,
                &sealed,
                Arc::new(CommitmentSnapshot::default()),
                Arc::new(EpochSnapshot::default()),
                dummy_ema_snapshot(),
                ChainState::Onchain,
            )
            .expect("add canonical child");
            tree.mark_tip(&child.block_hash)
                .expect("mark canonical child as tip");
        }

        // Release MDBX then the gate; the scrub proceeds and reads the tree (now
        // carrying tx_x) inside its own write txn.
        drop(blocker);
        drop(gate);

        handle.join().expect("prune thread panicked")?;

        db.view_cache(|rtx| -> eyre::Result<()> {
            let cached = rtx
                .get::<CachedDataRoots>(data_root)?
                .expect("CDR must still exist");
            eyre::ensure!(
                cached.txid_set.contains(&tx_x),
                "tx (re-)confirmed during the writer-lock wait must be kept in txid_set"
            );
            Ok(())
        })??;

        Ok(())
    }

    // T5: try_read defers while the tree write lock is held (no lock-order inversion).
    #[tokio::test]
    async fn defers_scrub_attempt_while_tree_lock_is_write_held() -> eyre::Result<()> {
        // Stale by construction: not in the tree window, no metadata row — an
        // uncontended scrub WOULD remove it.
        let tx_y = H256::random();
        let (_temp_dir, db, config, data_root) = seed_cdr(vec![tx_y])?;

        let task = task_with_canonical_submit_txids(&db, config, vec![]);
        let mut by_data_root: HashMap<DataCommitment, Vec<H256>> = HashMap::new();
        by_data_root.insert(data_root, vec![tx_y]);

        // Attempt 1: tree write-held → Deferred, tx_y untouched.
        {
            let _tree_write = task.block_tree_guard.write();
            assert_eq!(
                task.try_prune_txids_once(&by_data_root)?,
                TxidScrubAttempt::Deferred,
                "a write-held tree lock must defer the attempt, not block or scrub"
            );
        }
        db.view_cache(|rtx| -> eyre::Result<()> {
            let cached = rtx
                .get::<CachedDataRoots>(data_root)?
                .expect("CDR must still exist");
            eyre::ensure!(
                cached.txid_set.contains(&tx_y),
                "a deferred attempt must not drop entries"
            );
            Ok(())
        })??;

        // Attempt 2: uncontended → Done, the stale entry is scrubbed as normal.
        assert_eq!(
            task.try_prune_txids_once(&by_data_root)?,
            TxidScrubAttempt::Done
        );
        db.view_cache(|rtx| -> eyre::Result<()> {
            let cached = rtx
                .get::<CachedDataRoots>(data_root)?
                .expect("CDR must still exist");
            eyre::ensure!(
                !cached.txid_set.contains(&tx_y),
                "the next uncontended attempt must scrub the stale entry"
            );
            Ok(())
        })??;

        Ok(())
    }

    // T6: retrying wrapper completes a deferred one-shot batch once the tree frees.
    #[test]
    fn retries_deferred_scrub_until_tree_lock_frees() -> eyre::Result<()> {
        let tx_z = H256::random();
        let (_temp_dir, db, config, data_root) = seed_cdr(vec![tx_z])?;

        let task = task_with_canonical_submit_txids(&db, config, vec![]);
        let by: HashMap<DataCommitment, Vec<H256>> = HashMap::from([(data_root, vec![tx_z])]);

        let tree_write = task.block_tree_guard.write();
        let task_thread = task.clone();
        let handle =
            std::thread::spawn(move || task_thread.prune_txids_from_cached_data_roots(&by));
        // Let the worker reach (and spin on) the deferred attempt, then free
        // the lock; the loop's next attempt must land the scrub.
        std::thread::sleep(std::time::Duration::from_millis(120));
        drop(tree_write);
        handle.join().expect("scrub thread panicked")?;

        db.view_cache(|rtx| -> eyre::Result<()> {
            let cached = rtx
                .get::<CachedDataRoots>(data_root)?
                .expect("CDR must still exist");
            eyre::ensure!(
                !cached.txid_set.contains(&tx_z),
                "the retry loop must complete the deferred batch once the tree lock frees"
            );
            Ok(())
        })??;

        Ok(())
    }
}
