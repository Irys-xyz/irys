use crate::block_reward::block_emission;
use crate::packing_service::{PackingRequest, PackingSender};
use eyre::{OptionExt as _, ensure};
use irys_database::DatabaseProvider;
use irys_database::{
    append_block_stream_event, block_header_by_hash, clear_orphaned_block_tx_state,
    db::{DatabaseProviderCacheExt as _, IrysDatabaseExt as _},
    delete_block_index_range, insert_commitment_tx, insert_tx_header, prune_block_stream_below,
    tx_header_by_txid,
    tx_root_leaves::insert_tx_root_leaves,
};
use irys_domain::{
    BlockIndex, BlockTree, StorageModule, StorageModulesReadGuard, SupplyState,
    block_index_guard::BlockIndexReadGuard,
    forkchoice_markers::{finalized_height, stored_finalized_height},
};
use irys_reward_curve::HalvingCurve;
use irys_types::block_stream::{BlockEvent, BlockRef, StreamEvent, StreamFrame};
use irys_types::data_tree::Geometry;
use irys_types::{
    DataCommitment, DataLedger, DataTransactionHeader, DataTransactionLedger, H256,
    IrysBlockHeader, LedgerChunkOffset, LedgerChunkRange, SealedBlock, SendTraced as _,
    SystemLedger, Traced, U256,
};
use lru::LruCache;
use nodit::interval::ii;
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, PoisonError, RwLock,
        atomic::{AtomicU64, Ordering},
    },
};
use tokio::sync::mpsc::UnboundedSender;
use tracing::{debug, info, warn};

/// Optional reorg payload so `persist_metadata` can append a durable `reorged` stream frame
/// inside the same consensus RW txn as confirmation metadata.
#[derive(Debug)]
pub struct StreamReorgAppend {
    pub fork_parent: Arc<IrysBlockHeader>,
    pub old_fork: Arc<Vec<Arc<SealedBlock>>>,
    pub new_fork: Arc<Vec<Arc<SealedBlock>>>,
}

/// Stream-emission mode for [`BlockMigrationService::persist_metadata`].
/// Single parameter so invalid pairings (e.g. disabled + reorg payload) are unrepresentable.
#[derive(Debug, Clone, Copy)]
pub enum StreamEmission<'a> {
    /// Do not append durable stream frames.
    Disabled,
    /// Append one `observed` frame per confirmed block.
    Observed,
    /// Append one `reorged` frame; observed for the new fork is omitted.
    Reorged(&'a StreamReorgAppend),
}

/// Restart de-duplication for durable stream appends, seeded from the log tail
/// at construction. The producer's in-memory caches cannot guard these appends
/// — they happen upstream, inside consensus txns — so the writer holds its own:
/// a block re-confirmed after a restart (confirmed-but-unmigrated blocks are
/// absent from the restored tree and re-enter via gossip) must not append a
/// second `observed` frame, and a re-migration must not append a second
/// `finalized` unless a reorg rolled the block back in between.
///
/// Callers that check then append must hold this mutex across check, the
/// appending RW txn, and post-commit recording so concurrent writers cannot
/// both miss and both append.
struct StreamDedup {
    emitted: LruCache<H256, ()>,
    finalized: LruCache<H256, ()>,
}

impl std::fmt::Debug for StreamDedup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamDedup")
            .field("emitted", &self.emitted.len())
            .field("finalized", &self.finalized.len())
            .finish()
    }
}

/// Block migration orchestration and DB persistence, called inline by `BlockTreeServiceInner`.
#[derive(Debug)]
pub struct BlockMigrationService {
    db: DatabaseProvider,
    stream_dedup: Mutex<StreamDedup>,
    /// Counts durable stream frames appended by this service since the last
    /// in-txn prune. Writers prune so a halted producer cannot leave the log
    /// growing without bound (`RETENTION_EVENTS` still enforced).
    stream_appends_since_prune: AtomicU64,
    block_index_guard: BlockIndexReadGuard,
    supply_state: Option<Arc<SupplyState>>,
    /// Supply state counts each block's full reward-curve amount as emitted,
    /// including the part that goes to the treasury.
    reward_curve: Arc<HalvingCurve>,
    block_time_secs: u64,
    chunk_size: u64,
    /// Derives each tx's `data_commitment`, the key of its cache row and
    /// storage-module placements.
    data_tree_geometry: Geometry,
    /// Epoch length, used to identify non-genesis epoch blocks: those APPLY
    /// (re-list) every commitment of the epoch but never first-INCLUDE one, so
    /// they must not write commitment dedup metadata.
    num_blocks_in_epoch: u64,
    block_tree_depth: u64,
    block_migration_depth: u64,
    cache: Arc<RwLock<BlockTree>>,
    /// Used by `recover_from_network_partition` to re-request packing for
    /// offsets re-marked `Uninitialized` during a deep-reorg rollback (packing
    /// is otherwise only requested at startup / assignment transitions).
    packing_sender: PackingSender,
    /// Receives migrated blocks (index-only chunk migration) and deferred
    /// rollback repack spans.
    storage_module_sender: UnboundedSender<Traced<crate::StorageModuleServiceMessage>>,
    storage_modules_guard: Option<StorageModulesReadGuard>,
}

/// Asserts the block's body carries exactly the tx_ids its header advertises,
/// for every data ledger (Submit / Publish / OneYear / ThirtyDay).
///
/// `transactions().get_ledger_txs(ledger)` returns `&[]` for a SealedBlock
/// whose body has been stripped, even if `header.data_ledgers[ledger].tx_ids`
/// is populated — every downstream loop that iterates body txs (block_set
/// mutation, `insert_tx_header`, etc.) silently no-ops, while
/// `write_data_ledger_metadata` reads from `header.data_ledgers` and writes
/// `included_height` / `promoted_height` anyway.  `persist_block` also
/// writes `MigratedBlockHashes[height]` body-independently.  The result is
/// `IrysDataTxMetadata` + `MigratedBlockHashes` rows for tx_ids that
/// `IrysDataTxHeaders` has no entry for — `canonical_submit_height` /
/// `canonical_promoted_height` would return `Some(height)` for those
/// tx_ids, surfacing the divergence to the validator as a consensus-
/// relevant false positive ("canonically included" for a tx_id with no
/// header).  The pre-refactor `tx_header_by_txid_canonical` masked this by
/// gating on `IrysDataTxHeaders`; the new helpers don't, so this guard is
/// now load-bearing — fail loudly here rather than let the divergence
/// escape.
///
/// Compare as sorted lists — same-length-different-ids must also fail loudly.
fn ensure_header_body_consistent(block: &SealedBlock) -> eyre::Result<()> {
    for ledger in [
        DataLedger::Submit,
        DataLedger::Publish,
        DataLedger::OneYear,
        DataLedger::ThirtyDay,
    ] {
        let mut header_ids: Vec<H256> = block
            .header()
            .data_ledgers
            .iter()
            .find(|dl| dl.ledger_id == ledger as u32)
            .map(|dl| dl.tx_ids.0.clone())
            .unwrap_or_default();
        let mut body_ids: Vec<H256> = block
            .transactions()
            .get_ledger_txs(ledger)
            .iter()
            .map(|tx| tx.id)
            .collect();
        header_ids.sort();
        body_ids.sort();
        ensure!(
            header_ids == body_ids,
            "SealedBlock {} has header/body {:?} tx mismatch; transactions appear stripped or diverged — header={:?} body={:?}",
            block.header().block_hash,
            ledger,
            header_ids,
            body_ids,
        );
    }
    Ok(())
}

/// Write `included_height` for term ledgers and `promoted_height` for the
/// Publish ledger from a single block's `data_ledgers` slice.
///
/// NOTE: Keep the term-ledger pass first — same-block Submit→Publish
/// promotions require `included_height` to exist before
/// `set_data_tx_promoted_height` runs for the same tx_id.
fn write_data_ledger_metadata(
    tx: &(impl reth_db::transaction::DbTxMut + reth_db::transaction::DbTx),
    data_ledgers: &[irys_types::DataTransactionLedger],
    height: u64,
) -> Result<(), reth_db::DatabaseError> {
    // Term ledgers (Submit / OneYear / ThirtyDay): set included_height.
    for dl in data_ledgers
        .iter()
        .filter(|dl| dl.ledger_id != DataLedger::Publish as u32)
    {
        let tx_ids = &dl.tx_ids.0;
        if !tx_ids.is_empty() {
            irys_database::batch_set_data_tx_included_height(tx, tx_ids, height)?;
        }
    }
    // Publish ledger: set promoted_height only — never touch included_height.
    for dl in data_ledgers
        .iter()
        .filter(|dl| dl.ledger_id == DataLedger::Publish as u32)
    {
        let tx_ids = &dl.tx_ids.0;
        if !tx_ids.is_empty() {
            irys_database::batch_set_data_tx_promoted_height(tx, tx_ids, height)?;
        }
    }
    Ok(())
}

impl BlockMigrationService {
    pub fn new(
        db: DatabaseProvider,
        block_index_guard: BlockIndexReadGuard,
        supply_state: Option<Arc<SupplyState>>,
        reward_curve: Arc<HalvingCurve>,
        block_time_secs: u64,
        data_tree_geometry: Geometry,
        num_blocks_in_epoch: u64,
        block_tree_depth: u64,
        block_migration_depth: u64,
        cache: Arc<RwLock<BlockTree>>,
        packing_sender: PackingSender,
        storage_module_sender: UnboundedSender<Traced<crate::StorageModuleServiceMessage>>,
        // When false (`http.expose_internal_api` off), skip the 10k-entry log
        // scan: no frames will be appended and de-dup is unused.
        seed_stream_dedup: bool,
    ) -> Self {
        // Best-effort seed: an unreadable log tail degrades to an empty de-dup
        // (worst case a duplicate frame, exactly the pre-seed behaviour) rather
        // than failing construction.
        let empty_dedup = || StreamDedup {
            emitted: LruCache::new(crate::block_stream_service::DEDUP_CAPACITY),
            finalized: LruCache::new(crate::block_stream_service::DEDUP_CAPACITY),
        };
        let stream_dedup = if seed_stream_dedup {
            match crate::block_stream_service::rebuild_state(&db) {
                Ok((emitted, finalized)) => StreamDedup { emitted, finalized },
                Err(e) => {
                    warn!(
                        error = ?e,
                        "failed to seed stream de-dup from the log tail; starting empty"
                    );
                    empty_dedup()
                }
            }
        } else {
            empty_dedup()
        };
        Self {
            db,
            stream_dedup: Mutex::new(stream_dedup),
            stream_appends_since_prune: AtomicU64::new(0),
            block_index_guard,
            supply_state,
            reward_curve,
            block_time_secs,
            chunk_size: data_tree_geometry.chunk_size(),
            data_tree_geometry,
            num_blocks_in_epoch,
            block_tree_depth,
            block_migration_depth,
            cache,
            packing_sender,
            storage_module_sender,
            storage_modules_guard: None,
        }
    }

    /// A non-genesis epoch block (`height % num_blocks_in_epoch == 0`, height
    /// != 0) re-lists every commitment of the epoch as an application/rollup —
    /// it never first-includes one (validators enforce exact equality with the
    /// producer's epoch rollup, so a non-genesis epoch block cannot introduce a
    /// commitment). Its confirmation/migration must therefore NOT touch
    /// commitment dedup metadata, so `included_height` keeps naming the true
    /// inclusion block and survives an epoch-boundary reorg. Genesis (height 0)
    /// is the one epoch block that genuinely first-includes its commitments, so
    /// it is excluded here and retains normal write behavior.
    fn is_non_genesis_epoch_block(&self, height: u64) -> bool {
        irys_database::is_non_genesis_epoch_block(height, self.num_blocks_in_epoch)
    }

    /// Writes the commitment replay-dedup metadata (`included_height = header
    /// height`) for every commitment in `header`.
    ///
    /// Guarded by the invariant shared with [`clear_orphaned_block_tx_state`]:
    /// only blocks that first-INCLUDE a commitment own its dedup metadata. A
    /// non-genesis epoch block merely re-lists (applies) the epoch's commitments
    /// as a rollup — writing `included_height = h_epoch` would overwrite the
    /// commitment's true inclusion height, so it is skipped. Genesis (height 0)
    /// genuinely first-includes its commitments and is NOT skipped. A
    /// commitment-free block is a no-op.
    fn persist_commitment_inclusions(
        &self,
        tx: &(impl reth_db::transaction::DbTxMut + reth_db::transaction::DbTx),
        header: &IrysBlockHeader,
    ) -> eyre::Result<()> {
        let commitment_ids = header.commitment_tx_ids();
        if commitment_ids.is_empty() || self.is_non_genesis_epoch_block(header.height) {
            return Ok(());
        }
        irys_database::batch_set_commitment_tx_included_height(tx, commitment_ids, header.height)?;
        Ok(())
    }

    /// Update logical ledger geometry on canonical adoption, including reorgs.
    /// Destructive truncation is separately gated on finality by the storage service.
    ///
    /// Hot path: runs on every tip change for every module; the no-growth
    /// case is an atomic load and swap.
    pub fn update_partition_geometry(
        &self,
        epoch: &irys_domain::EpochSnapshot,
    ) -> eyre::Result<()> {
        let Some(modules) = &self.storage_modules_guard else {
            return Ok(());
        };
        let chunks = epoch.partition_chunks();
        for module in modules.read().iter() {
            // A growing bound (a branch without the activation became
            // canonical) re-exposes a suffix that was never packed. The module
            // records it and the storage-module service packs it on its next
            // tick, keeping it across a full packing channel.
            module.set_partition_chunks(chunks)?;
        }
        Ok(())
    }

    pub fn set_storage_modules_guard(&mut self, guard: StorageModulesReadGuard) {
        self.storage_modules_guard = Some(guard);
    }

    /// Runs at block confirmation (every tip change, `block_tree_service`), NOT
    /// at migration. It does two things: (1) on reorg, clears canonical tx
    /// metadata for orphaned blocks that had already migrated; (2) maintains the
    /// non-consensus `CachedDataRoots.block_set` hint for confirmed Submit txs.
    ///
    /// It does NOT *write* canonical tx metadata (`included_height` /
    /// `promoted_height`) — that happens only at migration (`persist_block`),
    /// atomically with `MigratedBlockHashes`. Confirmation is depth 0 and its
    /// blocks aren't durably persisted until migration, so writing canonical
    /// metadata here would let an orphaned tip strand a row that a later block
    /// migrating at the same height reads as canonical.
    ///
    /// For normal blocks: `blocks_to_clear` is empty, `blocks_to_confirm` contains just the tip.
    /// For reorgs: `blocks_to_clear` contains orphaned fork blocks, `blocks_to_confirm` contains
    /// the new canonical fork blocks. Hint removals and additions share one cache
    /// transaction, after the consensus metadata and stream transaction commits.
    /// A cache-write failure is logged; the function still returns the committed
    /// stream frames so live fan-out is not suppressed.
    ///
    /// Invariant established at every cache commit boundary: if a Submit-ledger tx
    /// in `blocks_to_confirm` has a [`CachedDataRoot`] entry, its `block_set`
    /// contains the confirming block hash and `expiry_height` is `None`.
    /// Orphan block hashes from `blocks_to_clear` are scrubbed from any
    /// `block_set` that retained them so the hint stays meaningful across
    /// reorgs.
    ///
    /// **`block_set` writer model.**  `block_set` is a hint, not consensus
    /// state — canonical truth lives in `IrysDataTxMetadata` +
    /// `MigratedBlockHashes`.  Two writers maintain the hint:
    ///   - The mempool `BlockConfirmed` path (`cache_data_root(_, Some(block))`)
    ///     fires *before* migration and serves as a forward-fill: it records
    ///     the confirming `block_hash` so when chunks arrive *after* block
    ///     confirmation, [`try_generate_ingress_proof_for_root`] finds a
    ///     populated `block_set` and proceeds.  It may fabricate a CDR row
    ///     for a data_commitment the node has no chunks for yet; the entry is
    ///     harmless until either chunks arrive or the prune pass evicts it.
    ///   - `persist_metadata` (this function) runs at confirmation: it
    ///     scrubs orphan block_hashes from any retained `block_set`, and
    ///     `update_data_root_block_set` is update-only — it never
    ///     fabricates, because by confirmation any data_commitment the node cares
    ///     about already has a CDR (either chunks have arrived, or the mempool
    ///     BlockConfirmed path put one there).
    ///
    /// A stale `BlockConfirmed` arriving after a reorg can re-add an orphan
    /// block_hash to `block_set`; that is tolerated because consumers treat
    /// `block_set` as a hint and re-verify canonicality through
    /// `find_canonical_ledger_range` before acting.
    ///
    /// Reorg invariant: if a Publish-promotion remains canonical, the
    /// underlying Submit inclusion must also be present in `blocks_to_confirm`
    /// — otherwise the Publish block itself would be in `blocks_to_clear`.
    /// Metadata clears only ever hit rows for orphaned blocks that had already
    /// *migrated* (a deep reorg past `block_migration_depth`); orphaned
    /// unmigrated blocks never wrote canonical metadata, so the clears are a
    /// no-op for them. Re-canonical blocks on the new fork get their metadata
    /// (re)written when they migrate, not here — so this function never
    /// recreates a `{None, Some}` state.
    /// Durable block-stream frames for `stream` are appended in the same consensus RW txn as
    /// the metadata writes and returned for live fan-out.
    pub fn persist_metadata(
        &self,
        blocks_to_clear: &[Arc<SealedBlock>],
        blocks_to_confirm: &[Arc<SealedBlock>],
        stream: StreamEmission<'_>,
    ) -> eyre::Result<Vec<StreamFrame>> {
        // Hint removals and additions both iterate
        // `block.transactions().get_ledger_txs(Submit)`.  The in-memory
        // block-tree path always carries full transactions, but future code
        // paths (e.g. blocks hydrated from disk without their body) could
        // regress this without any error.  Surface the divergence in every
        // build so the caller fails loudly rather than committing partial
        // state.  Checked across all data ledgers because metadata cleanup clears
        // orphaned metadata from `header.data_ledgers` for every ledger.
        for block in blocks_to_clear.iter().chain(blocks_to_confirm.iter()) {
            ensure_header_body_consistent(block)?;
        }

        // Defense-in-depth structural check on the reorg invariant documented
        // above: a Publish-ledger tx_id appearing in `blocks_to_confirm` while
        // its Submit row is being orphaned by `blocks_to_clear` (and NOT
        // re-confirmed in this same batch) is a malformed reorg batch — it would
        // eventually try to migrate a `promoted_height` with no prior
        // `included_height` (the illegal `{None, Some}` state), which
        // `batch_set_data_tx_promoted_height` rejects at migration. This assert
        // surfaces the caller-side construction bug earlier and more loudly in
        // debug builds, at confirmation, before the batch can reach migration.
        #[cfg(debug_assertions)]
        {
            use std::collections::HashSet;
            let confirmed_submit: HashSet<H256> = blocks_to_confirm
                .iter()
                .flat_map(|b| b.transactions().get_ledger_txs(DataLedger::Submit))
                .map(|tx| tx.id)
                .collect();
            let cleared_submit: HashSet<H256> = blocks_to_clear
                .iter()
                .flat_map(|b| b.transactions().get_ledger_txs(DataLedger::Submit))
                .map(|tx| tx.id)
                .collect();
            for block in blocks_to_confirm {
                for dl in &block.header().data_ledgers {
                    if dl.ledger_id != DataLedger::Publish as u32 {
                        continue;
                    }
                    for tx_id in &dl.tx_ids.0 {
                        debug_assert!(
                            !cleared_submit.contains(tx_id) || confirmed_submit.contains(tx_id),
                            "Publish-ledger tx {tx_id} in blocks_to_confirm has its Submit \
                             orphaned in blocks_to_clear with no re-confirmation in the same \
                             batch — caller would promote a tx whose included_height is about \
                             to be deleted",
                        );
                    }
                }
            }
        }

        // Serialize stream payloads before the consensus RW txn so a serde fault
        // cannot abort metadata / index writes already staged in that transaction.
        // Every emitting mode must hold `stream_dedup` through check, append, and
        // post-commit note so concurrent writers cannot both miss and both append.
        // `Reorged` records its `new_fork` hashes as emitted, the same key space
        // `Observed` checks, so it holds the guard for the same span.
        let mut stream_dedup = match &stream {
            StreamEmission::Disabled => None,
            StreamEmission::Observed | StreamEmission::Reorged(_) => Some(
                self.stream_dedup
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner),
            ),
        };
        let prepared_stream: Vec<(StreamEvent, Vec<u8>)> = match stream {
            StreamEmission::Disabled => Vec::new(),
            StreamEmission::Observed => {
                // Skip blocks already `observed` per the seeded restart de-dup:
                // a block re-confirmed after a restart must not append twice.
                let dedup = stream_dedup
                    .as_ref()
                    .expect("Observed holds stream_dedup for the append critical section");
                let mut out = Vec::with_capacity(blocks_to_confirm.len());
                for block in blocks_to_confirm {
                    if dedup.emitted.contains(&block.header().block_hash) {
                        continue;
                    }
                    let event =
                        StreamEvent::Observed(BlockEvent::from_sealed(block, self.chunk_size));
                    let payload = serde_json::to_vec(&event)?;
                    out.push((event, payload));
                }
                out
            }
            StreamEmission::Reorged(reorg) => {
                let event = StreamEvent::Reorged {
                    fork_parent: BlockRef {
                        height: reorg.fork_parent.height,
                        block_hash: reorg.fork_parent.block_hash,
                    },
                    orphaned: reorg
                        .old_fork
                        .iter()
                        .map(|b| BlockEvent::from_sealed(b, self.chunk_size))
                        .collect(),
                    new_fork: reorg
                        .new_fork
                        .iter()
                        .map(|b| BlockEvent::from_sealed(b, self.chunk_size))
                        .collect(),
                };
                let payload = serde_json::to_vec(&event)?;
                vec![(event, payload)]
            }
        };

        let (stream_frames, prune_interval_reached) =
            self.db.update_eyre_at("persist_metadata", |tx| {
                // Clear orphaned canonical tx metadata and header/commitment rows
                // (idempotent with `recover_from_network_partition`'s Phase 4 commit
                // for migrated orphans, and safe for Publish-only / epoch-rollup
                // orphans).
                for block in blocks_to_clear {
                    clear_orphaned_block_tx_state(tx, block.header(), self.num_blocks_in_epoch)?;
                }
                let mut frames = Vec::with_capacity(prepared_stream.len());
                for (event, payload) in prepared_stream {
                    let seq = append_block_stream_event(tx, payload)?;
                    frames.push(StreamFrame { seq, event });
                }
                // Writer-side retention: prune even if the producer has halted.
                let mut prune_interval_reached = false;
                if let Some(last) = frames.last() {
                    let n = u64::try_from(frames.len()).unwrap_or(u64::MAX);
                    prune_interval_reached = self.maybe_prune_stream_in_tx(tx, last.seq, n)?;
                }
                Ok((frames, prune_interval_reached))
            })?;
        // Note only after commit succeeds (update_eyre_at returned Ok), reusing the
        // guard held across check+append. `Disabled` produced no frames to note.
        if let Some(ref mut dedup) = stream_dedup {
            Self::note_stream_frames_locked(dedup, &stream_frames);
        }
        self.note_stream_appends(
            u64::try_from(stream_frames.len()).unwrap_or(u64::MAX),
            prune_interval_reached,
        );

        // Cache hints may lag consensus across a crash. Canonical metadata and
        // durable stream frames have already committed together; note that commit
        // before the cache write so a cache failure cannot lose stream dedup
        // state or skip live stream fan-out. Hint write is best-effort.
        if let Err(error) = self
            .db
            .update_cache_eyre_at("persist_metadata", |cache_tx| {
                for block in blocks_to_clear {
                    let orphan_block_hash = block.header().block_hash;
                    for submit_tx in block.transactions().get_ledger_txs(DataLedger::Submit) {
                        irys_database::remove_data_root_block_set_entry(
                            cache_tx,
                            submit_tx.data_commitment(&self.data_tree_geometry),
                            orphan_block_hash,
                        )?;
                    }
                }
                // Canonical tx metadata (`IrysDataTxMetadata` / `IrysCommitmentTxMetadata`)
                // is deliberately NOT written here. It is written only at migration
                // (`persist_block`), atomically with `MigratedBlockHashes` and the
                // block header — so a metadata row can never exist without its MBH
                // entry naming the same canonical block. Writing it here (at
                // confirmation, depth 0) previously let an orphaned tip strand a
                // metadata row that a later block migrating at the same height would
                // read as canonical. Unmigrated blocks are served branch-correctly
                // from the in-memory block tree (see `tx_inclusion` / the validator's
                // by-hash walk), so the DB metadata is only ever consulted for
                // migrated heights, where `MigratedBlockHashes` is branch-stable.
                // `block_set` is only a non-consensus hint (never read by
                // `find_canonical_ledger_range` / `canonical_*_height`), and the
                // ingress-proof pipeline needs it populated at confirmation, so it
                // stays here.
                for block in blocks_to_confirm {
                    let block_hash = block.header().block_hash;
                    for submit_tx in block.transactions().get_ledger_txs(DataLedger::Submit) {
                        irys_database::update_data_root_block_set(
                            cache_tx,
                            submit_tx.data_commitment(&self.data_tree_geometry),
                            block_hash,
                        )?;
                    }
                }
                Ok(())
            })
        {
            warn!(
                error = %error,
                "persist_metadata cache hint write failed; consensus metadata and stream frames already committed"
            );
        }

        info!(
            cleared_blocks = blocks_to_clear.len(),
            confirmed_blocks = blocks_to_confirm.len(),
            stream_frames = stream_frames.len(),
            "Persisted metadata to DB"
        );

        Ok(stream_frames)
    }

    /// Records appended frames in the restart de-dup. Called only after the
    /// appending txn commits, so a failed commit cannot mark a frame emitted.
    fn note_stream_frames_locked(dedup: &mut StreamDedup, frames: &[StreamFrame]) {
        for frame in frames {
            match &frame.event {
                StreamEvent::Observed(block) => {
                    dedup.emitted.put(block.header.block_hash, ());
                }
                StreamEvent::Finalized(block) => {
                    dedup.finalized.put(block.header.block_hash, ());
                }
                StreamEvent::Reorged {
                    orphaned, new_fork, ..
                } => {
                    // New-fork hashes are marked emitted so a later confirm does
                    // not also append `observed` for them (reorg frame already
                    // carries the switch). Orphaned hashes stay in `emitted`:
                    // re-adoption is delivered via a later reorged `new_fork`
                    // list, which re-marks them — popping would invite a
                    // duplicate Observed if confirmation ran first.
                    for block in new_fork {
                        dedup.emitted.put(block.header.block_hash, ());
                    }
                    // Pop finalized for orphans so re-migration after re-adoption
                    // can append a fresh `finalized` frame.
                    for block in orphaned {
                        dedup.finalized.pop(&block.header.block_hash);
                    }
                }
            }
        }
    }

    /// Rolls back blocks migrated on a minority fork during network partition recovery.
    ///
    /// Unassigns storage module offsets, truncates the block index, and rolls back
    /// the supply state to the fork parent height.
    pub fn recover_from_network_partition(&self, fork_parent_height: u64) -> eyre::Result<()> {
        let storage_modules_guard = self.storage_modules_guard.as_ref().ok_or_else(|| {
            eyre::eyre!("storage_modules_guard not set during partition recovery")
        })?;

        let block_index = self.block_index_guard.read();
        // Use the fallible height read so a transient DB error propagates rather
        // than masquerading as height 0 — which would trip the guard below and
        // silently skip the rollback. An empty index (`None`) is a genuine
        // nothing-to-roll-back case and returns early.
        let Some(latest) = block_index.try_latest_height()? else {
            return Ok(());
        };
        if fork_parent_height >= latest {
            return Ok(());
        }

        // The stored finalized block can be above the height derived from the index
        // tip: the tip goes down when a stop falls between a fork-choice update and
        // migration, or after an earlier recovery onto a fork that was not taller.
        let finalized = finalized_height(latest, self.block_tree_depth, self.block_migration_depth)
            .max(stored_finalized_height(&self.db)?);
        if fork_parent_height < finalized {
            return Err(eyre::eyre!(
                "network-partition recovery would roll back to height {fork_parent_height}, below the \
                 finalized height {finalized}; refusing to orphan a finalized block. A reorg below \
                 finalized means our view of finality was wrong; halting is the safe response."
            ));
        }

        let rollback_count = latest - fork_parent_height;
        warn!(
            fork_parent_height,
            latest_indexed = latest,
            rollback_count,
            "recovering from network partition"
        );

        // Phase 1: Collect per-block chunk ranges, tx data_commitments, and emissions
        // while the block index is still intact.
        struct BlockRollbackInfo {
            height: u64,
            header: IrysBlockHeader,
            ledger_ranges: Vec<(DataLedger, LedgerChunkRange)>,
            data_commitments: Vec<DataCommitment>,
            emission: U256,
        }

        let mut rollback_infos = Vec::with_capacity(rollback_count as usize);
        for h in (fork_parent_height + 1)..=latest {
            let item = block_index
                .get_item(h)
                .ok_or_else(|| eyre::eyre!("missing block index entry at height {h}"))?;

            let prev_item = block_index
                .get_item(h - 1)
                .ok_or_else(|| eyre::eyre!("missing block index entry at height {}", h - 1))?;

            let header = self
                .db
                .view_eyre(|tx| block_header_by_hash(tx, &item.block_hash, false))?
                .ok_or_else(|| eyre::eyre!("missing block header for {}", item.block_hash))?;

            let mut ledger_ranges = Vec::new();
            for ledger_item in &item.ledgers {
                let prev_total = prev_item
                    .ledgers
                    .iter()
                    .find(|li| li.ledger == ledger_item.ledger)
                    .map(|li| li.total_chunks)
                    .unwrap_or(0);

                if ledger_item.total_chunks > prev_total {
                    let range = LedgerChunkRange(ii(
                        LedgerChunkOffset::from(prev_total),
                        LedgerChunkOffset::from(ledger_item.total_chunks - 1),
                    ));
                    ledger_ranges.push((ledger_item.ledger, range));
                }
            }

            // Collect data_commitments from orphaned block's transactions. Propagate
            // DB read errors rather than swallowing them — a swallowed error
            // would silently drop the tx's data_commitment from the clear set,
            // leaving its orphaned placement in the offset index.
            let mut data_commitments = Vec::new();
            let tx_id_map = header.get_data_ledger_tx_ids()?;
            for tx_ids in tx_id_map.values() {
                for txid in tx_ids {
                    if let Some(tx_header) = self.db.view_eyre(|tx| tx_header_by_txid(tx, txid))? {
                        data_commitments.push(tx_header.data_commitment(&self.data_tree_geometry));
                    }
                }
            }

            rollback_infos.push(BlockRollbackInfo {
                height: h,
                header,
                ledger_ranges,
                data_commitments,
                emission: block_emission(&self.reward_curve, self.block_time_secs, h)?,
            });
        }

        // Phases 2-4 mutate three stores that cannot share a transaction — the
        // per-submodule RocksDBs, `supply_state.dat`, and the consensus MDBX DB
        // — ordered so Phase 4 is the single consensus commit boundary:
        //   - Phase 2 clears storage-module intervals (`Uninitialized`) and offset
        //     indexes before the block index moves; a crash before Phase 4 keeps the
        //     intact block index, and startup repacks + re-indexes from it.
        //   - Phase 3 rewinds `supply_state.dat` before the block index moves; a
        //     crash before Phase 4 leaves the checkpoint <= block index, and startup
        //     backfills the gap from the intact block index.
        //   - Phase 4 atomically clears orphaned tx metadata/headers and truncates
        //     the block index (`IrysBlockIndexItems` + `MigratedBlockHashes`) in one
        //     consensus RW transaction; a crash after Phase 4 leaves all three stores
        //     consistent at `fork_parent_height`.
        // Once mutation begins we abort the node on error rather than keep running
        // on partially-rolled-back in-memory state; each phase is idempotent if the
        // heavier fork arrives again after restart. Everything above this point is
        // read-only, so its failures propagate normally.
        /// Holds every module's data writes paused for the rollback; resumes on
        /// drop, including on the abort path.
        struct PausedDataWrites(Vec<Arc<StorageModule>>);
        impl PausedDataWrites {
            fn pause(modules: Vec<Arc<StorageModule>>) -> Self {
                for module in &modules {
                    module.pause_data_writes();
                }
                Self(modules)
            }
        }
        impl Drop for PausedDataWrites {
            fn drop(&mut self) {
                for module in &self.0 {
                    module.resume_data_writes();
                }
            }
        }
        let apply_rollback = || -> eyre::Result<()> {
            // Freeze data writes on every module for the whole rollback. The
            // body worker, data sync and chunk ingress all write through
            // `write_data_chunk`; any of them landing a write between
            // `drop_pending_writes_in_range` and the interval re-mark below
            // would flush orphaned bytes as `Data` over a cleared index.
            let modules: Vec<Arc<StorageModule>> =
                storage_modules_guard.read().iter().cloned().collect();
            let _writes_paused = PausedDataWrites::pause(modules.clone());
            // Hold every module's index gate until the block index truncate
            // returns. A registration that starts during recovery blocks on
            // the shared gate, then re-reads the index and writes nothing
            // when this block is no longer at its height. Lock order matches
            // the shared side: module id, then the gate, then assignment.
            let mut ordered = modules;
            ordered.sort_by_key(|module| module.id);
            let _index_recovery: Vec<_> = ordered
                .iter()
                .map(|module| module.lock_index_recovery_exclusive())
                .collect();
            // Phase 2: Unassign storage module offsets and clear orphaned index entries.
            // Every module is checked, parked ones included: a parked drive
            // still holds the bytes and rows of the slot its packing file
            // records, and a later adopt of that slot must not find the
            // orphaned `Data` (canonical migration does not write over it).
            for info in &rollback_infos {
                for (ledger, range) in &info.ledger_ranges {
                    for module in ordered.iter() {
                        // Wait out a durable point that already copied this batch.
                        // That point holds `sync_in_progress` until it has labeled
                        // the run. The clear runs after that label, then publishes
                        // `Uninitialized`. A missed packing send leaves that label.
                        // The span is stored with the other deferred packing ranges.
                        // The storage-module tick resends it while any offset is
                        // still `Uninitialized`.
                        let Some(partition_range) =
                            module.rollback_ledger_range(*ledger, range, &info.data_commitments)?
                        else {
                            continue;
                        };
                        // The range is packed again. Zeros in the rewritten span
                        // must not stay mismatches under the old flag.
                        if let Err(err) = module.clear_chunk_crc_complete() {
                            warn!(
                                module_id = module.id,
                                %err,
                                "failed to clear chunk crc complete during partition recovery"
                            );
                        }

                        // A parked module cannot pack; the adopt that assigns it
                        // again packs every `Uninitialized` span.
                        if module.partition_assignment().is_none() {
                            continue;
                        }
                        // Re-request packing for the re-marked range. These offsets
                        // are now `Uninitialized` with no entropy on disk; packing is
                        // otherwise only requested at startup / assignment
                        // transitions, so without this the canonical fork's
                        // re-migrated chunks would have no entropy to XOR against and
                        // silently fail to write. The packing channel is buffered. A
                        // non-blocking `try_send` from this sync path suffices. A
                        // full channel, a closed channel, or a request `new` refuses
                        // is kept for the storage-module tick.
                        //
                        // Packing is asynchronous, so canonical chunks re-migrated
                        // into this range before packing completes still find no
                        // entropy and are skipped by `write_data_chunk`. Those
                        // offsets stay `Uninitialized`. Data sync does not read that
                        // label. The deferred pack is what fills them.
                        let range = partition_range;
                        let accepted = match PackingRequest::new(module.clone(), range) {
                            Ok(req) => match self.packing_sender.try_send(req) {
                                Ok(()) => true,
                                Err(err) => {
                                    warn!(
                                        module_id = module.id,
                                        %err,
                                        "failed to enqueue repacking request during partition recovery"
                                    );
                                    false
                                }
                            },
                            Err(err) => {
                                warn!(
                                    module_id = module.id,
                                    %err,
                                    "failed to build repacking request during partition recovery"
                                );
                                false
                            }
                        };
                        if !accepted
                            && let Err(err) = self.storage_module_sender.send_traced(
                                crate::StorageModuleServiceMessage::RepackUninitialized {
                                    module_id: module.id,
                                    range,
                                },
                            )
                        {
                            warn!(
                                module_id = module.id,
                                %err,
                                "failed to record an uninitialized repack for a later tick"
                            );
                        }
                    }
                }
            }

            // Phase 3: Roll back supply state BEFORE truncating the block index.
            // Persisting the rewound checkpoint first guarantees `supply_state.dat`
            // never ends up ahead of the block index on a write failure or crash:
            // if truncation fails after this write, startup backfill simply re-sums
            // the gap between the lower checkpoint and the intact block index.
            if let Some(supply_state) = &self.supply_state {
                let rolled_back_emissions: Vec<(u64, U256)> = rollback_infos
                    .iter()
                    .map(|info| (info.height, info.emission))
                    .collect();
                supply_state.rollback_reward(fork_parent_height, &rolled_back_emissions)?;
            }

            // Phase 4: Atomically clear orphaned tx metadata/headers and truncate the
            // block index in one consensus RW transaction so a crash, early return, or
            // downstream error before `persist_metadata` cannot commit a truncated
            // index alongside stranded tx metadata or orphaned header rows.
            self.db
                .update_eyre_at("recover_from_network_partition", |tx| {
                    for info in &rollback_infos {
                        clear_orphaned_block_tx_state(tx, &info.header, self.num_blocks_in_epoch)?;
                    }
                    delete_block_index_range(tx, (fork_parent_height + 1)..)
                })?;

            Ok(())
        };

        if let Err(err) = apply_rollback() {
            panic!(
                "network-partition rollback failed after mutation began; aborting the \
                 node to avoid running on partially-rolled-back state (storage modules, \
                 supply_state.dat and the consensus DB may be left at the pre-commit \
                 boundary; the next start keeps the intact block index, backfills \
                 supply_state.dat from the lower checkpoint, and repacks/re-indexes \
                 the cleared storage ranges): {err:#}"
            );
        }

        info!(
            fork_parent_height,
            blocks_rolled_back = rollback_count,
            "network partition recovery complete"
        );

        Ok(())
    }

    /// Collects blocks from the cache, validates continuity, persists to DB,
    /// writes to the block index, and notifies downstream services.
    ///
    /// The cache read lock is held only while collecting blocks, then released
    /// before performing DB writes and block index mutations.
    #[tracing::instrument(level = "trace", skip_all, fields(block.hash = %migration_block.block_hash, block.height = migration_block.height))]
    pub fn migrate_blocks(
        &self,
        migration_block: &Arc<IrysBlockHeader>,
        emit_stream: bool,
        mut on_migrated: impl FnMut(&Arc<SealedBlock>, Option<StreamFrame>),
    ) -> eyre::Result<()> {
        debug!("migrating block via BlockMigrationService");

        // Collect blocks under the cache read lock, then release it.
        let prepared = {
            let cache = self.cache.read().expect("block tree lock poisoned");
            let blocks = self.get_blocks_to_migrate(migration_block, &cache)?;
            self.validate_migration_continuity(&blocks)?;

            for block in &blocks {
                let header = block.header();
                eyre::ensure!(
                    !header.poa_chunk_required() || header.poa.chunk.is_some(),
                    "poa chunk must be present for block {} at height {}",
                    header.block_hash,
                    header.height
                );
            }

            blocks
        }; // RwLockReadGuard dropped here

        debug!("prepared {} block(s) for migration", prepared.len());

        for sealed_block in &prepared {
            let stream_frame = self.persist_block(sealed_block, emit_stream)?;
            // Fan-out happens after commit: the DB/index write is irreversible, so later reward
            // and chunk-migration steps may fail without stranding a migrated block absent from
            // the durable stream log (frame already committed with the index write).
            on_migrated(sealed_block, stream_frame);
            if let Some(supply_state) = &self.supply_state {
                let height = sealed_block.header().height;
                supply_state.add_block_reward(
                    height,
                    block_emission(&self.reward_curve, self.block_time_secs, height)?,
                )?;
            }
            self.send_chunk_migration(sealed_block)?;
        }

        Ok(())
    }

    /// Validates height continuity and chain linkage across the migration slice.
    fn validate_migration_continuity(
        &self,
        blocks_to_migrate: &[Arc<SealedBlock>],
    ) -> eyre::Result<()> {
        let Some(first) = blocks_to_migrate.first() else {
            return Ok(());
        };
        let first = first.header();

        let block_index = self.block_index_guard.read();
        let latest_indexed = block_index
            .get_latest_item()
            .ok_or_eyre("Block index is empty")?;

        ensure!(
            block_index.latest_height() + 1 == first.height,
            "Height gap detected: block index at height {} ({}), trying to migrate height {} ({})",
            &block_index.latest_height(),
            &latest_indexed.block_hash,
            &first.height,
            &first.block_hash
        );
        ensure!(
            latest_indexed.block_hash == first.previous_block_hash,
            "Chain break detected: migration block ({}) doesn't link to indexed chain ({})",
            &latest_indexed.block_hash,
            &first.previous_block_hash
        );

        for pair in blocks_to_migrate.windows(2) {
            let prev = pair[0].header();
            let curr = pair[1].header();
            ensure!(
                curr.height == prev.height + 1,
                "Height gap in migration slice: block {} at height {}, next block {} at height {}",
                prev.block_hash,
                prev.height,
                curr.block_hash,
                curr.height
            );
            ensure!(
                curr.previous_block_hash == prev.block_hash,
                "Chain break in migration slice: block {} doesn't link to previous block {}",
                curr.block_hash,
                prev.block_hash
            );
        }

        Ok(())
    }

    /// Walks backward from `migration_block` to the block_index head, returning oldest-first.
    fn get_blocks_to_migrate(
        &self,
        migration_block: &Arc<IrysBlockHeader>,
        cache: &BlockTree,
    ) -> eyre::Result<Vec<Arc<SealedBlock>>> {
        let mut blocks_to_migrate = vec![];
        let block_index = self.block_index_guard.read();
        let last_migrated = block_index
            .get_latest_item()
            .ok_or_eyre("must have at least a single item in block index")?;
        let last_migrated_hash = last_migrated.block_hash;
        let mut current_hash = migration_block.block_hash;

        while current_hash != last_migrated_hash {
            let metadata = cache.blocks.get(&current_hash).ok_or_else(|| {
                eyre::eyre!(
                    "block {} not found while collecting blocks for migration",
                    current_hash
                )
            })?;
            let sealed_block = Arc::clone(&metadata.block);
            current_hash = sealed_block.header().previous_block_hash;
            blocks_to_migrate.push(sealed_block);
        }

        blocks_to_migrate.reverse();
        Ok(blocks_to_migrate)
    }

    /// Persists block data and block index in a single atomic DB transaction.
    /// When `emit_stream` is true, also appends a durable `finalized` stream frame in that txn.
    /// Optional `IrysTxRootLeaves` are persisted afterward in a separate best-effort transaction.
    #[tracing::instrument(level = "trace", skip_all, fields(block.hash = %sealed_block.header().block_hash, block.height = sealed_block.header().height))]
    fn persist_block(
        &self,
        sealed_block: &SealedBlock,
        emit_stream: bool,
    ) -> eyre::Result<Option<StreamFrame>> {
        self.persist_block_inner(sealed_block, emit_stream, |block_hash, leaves| {
            self.db.update_eyre_at("persist_tx_root_leaves", |tx| {
                insert_tx_root_leaves(tx, block_hash, leaves)
            })
        })
    }

    fn persist_block_inner<F>(
        &self,
        sealed_block: &SealedBlock,
        emit_stream: bool,
        write_tx_root_leaves: F,
    ) -> eyre::Result<Option<StreamFrame>>
    where
        F: FnOnce(H256, &[(u32, Vec<irys_types::data_tree::TxRootLeaf>)]) -> eyre::Result<()>,
    {
        // Mirror of the `persist_metadata` guard: a stripped body would write
        // ledger metadata + block index from `header.data_ledgers` while
        // inserting zero tx-header rows from `transactions().get_ledger_txs`,
        // leaving canonical metadata pointing at txs `IrysDataTxHeaders` has
        // no entry for.  `tx_inclusion::find_canonical_ledger_range` and the
        // prior-Submit fallback both depend on those rows existing.  Checked
        // for every data ledger since `write_data_ledger_metadata` below
        // touches all of them.
        ensure_header_body_consistent(sealed_block)?;

        let header = sealed_block.header();
        let transactions = sealed_block.transactions();

        let commitment_txs = transactions.get_ledger_system_txs(SystemLedger::Commitment);
        let block_height = header.height;

        let migrated_block = (**header).clone();

        let chunk_size = self.chunk_size;
        // Serialize finalized stream payload before the consensus RW txn so a
        // serde fault cannot abort index / header writes in that transaction.
        // The seeded restart de-dup suppresses a second `finalized` for a block
        // whose frame is already in the log (crash after commit, before the
        // producer restart). Hold `stream_dedup` across check, append, and
        // post-commit note so concurrent migrators cannot both miss and both
        // append.
        let mut finalized_dedup = if emit_stream {
            Some(
                self.stream_dedup
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner),
            )
        } else {
            None
        };
        let already_finalized = finalized_dedup
            .as_ref()
            .is_some_and(|d| d.finalized.contains(&header.block_hash));
        let prepared_finalized: Option<(StreamEvent, Vec<u8>)> = if emit_stream
            && !already_finalized
        {
            let event = StreamEvent::Finalized(BlockEvent::from_sealed(sealed_block, chunk_size));
            let payload = serde_json::to_vec(&event)?;
            Some((event, payload))
        } else {
            None
        };

        // Receipts can rebuild these leaves from the tx headers, so a failure
        // here must not stop migration.
        let mut tx_root_leaves = Vec::new();
        for dl in &header.data_ledgers {
            let ledger = DataLedger::try_from(dl.ledger_id)
                .map_err(|_| eyre::eyre!("Unknown ledger_id {}", dl.ledger_id))?;
            let txs = transactions.get_ledger_txs(ledger);
            if txs.is_empty() {
                continue;
            }
            match DataTransactionLedger::tx_root_leaves(dl.ledger_id, txs, &self.data_tree_geometry)
            {
                Ok(leaves) => tx_root_leaves.push((dl.ledger_id, leaves)),
                Err(error) => warn!(
                    block.hash = %header.block_hash,
                    ?ledger,
                    %error,
                    "tx_root leaves were not saved"
                ),
            }
        }

        let frame = self.db.update_eyre_at("persist_block", |tx| {
            for commitment_tx in commitment_txs {
                insert_commitment_tx(tx, commitment_tx)?;
            }

            // Persist tx headers and metadata for all data ledgers in the block
            for dl in &header.data_ledgers {
                let ledger = DataLedger::try_from(dl.ledger_id)
                    .map_err(|_| eyre::eyre!("Unknown ledger_id {}", dl.ledger_id))?;
                let mut ledger_txs = transactions.get_ledger_txs(ledger).to_vec();

                // Publish txs get promoted_height set on their headers
                if ledger == DataLedger::Publish {
                    for data_tx in &mut ledger_txs {
                        if data_tx.promoted_height().is_none() {
                            data_tx.metadata_mut().promoted_height = Some(block_height);
                        }
                    }
                }

                for data_tx in &ledger_txs {
                    insert_tx_header(tx, data_tx)?;
                }
            }

            write_data_ledger_metadata(tx, &header.data_ledgers, block_height)?;

            // `insert_commitment_tx` above (IrysCommitments) is unconditional and
            // untouched; this only owns the replay-dedup `included_height` row.
            self.persist_commitment_inclusions(tx, header)?;

            irys_database::insert_block_header(tx, &migrated_block)?;

            BlockIndex::push_block(tx, sealed_block, chunk_size)?;

            if let Some((event, payload)) = prepared_finalized {
                let seq = append_block_stream_event(tx, payload)?;
                // Writer-side retention: prune even if the producer has halted.
                let prune_interval_reached = self.maybe_prune_stream_in_tx(tx, seq, 1)?;
                Ok(Some((StreamFrame { seq, event }, prune_interval_reached)))
            } else {
                Ok(None)
            }
        })?;
        let frame = frame.map(|(frame, prune_interval_reached)| {
            self.note_stream_appends(1, prune_interval_reached);
            frame
        });
        if let Some(frame) = &frame {
            // Commit succeeded; record under the same lock held for the check.
            if let Some(ref mut dedup) = finalized_dedup {
                Self::note_stream_frames_locked(dedup, std::slice::from_ref(frame));
            }
        }
        drop(finalized_dedup);

        // Derived receipt acceleration data: persist in a separate best-effort
        // MDBX write transaction after the canonical block commit succeeds so
        // an error here cannot abort canonical migration.
        if !tx_root_leaves.is_empty()
            && let Err(error) = write_tx_root_leaves(header.block_hash, &tx_root_leaves)
        {
            warn!(
                block.hash = %header.block_hash,
                %error,
                "failed to persist optional tx_root leaves after canonical block commit"
            );
        }

        Ok(frame)
    }

    /// Count-based stream log retention, driven from the append path so a
    /// halted producer cannot leave the log growing without bound. Batched
    /// every [`crate::block_stream_service::PRUNE_INTERVAL`] frames; deletes
    /// below `latest_seq + 1 - RETENTION_EVENTS` inside the same RW txn.
    ///
    /// Returns whether the batching interval was reached. The counter itself is
    /// left untouched here and advanced by [`Self::note_stream_appends`] only
    /// after the enclosing txn commits: a rolled-back txn must neither count
    /// frames that never became durable nor reset the interval, since repeated
    /// failures at the threshold would defer pruning while the log keeps
    /// growing.
    fn maybe_prune_stream_in_tx<T: reth_db::transaction::DbTxMut>(
        &self,
        tx: &T,
        latest_seq: u64,
        frames_appended: u64,
    ) -> eyre::Result<bool> {
        if frames_appended == 0 {
            return Ok(false);
        }
        use crate::block_stream_service::{PRUNE_INTERVAL, RETENTION_EVENTS};
        let pending = self
            .stream_appends_since_prune
            .load(Ordering::Relaxed)
            .saturating_add(frames_appended);
        if pending < PRUNE_INTERVAL {
            return Ok(false);
        }
        // Interval reached: the counter resets on commit even when there is
        // nothing below the retention floor yet, so the check runs once per
        // interval rather than on every append.
        let Some(keep_from) = latest_seq
            .checked_add(1)
            .and_then(|len| len.checked_sub(RETENTION_EVENTS))
        else {
            return Ok(true);
        };
        if keep_from == 0 {
            return Ok(true);
        }
        prune_block_stream_below(tx, keep_from)?;
        Ok(true)
    }

    /// Advances the retention counter after the appending txn commits.
    /// See [`Self::maybe_prune_stream_in_tx`] for why this cannot run inside it.
    fn note_stream_appends(&self, frames_appended: u64, prune_interval_reached: bool) {
        if frames_appended == 0 {
            return;
        }
        if prune_interval_reached {
            self.stream_appends_since_prune.store(0, Ordering::Relaxed);
        } else {
            self.stream_appends_since_prune
                .fetch_add(frames_appended, Ordering::Relaxed);
        }
    }

    /// Notify StorageModuleService about the migrated block (fire-and-forget).
    fn send_chunk_migration(&self, sealed_block: &SealedBlock) -> eyre::Result<()> {
        let header = sealed_block.header();
        let transactions = sealed_block.transactions();

        let mut all_txs_map: HashMap<DataLedger, Vec<DataTransactionHeader>> = HashMap::new();
        for dl in &header.data_ledgers {
            if let Ok(ledger) = DataLedger::try_from(dl.ledger_id) {
                all_txs_map.insert(ledger, transactions.get_ledger_txs(ledger).to_vec());
            }
        }

        self.storage_module_sender
            .send_traced(crate::StorageModuleServiceMessage::BlockMigrated(
                Arc::clone(header),
                Arc::new(all_txs_map),
            ))
            .map_err(|e| eyre::eyre!("Failed to send BlockMigrated message: {}", e))?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    //! Focused unit tests for `BlockMigrationService::persist_metadata` (the
    //! confirmation-time maintainer of the `CachedDataRoot.block_set` hint and
    //! reorg-orphan metadata cleanup) and for the migration-time metadata writer
    //! `write_data_ledger_metadata` (`IrysDataTxMetadata` /
    //! `IrysCommitmentTxMetadata`). Canonical metadata is written only at
    //! migration, never at confirmation. Also covers the
    //! `recover_from_network_partition` rollback of storage module offsets.
    //!
    //! The function only touches `self.db`; the other service fields
    //! (block_index_guard, cache, storage_module_sender, supply_state) are
    //! satisfied with cheap placeholders.
    use super::*;
    use crate::block_reward::reward_curve_from_config;
    use irys_database::{
        DatabaseProviderTestExt as _, cache_data_root, read_block_stream_from,
        tables::CachedDataRoots,
    };
    use irys_domain::{BlockTree, ChunkType, StorageModuleInfo};
    use irys_testing_utils::IrysBlockHeaderTestExt as _;
    use irys_types::DataRoot;
    use irys_types::partition::PartitionAssignment;
    use irys_types::{
        BlockIndexItem, BlockTransactions, ConsensusConfig, DataTransactionHeader,
        DataTransactionHeaderV1, DataTransactionHeaderV1WithMetadata, DataTransactionMetadata,
        H256, H256List, IrysBlockHeader, LedgerIndexItem, NodeConfig, U256,
        partition_chunk_offset_ii,
    };
    use irys_types::{PartitionChunkOffset, PartitionChunkRange};
    use reth_db::Database as _;

    /// Build a `BlockMigrationService` whose only meaningful field is `db`.
    /// All other dependencies are placeholders sufficient to construct but
    /// not exercised by `persist_metadata`. Uses the testing epoch length.
    fn make_service(
        db: DatabaseProvider,
    ) -> (
        BlockMigrationService,
        irys_testing_utils::utils::tempfile::TempDir,
    ) {
        make_service_with_epoch(db, ConsensusConfig::testing().epoch.num_blocks_in_epoch)
    }

    /// Like [`make_service`] but with an explicit `num_blocks_in_epoch`, so
    /// `persist_block` epoch-skip coverage can reach an epoch height (height 1
    /// with `num_blocks_in_epoch = 1`) after seeding only genesis, instead of
    /// seeding a full 100-block index.
    fn make_service_with_epoch(
        db: DatabaseProvider,
        num_blocks_in_epoch: u64,
    ) -> (
        BlockMigrationService,
        irys_testing_utils::utils::tempfile::TempDir,
    ) {
        // BlockIndex needs a writable DB; reuse the test DB.
        let block_index = BlockIndex::new_for_testing(db.clone());
        let block_index_guard = BlockIndexReadGuard::new(block_index);

        // BlockTree needs a genesis to seal; consensus testing config.
        let mut genesis = IrysBlockHeader::new_mock_header();
        genesis.height = 0;
        genesis.previous_block_hash = H256::zero();
        genesis.cumulative_diff = U256::from(0);
        genesis.test_sign();
        let tree = BlockTree::new(&genesis, ConsensusConfig::testing());
        let cache = Arc::new(RwLock::new(tree));

        // Packing sender: these tests don't assert on packing, so a buffered
        // channel whose receiver is held (not dropped) is sufficient (enqueue
        // failures are warn-and-continue).
        let (packing_sender, _packing_rx) = tokio::sync::mpsc::channel(16);
        let (storage_module_sender, _storage_module_rx) = tokio::sync::mpsc::unbounded_channel();

        // Return a dummy tempdir alongside so callers can keep it alive if
        // they want; in practice the test owns its own tempdir for the DB.
        let tmp = irys_testing_utils::utils::TempDirBuilder::new().build();
        let svc = BlockMigrationService::new(
            db,
            block_index_guard,
            None, // supply_state — unused by persist_metadata
            Arc::new(reward_curve_from_config(&ConsensusConfig::testing())),
            ConsensusConfig::testing().difficulty_adjustment.block_time,
            ConsensusConfig::testing()
                .data_tree_geometry()
                .expect("testing geometry is valid"),
            num_blocks_in_epoch,
            ConsensusConfig::testing().block_tree_depth,
            ConsensusConfig::testing().block_migration_depth as u64,
            cache,
            packing_sender,
            storage_module_sender,
            true, // unit tests that exercise stream emission need a seeded de-dup
        );
        (svc, tmp)
    }

    fn open_db() -> eyre::Result<(
        DatabaseProvider,
        irys_testing_utils::utils::tempfile::TempDir,
    )> {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new().build();
        let env = DatabaseProvider::for_testing(tmp.path(), &tmp.path().join("cache"))?;
        Ok((env, tmp))
    }

    /// Build a signed block header with the given Submit-ledger `tx_ids`
    /// and `total_chunks`.
    fn make_block_header(
        height: u64,
        previous_block_hash: H256,
        submit_total_chunks: u64,
        submit_tx_ids: Vec<H256>,
    ) -> IrysBlockHeader {
        let mut header = IrysBlockHeader::new_mock_header();
        header.height = height;
        header.previous_block_hash = previous_block_hash;
        header.cumulative_diff = U256::from(height);
        let submit = &mut header.data_ledgers[DataLedger::Submit as usize];
        submit.total_chunks = submit_total_chunks;
        submit.tx_ids = H256List(submit_tx_ids);
        header.test_sign();
        header
    }

    /// Wrap a header in a `SealedBlock` whose body carries matching
    /// `DataTransactionHeader` entries for each Submit tx_id (so
    /// `block.transactions().get_ledger_txs(Submit)` returns non-empty).
    fn make_sealed_with_submit_txs(
        header: IrysBlockHeader,
        submit_data_roots: &[(H256, H256)], // (tx_id, data_root)
    ) -> Arc<SealedBlock> {
        let data_txs: Vec<DataTransactionHeader> = submit_data_roots
            .iter()
            .map(|(tx_id, data_root)| {
                DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
                    tx: DataTransactionHeaderV1 {
                        id: *tx_id,
                        data_root: DataRoot(*data_root),
                        ledger_id: DataLedger::Submit as u32,
                        ..Default::default()
                    },
                    metadata: DataTransactionMetadata::new(),
                })
            })
            .collect();
        let mut data_txs_map = HashMap::new();
        data_txs_map.insert(DataLedger::Submit, data_txs);
        let body = BlockTransactions {
            data_txs: data_txs_map,
            ..Default::default()
        };
        Arc::new(SealedBlock::new_unchecked(Arc::new(header), body))
    }

    /// Cache key of a seeded header: `data_root` with the default size 0.
    fn commitment_of(data_root: H256) -> DataCommitment {
        irys_types::data_tree::data_commitment(
            &irys_types::data_tree::Geometry::TESTING,
            DataRoot(data_root),
            0,
        )
    }

    /// Seed a CachedDataRoot via the normal `cache_data_root` path, then
    /// stamp specific `block_set` / `expiry_height` values.
    fn seed_cdr(
        db: &DatabaseProvider,
        data_root: H256,
        tx_id: H256,
        block_set: Vec<H256>,
        expiry: Option<u64>,
    ) {
        let tx_header = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1 {
                id: tx_id,
                data_root: DataRoot(data_root),
                ledger_id: DataLedger::Submit as u32,
                ..Default::default()
            },
            metadata: DataTransactionMetadata::new(),
        });
        db.update_cache_eyre(|tx| {
            cache_data_root(
                tx,
                &tx_header,
                None,
                &irys_types::data_tree::Geometry::TESTING,
            )?;
            let mut cdr = tx
                .get::<CachedDataRoots>(commitment_of(data_root))?
                .expect("seed_cdr: cache_data_root must produce an entry");
            cdr.block_set = block_set;
            cdr.expiry_height = expiry;
            tx.put::<CachedDataRoots>(commitment_of(data_root), cdr)?;
            Ok(())
        })
        .unwrap();
    }

    fn read_cdr(
        db: &DatabaseProvider,
        data_root: H256,
    ) -> Option<irys_database::db_cache::CachedDataRoot> {
        db.view_cache(|tx| tx.get::<CachedDataRoots>(commitment_of(data_root)))
            .unwrap()
            .unwrap()
    }

    /// Phase 3 normal advance: an existing CDR for a Submit tx in
    /// `blocks_to_confirm` gets the new tip's `block_hash` appended and
    /// `expiry_height` cleared.
    #[tokio::test]
    async fn phase3_appends_tip_hash_and_clears_expiry_on_existing_cdr() -> eyre::Result<()> {
        let (db, _db_tmp) = open_db()?;
        let (svc, _svc_tmp) = make_service(db.clone());

        let tx_id = H256::random();
        let data_root = H256::random();
        // Pre-confirmation state: expiry set, block_set empty.
        seed_cdr(&db, data_root, tx_id, vec![], Some(99));

        let tip = make_block_header(1, H256::random(), 50, vec![tx_id]);
        let tip_hash = tip.block_hash;
        let tip_sealed = make_sealed_with_submit_txs(tip, &[(tx_id, data_root)]);

        svc.persist_metadata(
            &[],
            std::slice::from_ref(&tip_sealed),
            StreamEmission::Disabled,
        )?;

        let cdr = read_cdr(&db, data_root).expect("CDR present");
        assert_eq!(
            cdr.block_set,
            vec![tip_hash],
            "tip hash appended to block_set"
        );
        assert!(
            cdr.expiry_height.is_none(),
            "expiry cleared by Phase 3 update_data_root_block_set"
        );
        Ok(())
    }

    /// Phase 3 update-only contract: a Submit tx in `blocks_to_confirm`
    /// with no corresponding CDR row produces no CDR write.  Mirrors
    /// `update_data_root_block_set`'s "must not fabricate" doc.
    #[tokio::test]
    async fn phase3_does_not_fabricate_cdr_when_missing() -> eyre::Result<()> {
        let (db, _db_tmp) = open_db()?;
        let (svc, _svc_tmp) = make_service(db.clone());

        let tx_id = H256::random();
        let data_root = H256::random();
        // No seed_cdr call — no CDR for this data_root.

        let tip = make_block_header(1, H256::random(), 50, vec![tx_id]);
        let tip_sealed = make_sealed_with_submit_txs(tip, &[(tx_id, data_root)]);

        svc.persist_metadata(
            &[],
            std::slice::from_ref(&tip_sealed),
            StreamEmission::Disabled,
        )?;

        assert!(
            read_cdr(&db, data_root).is_none(),
            "Phase 3 must not create a CDR for a data_root the node never tracked"
        );
        Ok(())
    }

    /// Phase 1 scrub on reorg: an existing CDR carrying the orphaned
    /// block's hash has that hash removed.  `expiry_height` is left
    /// untouched per the helper's docblock — mempool re-anchor restores it.
    #[tokio::test]
    async fn phase1_scrubs_orphan_block_hash_from_cdr() -> eyre::Result<()> {
        let (db, _db_tmp) = open_db()?;
        let (svc, _svc_tmp) = make_service(db.clone());

        let tx_id = H256::random();
        let data_root = H256::random();
        let other_canonical_hash = H256::random();
        let orphan_tip = make_block_header(1, H256::random(), 50, vec![tx_id]);
        let orphan_hash = orphan_tip.block_hash;

        // CDR currently records the orphaned tip alongside another canonical
        // hash; expiry already cleared (post-confirmation).
        seed_cdr(
            &db,
            data_root,
            tx_id,
            vec![orphan_hash, other_canonical_hash],
            None,
        );

        let orphan_sealed = make_sealed_with_submit_txs(orphan_tip, &[(tx_id, data_root)]);

        svc.persist_metadata(
            std::slice::from_ref(&orphan_sealed),
            &[],
            StreamEmission::Disabled,
        )?;

        let cdr = read_cdr(&db, data_root).expect("CDR present");
        assert_eq!(
            cdr.block_set,
            vec![other_canonical_hash],
            "orphan hash scrubbed; non-orphan hash retained"
        );
        assert!(
            cdr.expiry_height.is_none(),
            "expiry_height intentionally left untouched per helper docblock"
        );
        Ok(())
    }

    /// Build a block header that carries a single tx_id in the given ledger.
    /// For ledgers not present in `new_mock_header()` (OneYear, ThirtyDay),
    /// appends the appropriate `DataTransactionLedger` entry.
    fn make_block_header_with_ledger(
        height: u64,
        previous_block_hash: H256,
        ledger: DataLedger,
        tx_id: H256,
    ) -> IrysBlockHeader {
        use irys_types::DataTransactionLedger;
        let mut header = IrysBlockHeader::new_mock_header();
        header.height = height;
        header.previous_block_hash = previous_block_hash;
        header.cumulative_diff = U256::from(height);

        match ledger {
            DataLedger::Publish | DataLedger::Submit => {
                // These ledgers are already present in new_mock_header; just set tx_ids.
                let entry = &mut header.data_ledgers[ledger as usize];
                entry.tx_ids = H256List(vec![tx_id]);
            }
            DataLedger::OneYear | DataLedger::ThirtyDay => {
                header.data_ledgers.push(DataTransactionLedger {
                    ledger_id: ledger.into(),
                    tx_root: H256::zero(),
                    tx_ids: H256List(vec![tx_id]),
                    total_chunks: 0,
                    expires: Some(10),
                    proofs: None,
                    required_proof_count: None,
                });
            }
        }
        header.test_sign();
        header
    }

    /// Wrap a header in a `SealedBlock` whose body carries a single
    /// `DataTransactionHeader` for `tx_id` in `ledger`.
    fn make_sealed_single_ledger_tx(
        header: IrysBlockHeader,
        ledger: DataLedger,
        tx_id: H256,
    ) -> Arc<SealedBlock> {
        let tx_header = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1 {
                id: tx_id,
                data_root: DataRoot(H256::random()),
                ledger_id: ledger as u32,
                ..Default::default()
            },
            metadata: DataTransactionMetadata::new(),
        });
        let mut data_txs_map = HashMap::new();
        data_txs_map.insert(ledger, vec![tx_header]);
        let body = BlockTransactions {
            data_txs: data_txs_map,
            ..Default::default()
        };
        Arc::new(SealedBlock::new_unchecked(Arc::new(header), body))
    }

    /// Wrap a header in a `SealedBlock` whose body carries the same tx_id in
    /// both Submit and Publish. This models a same-block promotion.
    fn make_sealed_same_block_submit_publish_promotion(
        mut header: IrysBlockHeader,
        tx_id: H256,
        data_root: H256,
    ) -> Arc<SealedBlock> {
        header.data_ledgers[DataLedger::Publish].tx_ids = H256List(vec![tx_id]);
        header.data_ledgers[DataLedger::Submit].tx_ids = H256List(vec![tx_id]);

        let tx_header = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1 {
                id: tx_id,
                data_root: DataRoot(data_root),
                // Submit-ledger entries already carry Publish-targeting txs.
                ledger_id: DataLedger::Publish as u32,
                // The index rejects a zero data size. One byte is enough:
                // this fixture checks inclusion heights, not chunk totals.
                data_size: 1,
                ..Default::default()
            },
            metadata: DataTransactionMetadata::new(),
        });

        let mut data_txs_map = HashMap::new();
        data_txs_map.insert(DataLedger::Publish, vec![tx_header.clone()]);
        data_txs_map.insert(DataLedger::Submit, vec![tx_header]);

        let body = BlockTransactions {
            data_txs: data_txs_map,
            ..Default::default()
        };
        Arc::new(SealedBlock::new_unchecked(Arc::new(header), body))
    }

    fn read_data_tx_metadata(
        db: &DatabaseProvider,
        tx_id: &H256,
    ) -> Option<DataTransactionMetadata> {
        db.view(|tx| irys_database::get_data_tx_metadata(tx, tx_id))
            .unwrap()
            .unwrap()
    }

    fn read_commitment_tx_metadata(
        db: &DatabaseProvider,
        tx_id: &H256,
    ) -> Option<irys_types::CommitmentTransactionMetadata> {
        db.view(|tx| irys_database::get_commitment_tx_metadata(tx, tx_id))
            .unwrap()
            .unwrap()
    }

    /// Build a signed header whose `SystemLedger::Commitment` ledger lists
    /// `commitment_tx_ids` (what `header.commitment_tx_ids()` reads). Data
    /// ledgers are left empty so an empty body is header/body-consistent.
    fn make_commitment_header(
        height: u64,
        previous_block_hash: H256,
        commitment_tx_ids: Vec<H256>,
    ) -> IrysBlockHeader {
        use irys_types::SystemTransactionLedger;
        let mut header = IrysBlockHeader::new_mock_header();
        header.height = height;
        header.previous_block_hash = previous_block_hash;
        header.cumulative_diff = U256::from(height);
        header.system_ledgers = vec![SystemTransactionLedger {
            ledger_id: SystemLedger::Commitment as u32,
            tx_ids: H256List(commitment_tx_ids),
        }];
        header.test_sign();
        header
    }

    /// Wrap a commitment header in a `SealedBlock` with an empty body. The
    /// commitment-metadata paths under test read tx_ids from the header's
    /// system ledger, not the body.
    fn make_sealed_commitment(header: IrysBlockHeader) -> Arc<SealedBlock> {
        Arc::new(SealedBlock::new_unchecked(
            Arc::new(header),
            BlockTransactions::default(),
        ))
    }

    /// Seed a commitment dedup row (`IrysCommitmentTxMetadata.included_height`)
    /// at `height`, modeling a prior inclusion.
    fn seed_commitment_included_height(db: &DatabaseProvider, tx_id: H256, height: u64) {
        db.update_eyre(|tx| {
            irys_database::set_commitment_tx_included_height(tx, &tx_id, height)?;
            Ok(())
        })
        .unwrap();
    }

    // ---- commitment included_height: epoch-block skip tests ----
    //
    // Invariant: `included_height` names the block that INCLUDED a commitment,
    // never the (non-genesis) epoch block that later APPLIED it. Epoch blocks
    // re-list every commitment of the epoch as a rollup, so their
    // confirmation/migration must not create, overwrite, or delete commitment
    // dedup rows — otherwise an epoch-boundary reorg would strand or move rows
    // whose true inclusions remain canonical below the fork point.

    /// Confirming a non-genesis epoch block must neither overwrite an existing
    /// commitment row nor create a new one.
    #[tokio::test]
    async fn persist_metadata_epoch_confirm_does_not_write_commitment_rows() -> eyre::Result<()> {
        let (db, _db_tmp) = open_db()?;
        let (svc, _svc_tmp) = make_service(db.clone());
        let epoch_len = ConsensusConfig::testing().epoch.num_blocks_in_epoch;

        // A commitment truly included earlier at a non-epoch height.
        let included_commitment = H256::random();
        let true_inclusion_height = 5_u64;
        seed_commitment_included_height(&db, included_commitment, true_inclusion_height);

        // A commitment with no prior row (never included before this rollup).
        let fresh_commitment = H256::random();

        // Epoch block E re-lists both as a rollup at height = epoch_len.
        let epoch_block = make_commitment_header(
            epoch_len,
            H256::random(),
            vec![included_commitment, fresh_commitment],
        );
        let epoch_sealed = make_sealed_commitment(epoch_block);

        svc.persist_metadata(
            &[],
            std::slice::from_ref(&epoch_sealed),
            StreamEmission::Disabled,
        )?;

        assert_eq!(
            read_commitment_tx_metadata(&db, &included_commitment)
                .expect("row must still exist")
                .included_height,
            Some(true_inclusion_height),
            "epoch-block confirm must not overwrite the true inclusion height",
        );
        assert!(
            read_commitment_tx_metadata(&db, &fresh_commitment).is_none(),
            "epoch-block confirm must not create a commitment row",
        );
        Ok(())
    }

    /// Orphaning a non-genesis epoch block (in `blocks_to_clear`) must not
    /// delete commitment rows whose true inclusion remains canonical below the
    /// fork point.
    #[tokio::test]
    async fn persist_metadata_epoch_orphan_does_not_delete_commitment_rows() -> eyre::Result<()> {
        let (db, _db_tmp) = open_db()?;
        let (svc, _svc_tmp) = make_service(db.clone());
        let epoch_len = ConsensusConfig::testing().epoch.num_blocks_in_epoch;

        let included_commitment = H256::random();
        let true_inclusion_height = 5_u64;
        seed_commitment_included_height(&db, included_commitment, true_inclusion_height);

        let epoch_block =
            make_commitment_header(epoch_len, H256::random(), vec![included_commitment]);
        let epoch_sealed = make_sealed_commitment(epoch_block);

        // Orphan the epoch block.
        svc.persist_metadata(
            std::slice::from_ref(&epoch_sealed),
            &[],
            StreamEmission::Disabled,
        )?;

        assert_eq!(
            read_commitment_tx_metadata(&db, &included_commitment)
                .expect("row must survive an epoch-block orphan")
                .included_height,
            Some(true_inclusion_height),
            "orphaning an epoch block must not delete the dedup row",
        );
        Ok(())
    }

    /// Regression guard: orphaning a NON-epoch inclusion block still clears its
    /// commitment rows (the stranded-row self-heal / last-write-wins path is
    /// preserved for inclusion blocks).
    #[tokio::test]
    async fn persist_metadata_non_epoch_orphan_still_clears_commitment_rows() -> eyre::Result<()> {
        let (db, _db_tmp) = open_db()?;
        let (svc, _svc_tmp) = make_service(db.clone());

        let commitment = H256::random();
        let height = 5_u64; // non-epoch (5 % 100 != 0)
        seed_commitment_included_height(&db, commitment, height);

        let block = make_commitment_header(height, H256::random(), vec![commitment]);
        let sealed = make_sealed_commitment(block);

        svc.persist_metadata(std::slice::from_ref(&sealed), &[], StreamEmission::Disabled)?;

        assert!(
            read_commitment_tx_metadata(&db, &commitment).is_none(),
            "orphaning a non-epoch inclusion block must still clear its commitment row",
        );
        Ok(())
    }

    /// Genesis (height 0) is excluded from the epoch skip: it genuinely
    /// first-includes its commitments, so orphaning it clears the dedup row like
    /// any inclusion block. Metadata is written at migration (`persist_block`),
    /// so we seed the migrated row, then orphan. (The genesis migration write is
    /// covered by `persist_block_epoch_block_skips_commitment_included_height`.)
    #[tokio::test]
    async fn persist_metadata_genesis_orphan_clears_commitment_rows() -> eyre::Result<()> {
        let (db, _db_tmp) = open_db()?;
        let (svc, _svc_tmp) = make_service(db.clone());

        let commitment = H256::random();
        let genesis = make_commitment_header(0, H256::zero(), vec![commitment]);
        let genesis_sealed = make_sealed_commitment(genesis);

        // Migrated state: genesis wrote its commitment dedup row at migration.
        seed_commitment_included_height(&db, commitment, 0);

        svc.persist_metadata(
            std::slice::from_ref(&genesis_sealed),
            &[],
            StreamEmission::Disabled,
        )?;
        assert!(
            read_commitment_tx_metadata(&db, &commitment).is_none(),
            "genesis orphan clears the commitment dedup row (height 0 not epoch-skipped)",
        );
        Ok(())
    }

    /// Migration (`persist_block`) of a non-genesis epoch block must not write
    /// commitment `included_height`, while genesis migration still does.
    /// Uses `num_blocks_in_epoch = 1` so height 1 is an epoch block reachable
    /// after seeding only genesis (avoids seeding a full 100-block index).
    #[tokio::test]
    async fn persist_block_epoch_block_skips_commitment_included_height() -> eyre::Result<()> {
        let (db, _db_tmp) = open_db()?;
        let (svc, _svc_tmp) = make_service_with_epoch(db.clone(), 1);

        // Genesis (height 0) is not skipped: migrating it writes the row.
        let genesis_commitment = H256::random();
        let genesis = make_commitment_header(0, H256::zero(), vec![genesis_commitment]);
        let genesis_sealed = make_sealed_commitment(genesis);
        svc.persist_block(genesis_sealed.as_ref(), false)?;
        assert_eq!(
            read_commitment_tx_metadata(&db, &genesis_commitment).and_then(|m| m.included_height),
            Some(0),
            "genesis migration writes commitment included_height",
        );

        // Epoch block at height 1 (num_blocks_in_epoch = 1): migrating it must
        // NOT write the commitment row.
        let epoch_commitment = H256::random();
        let epoch_block = make_commitment_header(
            1,
            genesis_sealed.header().block_hash,
            vec![epoch_commitment],
        );
        let epoch_sealed = make_sealed_commitment(epoch_block);
        svc.persist_block(epoch_sealed.as_ref(), false)?;
        assert!(
            read_commitment_tx_metadata(&db, &epoch_commitment).is_none(),
            "migration of a non-genesis epoch block must not write commitment included_height",
        );
        Ok(())
    }

    // ---- included_height / promoted_height correctness tests ----

    /// Migration saves the leaves that rebuild the block's tx_root.
    #[tokio::test]
    async fn persist_block_saves_the_tx_root_leaves() -> eyre::Result<()> {
        let (db, _db_tmp) = open_db()?;
        let (svc, _svc_tmp) = make_service(db.clone());
        let ledger_id = DataLedger::Submit.get_id();
        let txs: Vec<DataTransactionHeader> = [1_u64, 3, 2]
            .into_iter()
            .map(|chunks| {
                DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
                    tx: DataTransactionHeaderV1 {
                        id: H256::random(),
                        data_root: DataRoot(H256::random()),
                        data_size: chunks * svc.chunk_size,
                        ..Default::default()
                    },
                    metadata: DataTransactionMetadata::new(),
                })
            })
            .collect();
        let header = make_block_header(0, H256::zero(), 0, txs.iter().map(|tx| tx.id).collect());
        let block_hash = header.block_hash;
        let tx_root =
            DataTransactionLedger::compute_tx_root(ledger_id, &txs, &svc.data_tree_geometry)?;
        let body = BlockTransactions {
            data_txs: HashMap::from([(DataLedger::Submit, txs)]),
            ..Default::default()
        };
        let sealed = SealedBlock::new_unchecked(Arc::new(header), body);

        svc.persist_block(&sealed, false)?;

        let read = |ledger_id| {
            db.view_eyre(|tx| {
                irys_database::tx_root_leaves::tx_root_leaves(tx, &block_hash, ledger_id)
            })
        };
        let leaves = read(ledger_id)?.expect("Submit leaves are saved");
        let tree =
            irys_types::data_tree::TxRootTree::<irys_types::data_tree::TxRootDomain>::from_leaves(
                &leaves,
            )?;
        assert_eq!(*tree.root().as_bytes(), tx_root.0);
        assert_eq!(read(DataLedger::Publish.get_id())?, None);
        Ok(())
    }

    /// The leaves only make receipts cheaper, so migration continues without them.
    #[tokio::test]
    async fn persist_block_continues_when_the_leaves_cannot_be_built() -> eyre::Result<()> {
        let (db, _db_tmp) = open_db()?;
        let (svc, _svc_tmp) = make_service(db.clone());
        let tx_id = H256::random();
        // Genesis Publish skips BlockIndex chunk-total validation, while `data_size` 0
        // still causes `tx_root_leaves` to fail and be skipped with a warning.
        let submit_header =
            make_block_header_with_ledger(0, H256::zero(), DataLedger::Submit, tx_id);
        db.update_eyre(|tx| {
            write_data_ledger_metadata(tx, &submit_header.data_ledgers, 0)?;
            Ok(())
        })?;
        let header = make_block_header_with_ledger(0, H256::zero(), DataLedger::Publish, tx_id);
        let block_hash = header.block_hash;
        let tx = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1 {
                id: tx_id,
                data_root: DataRoot(H256::random()),
                data_size: 0,
                ..Default::default()
            },
            metadata: DataTransactionMetadata::new(),
        });
        let body = BlockTransactions {
            data_txs: HashMap::from([(DataLedger::Publish, vec![tx])]),
            ..Default::default()
        };
        let sealed = SealedBlock::new_unchecked(Arc::new(header), body);

        svc.persist_block(&sealed, false)?;

        db.view_eyre(|tx| {
            assert!(block_header_by_hash(tx, &block_hash, false)?.is_some());
            let leaves = irys_database::tx_root_leaves::tx_root_leaves(
                tx,
                &block_hash,
                DataLedger::Publish.get_id(),
            )?;
            assert_eq!(leaves, None);
            Ok(())
        })
    }

    /// Saving `IrysTxRootLeaves` runs in a separate best-effort transaction after
    /// the canonical block commit, so a write failure there must not abort
    /// migration or roll back the block header / tx metadata.
    #[tokio::test]
    async fn persist_block_succeeds_when_saving_tx_root_leaves_fails() -> eyre::Result<()> {
        let (db, _db_tmp) = open_db()?;
        let (svc, _svc_tmp) = make_service(db.clone());
        let ledger_id = DataLedger::Submit.get_id();
        let tx = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1 {
                id: H256::random(),
                data_root: DataRoot(H256::random()),
                data_size: 2 * svc.chunk_size,
                ..Default::default()
            },
            metadata: DataTransactionMetadata::new(),
        });
        let tx_id = tx.id;
        let header = make_block_header(0, H256::zero(), 0, vec![tx_id]);
        let block_hash = header.block_hash;
        let body = BlockTransactions {
            data_txs: HashMap::from([(DataLedger::Submit, vec![tx])]),
            ..Default::default()
        };
        let sealed = SealedBlock::new_unchecked(Arc::new(header), body);

        let mut leaf_writer_called = false;
        svc.persist_block_inner(&sealed, false, |called_hash, called_leaves| {
            leaf_writer_called = true;
            assert_eq!(called_hash, block_hash);
            assert_eq!(called_leaves.len(), 1);
            assert_eq!(called_leaves[0].0, ledger_id);
            Err(eyre::eyre!("simulated mdbx put failure"))
        })?;
        assert!(leaf_writer_called);

        db.view_eyre(|tx| {
            assert!(block_header_by_hash(tx, &block_hash, false)?.is_some());
            assert!(tx_header_by_txid(tx, &tx_id)?.is_some());
            assert_eq!(
                irys_database::canonical_submit_height(tx, &tx_id, 0)?,
                Some(0)
            );
            assert_eq!(
                irys_database::tx_root_leaves::tx_root_leaves(tx, &block_hash, ledger_id)?,
                None
            );
            Ok(())
        })
    }

    /// Submit→Publish promotion: after confirming in a Submit block at height H,
    /// then a Publish block at height H+N, `included_height` must still be H
    /// and `promoted_height` must be H+N.
    #[tokio::test]
    async fn submit_to_publish_promotion_preserves_included_height() -> eyre::Result<()> {
        let (db, _db_tmp) = open_db()?;
        let (_svc, _svc_tmp) = make_service(db.clone());

        let tx_id = H256::random();
        let submit_height = 1_u64;
        let publish_height = 5_u64;

        // Migrate the Submit-ledger block at height 1 (metadata is written at
        // migration via `write_data_ledger_metadata`, never at confirmation).
        let submit_header =
            make_block_header_with_ledger(submit_height, H256::random(), DataLedger::Submit, tx_id);
        db.update_eyre(|tx| {
            write_data_ledger_metadata(tx, &submit_header.data_ledgers, submit_height)?;
            Ok(())
        })?;

        // Migrate the Publish-ledger block promoting the same tx at height 5
        let publish_header = make_block_header_with_ledger(
            publish_height,
            H256::random(),
            DataLedger::Publish,
            tx_id,
        );
        db.update_eyre(|tx| {
            write_data_ledger_metadata(tx, &publish_header.data_ledgers, publish_height)?;
            Ok(())
        })?;

        let meta = read_data_tx_metadata(&db, &tx_id).expect("metadata must exist after migration");
        assert_eq!(
            meta.included_height,
            Some(submit_height),
            "included_height must stay at Submit-block height, not be overwritten by Publish"
        );
        assert_eq!(
            meta.promoted_height,
            Some(publish_height),
            "promoted_height must be set to Publish-block height"
        );
        Ok(())
    }

    /// Same-block Submit→Publish promotion at migration: the term-ledger
    /// metadata write must happen before the Publish write so `promoted_height`
    /// can be set in the same transaction. (Covered via `persist_block` — the
    /// real migration path — below.)
    #[tokio::test]
    async fn persist_block_same_block_submit_publish_promotion_sets_both_heights()
    -> eyre::Result<()> {
        let (db, _db_tmp) = open_db()?;
        let (svc, _svc_tmp) = make_service(db.clone());

        let tx_id = H256::random();
        let data_root = H256::random();

        // Height 0 avoids block-index continuity requirements in this focused
        // unit test while still exercising the metadata write ordering.
        let header = make_block_header(0, H256::zero(), 50, vec![tx_id]);
        let sealed = make_sealed_same_block_submit_publish_promotion(header, tx_id, data_root);

        svc.persist_block(sealed.as_ref(), false)?;

        let meta = read_data_tx_metadata(&db, &tx_id).expect("metadata must exist after migration");
        assert_eq!(meta.included_height, Some(0));
        assert_eq!(meta.promoted_height, Some(0));
        Ok(())
    }

    /// Direct inclusion in a term ledger (no prior Submit):
    /// `included_height` is set, `promoted_height` stays `None`.
    #[rstest::rstest]
    #[case::oneyear(DataLedger::OneYear, 3_u64)]
    #[case::thirtyday(DataLedger::ThirtyDay, 7_u64)]
    #[tokio::test]
    async fn direct_inclusion_sets_included_height(
        #[case] ledger: DataLedger,
        #[case] height: u64,
    ) -> eyre::Result<()> {
        let (db, _db_tmp) = open_db()?;
        let (_svc, _svc_tmp) = make_service(db.clone());

        let tx_id = H256::random();

        let header = make_block_header_with_ledger(height, H256::random(), ledger, tx_id);
        db.update_eyre(|tx| {
            write_data_ledger_metadata(tx, &header.data_ledgers, height)?;
            Ok(())
        })?;

        let meta = read_data_tx_metadata(&db, &tx_id).expect("metadata must exist after migration");
        assert_eq!(meta.included_height, Some(height));
        assert_eq!(meta.promoted_height, None);
        Ok(())
    }

    /// Root-fix guard: `persist_metadata` (confirmation, depth 0) writes NO
    /// canonical tx metadata — `IrysDataTxMetadata` / `IrysCommitmentTxMetadata`
    /// are written only at migration (`persist_block`). It still maintains the
    /// non-consensus `block_set` hint. Writing canonical metadata at confirmation
    /// would let an orphaned tip strand a row that a later block migrating at the
    /// same height reads as canonical.
    #[tokio::test]
    async fn confirm_does_not_write_canonical_metadata() -> eyre::Result<()> {
        let (db, _db_tmp) = open_db()?;
        let (svc, _svc_tmp) = make_service(db.clone());

        // A Submit-ledger data tx with a pre-existing CDR (Phase 3 is update-only).
        let tx_id = H256::random();
        let data_root = H256::random();
        seed_cdr(&db, data_root, tx_id, vec![], None);
        let header = make_block_header(1, H256::random(), 50, vec![tx_id]);
        let block_hash = header.block_hash;
        let sealed = make_sealed_with_submit_txs(header, &[(tx_id, data_root)]);

        // A commitment tx in a separate confirmed block.
        let commitment = H256::random();
        let commitment_sealed =
            make_sealed_commitment(make_commitment_header(2, H256::random(), vec![commitment]));

        svc.persist_metadata(&[], &[sealed, commitment_sealed], StreamEmission::Disabled)?;

        // No canonical metadata written at confirmation.
        assert!(
            read_data_tx_metadata(&db, &tx_id).is_none(),
            "confirmation must NOT write IrysDataTxMetadata (written at migration only)"
        );
        assert!(
            read_commitment_tx_metadata(&db, &commitment).is_none(),
            "confirmation must NOT write IrysCommitmentTxMetadata (written at migration only)"
        );

        // But the non-consensus block_set hint IS maintained (Phase 3).
        let cdr = read_cdr(&db, data_root).expect("CDR present");
        assert!(
            cdr.block_set.contains(&block_hash),
            "confirmation still maintains the block_set hint the ingress pipeline needs"
        );
        Ok(())
    }

    /// Phase 1 orphan of Publish promotion only:
    /// tx confirmed in Submit at H, promoted in Publish at H+N.
    /// Orphan the Publish block. `included_height` must stay at H; `promoted_height` cleared.
    #[tokio::test]
    async fn phase1_orphan_publish_only_preserves_submit_included_height() -> eyre::Result<()> {
        let (db, _db_tmp) = open_db()?;
        let (svc, _svc_tmp) = make_service(db.clone());

        let tx_id = H256::random();
        let submit_height = 2_u64;
        let publish_height = 8_u64;

        // Migrate the Submit block at height 2 (metadata written at migration)
        let submit_header =
            make_block_header_with_ledger(submit_height, H256::random(), DataLedger::Submit, tx_id);
        db.update_eyre(|tx| {
            write_data_ledger_metadata(tx, &submit_header.data_ledgers, submit_height)?;
            Ok(())
        })?;

        // Migrate the Publish block promoting the tx at height 8
        let publish_header = make_block_header_with_ledger(
            publish_height,
            H256::random(),
            DataLedger::Publish,
            tx_id,
        );
        let publish_sealed =
            make_sealed_single_ledger_tx(publish_header, DataLedger::Publish, tx_id);
        db.update_eyre(|tx| {
            write_data_ledger_metadata(tx, &publish_sealed.header().data_ledgers, publish_height)?;
            Ok(())
        })?;

        // Verify both are set
        let meta = read_data_tx_metadata(&db, &tx_id).unwrap();
        assert_eq!(meta.included_height, Some(submit_height));
        assert_eq!(meta.promoted_height, Some(publish_height));

        // Orphan the Publish block only
        svc.persist_metadata(
            std::slice::from_ref(&publish_sealed),
            &[],
            StreamEmission::Disabled,
        )?;

        let meta = read_data_tx_metadata(&db, &tx_id)
            .expect("row must still exist: included_height is preserved");
        assert_eq!(
            meta.included_height,
            Some(submit_height),
            "Submit-block included_height must survive Publish-block orphan"
        );
        assert_eq!(
            meta.promoted_height, None,
            "promoted_height must be cleared by Phase 1"
        );
        Ok(())
    }

    /// Phase 1 orphan of Submit confirmation: tx in Submit at H.
    /// Orphan that block. `included_height` cleared, row deleted.
    #[tokio::test]
    async fn phase1_orphan_submit_clears_included_height_and_deletes_row() -> eyre::Result<()> {
        let (db, _db_tmp) = open_db()?;
        let (svc, _svc_tmp) = make_service(db.clone());

        let tx_id = H256::random();
        let height = 4_u64;

        let header =
            make_block_header_with_ledger(height, H256::random(), DataLedger::Submit, tx_id);
        let sealed = make_sealed_single_ledger_tx(header, DataLedger::Submit, tx_id);
        // Migrated state: the Submit block wrote its metadata at migration.
        db.update_eyre(|tx| {
            write_data_ledger_metadata(tx, &sealed.header().data_ledgers, height)?;
            Ok(())
        })?;

        // Verify it exists
        assert!(read_data_tx_metadata(&db, &tx_id).is_some());

        // Orphan it
        svc.persist_metadata(std::slice::from_ref(&sealed), &[], StreamEmission::Disabled)?;

        assert!(
            read_data_tx_metadata(&db, &tx_id).is_none(),
            "row must be deleted when Submit-block is orphaned"
        );
        Ok(())
    }

    /// Phase 1 orphan of a term-ledger confirmation: tx in `ledger` at H.
    /// Orphan. `included_height` cleared and the row is deleted.
    #[rstest::rstest]
    #[case::oneyear(DataLedger::OneYear, 6_u64)]
    #[case::thirtyday(DataLedger::ThirtyDay, 9_u64)]
    #[tokio::test]
    async fn phase1_orphan_term_ledger_clears_included_height(
        #[case] ledger: DataLedger,
        #[case] height: u64,
    ) -> eyre::Result<()> {
        let (db, _db_tmp) = open_db()?;
        let (svc, _svc_tmp) = make_service(db.clone());

        let tx_id = H256::random();

        let header = make_block_header_with_ledger(height, H256::random(), ledger, tx_id);
        let sealed = make_sealed_single_ledger_tx(header, ledger, tx_id);
        // Migrated state: the term-ledger block wrote its metadata at migration.
        db.update_eyre(|tx| {
            write_data_ledger_metadata(tx, &sealed.header().data_ledgers, height)?;
            Ok(())
        })?;

        assert!(read_data_tx_metadata(&db, &tx_id).is_some());

        svc.persist_metadata(std::slice::from_ref(&sealed), &[], StreamEmission::Disabled)?;

        assert!(
            read_data_tx_metadata(&db, &tx_id).is_none(),
            "row must be deleted when {ledger:?}-block is orphaned"
        );
        Ok(())
    }

    /// Phase 1 + Phase 3 ordering: a Submit tx appears in both the orphaned
    /// block (`blocks_to_clear`) and the new canonical block
    /// (`blocks_to_confirm`).  Phase 1 must run before Phase 3 so the
    /// orphan hash is scrubbed first and the new canonical hash appended
    /// second — final state has only the new canonical hash.
    ///
    /// Guards the ordering invariant: if the phases were swapped, the
    /// new canonical hash would be appended, then the orphan hash
    /// scrubbed (no effect), leaving both hashes present.  Worse, if
    /// they referenced the same hash by accident the final state could
    /// be empty.
    #[tokio::test]
    async fn phase1_before_phase3_for_overlapping_tx() -> eyre::Result<()> {
        let (db, _db_tmp) = open_db()?;
        let (svc, _svc_tmp) = make_service(db.clone());

        let tx_id = H256::random();
        let data_root = H256::random();
        let orphan = make_block_header(1, H256::random(), 50, vec![tx_id]);
        let orphan_hash = orphan.block_hash;
        let new_canonical = make_block_header(1, H256::random(), 50, vec![tx_id]);
        let new_canonical_hash = new_canonical.block_hash;
        // Distinct hashes — they're constructed with different parents so
        // even with otherwise identical contents the headers diverge.
        assert_ne!(orphan_hash, new_canonical_hash);

        // CDR currently records only the orphaned hash.
        seed_cdr(&db, data_root, tx_id, vec![orphan_hash], None);

        let orphan_sealed = make_sealed_with_submit_txs(orphan, &[(tx_id, data_root)]);
        let new_canonical_sealed =
            make_sealed_with_submit_txs(new_canonical, &[(tx_id, data_root)]);

        svc.persist_metadata(
            std::slice::from_ref(&orphan_sealed),
            std::slice::from_ref(&new_canonical_sealed),
            StreamEmission::Disabled,
        )?;

        let cdr = read_cdr(&db, data_root).expect("CDR present");
        assert_eq!(
            cdr.block_set,
            vec![new_canonical_hash],
            "orphan scrubbed then new canonical appended; final state has only the new hash"
        );
        assert!(
            cdr.expiry_height.is_none(),
            "expiry remains cleared post-Phase 3"
        );
        Ok(())
    }

    /// Multi-block reorg: both `blocks_to_clear` and `blocks_to_confirm` have
    /// length 2 in a single `persist_metadata` call.
    ///
    /// Guards atomicity across the loop: an early `?` exit, off-by-one, or
    /// phase ordering bug would leave one of the two txs in a stale state.
    #[tokio::test]
    async fn persist_metadata_multi_block_reorg_handles_both_slices() -> eyre::Result<()> {
        let (db, _db_tmp) = open_db()?;
        let (svc, _svc_tmp) = make_service(db.clone());

        // Two distinct tx_id / data_root pairs.
        let tx_id_a = H256::random();
        let data_root_a = H256::random();
        let tx_id_b = H256::random();
        let data_root_b = H256::random();

        // Build orphan blocks (different hashes via different previous_block_hash).
        let orphan1 = make_block_header(1, H256::random(), 50, vec![tx_id_a]);
        let orphan1_hash = orphan1.block_hash;
        let orphan2 = make_block_header(2, orphan1.block_hash, 50, vec![tx_id_b]);
        let orphan2_hash = orphan2.block_hash;

        // Seed CDRs with orphan hashes in block_set and a non-None expiry_height.
        seed_cdr(&db, data_root_a, tx_id_a, vec![orphan1_hash], Some(10));
        seed_cdr(&db, data_root_b, tx_id_b, vec![orphan2_hash], Some(20));

        // Pre-write IrysDataTxMetadata rows with included_height = Some(orphan_height).
        db.update_eyre(|tx| {
            irys_database::batch_set_data_tx_included_height(tx, &[tx_id_a], 1)?;
            irys_database::batch_set_data_tx_included_height(tx, &[tx_id_b], 2)?;
            Ok(())
        })?;

        // Build canonical blocks on the new fork.
        let new1 = make_block_header(10, H256::random(), 50, vec![tx_id_a]);
        let new1_hash = new1.block_hash;
        let new2 = make_block_header(11, new1.block_hash, 50, vec![tx_id_b]);
        let new2_hash = new2.block_hash;

        let orphan1_sealed = make_sealed_with_submit_txs(orphan1, &[(tx_id_a, data_root_a)]);
        let orphan2_sealed = make_sealed_with_submit_txs(orphan2, &[(tx_id_b, data_root_b)]);
        let new1_sealed = make_sealed_with_submit_txs(new1, &[(tx_id_a, data_root_a)]);
        let new2_sealed = make_sealed_with_submit_txs(new2, &[(tx_id_b, data_root_b)]);

        // Single call with both slices of length 2.
        svc.persist_metadata(
            &[orphan1_sealed, orphan2_sealed],
            &[new1_sealed, new2_sealed],
            StreamEmission::Disabled,
        )?;

        // Phase 1 cleared the orphaned rows. Confirmation no longer re-writes
        // canonical metadata — the new-fork blocks write their own
        // `included_height` when they migrate — so both rows are absent here.
        assert!(
            read_data_tx_metadata(&db, &tx_id_a).is_none(),
            "tx_a metadata cleared on reorg; re-written only when the new fork migrates"
        );
        assert!(
            read_data_tx_metadata(&db, &tx_id_b).is_none(),
            "tx_b metadata cleared on reorg; re-written only when the new fork migrates"
        );

        // Phase 1 scrubbed orphan hashes; Phase 3 appended new canonical hashes.
        let cdr_a = read_cdr(&db, data_root_a).expect("CDR A present");
        assert!(
            !cdr_a.block_set.contains(&orphan1_hash),
            "orphan1 hash must be scrubbed from CDR A"
        );
        assert!(
            cdr_a.block_set.contains(&new1_hash),
            "new1 hash must be appended to CDR A"
        );
        assert!(
            cdr_a.expiry_height.is_none(),
            "CDR A expiry cleared by Phase 3"
        );

        let cdr_b = read_cdr(&db, data_root_b).expect("CDR B present");
        assert!(
            !cdr_b.block_set.contains(&orphan2_hash),
            "orphan2 hash must be scrubbed from CDR B"
        );
        assert!(
            cdr_b.block_set.contains(&new2_hash),
            "new2 hash must be appended to CDR B"
        );
        assert!(
            cdr_b.expiry_height.is_none(),
            "CDR B expiry cleared by Phase 3"
        );

        Ok(())
    }

    /// Multi-block reorg where one cleared tx is permanently orphaned —
    /// present in `blocks_to_clear` but NOT re-confirmed in
    /// `blocks_to_confirm`.  Companion to
    /// `persist_metadata_multi_block_reorg_handles_both_slices`, which only
    /// asserts the re-confirmation case.
    ///
    /// Expected post-state for the permanently-orphaned tx:
    ///   - Metadata row fully deleted (Phase 1 term-ledger unconditional
    ///     delete; no Phase 2 recreation).
    ///   - CDR has the orphan block hash scrubbed (Phase 1) but no new hash
    ///     appended (Phase 3 only touches CDRs whose tx is in
    ///     `blocks_to_confirm`).
    ///   - CDR `expiry_height` is left untouched — the mempool reorg
    ///     re-anchor path (`handle_confirmed_data_tx_reorg`) is responsible
    ///     for refreshing it once the orphaned tx is re-ingested.
    #[tokio::test]
    async fn persist_metadata_multi_block_reorg_permanent_orphan() -> eyre::Result<()> {
        let (db, _db_tmp) = open_db()?;
        let (svc, _svc_tmp) = make_service(db.clone());

        let tx_id_a = H256::random();
        let data_root_a = H256::random();
        let tx_id_b = H256::random();
        let data_root_b = H256::random();

        // Orphan fork: orphan1 carries tx_a, orphan2 carries tx_b.
        let orphan1 = make_block_header(1, H256::random(), 50, vec![tx_id_a]);
        let orphan1_hash = orphan1.block_hash;
        let orphan2 = make_block_header(2, orphan1.block_hash, 50, vec![tx_id_b]);
        let orphan2_hash = orphan2.block_hash;

        // Seed CDRs and pre-write included_height as if both txs were once
        // confirmed on the orphan fork.
        seed_cdr(&db, data_root_a, tx_id_a, vec![orphan1_hash], Some(10));
        seed_cdr(&db, data_root_b, tx_id_b, vec![orphan2_hash], Some(20));
        db.update_eyre(|tx| {
            irys_database::batch_set_data_tx_included_height(tx, &[tx_id_a], 1)?;
            irys_database::batch_set_data_tx_included_height(tx, &[tx_id_b], 2)?;
            Ok(())
        })?;

        // New canonical fork re-confirms ONLY tx_a.  tx_b is permanently orphaned.
        let new1 = make_block_header(10, H256::random(), 50, vec![tx_id_a]);
        let new1_hash = new1.block_hash;

        let orphan1_sealed = make_sealed_with_submit_txs(orphan1, &[(tx_id_a, data_root_a)]);
        let orphan2_sealed = make_sealed_with_submit_txs(orphan2, &[(tx_id_b, data_root_b)]);
        let new1_sealed = make_sealed_with_submit_txs(new1, &[(tx_id_a, data_root_a)]);

        svc.persist_metadata(
            &[orphan1_sealed, orphan2_sealed],
            &[new1_sealed],
            StreamEmission::Disabled,
        )?;

        // tx_a: cleared by Phase 1. Confirmation no longer re-writes metadata,
        // so it's absent until the new fork migrates — the re-confirmation is
        // visible only in the CDR block_set below.
        assert!(
            read_data_tx_metadata(&db, &tx_id_a).is_none(),
            "tx_a metadata cleared on reorg; re-written only when the new fork migrates"
        );

        // tx_b: row deleted by Phase 1 (permanently orphaned, never re-confirmed).
        assert!(
            read_data_tx_metadata(&db, &tx_id_b).is_none(),
            "permanently-orphaned tx_b metadata row must be deleted"
        );

        // CDR A: re-confirmation path — orphan scrubbed, new canonical hash
        // appended, expiry cleared by Phase 3.
        let cdr_a = read_cdr(&db, data_root_a).expect("CDR A present");
        assert!(!cdr_a.block_set.contains(&orphan1_hash));
        assert!(cdr_a.block_set.contains(&new1_hash));
        assert!(cdr_a.expiry_height.is_none());

        // CDR B: permanent-orphan path — orphan hash scrubbed, no new hash
        // appended (Phase 3 doesn't run for un-re-confirmed txs).  Block_set
        // is now empty, but expiry_height stays at the pre-reorg value
        // because Phase 3 never executed for this CDR.
        let cdr_b = read_cdr(&db, data_root_b).expect("CDR B present");
        assert!(
            !cdr_b.block_set.contains(&orphan2_hash),
            "orphan2 hash must be scrubbed from CDR B"
        );
        assert!(
            cdr_b.block_set.is_empty(),
            "CDR B block_set must be empty after permanent-orphan scrub \
             (no Phase 3 append for un-re-confirmed tx)"
        );
        assert_eq!(
            cdr_b.expiry_height,
            Some(20),
            "CDR B expiry_height must remain untouched — Phase 3 doesn't run \
             when the tx is absent from `blocks_to_confirm`"
        );

        Ok(())
    }

    fn read_stream_frames(db: &DatabaseProvider) -> eyre::Result<Vec<StreamFrame>> {
        db.view_eyre(|tx| {
            let raw = read_block_stream_from(tx, 0)?;
            raw.into_iter()
                .map(|(seq, bytes)| {
                    let event: StreamEvent = serde_json::from_slice(&bytes)?;
                    Ok(StreamFrame { seq, event })
                })
                .collect()
        })
    }

    /// `StreamEmission::Observed` appends one `observed` frame per confirm.
    #[tokio::test]
    async fn stream_emission_observed_appends_one_frame_per_confirm() -> eyre::Result<()> {
        let (db, _db_tmp) = open_db()?;
        let (svc, _svc_tmp) = make_service(db.clone());

        let tx_id = H256::random();
        let data_root = H256::random();
        let tip = make_block_header(1, H256::zero(), 0, vec![tx_id]);
        let tip_hash = tip.block_hash;
        let sealed = make_sealed_with_submit_txs(tip, &[(tx_id, data_root)]);

        let frames =
            svc.persist_metadata(&[], std::slice::from_ref(&sealed), StreamEmission::Observed)?;
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].seq, 0);
        assert_eq!(frames[0].kind(), "observed");
        assert_eq!(frames[0].block_hash(), Some(tip_hash));

        let durable = read_stream_frames(&db)?;
        assert_eq!(durable.len(), 1);
        assert_eq!(durable[0].seq, 0);
        assert_eq!(durable[0].kind(), "observed");
        Ok(())
    }

    /// Reorg emission is a single `reorged` frame (no per-block observed).
    #[tokio::test]
    async fn stream_emission_reorged_appends_one_reorged_frame() -> eyre::Result<()> {
        let (db, _db_tmp) = open_db()?;
        let (svc, _svc_tmp) = make_service(db.clone());

        let orphan_tx = H256::random();
        let orphan_root = H256::random();
        let new_tx = H256::random();
        let new_root = H256::random();
        let orphan = make_block_header(1, H256::zero(), 0, vec![orphan_tx]);
        let new_tip = make_block_header(1, H256::zero(), 0, vec![new_tx]);
        let fork_parent = Arc::new(IrysBlockHeader::new_mock_header());
        let orphan_sealed = make_sealed_with_submit_txs(orphan, &[(orphan_tx, orphan_root)]);
        let new_sealed = make_sealed_with_submit_txs(new_tip, &[(new_tx, new_root)]);
        let reorg = StreamReorgAppend {
            fork_parent,
            old_fork: Arc::new(vec![Arc::clone(&orphan_sealed)]),
            new_fork: Arc::new(vec![Arc::clone(&new_sealed)]),
        };

        let frames = svc.persist_metadata(
            std::slice::from_ref(&orphan_sealed),
            std::slice::from_ref(&new_sealed),
            StreamEmission::Reorged(&reorg),
        )?;
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].kind(), "reorged");

        let durable = read_stream_frames(&db)?;
        assert_eq!(durable.len(), 1);
        assert_eq!(durable[0].kind(), "reorged");
        match &durable[0].event {
            StreamEvent::Reorged {
                orphaned, new_fork, ..
            } => {
                assert_eq!(orphaned.len(), 1);
                assert_eq!(new_fork.len(), 1);
            }
            other => panic!("expected reorged, got {other:?}"),
        }
        Ok(())
    }

    /// `persist_block(..., true)` returns a durable finalized frame.
    #[tokio::test]
    async fn stream_emission_persist_block_appends_finalized() -> eyre::Result<()> {
        let (db, _db_tmp) = open_db()?;
        let (svc, _svc_tmp) = make_service_with_epoch(db.clone(), 1);

        let commitment = H256::random();
        let genesis = make_commitment_header(0, H256::zero(), vec![commitment]);
        let genesis_hash = genesis.block_hash;
        let genesis_sealed = make_sealed_commitment(genesis);

        let frame = svc
            .persist_block(genesis_sealed.as_ref(), true)?
            .expect("finalized frame");
        assert_eq!(frame.kind(), "finalized");
        assert_eq!(frame.block_hash(), Some(genesis_hash));
        assert_eq!(frame.seq, 0);

        let durable = read_stream_frames(&db)?;
        assert_eq!(durable.len(), 1);
        assert_eq!(durable[0].kind(), "finalized");
        Ok(())
    }

    /// A disabled stream leaves the durable log empty.
    #[tokio::test]
    async fn stream_emission_disabled_leaves_log_empty() -> eyre::Result<()> {
        let (db, _db_tmp) = open_db()?;
        let (svc, _svc_tmp) = make_service(db.clone());

        let tx_id = H256::random();
        let data_root = H256::random();
        let tip = make_block_header(1, H256::zero(), 0, vec![tx_id]);
        let sealed = make_sealed_with_submit_txs(tip, &[(tx_id, data_root)]);

        let frames =
            svc.persist_metadata(&[], std::slice::from_ref(&sealed), StreamEmission::Disabled)?;
        assert!(frames.is_empty());
        assert!(read_stream_frames(&db)?.is_empty());
        Ok(())
    }

    /// Restart de-dup (M2): a block whose `observed` frame is already durable must not append a
    /// second one when it is re-confirmed by a fresh service (seeded from the log tail), while a
    /// genuinely new block still appends.
    #[tokio::test]
    async fn observed_append_is_idempotent_across_restart() -> eyre::Result<()> {
        let (db, _db_tmp) = open_db()?;
        let tx_id = H256::random();
        let data_root = H256::random();
        let tip = make_block_header(1, H256::zero(), 0, vec![tx_id]);
        let sealed = make_sealed_with_submit_txs(tip, &[(tx_id, data_root)]);

        {
            let (svc, _svc_tmp) = make_service(db.clone());
            let frames =
                svc.persist_metadata(&[], std::slice::from_ref(&sealed), StreamEmission::Observed)?;
            assert_eq!(frames.len(), 1);
        }

        // Restart: confirmed-but-unmigrated blocks are absent from the restored tree and
        // re-enter via gossip, so the same block is re-confirmed by a fresh service.
        let (svc, _svc_tmp) = make_service(db.clone());
        let frames =
            svc.persist_metadata(&[], std::slice::from_ref(&sealed), StreamEmission::Observed)?;
        assert!(
            frames.is_empty(),
            "re-confirmation after restart must not re-append observed"
        );
        assert_eq!(read_stream_frames(&db)?.len(), 1);

        let tx2 = H256::random();
        let root2 = H256::random();
        let tip2 = make_block_header(2, sealed.header().block_hash, 0, vec![tx2]);
        let sealed2 = make_sealed_with_submit_txs(tip2, &[(tx2, root2)]);
        let frames = svc.persist_metadata(
            &[],
            std::slice::from_ref(&sealed2),
            StreamEmission::Observed,
        )?;
        assert_eq!(frames.len(), 1, "a new block still appends");
        Ok(())
    }

    /// Restart de-dup (M2), finalized side: a re-migration of an already-finalised block appends
    /// nothing across a restart, but a reorg that orphans it reopens the emission — also across a
    /// restart between the reorg and the re-migration.
    #[tokio::test]
    async fn finalized_dedup_survives_restart_and_reorg_reopens_it() -> eyre::Result<()> {
        let (db, _db_tmp) = open_db()?;

        let genesis = make_commitment_header(0, H256::zero(), vec![H256::random()]);
        let genesis_hash = genesis.block_hash;
        let genesis_sealed = make_sealed_commitment(genesis);
        let block_1 = make_commitment_header(1, genesis_hash, vec![H256::random()]);
        let block_1_sealed = make_sealed_commitment(block_1);

        {
            let (svc, _svc_tmp) = make_service_with_epoch(db.clone(), 10);
            svc.persist_block(genesis_sealed.as_ref(), false)?;
            assert!(svc.persist_block(block_1_sealed.as_ref(), true)?.is_some());
        }

        // Restart: re-migrating the same block must be suppressed by the seeded de-dup.
        {
            let (svc, _svc_tmp) = make_service_with_epoch(db.clone(), 10);
            assert!(
                svc.persist_block(block_1_sealed.as_ref(), true)?.is_none(),
                "re-migration after restart must not re-append finalized"
            );

            // A reorg orphaning the block reopens its finalized emission.
            let reorg = StreamReorgAppend {
                fork_parent: Arc::new(IrysBlockHeader::new_mock_header()),
                old_fork: Arc::new(vec![Arc::clone(&block_1_sealed)]),
                new_fork: Arc::new(vec![]),
            };
            svc.persist_metadata(
                std::slice::from_ref(&block_1_sealed),
                &[],
                StreamEmission::Reorged(&reorg),
            )?;
        }

        // Restart between the reorg and the re-migration: the seeded de-dup mirrors the
        // eviction, so the re-adopted block emits finalized again.
        let (svc, _svc_tmp) = make_service_with_epoch(db, 10);
        assert!(
            svc.persist_block(block_1_sealed.as_ref(), true)?.is_some(),
            "re-migrated orphan must re-emit finalized"
        );
        Ok(())
    }

    /// Regression for the broadened `ensure_header_body_consistent` check:
    /// every data ledger (Submit / Publish / OneYear / ThirtyDay) must
    /// trigger the guard when its header advertises a tx_id its body lacks.
    /// Prior to broadening, only Submit was checked, so a stripped
    /// OneYear/ThirtyDay/Publish body would silently write `included_height` /
    /// `promoted_height` rows alongside `MigratedBlockHashes[height]` for
    /// tx_ids `IrysDataTxHeaders` has no entry for — `canonical_submit_height`
    /// / `canonical_promoted_height` would return `Some(height)` for them
    /// (both metadata and MBH get written body-independently), surfacing the
    /// divergence to the validator as a consensus-relevant false positive.
    #[rstest::rstest]
    #[case::submit(DataLedger::Submit)]
    #[case::publish(DataLedger::Publish)]
    #[case::oneyear(DataLedger::OneYear)]
    #[case::thirtyday(DataLedger::ThirtyDay)]
    #[tokio::test]
    async fn persist_metadata_rejects_stripped_body_for_any_ledger(
        #[case] ledger: DataLedger,
    ) -> eyre::Result<()> {
        let (db, _db_tmp) = open_db()?;
        let (svc, _svc_tmp) = make_service(db);

        let tx_id = H256::random();
        let header = make_block_header_with_ledger(1, H256::random(), ledger, tx_id);
        // Stripped body: header advertises `tx_id` in `ledger`, but the
        // BlockTransactions map has no entry for that ledger at all.
        let stripped = Arc::new(SealedBlock::new_unchecked(
            Arc::new(header),
            BlockTransactions::default(),
        ));

        let err = svc
            .persist_metadata(
                &[],
                std::slice::from_ref(&stripped),
                StreamEmission::Disabled,
            )
            .expect_err("stripped body must be rejected");
        let msg = err.to_string();
        assert!(
            msg.contains("header/body") && msg.contains(&format!("{ledger:?}")),
            "error must call out the offending ledger; got: {msg}"
        );

        // And the same for `persist_block`, which mirrors the guard.
        let err = svc
            .persist_block(&stripped, false)
            .expect_err("persist_block stripped body must be rejected");
        let msg = err.to_string();
        assert!(
            msg.contains("header/body") && msg.contains(&format!("{ledger:?}")),
            "persist_block error must call out the offending ledger; got: {msg}"
        );

        Ok(())
    }

    /// Regression test: an orphaned chunk range spanning a storage module
    /// (slot) boundary only partially overlaps each module, so
    /// `recover_from_network_partition` must clip the range to each module
    /// before converting it to partition offsets. The unclipped conversion
    /// underflowed for the higher module and overshot the lower one.
    #[test]
    fn recover_from_network_partition_handles_ranges_spanning_modules() -> eyre::Result<()> {
        let (db, _db_tmp) = open_db()?;
        let (mut svc, _svc_tmp) = make_service(db.clone());

        // Two Submit-ledger modules of 5 chunks each: slot 0 covers ledger
        // offsets [0, 4], slot 1 covers [5, 9].
        let sm_tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("recover_spanning_modules")
            .build();
        let node_config = NodeConfig {
            consensus: irys_types::ConsensusOptions::Custom(ConsensusConfig {
                chunk_size: 32,
                num_chunks_in_partition: 5,
                ..ConsensusConfig::testing()
            }),
            base_directory: sm_tmp.path().to_path_buf(),
            ..NodeConfig::testing()
        };
        let config = irys_types::Config::new_with_random_peer_id(node_config);
        let mut modules = Vec::new();
        for slot in 0..2_usize {
            let info = StorageModuleInfo {
                id: slot,
                partition_assignment: Some(PartitionAssignment {
                    ledger_id: Some(DataLedger::Submit as u32),
                    slot_index: Some(slot),
                    ..PartitionAssignment::default()
                }),
                submodules: vec![(
                    partition_chunk_offset_ii!(0, 4),
                    format!("submodule-{slot}").into(),
                )],
            };
            let module = Arc::new(StorageModule::new(&info, &config)?);
            module.pack_with_zeros();
            modules.push(module);
        }
        svc.set_storage_modules_guard(StorageModulesReadGuard::new(Arc::new(RwLock::new(
            modules.clone(),
        ))));

        // Genesis leaves the Submit ledger at 3 chunks; the orphaned block
        // takes it to 8, so its range [3, 7] crosses the slot boundary at 5.
        let genesis = make_block_header(0, H256::zero(), 3, vec![]);
        let orphan = make_block_header(1, genesis.block_hash, 8, vec![]);
        db.update_eyre(|tx| {
            irys_database::insert_block_header(tx, &genesis)?;
            irys_database::insert_block_header(tx, &orphan)
        })?;
        let submit_index_item = |header: &IrysBlockHeader, total_chunks| BlockIndexItem {
            block_hash: header.block_hash,
            num_ledgers: 1,
            ledgers: vec![LedgerIndexItem {
                total_chunks,
                tx_root: H256::zero(),
                ledger: DataLedger::Submit,
            }],
        };
        {
            let index = svc.block_index_guard.read();
            index.push_item(&submit_index_item(&genesis, 3), 0)?;
            index.push_item(&submit_index_item(&orphan, 8), 1)?;
        }

        // Indexed placements: one for the orphaned tx spanning both modules
        // (block 1), one for a genesis-range tx that must survive (block 0).
        let placement_tx = |data_size: u64| {
            let header = irys_types::DataTransactionHeader::V1(
                irys_types::DataTransactionHeaderV1WithMetadata {
                    tx: irys_types::DataTransactionHeaderV1 {
                        data_root: DataRoot(H256::random()),
                        data_size,
                        ledger_id: DataLedger::Submit.get_id(),
                        ..Default::default()
                    },
                    metadata: irys_types::DataTransactionMetadata::new(),
                },
            );
            let (_, proofs) = irys_types::DataTransactionLedger::merklize_tx_root(
                DataLedger::Submit.get_id(),
                std::slice::from_ref(&header),
                &config.data_tree_geometry(),
            )?;
            Ok::<_, eyre::Report>((header, proofs[0].proof.clone()))
        };
        let chunk_size = config.consensus.chunk_size;
        let (orphan_tx, orphan_path) = placement_tx(5 * chunk_size)?;
        let geometry = config.data_tree_geometry();
        let orphan_commitment = orphan_tx.data_commitment(&geometry);
        let orphan_range =
            LedgerChunkRange(ii(LedgerChunkOffset::from(3), LedgerChunkOffset::from(7)));
        for module in &modules {
            module.index_transaction_data(
                &orphan_tx,
                &orphan_path,
                orphan_range,
                1,
                DataLedger::Submit,
            )?;
        }
        let (genesis_tx, genesis_path) = placement_tx(3 * chunk_size)?;
        let genesis_commitment = genesis_tx.data_commitment(&geometry);
        modules[0].index_transaction_data(
            &genesis_tx,
            &genesis_path,
            LedgerChunkRange(ii(LedgerChunkOffset::from(0), LedgerChunkOffset::from(2))),
            0,
            DataLedger::Submit,
        )?;
        assert_eq!(
            modules[0]
                .collect_data_root_infos(orphan_commitment)?
                .0
                .len(),
            1
        );
        assert_eq!(
            modules[0]
                .collect_data_root_infos(genesis_commitment)?
                .0
                .len(),
            1
        );
        assert_eq!(
            modules[1]
                .collect_data_root_infos(orphan_commitment)?
                .0
                .len(),
            1
        );
        svc.recover_from_network_partition(0)?;

        {
            let index = svc.block_index_guard.read();
            assert_eq!(index.num_blocks(), 1);
            assert_eq!(index.latest_height(), 0);
        }
        // The orphaned tx's placements are gone from both modules; the genesis
        // tx's placement (partition offsets 0..=2 in slot 0) survives.
        assert!(
            modules[0]
                .collect_data_root_infos(orphan_commitment)?
                .0
                .is_empty()
        );
        assert!(
            modules[1]
                .collect_data_root_infos(orphan_commitment)?
                .0
                .is_empty()
        );
        assert_eq!(
            modules[0]
                .collect_data_root_infos(genesis_commitment)?
                .0
                .len(),
            1
        );
        // The write pause is scoped to the rollback: both modules accept data again.
        assert!(modules.iter().all(|module| !module.data_writes_paused()));

        // Each module had exactly its own slice of [3, 7] unassigned: the
        // genesis chunks [0, 2] stay packed in slot 0, and slot 1's offsets
        // past the orphaned range (ledger [8, 9]) stay packed.
        assert_eq!(
            modules[0].get_intervals(ChunkType::Uninitialized),
            [partition_chunk_offset_ii!(3, 4)]
        );
        assert_eq!(
            modules[0].get_intervals(ChunkType::Entropy),
            [partition_chunk_offset_ii!(0, 2)]
        );
        assert_eq!(
            modules[1].get_intervals(ChunkType::Uninitialized),
            [partition_chunk_offset_ii!(0, 2)]
        );
        assert_eq!(
            modules[1].get_intervals(ChunkType::Entropy),
            [partition_chunk_offset_ii!(3, 4)]
        );

        Ok(())
    }

    /// P0 finality-violation reproduction: a deep reorg whose fork point sits
    /// **at or below the finalized (prune) height** must never orphan the
    /// finalized block. `recover_from_network_partition` performs the
    /// irreversible block-index truncation, so it is the last line of defense —
    /// it must refuse (error out) rather than roll back an entry at or below
    /// finalized. A reorg below finalized means our view of finality was wrong;
    /// continuing would silently revert an already-announced-final block.
    ///
    /// Scenario mirrors the confirmed counterexample, scaled to `testing()`
    /// depths (`block_tree_depth = 50`, `block_migration_depth = 6`, so
    /// `depth_delta = 44`):
    ///   - the block index is migrated up to height 60 (latest indexed),
    ///   - finalized height = 60 - 44 = 16,
    ///   - a cdiff-heavier fork diverges at height 12 — *below* finalized.
    ///
    /// Rolling the index back to the fork parent (12) would orphan finalized
    /// block 16. The guard must reject the rollback and leave the index intact.
    #[test]
    fn recover_from_network_partition_refuses_to_orphan_finalized_block() -> eyre::Result<()> {
        let (db, _db_tmp) = open_db()?;
        let (mut svc, _svc_tmp) = make_service(db.clone());

        // recover requires a storage-modules guard. The seeded chain has no
        // ledger growth, so there are no offsets to unassign and an empty
        // module set is sufficient.
        svc.set_storage_modules_guard(StorageModulesReadGuard::new(Arc::new(RwLock::new(
            Vec::new(),
        ))));

        // depth_delta = block_tree_depth(50) - block_migration_depth(6) = 44.
        let consensus = ConsensusConfig::testing();
        let depth_delta = consensus.block_tree_depth - consensus.block_migration_depth as u64;
        let latest_indexed = 60_u64;
        let finalized_height = latest_indexed - depth_delta; // 16
        let fork_parent_height = finalized_height - 4; // 12, below finalized

        // Build a chained index 0..=latest_indexed with constant Submit chunks
        // (no ledger growth → recover finds no storage-module work). recover
        // reads block headers from the DB, so seed both headers and index items.
        let mut prev_hash = H256::zero();
        let mut headers = Vec::new();
        for height in 0..=latest_indexed {
            let header = make_block_header(height, prev_hash, 1, vec![]);
            prev_hash = header.block_hash;
            headers.push(header);
        }
        db.update_eyre(|tx| {
            for header in &headers {
                irys_database::insert_block_header(tx, header)?;
            }
            Ok(())
        })?;
        let submit_index_item = |header: &IrysBlockHeader| BlockIndexItem {
            block_hash: header.block_hash,
            num_ledgers: 1,
            ledgers: vec![LedgerIndexItem {
                total_chunks: 1,
                tx_root: H256::zero(),
                ledger: DataLedger::Submit,
            }],
        };
        {
            let index = svc.block_index_guard.read();
            for (height, header) in headers.iter().enumerate() {
                index.push_item(&submit_index_item(header), height as u64)?;
            }
        }

        let result = svc.recover_from_network_partition(fork_parent_height);

        assert!(
            result.is_err(),
            "recover_from_network_partition must refuse a rollback below the \
             finalized height {finalized_height} (fork parent {fork_parent_height}); \
             orphaning a finalized block is a silent finality violation",
        );

        let index = svc.block_index_guard.read();
        assert_eq!(
            index.latest_height(),
            latest_indexed,
            "the block index must not be truncated when a below-finalized reorg is rejected",
        );
        assert!(
            index.get_item(finalized_height).is_some(),
            "the finalized block at height {finalized_height} must survive the rejected reorg",
        );

        Ok(())
    }

    /// The stored finalized block can be above the height derived from the index
    /// tip (the tip went down after the fork-choice update that announced it). The
    /// guard must hold at the stored height: a fork parent between the derived and
    /// the stored height is refused, and a fork parent at the stored height is
    /// allowed (the finalized block stays). A stored record that does not match the
    /// index is refused too, because the guard can then not know which block is final.
    #[rstest::rstest]
    #[case::fork_parent_below_stored_finalized(18, true, Some("below the finalized height 20"))]
    #[case::fork_parent_at_stored_finalized(20, true, None)]
    #[case::stored_record_not_in_index(18, false, Some("is not in the block index"))]
    fn recover_from_network_partition_holds_at_stored_finalized_block(
        #[case] fork_parent_height: u64,
        #[case] record_matches_index: bool,
        #[case] expected_error: Option<&str>,
    ) -> eyre::Result<()> {
        let (db, _db_tmp) = open_db()?;
        let (mut svc, _svc_tmp) = make_service(db.clone());
        svc.set_storage_modules_guard(StorageModulesReadGuard::new(Arc::new(RwLock::new(
            Vec::new(),
        ))));

        // depth_delta = 44, so the derived finalized height is 60 - 44 = 16.
        let latest_indexed = 60_u64;
        let stored_finalized_height = 20_u64;

        let mut prev_hash = H256::zero();
        let mut headers = Vec::new();
        for height in 0..=latest_indexed {
            let header = make_block_header(height, prev_hash, 1, vec![]);
            prev_hash = header.block_hash;
            headers.push(header);
        }
        db.update_eyre(|tx| {
            for header in &headers {
                irys_database::insert_block_header(tx, header)?;
            }
            irys_database::advance_finalized_block(
                tx,
                &irys_database::FinalizedBlock {
                    height: stored_finalized_height,
                    block_hash: if record_matches_index {
                        headers[stored_finalized_height as usize].block_hash
                    } else {
                        H256::random()
                    },
                },
            )
        })?;
        {
            let index = svc.block_index_guard.read();
            for (height, header) in headers.iter().enumerate() {
                index.push_item(
                    &BlockIndexItem {
                        block_hash: header.block_hash,
                        num_ledgers: 1,
                        ledgers: vec![LedgerIndexItem {
                            total_chunks: 1,
                            tx_root: H256::zero(),
                            ledger: DataLedger::Submit,
                        }],
                    },
                    height as u64,
                )?;
            }
        }

        let result = svc.recover_from_network_partition(fork_parent_height);
        let Some(expected) = expected_error else {
            result.expect("a rollback to the stored finalized block is allowed");
            assert_eq!(
                svc.block_index_guard.read().latest_height(),
                fork_parent_height,
                "the block index is rolled back to the fork parent"
            );
            return Ok(());
        };
        let err = result.expect_err("the rollback must be refused");
        assert!(
            err.to_string().contains(expected),
            "error must name {expected:?}; got: {err}"
        );
        assert_eq!(
            svc.block_index_guard.read().latest_height(),
            latest_indexed,
            "the block index must not be truncated when the rollback is refused",
        );
        Ok(())
    }

    /// Regression test: the rollback must clear only the orphaned
    /// `DataRootInfo` placements, not wipe the whole list for a data_commitment that
    /// is also placed by a still-canonical block.
    #[test]
    fn recover_from_network_partition_scopes_data_root_infos_clear() -> eyre::Result<()> {
        use irys_database::submodule::tables::{DataRootInfo, TxLeafBinding};
        use irys_types::RelativeChunkOffset;

        let (db, _db_tmp) = open_db()?;
        let (mut svc, _svc_tmp) = make_service(db.clone());

        let sm_tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("recover_scoped_dri")
            .build();
        let node_config = NodeConfig {
            consensus: irys_types::ConsensusOptions::Custom(ConsensusConfig {
                chunk_size: 32,
                num_chunks_in_partition: 10,
                ..ConsensusConfig::testing()
            }),
            base_directory: sm_tmp.path().to_path_buf(),
            ..NodeConfig::testing()
        };
        let config = irys_types::Config::new_with_random_peer_id(node_config);
        let info = StorageModuleInfo {
            id: 0,
            partition_assignment: Some(PartitionAssignment {
                ledger_id: Some(DataLedger::Submit as u32),
                slot_index: Some(0),
                ..PartitionAssignment::default()
            }),
            submodules: vec![(partition_chunk_offset_ii!(0, 9), "submodule-0".into())],
        };
        let module = Arc::new(StorageModule::new(&info, &config)?);
        module.pack_with_zeros();
        svc.set_storage_modules_guard(StorageModulesReadGuard::new(Arc::new(RwLock::new(vec![
            module.clone(),
        ]))));

        // The same data_root placed twice: a canonical placement at partition
        // offset 0 (below the orphaned range) and an orphaned placement at
        // offset 3 (inside it).
        let shared_data_root = H256::random();
        let orphan_txid = H256::random();
        // The orphaned block carries the tx whose data root is shared; its
        // header must be resolvable so recovery adds it to the clear set.
        let orphan_tx = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1 {
                id: orphan_txid,
                data_root: DataRoot(shared_data_root),
                data_size: 32,
                ledger_id: DataLedger::Submit as u32,
                ..Default::default()
            },
            metadata: DataTransactionMetadata::new(),
        });
        let shared_commitment = orphan_tx.data_commitment(&config.data_tree_geometry());
        // One update per placement. RocksDB fills the data-commitment row of the
        // interval written in that same update, and two unfilled intervals of
        // one commitment in one update are refused.
        let (_, submodule) = module.get_submodule_for_offset(PartitionChunkOffset::from(3))?;
        for (start, tx_path_hash) in [(0_u32, H256::random()), (3, H256::random())] {
            submodule.db.update(|tx| {
                tx.add_tx_leaf_binding(
                    tx_path_hash,
                    &TxLeafBinding::from_header(DataLedger::Submit.get_id(), &orphan_tx),
                    &config.data_tree_geometry(),
                )?;
                tx.add_tx_path_hash_to_offset_range(
                    PartitionChunkOffset::from(start),
                    PartitionChunkOffset::from(start),
                    Some(tx_path_hash),
                )?;
                tx.add_data_root_info(
                    shared_commitment,
                    &DataRootInfo {
                        start_offset: RelativeChunkOffset(i32::try_from(start)?),
                        data_size: 32,
                        data_root: DataRoot(shared_data_root),
                    },
                )
            })?;
        }

        // Genesis leaves Submit at 3 chunks; the orphan takes it to 6, so the
        // orphaned range is ledger/partition [3, 5].
        let genesis = make_block_header(0, H256::zero(), 3, vec![]);
        let orphan = make_block_header(1, genesis.block_hash, 6, vec![orphan_txid]);
        db.update_eyre(|tx| {
            irys_database::insert_block_header(tx, &genesis)?;
            irys_database::insert_block_header(tx, &orphan)?;
            insert_tx_header(tx, &orphan_tx)
        })?;
        let submit_index_item = |header: &IrysBlockHeader, total_chunks| BlockIndexItem {
            block_hash: header.block_hash,
            num_ledgers: 1,
            ledgers: vec![LedgerIndexItem {
                total_chunks,
                tx_root: H256::zero(),
                ledger: DataLedger::Submit,
            }],
        };
        {
            let index = svc.block_index_guard.read();
            index.push_item(&submit_index_item(&genesis, 3), 0)?;
            index.push_item(&submit_index_item(&orphan, 6), 1)?;
        }

        svc.recover_from_network_partition(0)?;

        let infos = module.collect_data_root_infos(shared_commitment)?;
        assert_eq!(
            infos.0,
            vec![DataRootInfo {
                start_offset: RelativeChunkOffset(0),
                data_size: 32,
                data_root: DataRoot(shared_data_root),
            }],
            "canonical placement (start_offset 0, below the orphaned range) survives; \
             orphaned placement (start_offset 3, inside it) is removed"
        );

        Ok(())
    }

    struct RepackRecovery {
        svc: BlockMigrationService,
        module: Arc<StorageModule>,
        storage_rx:
            tokio::sync::mpsc::UnboundedReceiver<Traced<crate::StorageModuleServiceMessage>>,
        packing_rx: tokio::sync::mpsc::Receiver<PackingRequest>,
        _db_tmp: irys_testing_utils::utils::tempfile::TempDir,
        _sm_tmp: irys_testing_utils::utils::tempfile::TempDir,
    }

    /// Genesis holds Submit chunks [0, 2]. The orphan adds [3, 5]. Slot 0
    /// owns the whole partition, so the rollback span is partition [3, 5].
    fn repack_recovery(fill_packing: bool) -> eyre::Result<RepackRecovery> {
        let (db, db_tmp) = open_db()?;
        let sm_tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("recover_repack")
            .build();
        let node_config = NodeConfig {
            consensus: irys_types::ConsensusOptions::Custom(ConsensusConfig {
                chunk_size: 32,
                num_chunks_in_partition: 10,
                ..ConsensusConfig::testing()
            }),
            base_directory: sm_tmp.path().to_path_buf(),
            ..NodeConfig::testing()
        };
        let config = irys_types::Config::new_with_random_peer_id(node_config);
        let info = StorageModuleInfo {
            id: 0,
            partition_assignment: Some(PartitionAssignment {
                ledger_id: Some(DataLedger::Submit as u32),
                slot_index: Some(0),
                ..PartitionAssignment::default()
            }),
            submodules: vec![(partition_chunk_offset_ii!(0, 9), "submodule-0".into())],
        };
        let module = Arc::new(StorageModule::new(&info, &config)?);
        module.pack_with_zeros();

        let (packing_sender, packing_rx) = tokio::sync::mpsc::channel(1);
        if fill_packing {
            let filler = PackingRequest::new(
                module.clone(),
                PartitionChunkRange(partition_chunk_offset_ii!(0, 0)),
            )
            .expect("assigned module accepts the filler");
            packing_sender
                .try_send(filler)
                .expect("one slot holds the filler");
        }
        let (storage_module_sender, storage_rx) = tokio::sync::mpsc::unbounded_channel();

        let block_index = BlockIndex::new_for_testing(db.clone());
        let block_index_guard = BlockIndexReadGuard::new(block_index);
        let mut genesis_header = IrysBlockHeader::new_mock_header();
        genesis_header.height = 0;
        genesis_header.previous_block_hash = H256::zero();
        genesis_header.cumulative_diff = U256::from(0);
        genesis_header.test_sign();
        let tree = BlockTree::new(&genesis_header, ConsensusConfig::testing());
        let cache = Arc::new(RwLock::new(tree));
        let mut svc = BlockMigrationService::new(
            db.clone(),
            block_index_guard,
            None,
            Arc::new(reward_curve_from_config(&config.consensus)),
            config.consensus.difficulty_adjustment.block_time,
            config.data_tree_geometry(),
            ConsensusConfig::testing().epoch.num_blocks_in_epoch,
            ConsensusConfig::testing().block_tree_depth,
            ConsensusConfig::testing().block_migration_depth as u64,
            cache,
            packing_sender,
            storage_module_sender,
            false,
        );
        svc.set_storage_modules_guard(StorageModulesReadGuard::new(Arc::new(RwLock::new(vec![
            module.clone(),
        ]))));

        let genesis = make_block_header(0, H256::zero(), 3, vec![]);
        let orphan = make_block_header(1, genesis.block_hash, 6, vec![]);
        db.update_eyre(|tx| {
            irys_database::insert_block_header(tx, &genesis)?;
            irys_database::insert_block_header(tx, &orphan)
        })?;
        let submit_index_item = |header: &IrysBlockHeader, total_chunks| BlockIndexItem {
            block_hash: header.block_hash,
            num_ledgers: 1,
            ledgers: vec![LedgerIndexItem {
                total_chunks,
                tx_root: H256::zero(),
                ledger: DataLedger::Submit,
            }],
        };
        {
            let index = svc.block_index_guard.read();
            index.push_item(&submit_index_item(&genesis, 3), 0)?;
            index.push_item(&submit_index_item(&orphan, 6), 1)?;
        }

        Ok(RepackRecovery {
            svc,
            module,
            storage_rx,
            packing_rx,
            _db_tmp: db_tmp,
            _sm_tmp: sm_tmp,
        })
    }

    /// The packing channel is full. Recovery still records the uninitialized
    /// span so a later tick can send it.
    #[test]
    fn recover_from_network_partition_records_a_repack_when_the_packing_channel_is_full()
    -> eyre::Result<()> {
        let RepackRecovery {
            svc,
            module,
            mut storage_rx,
            _db_tmp,
            _sm_tmp,
            ..
        } = repack_recovery(true)?;
        svc.recover_from_network_partition(0)?;
        assert_eq!(
            module.get_intervals(ChunkType::Uninitialized),
            [partition_chunk_offset_ii!(3, 5)]
        );
        let (msg, _span) = storage_rx
            .try_recv()
            .expect("a full channel records the uninitialized span")
            .into_parts();
        match msg {
            crate::StorageModuleServiceMessage::RepackUninitialized { module_id, range } => {
                assert_eq!(module_id, 0);
                assert_eq!(*range.0.start(), 3);
                assert_eq!(*range.0.end(), 5);
            }
            other => panic!("expected a repack record, got {other:?}"),
        }
        assert!(storage_rx.try_recv().is_err(), "one span, one record");
        Ok(())
    }

    /// An open channel takes the span now. Recovery does not also record it.
    #[test]
    fn recover_from_network_partition_does_not_record_a_repack_the_channel_accepted()
    -> eyre::Result<()> {
        let RepackRecovery {
            svc,
            mut storage_rx,
            mut packing_rx,
            _db_tmp,
            _sm_tmp,
            ..
        } = repack_recovery(false)?;
        svc.recover_from_network_partition(0)?;
        let request = packing_rx
            .try_recv()
            .expect("an open channel accepts the repack");
        assert_eq!(*request.chunk_range().0.start(), 3);
        assert_eq!(*request.chunk_range().0.end(), 5);
        assert!(
            storage_rx.try_recv().is_err(),
            "an accepted send is not recorded for a later tick"
        );
        Ok(())
    }

    /// Regression test for MC-001/MC-003/MC-004/MC-006/MC-007:
    /// `recover_from_network_partition` clears orphaned tx metadata AND deletes
    /// orphaned `IrysDataTxHeaders` / `IrysCommitments` in the SAME consensus DB
    /// transaction as `delete_block_index_range`, without needing `persist_metadata`
    /// to run afterward. Canonical Submit headers (for Publish-only orphans) and
    /// canonical commitments re-listed in an orphaned non-genesis epoch block survive.
    #[test]
    fn recover_from_network_partition_atomically_clears_tx_metadata_and_headers() -> eyre::Result<()>
    {
        use irys_database::{
            commitment_tx_by_txid, is_commitment_tx_canonically_migrated,
            is_data_tx_canonically_migrated,
        };
        use irys_types::{
            CommitmentTransaction, CommitmentTransactionV2, CommitmentV2WithMetadata,
            SystemTransactionLedger,
        };

        let (db, _db_tmp) = open_db()?;
        let epoch_len = 3_u64;
        let (mut svc, _svc_tmp) = make_service_with_epoch(db.clone(), epoch_len);
        svc.set_storage_modules_guard(StorageModulesReadGuard::new(Arc::new(RwLock::new(
            Vec::new(),
        ))));

        let make_data_tx = |id: H256, ledger: DataLedger| {
            DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
                tx: DataTransactionHeaderV1 {
                    id,
                    data_root: DataRoot(H256::random()),
                    data_size: 1,
                    ledger_id: u32::from(ledger),
                    ..Default::default()
                },
                metadata: DataTransactionMetadata::new(),
            })
        };
        let make_commit = |id: H256| {
            CommitmentTransaction::V2(CommitmentV2WithMetadata::new(CommitmentTransactionV2 {
                id,
                ..Default::default()
            }))
        };

        // Block 0 (genesis): empty.
        let genesis = make_block_header(0, H256::zero(), 0, vec![]);
        let genesis_sealed =
            SealedBlock::new_unchecked(Arc::new(genesis.clone()), BlockTransactions::default());
        svc.persist_block(&genesis_sealed, false)?;

        // Block 1 (canonical, survives rollback to height 1): Submit tx + commitment.
        let kept_submit_tx = make_data_tx(H256::random(), DataLedger::Publish);
        let kept_commit_tx = make_commit(H256::random());
        let mut h1 = make_block_header(1, genesis.block_hash, 1, vec![kept_submit_tx.id]);
        h1.system_ledgers = vec![SystemTransactionLedger {
            ledger_id: u32::from(SystemLedger::Commitment),
            tx_ids: H256List(vec![kept_commit_tx.id()]),
        }];
        h1.test_sign();
        let mut h1_data = HashMap::new();
        h1_data.insert(DataLedger::Submit, vec![kept_submit_tx.clone()]);
        let mut h1_sys = HashMap::new();
        h1_sys.insert(SystemLedger::Commitment, vec![kept_commit_tx.clone()]);
        let h1_sealed = SealedBlock::new_unchecked(
            Arc::new(h1.clone()),
            BlockTransactions {
                data_txs: h1_data,
                system_txs: h1_sys,
            },
        );
        svc.persist_block(&h1_sealed, false)?;

        // Block 2 (orphaned): Submit tx, OneYear tx, Publish promotion of kept_submit_tx,
        // and a new commitment tx.
        let orphan_submit_tx = make_data_tx(H256::random(), DataLedger::Submit);
        let orphan_oneyear_tx = make_data_tx(H256::random(), DataLedger::OneYear);
        let orphan_commit_tx = make_commit(H256::random());
        let mut h2 = make_block_header(2, h1.block_hash, 2, vec![orphan_submit_tx.id]);
        h2.data_ledgers[DataLedger::Publish].tx_ids = H256List(vec![kept_submit_tx.id]);
        h2.data_ledgers.push(DataTransactionLedger {
            ledger_id: u32::from(DataLedger::OneYear),
            tx_root: H256::zero(),
            tx_ids: H256List(vec![orphan_oneyear_tx.id]),
            total_chunks: 1,
            expires: Some(10),
            proofs: None,
            required_proof_count: None,
        });
        h2.system_ledgers = vec![SystemTransactionLedger {
            ledger_id: u32::from(SystemLedger::Commitment),
            tx_ids: H256List(vec![orphan_commit_tx.id()]),
        }];
        h2.test_sign();
        let mut h2_data = HashMap::new();
        h2_data.insert(DataLedger::Submit, vec![orphan_submit_tx.clone()]);
        h2_data.insert(DataLedger::Publish, vec![kept_submit_tx.clone()]);
        h2_data.insert(DataLedger::OneYear, vec![orphan_oneyear_tx.clone()]);
        let mut h2_sys = HashMap::new();
        h2_sys.insert(SystemLedger::Commitment, vec![orphan_commit_tx.clone()]);
        let h2_sealed = SealedBlock::new_unchecked(
            Arc::new(h2.clone()),
            BlockTransactions {
                data_txs: h2_data,
                system_txs: h2_sys,
            },
        );
        svc.persist_block(&h2_sealed, false)?;

        // Block 3 (orphaned non-genesis epoch rollup at height = epoch_len = 3):
        // re-lists `kept_commit_tx`.
        let mut h3 = make_block_header(3, h2.block_hash, 2, vec![]);
        h3.system_ledgers = vec![SystemTransactionLedger {
            ledger_id: u32::from(SystemLedger::Commitment),
            tx_ids: H256List(vec![kept_commit_tx.id()]),
        }];
        h3.test_sign();
        let mut h3_sys = HashMap::new();
        h3_sys.insert(SystemLedger::Commitment, vec![kept_commit_tx.clone()]);
        let h3_sealed = SealedBlock::new_unchecked(
            Arc::new(h3),
            BlockTransactions {
                data_txs: HashMap::new(),
                system_txs: h3_sys,
            },
        );
        svc.persist_block(&h3_sealed, false)?;

        // Roll back to height 1 WITHOUT ever calling `persist_metadata` (simulates a
        // crash or early return right after `recover_from_network_partition`).
        svc.recover_from_network_partition(1)?;

        assert_eq!(svc.block_index_guard.read().latest_height(), 1);
        assert!(svc.block_index_guard.read().get_item(2).is_none());
        assert!(svc.block_index_guard.read().get_item(3).is_none());

        db.view_eyre(|tx| {
            // Orphaned term-ledger txs: metadata + header rows both deleted.
            for orphan_id in [orphan_submit_tx.id, orphan_oneyear_tx.id] {
                assert!(irys_database::get_data_tx_metadata(tx, &orphan_id)?.is_none());
                assert!(tx_header_by_txid(tx, &orphan_id)?.is_none());
                assert!(!is_data_tx_canonically_migrated(tx, &orphan_id)?);
            }

            // Publish-only orphan: promoted_height cleared, Submit included_height + header kept.
            let kept_meta = irys_database::get_data_tx_metadata(tx, &kept_submit_tx.id)?
                .expect("canonical Submit tx metadata must survive Publish orphan");
            assert_eq!(kept_meta.included_height, Some(1));
            assert_eq!(kept_meta.promoted_height, None);
            assert!(tx_header_by_txid(tx, &kept_submit_tx.id)?.is_some());
            assert!(is_data_tx_canonically_migrated(tx, &kept_submit_tx.id)?);

            // Orphaned non-epoch commitment: metadata + commitment row both deleted.
            assert!(
                irys_database::get_commitment_tx_metadata(tx, &orphan_commit_tx.id())?.is_none()
            );
            assert!(commitment_tx_by_txid(tx, &orphan_commit_tx.id())?.is_none());
            assert!(!is_commitment_tx_canonically_migrated(
                tx,
                &orphan_commit_tx.id()
            )?);

            // Canonical commitment re-listed in orphaned epoch rollup: preserved.
            let kept_commit_meta =
                irys_database::get_commitment_tx_metadata(tx, &kept_commit_tx.id())?
                    .expect("canonical commitment metadata must survive epoch-rollup orphan");
            assert_eq!(kept_commit_meta.included_height, Some(1));
            assert!(commitment_tx_by_txid(tx, &kept_commit_tx.id())?.is_some());
            assert!(is_commitment_tx_canonically_migrated(
                tx,
                &kept_commit_tx.id()
            )?);

            Ok(())
        })?;

        Ok(())
    }

    /// Regression test for MC-007: if a crash occurs after Phase 2/3 (storage module
    /// cleared and `supply_state.dat` rewound to `fork_parent_height`) and before Phase 4
    /// commits, restarting and re-running `recover_from_network_partition` is idempotent
    /// and leaves `supply_state.dat`, the block index, and tx tables consistent.
    #[test]
    fn recover_from_network_partition_is_idempotent_after_pre_phase4_supply_rewind()
    -> eyre::Result<()> {
        let (db, _db_tmp) = open_db()?;
        let supply_tmp = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("recover_supply_idempotent")
            .build();
        let node_config = NodeConfig {
            base_directory: supply_tmp.path().to_path_buf(),
            ..NodeConfig::testing()
        };
        let consensus = ConsensusConfig::testing();
        let reward_curve = Arc::new(reward_curve_from_config(&consensus));
        let block_time = consensus.difficulty_adjustment.block_time;

        let e0 = block_emission(&reward_curve, block_time, 0)?;
        let e1 = block_emission(&reward_curve, block_time, 1)?;
        let e2 = block_emission(&reward_curve, block_time, 2)?;

        // Seed supply_state.dat at persisted_backfill_height = Some(2), then rewind it to 0
        // (simulating Phase 3 having committed on disk right before a crash prior to Phase 4).
        let supply_pre_crash = Arc::new(SupplyState::new(&node_config)?);
        supply_pre_crash.add_block_reward(3, block_emission(&reward_curve, block_time, 3)?)?;
        supply_pre_crash.add_historical_sum_and_mark_ready(e0 + e1 + e2)?;
        assert_eq!(supply_pre_crash.persisted_backfill_height(), Some(2));
        supply_pre_crash.rollback_reward(0, &[(1, e1), (2, e2)])?;
        assert_eq!(supply_pre_crash.persisted_backfill_height(), Some(0));
        assert_eq!(supply_pre_crash.persisted_backfill_value(), e0);

        // Simulate restart: reload SupplyState from disk while BlockIndex is still at height 2.
        let supply_restarted = Arc::new(SupplyState::new(&node_config)?);
        assert_eq!(supply_restarted.persisted_backfill_height(), Some(0));
        assert_eq!(supply_restarted.persisted_backfill_value(), e0);

        let block_index = BlockIndex::new_for_testing(db.clone());
        let block_index_guard = BlockIndexReadGuard::new(block_index);
        let mut tree_genesis = IrysBlockHeader::new_mock_header();
        tree_genesis.height = 0;
        tree_genesis.previous_block_hash = H256::zero();
        tree_genesis.test_sign();
        let cache = Arc::new(RwLock::new(BlockTree::new(
            &tree_genesis,
            consensus.clone(),
        )));
        let (packing_sender, _packing_rx) = tokio::sync::mpsc::channel(16);
        let (storage_module_sender, _storage_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut svc = BlockMigrationService::new(
            db.clone(),
            block_index_guard,
            Some(Arc::clone(&supply_restarted)),
            reward_curve,
            block_time,
            consensus.data_tree_geometry()?,
            consensus.epoch.num_blocks_in_epoch,
            consensus.block_tree_depth,
            u64::from(consensus.block_migration_depth),
            cache,
            packing_sender,
            storage_module_sender,
            false,
        );
        svc.set_storage_modules_guard(StorageModulesReadGuard::new(Arc::new(RwLock::new(
            Vec::new(),
        ))));

        let h0 = make_block_header(0, H256::zero(), 0, vec![]);
        let h1 = make_block_header(1, h0.block_hash, 0, vec![]);
        let orphan_tx_id = H256::random();
        let h2 = make_block_header(2, h1.block_hash, 1, vec![orphan_tx_id]);
        svc.persist_block(
            &SealedBlock::new_unchecked(Arc::new(h0), BlockTransactions::default()),
            false,
        )?;
        svc.persist_block(
            &SealedBlock::new_unchecked(Arc::new(h1), BlockTransactions::default()),
            false,
        )?;
        let h2_sealed = make_sealed_with_submit_txs(h2, &[(orphan_tx_id, H256::random())]);
        let mut h2_body = (**h2_sealed.transactions()).clone();
        h2_body
            .data_txs
            .get_mut(&DataLedger::Submit)
            .expect("submit tx present")[0]
            .data_size = 1;
        svc.persist_block(
            &SealedBlock::new_unchecked(Arc::clone(h2_sealed.header()), h2_body),
            false,
        )?;

        // Re-running recovery after restart must succeed idempotently.
        svc.recover_from_network_partition(0)?;

        assert_eq!(svc.block_index_guard.read().latest_height(), 0);
        assert_eq!(supply_restarted.persisted_backfill_height(), Some(0));
        assert_eq!(supply_restarted.persisted_backfill_value(), e0);
        assert!(read_data_tx_metadata(&db, &orphan_tx_id).is_none());
        assert!(
            db.view_eyre(|tx| tx_header_by_txid(tx, &orphan_tx_id))?
                .is_none()
        );
        Ok(())
    }

    /// Regression test for MC-001 on direct `persist_metadata` orphan cleanup:
    /// deletes orphaned `IrysDataTxHeaders` (term ledger) and `IrysCommitments`
    /// (non-epoch), while preserving Publish-only Submit headers and epoch-rollup
    /// commitments.
    #[test]
    fn persist_metadata_deletes_orphaned_headers_and_preserves_canonical() -> eyre::Result<()> {
        use irys_database::commitment_tx_by_txid;
        use irys_types::{
            CommitmentTransaction, CommitmentTransactionV2, CommitmentV2WithMetadata,
        };

        let (db, _db_tmp) = open_db()?;
        let epoch_len = 4_u64;
        let (svc, _svc_tmp) = make_service_with_epoch(db.clone(), epoch_len);

        let orphan_submit_id = H256::random();
        let publish_only_id = H256::random();
        let orphan_commit =
            CommitmentTransaction::V2(CommitmentV2WithMetadata::new(CommitmentTransactionV2 {
                id: H256::random(),
                ..Default::default()
            }));
        let kept_commit =
            CommitmentTransaction::V2(CommitmentV2WithMetadata::new(CommitmentTransactionV2 {
                id: H256::random(),
                ..Default::default()
            }));

        let orphan_submit_sealed = make_sealed_single_ledger_tx(
            make_block_header_with_ledger(2, H256::random(), DataLedger::Submit, orphan_submit_id),
            DataLedger::Submit,
            orphan_submit_id,
        );
        let orphan_publish_sealed = make_sealed_single_ledger_tx(
            make_block_header_with_ledger(2, H256::random(), DataLedger::Publish, publish_only_id),
            DataLedger::Publish,
            publish_only_id,
        );
        let orphan_commit_sealed = make_sealed_commitment(make_commitment_header(
            2,
            H256::random(),
            vec![orphan_commit.id()],
        ));
        let orphan_epoch_sealed = make_sealed_commitment(make_commitment_header(
            epoch_len,
            H256::random(),
            vec![kept_commit.id()],
        ));

        db.update_eyre(|tx| {
            insert_tx_header(
                tx,
                &orphan_submit_sealed
                    .transactions()
                    .get_ledger_txs(DataLedger::Submit)[0],
            )?;
            insert_tx_header(
                tx,
                &orphan_publish_sealed
                    .transactions()
                    .get_ledger_txs(DataLedger::Publish)[0],
            )?;
            insert_commitment_tx(tx, &orphan_commit)?;
            insert_commitment_tx(tx, &kept_commit)?;
            irys_database::set_data_tx_included_height(tx, &orphan_submit_id, 2)?;
            irys_database::set_data_tx_included_height(tx, &publish_only_id, 1)?;
            irys_database::set_data_tx_promoted_height(tx, &publish_only_id, 2)?;
            irys_database::set_commitment_tx_included_height(tx, &orphan_commit.id(), 2)?;
            irys_database::set_commitment_tx_included_height(tx, &kept_commit.id(), 1)?;
            Ok(())
        })?;

        svc.persist_metadata(
            &[
                orphan_submit_sealed,
                orphan_publish_sealed,
                orphan_commit_sealed,
                orphan_epoch_sealed,
            ],
            &[],
            StreamEmission::Disabled,
        )?;

        db.view_eyre(|tx| {
            assert!(tx_header_by_txid(tx, &orphan_submit_id)?.is_none());
            assert!(tx_header_by_txid(tx, &publish_only_id)?.is_some());
            assert!(commitment_tx_by_txid(tx, &orphan_commit.id())?.is_none());
            assert!(commitment_tx_by_txid(tx, &kept_commit.id())?.is_some());
            Ok(())
        })
    }
}
