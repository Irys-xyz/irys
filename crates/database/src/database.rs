use std::ops::RangeBounds;
use std::path::Path;

use irys_types::DbSyncMode;

use crate::db_cache::{
    CachedChunk, CachedChunkIndexEntry, CachedChunkIndexMetadata, CachedDataRoot,
    CachedIngressChunkRoot, CachedIngressChunkRootKey,
};
use crate::tables::{
    CacheMetadata, CachedChunks, CachedChunksIndex, CachedDataRoots, CachedIngressChunkRoots,
    CompactCachedIngressProof, CompactCommitment, CompactIrysBlockHeader, CompactLedgerIndexItem,
    CompactTxHeader, IngressProofSubKey, IngressProofs, IrysBlockHeaders, IrysBlockIndexItems,
    IrysBlockStreamEvents, IrysCommitments, IrysDataTxHeaders, IrysPoAChunks, Metadata,
    MigratedBlockHashes, PeerListItems,
};

use crate::DatabaseProvider;
use crate::db::{IrysDatabaseExt as _, IrysDupCursorExt};
use crate::metadata::MetadataKey;
use crate::reth_ext::IrysRethDatabaseEnvMetricsExt as _;
use crate::scoped_tx::{Cache, ScopedTxMut};
use irys_types::data_tree::{Geometry, chunk_key, verify_data_chunk};
use irys_types::ingress::CachedIngressProof;
use irys_types::irys::IrysSigner;
use irys_types::{
    BlockHash, BlockHeight, BlockIndexItem, CommitmentTransaction, DataCommitment, DataLedger,
    DataTransactionHeader, DataTransactionMetadata, DatabaseVersion, H256, IngressProof,
    IrysAddress, IrysBlockHeader, IrysPeerId, IrysTransactionId, LedgerIndexItem,
    MAX_STORED_INGRESS_PROOFS_PER_SIGNER, MEGABYTE, PeerListItem, TxChunkOffset, UnixTimestamp,
    UnpackedChunk, generate_signer_chunk_root,
};
use reth_db::TableSet;
use reth_db::cursor::DbDupCursorRO as _;
use reth_db::mdbx::init_db_for;
use reth_db::table::{Table, TableInfo};
use reth_db::transaction::DbTx;
use reth_db::transaction::DbTxMut;
use reth_db::{
    ClientVersion, DatabaseEnv, DatabaseError,
    cursor::*,
    mdbx::{DatabaseArguments, MaxReadTransactionDuration},
};
use std::collections::BTreeSet;
use tracing::{debug, warn};

/// Extension trait adding Irys preset constructors to [`DatabaseArguments`].
pub trait IrysDatabaseArgs {
    /// Default args with the given sync mode.
    ///
    /// Unbounded read transaction duration, 10 MB growth step, 20 MB shrink threshold.
    fn irys_default(sync_mode: DbSyncMode) -> eyre::Result<DatabaseArguments>;

    /// Default args with `UtterlyNoSync` — for tests only.
    fn irys_testing() -> eyre::Result<DatabaseArguments>;

    /// Cache-tuned args: larger growth/shrink thresholds (50 MB / 100 MB).
    fn irys_cache(sync_mode: DbSyncMode) -> eyre::Result<DatabaseArguments>;
}

fn build_irys_db_args(
    sync_mode: DbSyncMode,
    growth_step_mb: usize,
    shrink_threshold_mb: usize,
) -> eyre::Result<DatabaseArguments> {
    Ok(DatabaseArguments::new(ClientVersion::default())
        .with_max_read_transaction_duration(Some(MaxReadTransactionDuration::Unbounded))
        // see https://github.com/isar/libmdbx/blob/0e8cb90d0622076ce8862e5ffbe4f5fcaa579006/mdbx.h#L3608
        .with_growth_step((growth_step_mb * MEGABYTE).into())
        .with_shrink_threshold((shrink_threshold_mb * MEGABYTE).try_into()?)
        .with_sync_mode(Some(sync_mode.into())))
}

impl IrysDatabaseArgs for DatabaseArguments {
    fn irys_default(sync_mode: DbSyncMode) -> eyre::Result<DatabaseArguments> {
        build_irys_db_args(sync_mode, 10, 20)
    }

    fn irys_testing() -> eyre::Result<DatabaseArguments> {
        // Cap the geometry so each unit-test DB doesn't reserve reth's 8 TiB
        // default map — many concurrent test envs would otherwise exhaust the
        // process's virtual address space (see `TEST_DB_GEOMETRY_MAX_SIZE`).
        Ok(Self::irys_default(DbSyncMode::UtterlyNoSync)?
            .with_geometry_max_size(Some(irys_types::TEST_DB_GEOMETRY_MAX_SIZE)))
    }

    fn irys_cache(sync_mode: DbSyncMode) -> eyre::Result<DatabaseArguments> {
        // Cache preset adjusts geometry for larger write batches (bigger growth
        // step / shrink threshold). Durability semantics are determined by the
        // caller-provided sync_mode, not by this preset.
        build_irys_db_args(sync_mode, 50, 100)
    }
}

fn with_optional_geometry_cap(
    mut args: DatabaseArguments,
    max_size: Option<usize>,
) -> DatabaseArguments {
    if let Some(max_size) = max_size {
        args = args.with_geometry_max_size(Some(max_size));
    }
    args
}

/// Builds [`DatabaseArguments`] for the **main consensus** database from a
/// [`irys_types::DatabaseConfig`]. Production uses reth's large default geometry;
/// when the config sets `geometry_max_size` (test configs do) that caps both the
/// max DB size and the virtual address-space reservation MDBX makes at open, so
/// many concurrent node databases don't exhaust the process's address space.
pub fn consensus_db_args(
    db_config: &irys_types::DatabaseConfig,
) -> eyre::Result<DatabaseArguments> {
    Ok(with_optional_geometry_cap(
        DatabaseArguments::irys_default(db_config.sync_mode)?,
        db_config.geometry_max_size,
    ))
}

/// Builds [`DatabaseArguments`] for the **cache** database from a
/// [`irys_types::DatabaseConfig`]: the `irys_cache` preset with `cache_sync_mode`,
/// capped by `geometry_max_size` exactly as [`consensus_db_args`] is.
pub fn cache_db_args(db_config: &irys_types::DatabaseConfig) -> eyre::Result<DatabaseArguments> {
    Ok(with_optional_geometry_cap(
        DatabaseArguments::irys_cache(db_config.cache_sync_mode)?,
        db_config.geometry_max_size,
    ))
}

/// Opens up an existing database or creates a new one at the specified path. Creates tables if
/// necessary. Read/Write mode.
pub fn open_or_create_db<P: AsRef<Path>, T: TableSet + TableInfo>(
    path: P,
    tables: &[T],
    args: DatabaseArguments,
) -> eyre::Result<DatabaseEnv> {
    // `with_metrics_and_tables` registers per-table counter/histogram handles
    // eagerly. A metrics recorder must be installed first; handles bound while
    // the no-op recorder is active stay no-op for the process lifetime.
    let db = init_db_for::<P, T>(path, args)?.with_metrics_and_tables(tables);

    Ok(db)
}

/// Inserts a [`IrysBlockHeader`] into [`IrysBlockHeaders`]
#[tracing::instrument(level = "debug", skip_all, fields(block_hash = ?block.block_hash))]
pub fn insert_block_header<T: DbTxMut>(tx: &T, block: &IrysBlockHeader) -> eyre::Result<()> {
    // A version 2 capacity header has no chunk and no row. A data header
    // still stores the chunk apart from the header body.
    if block.poa_chunk_required() {
        if let Some(chunk) = &block.poa.chunk {
            tx.put::<IrysPoAChunks>(block.block_hash, chunk.clone().into())?;
        } else {
            tracing::error!(block.hash = ?block.block_hash, target = "db::block_header", "poa chunk not present when writing the header");
        }
    }
    let mut block_without_chunk = block.clone();
    block_without_chunk.poa.chunk = None;
    tx.put::<IrysBlockHeaders>(
        block.block_hash,
        CompactIrysBlockHeader::for_key(block_without_chunk, block.block_hash)?,
    )?;
    Ok(())
}

/// Gets a [`IrysBlockHeader`] by it's [`BlockHash`]
pub fn block_header_by_hash<T: DbTx>(
    tx: &T,
    block_hash: &BlockHash,
    include_chunk: bool,
    // TODO: we should be typing these Results correctly (DatabaseError instead of eyre::Report)
) -> eyre::Result<Option<IrysBlockHeader>> {
    let mut block = tx
        .get::<IrysBlockHeaders>(*block_hash)?
        .map(|row| row.into_value(*block_hash))
        .transpose()?;

    if include_chunk
        && let Some(ref mut b) = block
        && b.poa_chunk_required()
    {
        b.poa.chunk = tx.get::<IrysPoAChunks>(*block_hash)?.map(Into::into);
        if b.poa.chunk.is_none() {
            match b {
                IrysBlockHeader::V1(_) => {}
                IrysBlockHeader::V2(_) => {
                    eyre::bail!(
                        "poa chunk not present when reading the header {}",
                        block_hash
                    );
                }
            }
        }
        if b.poa.chunk.is_none() && b.height != 0 {
            tracing::error!(block.hash = ?b.block_hash, height = b.height,  target = "db::block_header", "poa chunk not present when reading the header");
        }
    }

    Ok(block)
}

/// Resolves a block hash to its height, verifying canonical membership.
///
/// Looks up the hash in [`IrysBlockHeaders`] to get the height, then cross-checks
/// [`MigratedBlockHashes`] to confirm the canonical block at that height matches
/// the requested hash. Returns `None` if the block is unknown or non-canonical
/// (e.g., an orphan from a resolved fork).
///
/// Both reads happen in the same MDBX read transaction to avoid split-view races
/// during concurrent migration or rollback.
pub fn canonical_block_height_by_hash<T: DbTx>(
    tx: &T,
    block_hash: &BlockHash,
) -> eyre::Result<Option<u64>> {
    let Some(hdr) = tx
        .get::<IrysBlockHeaders>(*block_hash)?
        .map(|row| row.into_value(*block_hash))
        .transpose()?
    else {
        return Ok(None);
    };

    let canonical_hash = tx.get::<MigratedBlockHashes>(hdr.height)?;
    if canonical_hash == Some(*block_hash) {
        Ok(Some(hdr.height))
    } else {
        Ok(None)
    }
}

/// Returns the canonical block header at `height`, verified against
/// [`MigratedBlockHashes`].
///
/// `Ok(None)` when no canonical block is recorded at `height` (MBH has no row).
/// `Err` when MBH attests a canonical block at `height` but `IrysBlockHeaders`
/// has no entry for that hash — the two tables disagree, a hard inconsistency.
pub fn canonical_header_at_height<T: DbTx>(
    tx: &T,
    height: u64,
) -> eyre::Result<Option<IrysBlockHeader>> {
    let Some(canonical_hash) = tx.get::<MigratedBlockHashes>(height)? else {
        return Ok(None);
    };
    // MBH attested a canonical block at this height; a missing header means the
    // two tables disagree.
    let header = block_header_by_hash(tx, &canonical_hash, false)?.ok_or_else(|| {
        eyre::eyre!(
            "canonical metadata inconsistent: MigratedBlockHashes[{}] = {} but IrysBlockHeaders has no entry for that hash",
            height,
            canonical_hash
        )
    })?;
    if header.height != height {
        eyre::bail!(
            "canonical metadata inconsistent: MigratedBlockHashes[{}] = {} but IrysBlockHeaders[{}].height = {}",
            height,
            canonical_hash,
            canonical_hash,
            header.height
        );
    }
    Ok(Some(header))
}

/// Inserts a [`DataTransactionHeader`] into [`IrysDataTxHeaders`]
pub fn insert_tx_header<T: DbTxMut>(tx: &T, tx_header: &DataTransactionHeader) -> eyre::Result<()> {
    Ok(tx.put::<IrysDataTxHeaders>(
        tx_header.id,
        CompactTxHeader::for_key(tx_header.clone(), tx_header.id)?,
    )?)
}

/// Gets a [`DataTransactionHeader`] by it's [`IrysTransactionId`]
pub fn tx_header_by_txid<T: DbTx>(
    tx: &T,
    txid: &IrysTransactionId,
) -> eyre::Result<Option<DataTransactionHeader>> {
    if let Some(mut header) = tx
        .get::<IrysDataTxHeaders>(*txid)?
        .map(|row| row.into_value(*txid))
        .transpose()?
    {
        // Load metadata from separate table if it exists
        if let Some(metadata) = crate::get_data_tx_metadata(tx, txid)? {
            *header.metadata_mut() = metadata;
        }
        Ok(Some(header))
    } else {
        Ok(None)
    }
}

/// Fork-aware canonical-height lookups
/// ====================================
///
/// `IrysDataTxMetadata` (the non-fork-aware hint table written from
/// whatever block last became the local node's tip at a given height) is
/// not safe to trust on its own when answering "is this tx canonically
/// included on the chain a validator is currently evaluating?".  An
/// orphaned tip can leave a stranded `included_height` / `promoted_height`
/// behind, and Phase-1 scrub only fires on reorg.
///
/// `MigratedBlockHashes` (MBH) records the local node's canonical block hash
/// at each migrated height.  It is *branch-invariant* — attests the same hash
/// from every chain's perspective — ONLY for heights below the reorg floor.
///
/// **Reorg ceiling.**  Network-partition / deep-reorg recovery lets a
/// reorg rewind and rewrite already-migrated MBH rows up to
/// `block_tree_depth` deep (`recover_from_network_partition` →
/// `truncate_to_height` → `delete_block_index_range`).  So within
/// `(tip - block_tree_depth, tip - block_migration_depth]`, MBH is a
/// LOCAL-canonical view that can change across a reorg and disagree between
/// nodes evaluating competing forks.  Only heights at/below
/// `tip - block_tree_depth` are finalized and safe to key on by existence
/// alone.
///
/// The two helpers in this section return a height from `IrysDataTxMetadata`
/// only if MBH has a row for it ≤ `max_height` AND the canonical block at that
/// height actually carries the tx in the corresponding ledger (Submit for
/// `included_height`, Publish for `promoted_height`).  They return primitive
/// `Option<u64>` (no header mutation) so call sites can't accidentally treat a
/// stranded hint as canonical.  The content check is what makes `Some(h)` mean
/// "canonically included at `h` on THIS node's canonical chain" rather than "a
/// hint pointing at `h` exists": canonical metadata is now written only at
/// migration (atomically with `MigratedBlockHashes`), but a legacy/stranded
/// row — e.g. one written at depth-0 confirmation before that fix, or an
/// orphaned tip's row surviving a restart-interrupted reorg — can still collide
/// with a different canonical block migrated at the same height, where the
/// MBH-existence check alone would read it as truth.
///
/// The content check neutralizes stranded rows, but it does NOT make the result
/// branch-invariant inside the reorg window: `MigratedBlockHashes` is node-local
/// and can differ per branch above the reorg floor, so `Some(h)` is only
/// branch-agnostic when `h` is BELOW the reorg floor (`tip - block_tree_depth`),
/// where MBH is stable across every node/branch — exactly the contract of
/// `canonical_commitment_included_height`.  Callers evaluating a specific branch
/// within the reorg window must therefore either cap `max_height` at/below the
/// reorg floor or confirm membership against that branch's own by-hash ancestry;
/// they must not treat an in-window `Some(h)` as authoritative for a branch other
/// than this node's own.  Current callers:
///   - `data_txs_are_valid` (`block_validation.rs`) uses the content-based
///     ancestry walk (`get_previous_tx_inclusions`) as its primary path and
///     only falls back to these helpers for inclusions strictly below its
///     inclusion-history walk window (which spans at least the reorg window).
///   - the NC-0042 expiry fast path
///     (`ledger_expiry::resolve_submit_inclusion`) relies on the config
///     invariant that a ledger slot's lifetime exceeds `block_tree_depth`
///     (enforced in `Config::validate`), so any *expired* tx's inclusion is
///     necessarily below the reorg floor.
///   - `lookup_via_migrated_metadata` (`tx_inclusion.rs`) re-reads the block
///     and re-checks Submit membership before trusting the height.
/// Re-audit all of these together (and the `Searching { Publish }` arm in
/// `data_txs_are_valid`) whenever the reorg ceiling or those windows change.
fn canonical_metadata_height<T: DbTx>(
    tx: &T,
    txid: &IrysTransactionId,
    max_height: u64,
    pick: impl FnOnce(&DataTransactionMetadata) -> Option<u64>,
    ledger: DataLedger,
    field_name: &'static str,
) -> eyre::Result<Option<u64>> {
    let Some(metadata) = crate::get_data_tx_metadata(tx, txid)? else {
        return Ok(None);
    };
    let Some(height) = pick(&metadata) else {
        return Ok(None);
    };
    if height > max_height {
        debug!(
            tx.id = %txid,
            tx.height = height,
            max_height,
            field = field_name,
            "canonical lookup: metadata height exceeds max_height — rejecting hint"
        );
        return Ok(None);
    }
    // MBH-verified canonical header at the hint height. `None` = no canonical
    // block migrated at `height` (stranded local-tip write or not yet migrated);
    // `Err` = MBH/header cross-table inconsistency (surfaced to the caller).
    let Some(canonical_header) = canonical_header_at_height(tx, height)? else {
        debug!(
            tx.id = %txid,
            tx.height = height,
            field = field_name,
            "canonical lookup: MigratedBlockHashes has no row for hint — rejecting (stranded write or unmigrated)"
        );
        return Ok(None);
    };
    // Content check: a stranded/legacy metadata row not backed by canonical
    // block content (one not written atomically with `MigratedBlockHashes` at
    // migration — e.g. a depth-0 confirmation-time row from before metadata
    // became migration-only, or an orphaned tip's row surviving a
    // restart-interrupted reorg) can collide with a *different* canonical block
    // that migrated at the same height. `MigratedBlockHashes` existence alone
    // would then read that stranded hint as canonical truth.
    // Requiring the canonical block to actually carry the tx in `ledger` makes
    // such rows harmless — `Some(h)` proves canonical inclusion at `h`, not
    // merely that a hint exists. (This is the data-tx analogue of the check in
    // `canonical_commitment_included_height`.)
    if !canonical_header
        .get_data_ledger_tx_ids_ordered(ledger)
        .is_some_and(|ids| ids.contains(txid))
    {
        debug!(
            tx.id = %txid,
            tx.height = height,
            field = field_name,
            "canonical lookup: canonical block at hint does not carry tx in ledger — rejecting (stranded write)"
        );
        return Ok(None);
    }
    Ok(Some(height))
}

/// Returns the content-verified Submit-ledger inclusion height of `txid`, if
/// any, capped at `max_height`.
///
/// `Some(h)` means: `IrysDataTxMetadata` carries `included_height = h ≤
/// max_height`, `MigratedBlockHashes[h]` is `Some` (canonical), AND the
/// canonical block at `h` actually carries `txid` in its Submit ledger.  The
/// content check neutralizes a stranded hint left behind by an orphaned tip
/// (see `canonical_metadata_height`).
///
/// `None` means: tx unknown, metadata missing, hint > `max_height`, hint not
/// confirmed by MBH (stranded/unmigrated), OR the canonical block at the hint
/// does not include the tx.  Callers cannot distinguish these cases from the
/// return value alone — by design, since they all share the same outcome at
/// every existing call site ("no canonical Submit at or below `max_height`").
pub fn canonical_submit_height<T: DbTx>(
    tx: &T,
    txid: &IrysTransactionId,
    max_height: u64,
) -> eyre::Result<Option<u64>> {
    canonical_ledger_height(tx, txid, DataLedger::Submit, max_height)
}

/// Returns the content-verified Publish (promotion) height of `txid`, if any,
/// capped at `max_height`.
///
/// `Some(h)` means: `IrysDataTxMetadata` carries `promoted_height = h ≤
/// max_height`, `MigratedBlockHashes[h]` is `Some` (canonical), AND the
/// canonical block at `h` actually carries `txid` in its Publish ledger.
///
/// `None` is the validator-safe answer for *all* of: tx unknown, no
/// `promoted_height` hint, hint > `max_height`, hint not confirmed by MBH, OR
/// the canonical block at the hint does not include the tx.  This covers the
/// stranded-`promoted_height` bug: an orphaned local-tip write can leave a hint
/// that `MigratedBlockHashes` never recorded (unmigrated), or — once a
/// *different* block later migrates at the same height — one that MBH confirms
/// but the canonical block does not actually carry. Both now classify as "no
/// canonical promotion."
pub fn canonical_promoted_height<T: DbTx>(
    tx: &T,
    txid: &IrysTransactionId,
    max_height: u64,
) -> eyre::Result<Option<u64>> {
    canonical_ledger_height(tx, txid, DataLedger::Publish, max_height)
}

/// Returns the content-verified inclusion height of `txid` in `ledger`, if any,
/// capped at `max_height`.
///
/// `Publish` checks `promoted_height`; term ledgers (`Submit`, `OneYear`,
/// `ThirtyDay`) check `included_height`. In every case, `MigratedBlockHashes`
/// must confirm a canonical block at that height and that block must actually
/// carry `txid` in `ledger`.
pub fn canonical_ledger_height<T: DbTx>(
    tx: &T,
    txid: &IrysTransactionId,
    ledger: DataLedger,
    max_height: u64,
) -> eyre::Result<Option<u64>> {
    match ledger {
        DataLedger::Publish => canonical_metadata_height(
            tx,
            txid,
            max_height,
            |m| m.promoted_height,
            DataLedger::Publish,
            "promoted_height",
        ),
        DataLedger::Submit | DataLedger::OneYear | DataLedger::ThirtyDay => {
            canonical_metadata_height(
                tx,
                txid,
                max_height,
                |m| m.included_height,
                ledger,
                "included_height",
            )
        }
    }
}

/// Returns the content-verified term-ledger (`Submit`, `OneYear`, or
/// `ThirtyDay`) inclusion height of `txid`, if any, capped at `max_height`.
///
/// `Some(h)` means `IrysDataTxMetadata` carries `included_height = h <= max_height`,
/// `MigratedBlockHashes[h]` names a canonical block, and that block carries
/// `txid` in a non-Publish (term) data ledger.
pub fn canonical_data_tx_included_height<T: DbTx>(
    tx: &T,
    txid: &IrysTransactionId,
    max_height: u64,
) -> eyre::Result<Option<u64>> {
    let Some(metadata) = crate::get_data_tx_metadata(tx, txid)? else {
        return Ok(None);
    };
    let Some(height) = metadata.included_height else {
        return Ok(None);
    };
    if height > max_height {
        return Ok(None);
    }
    let Some(canonical_header) = canonical_header_at_height(tx, height)? else {
        return Ok(None);
    };
    let publish_id = u32::from(DataLedger::Publish);
    let in_term_ledger = canonical_header
        .data_ledgers
        .iter()
        .any(|dl| dl.ledger_id != publish_id && dl.tx_ids.0.contains(txid));
    if !in_term_ledger {
        return Ok(None);
    }
    Ok(Some(height))
}

/// Returns `true` iff `txid` is canonically migrated in any term data ledger
/// (`Submit`, `OneYear`, or `ThirtyDay`).
pub fn is_data_tx_canonically_migrated<T: DbTx>(
    tx: &T,
    txid: &IrysTransactionId,
) -> eyre::Result<bool> {
    Ok(canonical_data_tx_included_height(tx, txid, u64::MAX)?.is_some())
}

/// Returns `true` iff `txid` is canonically migrated in the commitment ledger.
pub fn is_commitment_tx_canonically_migrated<T: DbTx>(
    tx: &T,
    txid: &IrysTransactionId,
) -> eyre::Result<bool> {
    Ok(canonical_commitment_included_height(tx, txid, u64::MAX)?.is_some())
}

/// Returns the content-verified commitment inclusion height of `txid`, if any,
/// capped at `max_height`.
///
/// `Some(h)` means: `IrysCommitmentTxMetadata` carries `included_height = h ≤
/// max_height`, `MigratedBlockHashes[h]` is `Some` (canonical), AND the
/// canonical block at `h` actually carries `txid` in its commitment ledger.
///
/// The final content check exists to neutralize a stranded/legacy metadata row
/// not backed by canonical block content. Canonical metadata is now written only
/// at migration (atomically with `MigratedBlockHashes`), but a legacy row
/// written at depth-0 confirmation — or any `included_height` hint an orphaned
/// local tip left behind that no `ReorgEvent` cleared because the node restarted
/// before processing the orphan (the tree is rebuilt from the block index, which
/// forgets confirmed-but-unmigrated tips) — can survive. Once ANY winning block
/// later migrates at `h`, the MBH check alone reads that stranded hint as
/// canonical truth. Requiring the canonical header to actually include the tx
/// makes such stranded rows harmless — the invariant is that `Some(h)` proves
/// canonical inclusion at `h`, not merely that a hint exists.
/// Like the data-tx `canonical_submit_height`, this is only branch-invariant
/// BELOW the reorg floor — callers must pass `max_height ≤ tip -
/// block_tree_depth` and cover the reorg window by-hash separately.
///
/// `None` = tx unknown / no `included_height` / hint > `max_height` / hint not
/// confirmed by MBH / canonical block at the hint does not include the tx
/// (stranded write from an orphaned block).
///
/// Returns `Err` on cross-table inconsistency: MBH attests a canonical block at
/// `h` but `IrysBlockHeaders` has no entry for that hash.
pub fn canonical_commitment_included_height<T: DbTx>(
    tx: &T,
    txid: &IrysTransactionId,
    max_height: u64,
) -> eyre::Result<Option<u64>> {
    let Some(metadata) = crate::db_index::get_commitment_tx_metadata(tx, txid)? else {
        return Ok(None);
    };
    let Some(height) = metadata.included_height else {
        return Ok(None);
    };
    if height > max_height {
        return Ok(None);
    }
    let Some(canonical_header) = canonical_header_at_height(tx, height)? else {
        return Ok(None);
    };
    // Content check: a stranded hint from an orphaned tip points at a canonical
    // block that does not actually carry this commitment tx — treat it as no
    // canonical inclusion.
    if !canonical_header.commitment_tx_ids().contains(txid) {
        return Ok(None);
    }
    Ok(Some(height))
}

/// Writes `included_height = 0` for every commitment tx in the genesis block.
///
/// The commitment replay-dedup's finalized lookup
/// ([`canonical_commitment_included_height`]) keys on
/// `IrysCommitmentTxMetadata.included_height`, which is written for ordinary
/// blocks at migration by `BlockMigrationService`. Genesis
/// first-includes its commitments but is the block-index head, so it never
/// flows through the migration metadata writer and no row is ever
/// written for its commitment tx ids. Once genesis falls below the reorg floor
/// (`tip - block_tree_depth`), that finalized lookup is the ONLY dedup path
/// that can see a replayed genesis commitment — the by-hash ancestry walk only
/// covers the reorg window — so the row must exist for the dedup to be sound.
///
/// The write is unconditional and trivially idempotent (same value every boot):
/// a genesis commitment tx's only canonical inclusion IS genesis, so
/// `included_height = 0` is always correct; any pre-existing different value
/// would itself be a stray row this corrects. Running it at every boot (not
/// only at fresh genesis init) makes already-initialized data dirs converge on
/// upgrade restart — init-only would leave existing nodes without the row while
/// fresh nodes have it, yielding node-divergent replay verdicts.
///
/// Genesis must already be persisted before this runs. A missing
/// `MigratedBlockHashes[0]` or missing genesis header is therefore a hard
/// invariant violation and returns `Err` (fail loud, node refuses to start)
/// rather than silently skipping.
pub fn backfill_genesis_commitment_included_height(db: &DatabaseProvider) -> eyre::Result<()> {
    db.update_eyre(|tx| {
        let Some(genesis_header) = canonical_header_at_height(tx, 0)? else {
            eyre::bail!("genesis commitment backfill: MigratedBlockHashes has no row at height 0")
        };
        let commitment_ids = genesis_header.commitment_tx_ids();
        if !commitment_ids.is_empty() {
            crate::db_index::batch_set_commitment_tx_included_height(tx, commitment_ids.iter(), 0)?;
        }
        Ok(())
    })
}

/// Inserts a [`CommitmentTransaction`] into [`IrysCommitments`]
pub fn insert_commitment_tx<T: DbTxMut>(
    tx: &T,
    commitment_tx: &CommitmentTransaction,
) -> eyre::Result<()> {
    Ok(tx.put::<IrysCommitments>(
        commitment_tx.id(),
        CompactCommitment::for_key(commitment_tx.clone(), commitment_tx.id())?,
    )?)
}

/// Gets a [`CommitmentTransaction`] by it's [`IrysTransactionId`]
pub fn commitment_tx_by_txid<T: DbTx>(
    tx: &T,
    txid: &IrysTransactionId,
) -> eyre::Result<Option<CommitmentTransaction>> {
    Ok(tx
        .get::<IrysCommitments>(*txid)?
        .map(|row| row.into_value(*txid))
        .transpose()?)
}

/// Takes a [`DataTransactionHeader`] and caches its `data_commitment` and tx.id in a
/// cache database table ([`CachedDataRoots`]). Tracks all the tx.ids' that share the same
/// `data_commitment` (the same `data_root` and `data_size` under `geometry`).
pub fn cache_data_root(
    tx: &crate::scoped_tx::ScopedTxMut<crate::scoped_tx::Cache>,
    tx_header: &DataTransactionHeader,
    block_header: Option<&IrysBlockHeader>,
    geometry: &Geometry,
) -> eyre::Result<Option<CachedDataRoot>> {
    let key = tx_header.data_commitment(geometry);

    // Access the current cached entry from the database
    let result = tx.get::<CachedDataRoots>(key)?;

    // Create or update the CachedDataRoot
    let mut cached_data_root = match result {
        Some(existing) => existing,
        None => CachedDataRoot {
            data_size: tx_header.data_size,
            data_root: tx_header.data_root,
            txid_set: vec![tx_header.id],
            block_set: vec![],
            expiry_height: None,
            cached_at: UnixTimestamp::now()
                .map_err(|e| eyre::eyre!("Failed to get current timestamp: {}", e))?,
        },
    };

    // If the entry exists, update the timestamp and add the txid if necessary
    if !cached_data_root.txid_set.contains(&tx_header.id) {
        cached_data_root.txid_set.push(tx_header.id);
    }

    // If a block header is provided, record it in block_set and clear any
    // pre-confirmation expiry.  Authoritative block_set maintenance happens
    // atomically with the tip change in
    // `BlockMigrationService::persist_metadata` (see
    // `update_data_root_block_set` / `remove_data_root_block_set_entry`) —
    // by the time this is called from mempool's `on_block_confirmed`, the
    // hash is already present.  The append is kept as a defensive idempotent
    // write so direct callers of `cache_data_root` (tests, etc.) get
    // consistent state.
    if let Some(block_header) = block_header {
        if !cached_data_root
            .block_set
            .contains(&block_header.block_hash)
        {
            cached_data_root.block_set.push(block_header.block_hash);
        }
        cached_data_root.expiry_height = None;
    }

    // Update the database with the modified or new entry
    tx.put::<CachedDataRoots>(key, cached_data_root.clone())?;

    // Surface anomalous writes: a CDR with `block_set.is_empty()` and
    // `expiry_height.is_none()` has no lifetime bound and will land in the
    // `(None, None)` arm of `prune_data_root_cache` (evicted unless a local
    // ingress proof is present).  Under the authoritative-writer model this
    // should not be produced by the normal flow: confirmed entries get
    // their block_set populated by `BlockMigrationService::persist_metadata`
    // Phase 3, and unconfirmed entries get `expiry_height` set by
    // `cache_data_root_with_expiry`.  Direct callers of `cache_data_root`
    // that bypass both paths (e.g. test fixtures) can produce
    // this state — warn so operators see them.
    if cached_data_root.block_set.is_empty() && cached_data_root.expiry_height.is_none() {
        warn!(
            data_commitment = %key,
            tx.id = %tx_header.id,
            had_block_header = block_header.is_some(),
            "cached_data_commitment.anomalous_write: block_set empty and expiry_height None — entry has no lifetime bound"
        );
    }

    Ok(Some(cached_data_root))
}

/// Gets a [`CachedDataRoot`] by its [`DataCommitment`] from [`CachedDataRoots`] .
pub fn cached_data_root_by_commitment(
    tx: &crate::scoped_tx::ScopedTx<crate::scoped_tx::Cache>,
    data_commitment: DataCommitment,
) -> eyre::Result<Option<CachedDataRoot>> {
    Ok(tx.get::<CachedDataRoots>(data_commitment)?)
}

/// Ensures `block_hash` is present in the `block_set` of an existing
/// [`CachedDataRoot`] and clears `expiry_height` (matching `cache_data_root`'s
/// confirmation semantics). No-op if no entry exists for `data_commitment`.
/// helper is intended for migration-time consistency and must not fabricate
/// cache entries for commitments whose chunks the node never tracked.
///
/// **Append-before-clear ordering** (mirrors the `(empty, None)` warn in
/// `remove_data_root_block_set_entry`): the `block_set.push` happens before
/// `expiry_height` is cleared in the same write tx, so the
/// `(block_set.is_empty(), expiry_height.is_none())` post-condition is
/// unreachable here — the new block_hash anchors the lifetime bound before
/// the pre-confirmation expiry is dropped.  No warn arm needed.
///
/// Returns `true` if the row was modified.
pub fn update_data_root_block_set(
    tx: &ScopedTxMut<Cache>,
    data_commitment: DataCommitment,
    block_hash: H256,
) -> eyre::Result<bool> {
    let Some(mut cdr) = tx.get::<CachedDataRoots>(data_commitment)? else {
        return Ok(false);
    };
    let already_present = cdr.block_set.contains(&block_hash);
    let needs_expiry_clear = cdr.expiry_height.is_some();
    if already_present && !needs_expiry_clear {
        return Ok(false);
    }
    if !already_present {
        cdr.block_set.push(block_hash);
    }
    if needs_expiry_clear {
        cdr.expiry_height = None;
    }
    tx.put::<CachedDataRoots>(data_commitment, cdr)?;
    Ok(true)
}

/// Removes `block_hash` from the `block_set` of an existing [`CachedDataRoot`].
/// Used when migration clears an orphaned block during reorg so `block_set`
/// stops accumulating dead references.  No-op if the entry is absent or the
/// hash is not present.  `expiry_height` is intentionally left untouched: any
/// re-anchoring of an orphaned tx is handled by the mempool reorg path.
///
/// Returns `true` if the row was modified.
pub fn remove_data_root_block_set_entry(
    tx: &ScopedTxMut<Cache>,
    data_commitment: DataCommitment,
    block_hash: H256,
) -> eyre::Result<bool> {
    let Some(mut cdr) = tx.get::<CachedDataRoots>(data_commitment)? else {
        return Ok(false);
    };
    let before = cdr.block_set.len();
    cdr.block_set.retain(|h| h != &block_hash);
    if cdr.block_set.len() == before {
        return Ok(false);
    }
    let now_anomalous = cdr.block_set.is_empty() && cdr.expiry_height.is_none();
    tx.put::<CachedDataRoots>(data_commitment, cdr)?;
    if now_anomalous {
        // Reorg scrub left the CDR with no canonical block hashes and no
        // pre-confirmation expiry.  Mempool's orphan re-anchor path
        // (`handle_confirmed_data_tx_reorg`) is expected to re-ingest the
        // orphaned tx and restore `expiry_height` via
        // `cache_data_root_with_expiry`.  If that doesn't happen, the entry
        // sits in the `(None, None)` arm and is only evicted by
        // `prune_data_root_cache` after the local-proof exemption check.
        warn!(
            %data_commitment,
            removed_block_hash = %block_hash,
            "cached_data_commitment.anomalous_state_after_scrub: block_set now empty and expiry_height None — awaiting mempool orphan re-anchor or prune"
        );
    }
    Ok(true)
}

type IsDuplicate = bool;

/// Caches a [`UnpackedChunk`] - returns `true` if the chunk was a duplicate (present in [`CachedChunks`])
/// and was not inserted into [`CachedChunksIndex`] or [`CachedChunks`]
/// This function ensures that the chunk's `data_commitment` exists in CachedDataRoots before
/// storing the chunk.
pub fn cache_chunk(
    tx: &crate::scoped_tx::ScopedTxMut<crate::scoped_tx::Cache>,
    chunk: &UnpackedChunk,
    geometry: &Geometry,
) -> eyre::Result<IsDuplicate> {
    let data_commitment = chunk.data_commitment(geometry);
    if tx.get::<CachedDataRoots>(data_commitment)?.is_none() {
        return Err(eyre::eyre!(
            "Data commitment {} not found in CachedDataRoots",
            data_commitment
        ));
    }

    Ok(cache_chunk_verified(tx, chunk, geometry)? == CacheChunkOutcome::Duplicate)
}

/// What [`cache_chunk_verified`] did with a chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheChunkOutcome {
    Written,
    /// Already present in [`CachedChunks`]; nothing was inserted.
    Duplicate,
    /// The chunk's `data_commitment` is absent from [`CachedDataRoots`]; nothing was inserted.
    DataRootGone,
}

/// Caches a [`UnpackedChunk`] for callers that check the `data_commitment` earlier than the
/// commit (e.g. the write-behind writer).
///
/// The [`CachedDataRoots`] row is re-read in the same transaction as the writes, so a
/// commitment pruned since the caller's check cannot leave orphaned chunk rows. A chunk whose
/// commitment is gone is skipped and reported as [`CacheChunkOutcome::DataRootGone`].
#[tracing::instrument(level = "trace", skip_all)]
pub fn cache_chunk_verified(
    tx: &crate::scoped_tx::ScopedTxMut<crate::scoped_tx::Cache>,
    chunk: &UnpackedChunk,
    geometry: &Geometry,
) -> eyre::Result<CacheChunkOutcome> {
    let data_commitment = chunk.data_commitment(geometry);
    // The body is keyed by commitment and chunk index.
    // Proof storage identity does not define body identity.
    let chunk_key = chunk_key(data_commitment, chunk.tx_offset);

    if tx.get::<CachedDataRoots>(data_commitment)?.is_none() {
        debug!(
            "Data commitment {} is no longer cached, skipping chunk {}",
            &data_commitment, &chunk_key
        );
        return Ok(CacheChunkOutcome::DataRootGone);
    }

    if tx.get::<CachedChunks>(chunk_key)?.is_some() {
        warn!(
            "Chunk {} of {} is already cached, skipping..",
            &chunk_key, &data_commitment
        );
        return Ok(CacheChunkOutcome::Duplicate);
    }

    let value = CachedChunkIndexEntry {
        index: chunk.tx_offset,
        meta: CachedChunkIndexMetadata {
            chunk_key,
            chunk_path_hash: chunk.chunk_path_hash(),
            updated_at: UnixTimestamp::now()
                .map_err(|e| eyre::eyre!("Failed to get current timestamp: {}", e))?,
        },
    };

    debug!(
        "Caching chunk {} ({}) of {}",
        &chunk.tx_offset, &chunk_key, &data_commitment
    );

    tx.put::<CachedChunksIndex>(data_commitment, value)?;
    tx.put::<CachedChunks>(
        chunk_key,
        CachedChunk {
            chunk: Some(chunk.bytes.clone()),
            data_path: chunk.data_path.clone(),
            data_commitment,
            tx_offset: chunk.tx_offset,
        },
    )?;
    Ok(CacheChunkOutcome::Written)
}

/// Retrieves a cached chunk ([`CachedChunkIndexMetadata`]) from the [`CachedChunksIndex`] using its parent [`DataCommitment`] and [`TxChunkOffset`]
pub fn cached_chunk_meta_by_offset(
    tx: &crate::scoped_tx::ScopedTx<crate::scoped_tx::Cache>,
    data_commitment: DataCommitment,
    chunk_offset: TxChunkOffset,
) -> eyre::Result<Option<CachedChunkIndexMetadata>> {
    let mut cursor = tx.cursor_dup_read::<CachedChunksIndex>()?;
    Ok(cursor
        .seek_by_key_subkey(data_commitment, *chunk_offset)?
        // make sure we find the exact subkey - dupsort seek can seek to the value, or a value greater than if it doesn't exist.
        .filter(|result| result.index == chunk_offset)
        .map(|index_entry| index_entry.meta))
}
/// Retrieves a cached chunk ([`(CachedChunkIndexMetadata, CachedChunk)`]) from the cache ([`CachedChunks`] and [`CachedChunksIndex`]) using its parent  [`DataCommitment`] and [`TxChunkOffset`]
pub fn cached_chunk_by_chunk_offset(
    tx: &crate::scoped_tx::ScopedTx<crate::scoped_tx::Cache>,
    data_commitment: DataCommitment,
    chunk_offset: TxChunkOffset,
) -> eyre::Result<Option<(CachedChunkIndexMetadata, CachedChunk)>> {
    let mut cursor = tx.cursor_dup_read::<CachedChunksIndex>()?;

    if let Some(index_entry) = cursor
        .seek_by_key_subkey(data_commitment, *chunk_offset)?
        .filter(|e| e.index == chunk_offset)
    {
        let meta: CachedChunkIndexMetadata = index_entry.into();
        // the cached chunk always has an entry if the index entry exists
        Ok(Some((
            meta.clone(),
            tx.get::<CachedChunks>(meta.chunk_key)?
                .ok_or_else(|| eyre::eyre!("Chunk has an index entry but no data entry"))?,
        )))
    } else {
        Ok(None)
    }
}

/// Checks whether a chunk is held in the cache without copying its 256 KiB body
/// on the common hit path.
///
/// Looks up the small [`CachedChunksIndex`] row for `(data_commitment, tx_offset)`
/// and compares its `chunk_key`. The index row and body are written and
/// deleted together, so an index match confirms possession directly. Falls back
/// to [`CachedChunks`] only on an index miss, preserving possession checks for
/// keys cached under different coordinates while costing nothing on a miss.
pub fn cached_chunk_is_held(
    tx: &crate::scoped_tx::ScopedTx<crate::scoped_tx::Cache>,
    data_commitment: DataCommitment,
    tx_offset: TxChunkOffset,
    expected_chunk_key: &irys_types::ChunkKey,
) -> eyre::Result<bool> {
    if let Some(meta) = cached_chunk_meta_by_offset(tx, data_commitment, tx_offset)?
        && meta.chunk_key == *expected_chunk_key
    {
        return Ok(true);
    }
    Ok(tx.get::<CachedChunks>(*expected_chunk_key)?.is_some())
}

fn validated_cached_data_root(
    tx: &crate::scoped_tx::ScopedTx<crate::scoped_tx::Cache>,
    data_commitment: DataCommitment,
    tx_offset: TxChunkOffset,
    geometry: &Geometry,
) -> eyre::Result<Option<CachedDataRoot>> {
    let Some(cdr) = cached_data_root_by_commitment(tx, data_commitment)? else {
        return Ok(None);
    };
    let Ok(chunk_count) =
        crate::db_cache::data_size_to_chunk_count(cdr.data_size, geometry.chunk_size())
    else {
        return Ok(None);
    };
    if *tx_offset >= chunk_count {
        debug!(
            %data_commitment,
            tx_offset = %tx_offset,
            data_size = cdr.data_size,
            "data commitment offset is past the cached data size"
        );
        return Ok(None);
    }
    Ok(Some(cdr))
}

/// Announcement metadata for `(data_commitment, tx_offset)` from the chunk cache
/// index without reading the 256 KiB chunk body from [`CachedChunks`].
///
/// The tree root and size come from [`CachedDataRoots`]. `Ok(None)` when the commitment is
/// not cached, the offset is outside `[0, chunk_count(data_size))`, or the
/// offset is not indexed (reclaim deletes the index entry and body atomically).
pub fn cached_chunk_announcement(
    tx: &crate::scoped_tx::ScopedTx<crate::scoped_tx::Cache>,
    data_commitment: DataCommitment,
    tx_offset: TxChunkOffset,
    geometry: &Geometry,
) -> eyre::Result<Option<irys_types::gossip::v2::ChunkAnnouncement>> {
    let Some(cached_data_root) =
        validated_cached_data_root(tx, data_commitment, tx_offset, geometry)?
    else {
        return Ok(None);
    };
    let Some(meta) = cached_chunk_meta_by_offset(tx, data_commitment, tx_offset)? else {
        return Ok(None);
    };
    Ok(Some(irys_types::gossip::v2::ChunkAnnouncement {
        data_root: cached_data_root.data_root,
        data_size: cached_data_root.data_size,
        tx_offset,
        chunk_path_hash: meta.chunk_path_hash,
    }))
}

/// Unpacked body for `(data_commitment, tx_offset)` from the chunk cache.
///
/// `data_root` and `data_size` come from [`CachedDataRoots`], never from a
/// caller, so a peer cannot make us echo a wrong size. `Ok(None)` when the
/// commitment is not cached, the offset is outside `[0, chunk_count(data_size))`,
/// the offset is not indexed, or the body was reclaimed.
pub fn cached_unpacked_chunk(
    tx: &crate::scoped_tx::ScopedTx<crate::scoped_tx::Cache>,
    data_commitment: DataCommitment,
    tx_offset: TxChunkOffset,
    geometry: &Geometry,
) -> eyre::Result<Option<UnpackedChunk>> {
    let Some(cdr) = validated_cached_data_root(tx, data_commitment, tx_offset, geometry)? else {
        return Ok(None);
    };
    let Some((_meta, cached)) = cached_chunk_by_chunk_offset(tx, data_commitment, tx_offset)?
    else {
        return Ok(None);
    };
    let Some(bytes) = cached.chunk else {
        debug!(
            %data_commitment,
            tx_offset = %tx_offset,
            "cache index hit but chunk body missing; cannot serve data commitment fetch"
        );
        return Ok(None);
    };
    Ok(Some(UnpackedChunk {
        data_root: cdr.data_root,
        data_size: cdr.data_size,
        data_path: cached.data_path,
        bytes,
        tx_offset,
    }))
}

/// Retrieves one validated compact ingress chunk root for an exact signer and tx offset.
pub fn cached_ingress_chunk_root<T: DbTx>(
    tx: &T,
    data_commitment: DataCommitment,
    address: IrysAddress,
    tx_offset: TxChunkOffset,
) -> Result<Option<CachedIngressChunkRoot>, DatabaseError> {
    let key = CachedIngressChunkRootKey {
        data_commitment,
        address,
    };
    let mut cursor = tx.cursor_dup_read::<CachedIngressChunkRoots>()?;
    Ok(cursor
        .seek_by_key_subkey(key, *tx_offset)?
        .filter(|leaf| leaf.tx_offset == tx_offset))
}

/// Loads a complete, gap-free compact signer-bound chunk-root sequence.
///
/// `None` means at least one expected validated position has not been recorded.
/// Rows are returned only after every exact offset is present.
pub fn complete_ingress_chunk_roots<T>(
    tx: &T,
    data_commitment: DataCommitment,
    address: IrysAddress,
    data_size: u64,
    chunk_size: u64,
) -> eyre::Result<Option<Vec<CachedIngressChunkRoot>>>
where
    T: DbTx,
    T::DupCursor<CachedIngressChunkRoots>: IrysDupCursorExt<CachedIngressChunkRoots>,
{
    let expected_count = crate::db_cache::data_size_to_chunk_count(data_size, chunk_size)?;
    complete_ingress_chunk_roots_in_range(
        tx,
        data_commitment,
        address,
        0,
        expected_count,
        data_size,
        chunk_size,
    )
}

/// Loads a complete, gap-free compact chunk-root sequence for the requested
/// half-open transaction-relative chunk range.
pub fn complete_ingress_chunk_roots_in_range<T>(
    tx: &T,
    data_commitment: DataCommitment,
    address: IrysAddress,
    chunk_start: u32,
    chunk_end: u32,
    data_size: u64,
    chunk_size: u64,
) -> eyre::Result<Option<Vec<CachedIngressChunkRoot>>>
where
    T: DbTx,
    T::DupCursor<CachedIngressChunkRoots>: IrysDupCursorExt<CachedIngressChunkRoots>,
{
    let expected_count = crate::db_cache::data_size_to_chunk_count(data_size, chunk_size)?;
    eyre::ensure!(
        chunk_start < chunk_end && chunk_end <= expected_count,
        "invalid ingress chunk-root range [{chunk_start}, {chunk_end}) for {expected_count} chunks"
    );
    let key = CachedIngressChunkRootKey {
        data_commitment,
        address,
    };
    let mut cursor = tx.cursor_dup_read::<CachedIngressChunkRoots>()?;
    // Rows may be missing, so do not reserve the full range before the first read.
    let mut roots = Vec::with_capacity(((chunk_end - chunk_start) as usize).min(1024));
    let mut walker = cursor.walk_dup(Some(key), Some(chunk_start))?;
    for raw_offset in chunk_start..chunk_end {
        let Some((walked_key, leaf)) = walker.next().transpose()? else {
            return Ok(None);
        };
        if walked_key != key || leaf.tx_offset != TxChunkOffset::from(raw_offset) {
            return Ok(None);
        }
        roots.push(leaf);
    }
    Ok(Some(roots))
}

/// Persists one validated signer-bound chunk root idempotently. The key
/// includes the signer address, so a key change cannot silently reuse roots
/// derived for another signer. Recording a root never authorizes cached-body eviction; see
/// [`delete_reclaimable_cached_chunks_older_than`].
pub fn store_signer_chunk_root(
    tx: &ScopedTxMut<Cache>,
    data_commitment: DataCommitment,
    address: IrysAddress,
    tx_offset: TxChunkOffset,
    signer_chunk_root: H256,
) -> Result<(), DatabaseError> {
    let key = CachedIngressChunkRootKey {
        data_commitment,
        address,
    };
    let mut cursor = tx.cursor_dup_read::<CachedIngressChunkRoots>()?;
    // A duplicate gossip delivery must not change an already-validated root.
    if let Some(existing) = cursor
        .seek_by_key_subkey(key, *tx_offset)?
        .filter(|existing| existing.tx_offset == tx_offset)
    {
        if existing.signer_chunk_root != signer_chunk_root {
            return Err(DatabaseError::Other(format!(
                "conflicting ingress chunk root for data commitment {data_commitment}, address {address}, offset {tx_offset}"
            )));
        }
        return Ok(());
    }
    drop(cursor);
    tx.put::<CachedIngressChunkRoots>(
        key,
        CachedIngressChunkRoot {
            tx_offset,
            signer_chunk_root,
        },
    )
}

/// Backfills compact ingress hashes for validated chunk bodies cached by a
/// pre-compact-leaf binary and returns commitments that should retry proof generation.
///
/// Existing records are scanned first, so ordinary restarts only perform
/// metadata reads. Chunk bodies are hashed only when the current signer lacks
/// the exact `(data_commitment, tx_offset)` record. The write phase rechecks that the
/// cache row and body still exist, preventing terminal cache cleanup from racing a
/// stale backfill snapshot and resurrecting orphan leaf state.
pub fn backfill_cached_ingress_chunk_roots(
    db: &DatabaseProvider,
    address: IrysAddress,
    geometry: &Geometry,
) -> eyre::Result<BTreeSet<DataCommitment>> {
    use crate::db::DatabaseProviderCacheExt as _;
    let (mut retry_roots, missing) = db.view_cache_eyre(|tx| {
        let mut existing = BTreeSet::new();
        let mut retry_roots = BTreeSet::new();
        let mut leaf_roots = BTreeSet::new();
        let mut leaf_cursor = tx.cursor_read::<CachedIngressChunkRoots>()?;
        let mut leaf_walker = leaf_cursor.walk(None)?;
        while let Some((key, leaf)) = leaf_walker.next().transpose()? {
            if key.address != address {
                continue;
            }
            existing.insert((key.data_commitment, leaf.tx_offset));
            leaf_roots.insert(key.data_commitment);
        }
        drop(leaf_walker);
        drop(leaf_cursor);

        for data_commitment in leaf_roots {
            if let Some(cdr) = tx.get::<CachedDataRoots>(data_commitment)?
                && !cdr.block_set.is_empty()
            {
                let mut tx_ids = cdr.txid_set;
                tx_ids.sort_unstable();
                tx_ids.dedup();
                let mut missing_proof = false;
                for tx_id in tx_ids {
                    if ingress_proofs_by_tx_signer(tx, tx_id, address)?.is_empty() {
                        missing_proof = true;
                        break;
                    }
                }
                if missing_proof {
                    retry_roots.insert(data_commitment);
                }
            }
        }

        let mut missing = Vec::new();
        let mut chunk_cursor = tx.cursor_dup_read::<CachedChunksIndex>()?;
        let mut chunk_walker = chunk_cursor.walk(None)?;
        while let Some((data_commitment, entry)) = chunk_walker.next().transpose()? {
            if existing.contains(&(data_commitment, entry.index)) {
                continue;
            }
            // The cached proof is checked against the commitment that keys the
            // cache row and the size the row keeps.
            let Some(data_size) = tx
                .get::<CachedDataRoots>(data_commitment)?
                .map(|cdr| cdr.data_size)
            else {
                continue;
            };
            let Some(cached) = tx.get::<CachedChunks>(entry.meta.chunk_key)? else {
                warn!(
                    %data_commitment,
                    tx_offset = %entry.index,
                    "Skipping ingress-hash backfill for an index entry without a cached body"
                );
                continue;
            };
            let Some(bytes) = cached.chunk else {
                continue;
            };
            if let Err(error) = verify_data_chunk(
                geometry,
                data_commitment,
                data_size,
                entry.index,
                &bytes.0,
                &cached.data_path.0,
            ) {
                warn!(
                    %data_commitment,
                    tx_offset = %entry.index,
                    %error,
                    "Skipping invalid cached chunk during ingress-root backfill"
                );
                continue;
            }
            let signer_chunk_root = generate_signer_chunk_root(geometry, &bytes.0, address)?;
            missing.push((
                data_commitment,
                entry.index,
                entry.meta.chunk_key,
                signer_chunk_root,
            ));
        }
        Ok((retry_roots, missing))
    })?;

    let inserted_roots = db.update_cache_eyre(|tx| {
        let mut inserted_roots = BTreeSet::new();
        for (data_commitment, tx_offset, chunk_key, signer_chunk_root) in &missing {
            if tx.get::<CachedDataRoots>(*data_commitment)?.is_none()
                || tx.get::<CachedChunks>(*chunk_key)?.is_none()
            {
                continue;
            }
            store_signer_chunk_root(
                tx,
                *data_commitment,
                address,
                *tx_offset,
                *signer_chunk_root,
            )?;
            inserted_roots.insert(*data_commitment);
        }
        Ok(inserted_roots)
    })?;
    retry_roots.extend(inserted_roots);
    Ok(retry_roots)
}

/// Deletes every cached ingress chunk root associated with a data commitment.
/// The deletion covers all signer keys.
pub fn delete_ingress_chunk_roots_by_commitment(
    tx: &ScopedTxMut<Cache>,
    data_commitment: DataCommitment,
) -> eyre::Result<u64> {
    let start = CachedIngressChunkRootKey {
        data_commitment,
        address: IrysAddress::default(),
    };
    let mut cursor = tx.cursor_read::<CachedIngressChunkRoots>()?;
    let mut walker = cursor.walk(Some(start))?;
    let mut keys = BTreeSet::new();
    let mut deleted = 0_u64;
    while let Some((key, _)) = walker.next().transpose()? {
        if key.data_commitment != data_commitment {
            break;
        }
        keys.insert(key);
        deleted = deleted.saturating_add(1);
    }
    drop(walker);
    drop(cursor);
    for key in &keys {
        tx.delete::<CachedIngressChunkRoots>(*key, None)?;
    }
    Ok(deleted)
}

/// Deletes [`CachedChunk`]s from [`CachedChunks`] by looking up the [`ChunkKey`] in [`CachedChunksIndex`]
/// It also removes the index values
pub fn delete_cached_chunks_by_data_commitment(
    tx: &crate::scoped_tx::ScopedTxMut<crate::scoped_tx::Cache>,
    data_commitment: DataCommitment,
) -> eyre::Result<u64> {
    let mut chunks_pruned = 0;
    // get all chunks specified by the `CachedChunksIndex`
    let mut cursor = tx.cursor_dup_write::<CachedChunksIndex>()?;
    let mut walker = cursor.walk_dup(Some(data_commitment), None)?; // iterate a specific key's subkeys
    while let Some((_k, c)) = walker.next().transpose()? {
        // delete them
        tx.delete::<CachedChunks>(c.meta.chunk_key, None)?;
        chunks_pruned += 1;
    }
    // delete the key (and all subkeys) from the index
    tx.delete::<CachedChunksIndex>(data_commitment, None)?;
    Ok(chunks_pruned)
}

/// Capacity-prunes only bodies old enough to evict, present in
/// `durable_tx_offsets`, and backed by the current signer's compact ingress
/// hash. The independent gates preserve the reclamation invariant during
/// rolling upgrade as well as normal writes.
pub fn delete_reclaimable_cached_chunks_older_than(
    tx: &crate::scoped_tx::ScopedTxMut<crate::scoped_tx::Cache>,
    data_commitment: DataCommitment,
    address: IrysAddress,
    durable_tx_offsets: &BTreeSet<TxChunkOffset>,
    older_than: UnixTimestamp,
) -> eyre::Result<u64> {
    reclaim_cached_chunks_older_than(tx, data_commitment, address, durable_tx_offsets, older_than)
        .map(|counts| counts.deleted)
}

/// What [`reclaim_cached_chunks_older_than`] did with the bodies of one root
/// whose offsets were in `durable_tx_offsets`. Other bodies of the root are
/// not counted.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ReclaimCounts {
    pub deleted: u64,
    /// Durable, but updated at or after `older_than`.
    pub too_young: u64,
    /// Durable and old enough, but the current signer has no compact ingress
    /// hash for the chunk. These are never deleted by this path.
    pub no_ingress_hash: u64,
}

/// [`delete_reclaimable_cached_chunks_older_than`], reporting why each
/// durable body was kept or deleted.
pub fn reclaim_cached_chunks_older_than(
    tx: &ScopedTxMut<Cache>,
    data_commitment: DataCommitment,
    address: IrysAddress,
    durable_tx_offsets: &BTreeSet<TxChunkOffset>,
    older_than: UnixTimestamp,
) -> eyre::Result<ReclaimCounts> {
    let mut counts = ReclaimCounts::default();
    let leaf_key = CachedIngressChunkRootKey {
        data_commitment,
        address,
    };
    let mut leaf_cursor = tx.cursor_dup_read::<CachedIngressChunkRoots>()?;
    let mut cursor = tx.cursor_dup_write::<CachedChunksIndex>()?;
    let mut walker = cursor.walk_dup(Some(data_commitment), None)?;
    while let Some((_key, entry)) = walker.next().transpose()? {
        if !durable_tx_offsets.contains(&entry.index) {
            continue;
        }
        if entry.meta.updated_at >= older_than {
            counts.too_young += 1;
            continue;
        }
        let has_ingress_hash = leaf_cursor
            .seek_by_key_subkey(leaf_key, *entry.index)?
            .is_some_and(|leaf| leaf.tx_offset == entry.index);
        if !has_ingress_hash {
            counts.no_ingress_hash += 1;
            continue;
        }
        tx.delete::<CachedChunks>(entry.meta.chunk_key, None)?;
        walker.delete_current()?;
        counts.deleted += 1;
    }
    // MDBX removes the dupsort key with its final value, preserving the
    // `dup_count(root) == None` empty-bucket invariant used by cache callers.
    Ok(counts)
}

/// Capacity-prunes bodies of `tx_offsets` older than `older_than`, with no
/// durability or ingress-hash gate. Only for chunks this node is neither
/// assigned to store nor proving: their only copy is not here.
pub fn delete_unprotected_cached_chunks_older_than(
    tx: &ScopedTxMut<Cache>,
    data_commitment: DataCommitment,
    tx_offsets: &BTreeSet<TxChunkOffset>,
    older_than: UnixTimestamp,
) -> eyre::Result<u64> {
    let mut chunks_pruned = 0;
    let mut cursor = tx.cursor_dup_write::<CachedChunksIndex>()?;
    let mut walker = cursor.walk_dup(Some(data_commitment), None)?;
    while let Some((_key, entry)) = walker.next().transpose()? {
        if entry.meta.updated_at >= older_than || !tx_offsets.contains(&entry.index) {
            continue;
        }
        tx.delete::<CachedChunks>(entry.meta.chunk_key, None)?;
        walker.delete_current()?;
        chunks_pruned += 1;
    }
    Ok(chunks_pruned)
}

pub fn get_cache_size<T: Table, TX: DbTx>(tx: &TX, chunk_size: u64) -> eyre::Result<(u64, u64)> {
    let chunk_count: usize = tx.entries::<T>()?;
    let chunk_count_u64 = u64::try_from(chunk_count)
        .map_err(|_| eyre::eyre!("Cache size chunk_count does not fit into u64"))?;
    let total_size = chunk_count_u64
        .checked_mul(chunk_size)
        .ok_or_else(|| eyre::eyre!("Cache size calculation overflow"))?;
    Ok((chunk_count_u64, total_size))
}

pub fn insert_peer_list_item<T: DbTxMut>(
    tx: &T,
    peer_id: &IrysPeerId,
    peer_list_entry: &PeerListItem,
) -> eyre::Result<()> {
    // Convert PeerListItem to PeerListItemInner for database storage
    let inner = peer_list_entry.to_inner();

    // Validate that the peer_id in the payload matches the supplied peer_id
    if peer_list_entry.peer_id != *peer_id {
        eyre::bail!(
            "Peer ID mismatch: supplied peer_id {:?} does not match PeerListItem.peer_id {:?}",
            peer_id,
            peer_list_entry.peer_id
        );
    }

    Ok(tx.put::<PeerListItems>(*peer_id, inner.into())?)
}

/// Deletes a peer from the persistent peer list. Returns `true` if a row was
/// present. Used to evict a peer we can no longer peer with (e.g. a `chain_id`
/// mismatch surfaced during a handshake) so it is not reloaded on restart.
pub fn delete_peer_list_item<T: DbTxMut>(tx: &T, peer_id: &IrysPeerId) -> eyre::Result<bool> {
    Ok(tx.delete::<PeerListItems>(*peer_id, None)?)
}

/// Gets all ingress proofs associated with one transaction.
pub fn ingress_proofs_by_tx(
    read_tx: &crate::scoped_tx::ScopedTx<crate::scoped_tx::Cache>,
    tx_id: H256,
) -> eyre::Result<Vec<(H256, CompactCachedIngressProof)>> {
    let mut cursor = read_tx.cursor_dup_read::<IngressProofs>()?;
    let walker = cursor.walk_dup(Some(tx_id), None)?;
    let proofs: Vec<(H256, CompactCachedIngressProof)> =
        walker.collect::<Result<Vec<_>, DatabaseError>>()?;

    Ok(proofs)
}

fn collect_ingress_proofs_by_tx_signer<TX: DbTx>(
    tx: &TX,
    tx_id: H256,
    address: IrysAddress,
) -> Result<Vec<CompactCachedIngressProof>, DatabaseError> {
    let mut cursor = tx.cursor_dup_read::<IngressProofs>()?;
    let walker = cursor.walk_dup(
        Some(tx_id),
        Some(IngressProofSubKey {
            address,
            chunk_start: 0,
        }),
    )?;
    let mut proofs = Vec::new();
    for entry in walker {
        let (_, proof) = entry?;
        if proof.address != address {
            break;
        }
        proofs.push(proof);
    }
    Ok(proofs)
}

pub fn ingress_proofs_by_tx_signer(
    read_tx: &crate::scoped_tx::ScopedTx<crate::scoped_tx::Cache>,
    tx_id: H256,
    address: IrysAddress,
) -> eyre::Result<Vec<CompactCachedIngressProof>> {
    Ok(collect_ingress_proofs_by_tx_signer(
        read_tx.inner(),
        tx_id,
        address,
    )?)
}

/// Deletes all ingress proof rows for a specific (transaction, address) pair,
/// leaving proofs from other signers intact.
/// Returns `true` if any row was deleted, `false` if no matching row was found.
///
/// **Test-only** (`#[cfg(test)]`). This performs **no content check** (no TOCTOU
/// guard), so it must never become a production deletion path: gating it on
/// `cfg(test)` makes that misuse impossible at compile time. Production callers
/// that need TOCTOU safety must use [`delete_ingress_proof_if_unchanged`].
#[cfg(test)]
pub(crate) fn delete_ingress_proof_by_signer(
    tx: &crate::scoped_tx::ScopedTxMut<crate::scoped_tx::Cache>,
    tx_id: H256,
    address: IrysAddress,
) -> eyre::Result<bool> {
    let existing_proofs = collect_ingress_proofs_by_tx_signer(tx.inner(), tx_id, address)?;
    let deleted = !existing_proofs.is_empty();
    for existing in existing_proofs {
        tx.delete::<IngressProofs>(tx_id, Some(existing))?;
    }
    Ok(deleted)
}

/// Deletes the ingress proof for (transaction, address, chunk start) only if the
/// stored row still matches `expected`. Used by the prune loop to close the
/// TOCTOU window between the scan and the delete: if another task stored a fresh
/// proof for the same key between the scan and this call, the stale scanned
/// value will not match and the fresh proof is preserved.
/// Returns `true` if the row was deleted, `false` if absent or content differs.
pub fn delete_ingress_proof_if_unchanged(
    tx: &crate::scoped_tx::ScopedTxMut<crate::scoped_tx::Cache>,
    tx_id: H256,
    expected: CompactCachedIngressProof,
) -> eyre::Result<bool> {
    let address = expected.address;
    let chunk_start = expected.proof.chunk_start;
    match tx
        .cursor_dup_read::<IngressProofs>()?
        .seek_by_key_subkey(
            tx_id,
            IngressProofSubKey {
                address,
                chunk_start,
            },
        )?
        .filter(|current| current.address == address && current.proof.chunk_start == chunk_start)
    {
        // Compare inner CachedIngressProof (derives PartialEq); the wrapper does not.
        Some(current) if current.0 == expected.0 => {
            Ok(tx.delete::<IngressProofs>(tx_id, Some(current))?)
        }
        _ => Ok(false),
    }
}

/// Result of applying the ingress proof replacement and signer-limit policy.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum StoreOutcome {
    Stored,
    Replaced,
    DroppedAsDuplicate,
    RejectedOverLimit,
}

pub fn store_ingress_proof_checked(
    tx: &crate::scoped_tx::ScopedTxMut<crate::scoped_tx::Cache>,
    ingress_proof: &IngressProof,
    signer: &IrysSigner,
    geometry: &irys_types::data_tree::Geometry,
    new_anchor_height: Option<u64>,
    minimum_valid_anchor_height: u64,
    reanchor_margin: u64,
    anchor_height: impl Fn(H256) -> eyre::Result<Option<u64>>,
) -> eyre::Result<StoreOutcome> {
    store_ingress_proof_for_address_checked(
        tx,
        ingress_proof,
        signer.address(),
        geometry,
        new_anchor_height,
        minimum_valid_anchor_height,
        reanchor_margin,
        anchor_height,
        false,
    )
}

fn store_ingress_proof_for_address_checked(
    tx: &crate::scoped_tx::ScopedTxMut<crate::scoped_tx::Cache>,
    ingress_proof: &IngressProof,
    address: IrysAddress,
    geometry: &irys_types::data_tree::Geometry,
    new_anchor_height: Option<u64>,
    minimum_valid_anchor_height: u64,
    reanchor_margin: u64,
    anchor_height: impl Fn(H256) -> eyre::Result<Option<u64>>,
    from_peer: bool,
) -> eyre::Result<StoreOutcome> {
    let data_commitment = ingress_proof.data_commitment(geometry)?;
    let new_covers_whole_tx = ingress_proof.chunk_start == 0
        && ingress_proof.chunk_end == geometry.chunk_count(ingress_proof.data_size)?;
    let cdr = tx.get::<CachedDataRoots>(data_commitment)?.ok_or_else(|| {
        eyre::eyre!("Data commitment {data_commitment} not found in CachedDataRoots")
    })?;
    eyre::ensure!(
        cdr.txid_set.contains(&ingress_proof.tx_id),
        "Ingress proof transaction {} is not a member of cached commitment {data_commitment}",
        ingress_proof.tx_id
    );
    eyre::ensure!(
        (cdr.data_root, cdr.data_size) == (ingress_proof.data_root, ingress_proof.data_size),
        "Ingress proof transaction fields do not match CachedDataRoots"
    );
    let tx_id = ingress_proof.tx_id;
    let existing_proofs = collect_ingress_proofs_by_tx_signer(tx.inner(), tx_id, address)?;

    let stored_anchor_heights = existing_proofs
        .iter()
        .map(|existing| anchor_height(existing.proof.anchor))
        .collect::<eyre::Result<Vec<_>>>()?;
    let mut replace = vec![false; existing_proofs.len()];
    for (index, existing) in existing_proofs.iter().enumerate() {
        let old = &existing.proof;
        let ranges_overlap =
            ingress_proof.chunk_start < old.chunk_end && old.chunk_start < ingress_proof.chunk_end;
        if !ranges_overlap {
            continue;
        }

        let ranges_equal = ingress_proof.chunk_start == old.chunk_start
            && ingress_proof.chunk_end == old.chunk_end;
        let stored_anchor_height = stored_anchor_heights[index];
        let old_is_live =
            stored_anchor_height.is_some_and(|height| height >= minimum_valid_anchor_height);

        if !old_is_live {
            replace[index] = true;
            continue;
        }

        let new_anchor_is_past_margin = new_anchor_height.is_some_and(|new_height| {
            stored_anchor_height
                .is_some_and(|old_height| new_height > old_height.saturating_add(reanchor_margin))
        });
        if ranges_equal {
            if new_anchor_is_past_margin {
                replace[index] = true;
            } else {
                return Ok(StoreOutcome::DroppedAsDuplicate);
            }
            continue;
        }

        // A strictly wider containing proof from a peer must double the stored
        // length within a re-anchor window, or cover the whole tx. This bounds the
        // replacements a peer can force to about log2 of the chunk count, not one per
        // added chunk. The whole-tx proof is the widest possible, so it ends the chain.
        // This node's own proofs are not bounded: they grow only as its held runs and
        // complete units grow, and dropping them would make the sweep sign them again.
        let new_contains_old = ingress_proof.chunk_start <= old.chunk_start
            && ingress_proof.chunk_end >= old.chunk_end;
        let new_anchor_not_older = new_anchor_height
            .zip(stored_anchor_height)
            .is_some_and(|(new_height, old_height)| new_height >= old_height);
        let new_range_at_least_doubles = new_contains_old && {
            let new_range_len =
                u64::from(ingress_proof.chunk_end) - u64::from(ingress_proof.chunk_start);
            let old_range_len = u64::from(old.chunk_end) - u64::from(old.chunk_start);
            new_range_len >= old_range_len * 2
        };
        if new_contains_old
            && new_anchor_not_older
            && (!from_peer
                || new_anchor_is_past_margin
                || new_range_at_least_doubles
                || new_covers_whole_tx)
        {
            replace[index] = true;
        } else {
            return Ok(StoreOutcome::DroppedAsDuplicate);
        }
    }

    let resulting_proof_count =
        existing_proofs.len() - replace.iter().filter(|replace| **replace).count() + 1;
    if resulting_proof_count > usize::from(MAX_STORED_INGRESS_PROOFS_PER_SIGNER) {
        let new_anchor_is_live =
            new_anchor_height.is_some_and(|height| height >= minimum_valid_anchor_height);
        if !new_anchor_is_live {
            return Ok(StoreOutcome::RejectedOverLimit);
        }

        let mut proofs_over_limit =
            resulting_proof_count - usize::from(MAX_STORED_INGRESS_PROOFS_PER_SIGNER);
        let mut dead_proofs = existing_proofs
            .iter()
            .zip(&stored_anchor_heights)
            .enumerate()
            .filter_map(|(index, (existing, height))| {
                (!replace[index]
                    && !height.is_some_and(|height| height >= minimum_valid_anchor_height))
                .then_some((index, existing.proof.chunk_start))
            })
            .collect::<Vec<_>>();
        dead_proofs.sort_unstable_by_key(|(_, chunk_start)| *chunk_start);
        for (index, _) in dead_proofs.into_iter().take(proofs_over_limit) {
            replace[index] = true;
            proofs_over_limit -= 1;
        }

        if proofs_over_limit > 0 {
            let oldest_live = existing_proofs
                .iter()
                .zip(&stored_anchor_heights)
                .enumerate()
                .filter_map(|(index, (existing, height))| {
                    if replace[index] {
                        return None;
                    }
                    let height = (*height)?;
                    (height >= minimum_valid_anchor_height).then_some((
                        index,
                        height,
                        existing.proof.chunk_start,
                    ))
                })
                .min_by_key(|(_, height, chunk_start)| (*height, *chunk_start));
            let Some((oldest_index, oldest_height, _)) = oldest_live else {
                return Ok(StoreOutcome::RejectedOverLimit);
            };
            if !new_anchor_height.is_some_and(|new_height| new_height > oldest_height) {
                return Ok(StoreOutcome::RejectedOverLimit);
            }
            replace[oldest_index] = true;
        }
    }

    let outcome = if replace.iter().any(|replace| *replace) {
        StoreOutcome::Replaced
    } else {
        StoreOutcome::Stored
    };
    for (existing, replace) in existing_proofs.into_iter().zip(replace) {
        if replace {
            tx.delete::<IngressProofs>(tx_id, Some(existing))?;
        }
    }

    tx.put::<IngressProofs>(
        tx_id,
        CompactCachedIngressProof(CachedIngressProof {
            address,
            proof: ingress_proof.clone(),
        }),
    )?;
    Ok(outcome)
}

pub fn store_external_ingress_proof_checked(
    tx: &crate::scoped_tx::ScopedTxMut<crate::scoped_tx::Cache>,
    ingress_proof: &IngressProof,
    address: IrysAddress,
    geometry: &irys_types::data_tree::Geometry,
    new_anchor_height: Option<u64>,
    minimum_valid_anchor_height: u64,
    reanchor_margin: u64,
    anchor_height: impl Fn(H256) -> eyre::Result<Option<u64>>,
) -> eyre::Result<StoreOutcome> {
    store_ingress_proof_for_address_checked(
        tx,
        ingress_proof,
        address,
        geometry,
        new_anchor_height,
        minimum_valid_anchor_height,
        reanchor_margin,
        anchor_height,
        true,
    )
}

fn replace_block_index_rows<T: DbTxMut>(
    tx: &T,
    height: BlockHeight,
    block_hash: H256,
    ledgers: &[LedgerIndexItem],
) -> eyre::Result<()> {
    // Validate ledger uniqueness before mutating any rows for this height
    // so an error preserves any existing height rows untouched.
    let mut seen_ledgers = BTreeSet::new();
    for ledger_item in ledgers {
        if !seen_ledgers.insert(ledger_item.ledger) {
            eyre::bail!(
                "duplicate ledger {:?} in block index item at height {height}",
                ledger_item.ledger
            );
        }
    }

    // Delete any existing dups for this height to make the insert idempotent
    tx.delete::<IrysBlockIndexItems>(height, None)?;

    tx.put::<MigratedBlockHashes>(height, block_hash)?;
    for ledger_item in ledgers {
        tx.put::<IrysBlockIndexItems>(height, CompactLedgerIndexItem(ledger_item.clone()))?;
    }
    Ok(())
}

/// Stores block index data in the database for a given block.
///
/// Decomposes the block header into individual LedgerIndexItems for efficient storage
/// and pruning. Each ledger (Publish, Submit, etc.) is stored as a separate SubKey under the
/// block_height, allowing ledgers to be pruned independently without affecting others in the block.
pub fn insert_block_index_items_for_block<T: DbTxMut>(
    tx: &T,
    block: &IrysBlockHeader,
) -> eyre::Result<()> {
    // Validate ledger IDs before mutating any rows for this height.
    let items = block
        .data_ledgers
        .iter()
        .map(|data_ledger| {
            Ok(LedgerIndexItem {
                total_chunks: data_ledger.total_chunks,
                tx_root: data_ledger.tx_root,
                ledger: DataLedger::try_from(data_ledger.ledger_id)?,
            })
        })
        .collect::<eyre::Result<Vec<_>>>()?;
    replace_block_index_rows(tx, block.height, block.block_hash, &items)
}

/// Retrieves a single [`LedgerIndexItem`] for `(height, ledger)` via an O(1)
/// MDBX `DupSort` subkey seek.
pub fn block_index_ledger_item_by_height<T: DbTx>(
    tx: &T,
    height: BlockHeight,
    ledger: DataLedger,
) -> eyre::Result<Option<LedgerIndexItem>> {
    let mut cursor = tx.cursor_dup_read::<IrysBlockIndexItems>()?;
    Ok(cursor
        .seek_by_key_subkey(height, ledger)?
        .filter(|item| item.ledger == ledger)
        .map(|item| item.0))
}

/// Reconstructs a BlockIndexItem from the db for a given block height.
///
/// Retrieves block_hash and all LedgerIndexItems at the specified height, then combines them
/// into a single BlockIndexItem structure used for chunk validation during mining.
pub fn block_index_item_by_height<T: DbTx>(
    tx: &T,
    height: &BlockHeight,
) -> eyre::Result<BlockIndexItem> {
    // Step 1: Retrieve CompactLedgerIndexItems for each DataLedger at the given block_height.
    let mut cursor = tx.cursor_dup_read::<IrysBlockIndexItems>()?;
    let walker = cursor.walk_dup(Some(*height), None)?; // iterate over all subkeys
    let ledger_index_items: Vec<(BlockHeight, CompactLedgerIndexItem)> =
        walker.collect::<Result<Vec<_>, DatabaseError>>()?;

    // Step 2: Retrieve the block_hash
    let block_hash = tx
        .get::<MigratedBlockHashes>(*height)?
        .ok_or_else(|| eyre::eyre!("No block hash found at height {}", height))?;

    // Step 3: Transform the CompactLedgerIndexItems into a single BlockIndexItem.
    // This transformation is necessary because:
    // - CompactLedgerIndexItem: Optimized for pruning term ledgers efficiently
    // - BlockIndexItem: Optimized for validation of chunks within a block (mining)
    let mut ledgers: Vec<LedgerIndexItem> = Vec::new();
    for ledger_item in &ledger_index_items {
        ledgers.push(LedgerIndexItem {
            total_chunks: ledger_item.1.total_chunks,
            tx_root: ledger_item.1.tx_root,
            ledger: ledger_item.1.ledger,
        });
    }

    // Step 4: Build and return the BlockIndexItem
    let num_ledgers: u8 = ledger_index_items.len().try_into()?;
    let block_index_item = BlockIndexItem {
        num_ledgers,
        block_hash,
        ledgers,
    };

    Ok(block_index_item)
}

/// Deletes all LedgerIndexItems for the specified ledger bounded by the height range.
///
/// This function preserves LedgerIndexItems for other ledgers at the same heights,
/// only removing entries that match the target ledger.
pub fn prune_ledger_range<T: DbTxMut, U: RangeBounds<BlockHeight>>(
    tx: &T,
    ledger: DataLedger,
    range: U,
) -> eyre::Result<()> {
    let mut cursor = tx.cursor_write::<IrysBlockIndexItems>()?;
    let mut range_walker = cursor.walk_range(range)?;

    while let Some(result) = range_walker.next() {
        let (_height, item) = result?;
        if item.ledger == ledger {
            range_walker.delete_current()?;
        }
    }
    Ok(())
}

/// Inserts a single [`BlockIndexItem`] into the block index tables.
///
/// Writes the `block_hash` to [`MigratedBlockHashes`] and each [`LedgerIndexItem`]
/// to [`IrysBlockIndexItems`]. Used by the migration path and `push_item`.
pub fn insert_block_index_item<T: DbTxMut>(
    tx: &T,
    height: BlockHeight,
    item: &BlockIndexItem,
) -> eyre::Result<()> {
    replace_block_index_rows(tx, height, item.block_hash, &item.ledgers)
}

/// Returns the latest (highest) block height in the block index, or `None` if empty.
pub fn block_index_latest_height<T: DbTx>(tx: &T) -> eyre::Result<Option<u64>> {
    let mut cursor = tx.cursor_read::<MigratedBlockHashes>()?;
    Ok(cursor.last()?.map(|(height, _)| height))
}

/// Returns the canonical migrated block hash recorded at `height`.
pub fn block_index_hash_by_height<T: DbTx>(
    tx: &T,
    height: BlockHeight,
) -> eyre::Result<Option<H256>> {
    Ok(tx.get::<MigratedBlockHashes>(height)?)
}

/// Returns the number of blocks stored in the block index.
pub fn block_index_num_blocks<T: DbTx>(tx: &T) -> eyre::Result<u64> {
    let count = tx.entries::<MigratedBlockHashes>()?;
    Ok(u64::try_from(count)?)
}

fn delete_table_range<T: Table, TX: DbTxMut, R: RangeBounds<T::Key>>(
    tx: &TX,
    range: R,
) -> eyre::Result<()> {
    let mut cursor = tx.cursor_write::<T>()?;
    let mut range_walker = cursor.walk_range(range)?;
    while let Some(result) = range_walker.next() {
        result?;
        range_walker.delete_current()?;
    }
    Ok(())
}

/// Deletes block index entries for all heights in the given range from both tables.
///
/// Used for rollback operations. Removes entries from both [`IrysBlockIndexItems`]
/// and [`MigratedBlockHashes`].
pub fn delete_block_index_range<T: DbTxMut, U: RangeBounds<BlockHeight> + Clone>(
    tx: &T,
    range: U,
) -> eyre::Result<()> {
    delete_table_range::<IrysBlockIndexItems, _, _>(tx, range.clone())?;
    delete_table_range::<MigratedBlockHashes, _, _>(tx, range)
}

pub fn walk_all<T: Table, TX: DbTx>(
    read_tx: &TX,
) -> eyre::Result<Vec<(<T as Table>::Key, <T as Table>::Value)>> {
    let mut read_cursor = read_tx.cursor_read::<T>()?;
    let walker = read_cursor.walk(None)?;
    Ok(walker.collect::<Result<Vec<_>, _>>()?)
}

fn put_schema_version<Tab: Table<Key = MetadataKey, Value = Vec<u8>>, T: DbTxMut>(
    tx: &T,
    version: DatabaseVersion,
) -> Result<(), DatabaseError> {
    tx.put::<Tab>(
        MetadataKey::DBSchemaVersion,
        u32::from(version).to_le_bytes().to_vec(),
    )
}

pub(crate) fn read_schema_version<Tab: Table<Key = MetadataKey, Value = Vec<u8>>, T: DbTx>(
    tx: &T,
    label: &str,
) -> Result<Option<u32>, DatabaseError> {
    let Some(bytes) = tx.get::<Tab>(MetadataKey::DBSchemaVersion)? else {
        return Ok(None);
    };
    let arr: [u8; 4] = bytes.as_slice().try_into().map_err(|_| {
        DatabaseError::Other(format!(
            "{label} schema version metadata does not have exactly 4 bytes"
        ))
    })?;
    Ok(Some(u32::from_le_bytes(arr)))
}

pub fn set_database_schema_version<T: DbTxMut>(
    tx: &T,
    version: DatabaseVersion,
) -> Result<(), DatabaseError> {
    put_schema_version::<Metadata, _>(tx, version)
}

pub fn database_schema_version<T: DbTx>(tx: &mut T) -> Result<Option<u32>, DatabaseError> {
    read_schema_version::<Metadata, _>(tx, "Db")
}

/// The finalized block last sent to the execution layer.
///
/// Stored before the fork-choice update that announces it, so a restart can
/// never announce, or open a reorg window below, a lower finalized block. The
/// block index derives a finalized height from its tip, but the tip can go down
/// (a stop between the fork-choice update and migration, or a partition
/// recovery onto a fork that is not taller). This record cannot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FinalizedBlock {
    pub height: BlockHeight,
    pub block_hash: BlockHash,
}

const FINALIZED_BLOCK_RECORD_LEN: usize = 8 + 32;

/// Reads the [`FinalizedBlock`] record. `None` when no fork-choice update has
/// stored one yet, or an operator rollback deleted it.
pub fn finalized_block<T: DbTx>(tx: &T) -> eyre::Result<Option<FinalizedBlock>> {
    let Some(bytes) = tx.get::<Metadata>(MetadataKey::FinalizedBlock)? else {
        return Ok(None);
    };
    let record: [u8; FINALIZED_BLOCK_RECORD_LEN] = bytes.as_slice().try_into().map_err(|_| {
        eyre::eyre!(
            "finalized block record has {} bytes, expected {FINALIZED_BLOCK_RECORD_LEN}",
            bytes.len()
        )
    })?;
    let (height, block_hash) = record.split_at(8);
    Ok(Some(FinalizedBlock {
        height: u64::from_be_bytes(height.try_into().expect("8-byte split")),
        block_hash: BlockHash::from_slice(block_hash),
    }))
}

/// Stores `block` as the [`FinalizedBlock`] record.
///
/// The record only advances. The same block again is a no-op. A lower height,
/// or a different block at the same height, is an error: either means the
/// caller is about to announce a finalized block that contradicts one it
/// already announced.
pub fn advance_finalized_block<T: DbTxMut + DbTx>(
    tx: &T,
    block: &FinalizedBlock,
) -> eyre::Result<()> {
    if let Some(stored) = finalized_block(tx)? {
        if stored == *block {
            return Ok(());
        }
        eyre::ensure!(
            block.height > stored.height,
            "finalized block would recede or conflict: stored {}@{}, new {}@{}",
            stored.block_hash,
            stored.height,
            block.block_hash,
            block.height,
        );
    }
    let mut record = Vec::with_capacity(FINALIZED_BLOCK_RECORD_LEN);
    record.extend_from_slice(&block.height.to_be_bytes());
    record.extend_from_slice(block.block_hash.as_bytes());
    tx.put::<Metadata>(MetadataKey::FinalizedBlock, record)?;
    Ok(())
}

/// Deletes the [`FinalizedBlock`] record. Only an operator rollback below the
/// finalized block does this; the node then derives finalized from the block
/// index again.
pub fn delete_finalized_block<T: DbTxMut>(tx: &T) -> eyre::Result<()> {
    tx.delete::<Metadata>(MetadataKey::FinalizedBlock, None)?;
    Ok(())
}

/// Resolves the ordered transaction headers of one ledger of a migrated block.
///
/// Fails closed: a tx id with no header row aborts the read rather than yielding a truncated
/// ledger — a dropped tx would shift the derived `tx_start_offset` of every surviving tx, so a
/// short result silently misrepresents canonical contents.
pub fn block_ledger_tx_headers<T: DbTx>(
    tx: &T,
    header: &IrysBlockHeader,
    ledger: DataLedger,
) -> eyre::Result<Vec<DataTransactionHeader>> {
    let ledger_id = ledger.get_id();
    let Some(data_ledger) = header
        .data_ledgers
        .iter()
        .find(|dl| dl.ledger_id == ledger_id)
    else {
        return Ok(Vec::new());
    };
    let mut txs = Vec::with_capacity(data_ledger.tx_ids.0.len());
    for tx_id in &data_ledger.tx_ids.0 {
        let header = tx_header_by_txid(tx, tx_id)?
            .ok_or_else(|| eyre::eyre!("canonical block missing tx header for {tx_id}"))?;
        txs.push(header);
    }
    Ok(txs)
}

/// Appends a block-stream event to the durable log, assigning and returning the next monotonic
/// `seq`.
///
/// Appends are serialized by the consensus environment's writer gate / single RW txn:
/// confirmation and migration append inside their canonical txns; the producer appends only
/// during startup reconciliation. Reading the last key and incrementing within the same write
/// transaction is race-free. `seq` keys sort numerically because reth encodes integer DB keys
/// big-endian (the same property the block-index range scans rely on).
pub fn append_block_stream_event<T: DbTx + DbTxMut>(tx: &T, value: Vec<u8>) -> eyre::Result<u64> {
    let next_seq = {
        let mut cursor = tx.cursor_read::<IrysBlockStreamEvents>()?;
        match cursor.last()? {
            Some((seq, _)) => seq
                .checked_add(1)
                .ok_or_else(|| eyre::eyre!("block-stream seq overflow"))?,
            None => 0,
        }
    };
    tx.put::<IrysBlockStreamEvents>(next_seq, value)?;
    Ok(next_seq)
}

/// Reads block-stream events with `seq >= from_seq`, ascending and unbounded — callers cap the
/// span via `from_seq`.
pub fn read_block_stream_from<T: DbTx>(tx: &T, from_seq: u64) -> eyre::Result<Vec<(u64, Vec<u8>)>> {
    let mut cursor = tx.cursor_read::<IrysBlockStreamEvents>()?;
    let mut events = Vec::new();
    for entry in cursor.walk(Some(from_seq))? {
        events.push(entry?);
    }
    Ok(events)
}

/// Reads up to `limit` block-stream events with `seq >= from_seq`, ascending — the bounded page served
/// on `GET /internal/blocks/events`. Unlike [`read_block_stream_from`], the walk is capped at `limit` so
/// a large log cannot be drained into a single response.
pub fn read_block_stream_range<T: DbTx>(
    tx: &T,
    from_seq: u64,
    limit: usize,
) -> eyre::Result<Vec<(u64, Vec<u8>)>> {
    let mut cursor = tx.cursor_read::<IrysBlockStreamEvents>()?;
    let mut events = Vec::new();
    for entry in cursor.walk(Some(from_seq))?.take(limit) {
        events.push(entry?);
    }
    Ok(events)
}

/// Returns the highest `seq` in the block-stream log, or `None` if empty. Lets the producer rebuild
/// its in-memory de-dup state from just the log tail on startup, without reading the whole log.
pub fn block_stream_latest_seq<T: DbTx>(tx: &T) -> eyre::Result<Option<u64>> {
    let mut cursor = tx.cursor_read::<IrysBlockStreamEvents>()?;
    Ok(cursor.last()?.map(|(seq, _)| seq))
}

/// Returns the lowest `seq` still retained in the block-stream log (the first key), or `None` if the log
/// is empty. Count-based pruning advances this floor over time, so a poll cursor below it is a truncation
/// rather than a contiguous resume point.
pub fn block_stream_lowest_seq<T: DbTx>(tx: &T) -> eyre::Result<Option<u64>> {
    let mut cursor = tx.cursor_read::<IrysBlockStreamEvents>()?;
    Ok(cursor.first()?.map(|(seq, _)| seq))
}

/// Returns `(lowest_retained_seq, logical_len)` for the block-stream log in one read: the lowest retained
/// `seq` (the prune floor, `0` if empty) and the current highest retained `seq` plus one (`0` if empty —
/// no high-watermark is persisted, so a fully emptied log reports `0`). Shared by the SSE `subscribe`
/// snapshot and the `/events` poll so both derive the cursor window from one read; each clamps that
/// window differently by design, so only the read is shared, never the clamp.
pub fn block_stream_log_bounds<T: DbTx>(tx: &T) -> eyre::Result<(u64, u64)> {
    let lowest = block_stream_lowest_seq(tx)?.unwrap_or(0);
    let logical_len = match block_stream_latest_seq(tx)? {
        Some(seq) => seq
            .checked_add(1)
            .ok_or_else(|| eyre::eyre!("block-stream seq overflow"))?,
        None => 0,
    };
    Ok((lowest, logical_len))
}

/// Prunes block-stream events with `seq < keep_from_seq` — count-based retention, deleting the
/// oldest beyond the configured window.
pub fn prune_block_stream_below<T: DbTxMut>(tx: &T, keep_from_seq: u64) -> eyre::Result<()> {
    if keep_from_seq == 0 {
        return Ok(());
    }
    delete_table_range::<IrysBlockStreamEvents, _, _>(tx, 0..keep_from_seq)
}

/// Set the schema version in the cache database's `CacheMetadata` table.
pub fn set_cache_database_schema_version<T: DbTxMut>(
    tx: &T,
    version: DatabaseVersion,
) -> Result<(), DatabaseError> {
    put_schema_version::<CacheMetadata, _>(tx, version)
}

/// Read the schema version from the cache database's `CacheMetadata` table.
pub fn cache_database_schema_version<T: DbTx>(tx: &mut T) -> Result<Option<u32>, DatabaseError> {
    read_schema_version::<CacheMetadata, _>(tx, "Cache DB")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        DatabaseProvider, ScopedTx,
        db::{DatabaseProviderCacheExt as _, DatabaseProviderTestExt as _},
        db_cache::CachedDataRoot,
        db_index::{
            set_commitment_tx_included_height, set_data_tx_included_height,
            set_data_tx_promoted_height,
        },
        tables::{
            CacheTables, CachedChunks, CachedChunksIndex, CachedDataRoots, CachedIngressChunkRoots,
            CompactCachedIngressProof, ConsensusTables, IngressProofs, MigratedBlockHashes,
            PeerListItems,
        },
    };
    #[cfg(feature = "arbitrary")]
    use arbitrary::Arbitrary as _;
    use irys_testing_utils::utils::TempDirBuilder;
    use irys_types::{
        Base64, ChunkKey, CommitmentTransaction, DataCommitment, DataLedger, DataRoot,
        DataTransactionHeader, DataTransactionHeaderV1, DataTransactionHeaderV1WithMetadata,
        DataTransactionLedger, DataTransactionMetadata, H256, H256List, IngressProof, IrysAddress,
        IrysBlockHeader, MAX_STORED_INGRESS_PROOFS_PER_SIGNER, TxChunkOffset, UnixTimestamp,
        UnpackedChunk,
        data_tree::{Geometry, data_commitment},
        ingress::{
            CachedIngressProof, generate_ingress_proof_from_root, verify_ingress_proof_range,
        },
        irys::IrysSigner,
    };
    use rand::Rng as _;
    use reth_db::{Database as _, DatabaseEnv, DatabaseError, mdbx::DatabaseArguments};
    use rstest::rstest;
    use std::collections::BTreeSet;

    fn open_provider() -> eyre::Result<(tempfile::TempDir, DatabaseProvider)> {
        let dir = TempDirBuilder::new().build();
        let db = DatabaseProvider::for_testing(dir.path(), &dir.path().join("cache"))?;
        Ok((dir, db))
    }

    fn open_tables_db<T: TableSet + TableInfo>(tables: &[T]) -> (tempfile::TempDir, DatabaseEnv) {
        let dir = TempDirBuilder::new().build();
        let db = open_or_create_db(
            dir.path(),
            tables,
            DatabaseArguments::irys_testing().unwrap(),
        )
        .unwrap();
        (dir, db)
    }

    fn open_consensus_db() -> (tempfile::TempDir, DatabaseEnv) {
        open_tables_db(ConsensusTables::ALL)
    }

    fn open_cache_db() -> (tempfile::TempDir, DatabaseEnv) {
        open_tables_db(CacheTables::ALL)
    }

    fn v1_tx_header(id: H256, data_root: DataRoot, data_size: u64) -> DataTransactionHeader {
        DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1 {
                id,
                data_root,
                data_size,
                ..Default::default()
            },
            metadata: DataTransactionMetadata::new(),
        })
    }

    /// Root and chunk proof of a one-chunk upload under the testing geometry.
    fn one_chunk_tree(bytes: &[u8]) -> (DataRoot, Base64) {
        let tree = irys_data_tree::DataTree::from_bytes(Geometry::TESTING, bytes)
            .expect("one-chunk data tree");
        (
            tree.data_root().into(),
            Base64(tree.chunk_proof(0).expect("chunk proof").into_bytes()),
        )
    }

    #[test]
    fn block_index_writers_reject_duplicate_ledgers_and_preserve_existing_rows() -> eyre::Result<()>
    {
        let (_dir, db) = open_consensus_db();
        let height: BlockHeight = 42;
        let ledger_item = |ledger, total_chunks, root_byte| LedgerIndexItem {
            total_chunks,
            tx_root: H256::repeat_byte(root_byte),
            ledger,
        };
        let original = BlockIndexItem {
            block_hash: H256::repeat_byte(0xAA),
            num_ledgers: 2,
            ledgers: vec![
                ledger_item(DataLedger::Publish, 10, 0x11),
                ledger_item(DataLedger::Submit, 20, 0x22),
            ],
        };

        let tx = db.tx_mut()?;
        insert_block_index_item(&tx, height, &original)?;
        tx.commit()?;

        let assert_rejected_and_preserved =
            |label: &str,
             attempt: &dyn Fn(&<DatabaseEnv as reth_db::Database>::TXMut) -> eyre::Result<()>|
             -> eyre::Result<()> {
                let tx = db.tx_mut()?;
                let err = attempt(&tx).expect_err(label);
                assert!(
                    err.to_string().contains("duplicate ledger"),
                    "{label}: unexpected error: {err:#}"
                );
                // Existing rows must be untouched even inside the same transaction before commit.
                assert_eq!(block_index_item_by_height(&tx, &height)?, original);
                tx.commit()?;
                assert_eq!(
                    db.view(|rtx| block_index_item_by_height(rtx, &height))??,
                    original
                );
                Ok(())
            };

        // Attempt to overwrite via insert_block_index_items_for_block with duplicate Publish entries.
        let mut dup_block = IrysBlockHeader::new_mock_header();
        dup_block.height = height;
        dup_block.block_hash = H256::repeat_byte(0xBB);
        dup_block.data_ledgers = vec![
            DataTransactionLedger {
                ledger_id: DataLedger::Publish.into(),
                tx_root: H256::repeat_byte(0x33),
                total_chunks: 1,
                ..Default::default()
            },
            DataTransactionLedger {
                ledger_id: DataLedger::Publish.into(),
                tx_root: H256::repeat_byte(0x44),
                total_chunks: 2,
                ..Default::default()
            },
        ];
        assert_rejected_and_preserved(
            "duplicate Publish ledger in block header must be rejected",
            &|tx| insert_block_index_items_for_block(tx, &dup_block),
        )?;

        // Attempt to overwrite via insert_block_index_item with duplicate Publish entries.
        let dup_item = BlockIndexItem {
            block_hash: H256::repeat_byte(0xCC),
            num_ledgers: 2,
            ledgers: vec![
                ledger_item(DataLedger::Publish, 1, 0x55),
                ledger_item(DataLedger::Publish, 2, 0x66),
            ],
        };
        assert_rejected_and_preserved(
            "duplicate Publish ledger in BlockIndexItem must be rejected",
            &|tx| insert_block_index_item(tx, height, &dup_item),
        )?;

        Ok(())
    }

    #[test]
    fn compact_ingress_leaves_lifecycle_range_and_scoped_deletion() -> eyre::Result<()> {
        let (_dir, db) = open_provider()?;
        let target = DataCommitment(H256::random());
        let other_root = DataCommitment(H256::random());
        let addr = IrysAddress::random();
        let other_addr = IrysAddress::random();
        let hashes = [
            H256::random(),
            H256::random(),
            H256::random(),
            H256::random(),
        ];

        // Persist out of order and repeat offset 0: duplicate is idempotent, missing
        // middle offset stays incomplete, and another signer receives no credit.
        db.update_cache_eyre(|tx| {
            store_signer_chunk_root(tx, target, addr, TxChunkOffset::from(2), hashes[2])?;
            store_signer_chunk_root(tx, target, addr, TxChunkOffset::from(0), hashes[0])?;
            store_signer_chunk_root(tx, target, addr, TxChunkOffset::from(0), hashes[0])?;
            Ok(())
        })?;
        db.view_cache_eyre(|tx| {
            assert!(complete_ingress_chunk_roots(tx.inner(), target, addr, 71, 32)?.is_none());
            assert!(
                complete_ingress_chunk_roots(tx.inner(), target, other_addr, 71, 32)?.is_none(),
                "leaves from another signer must not receive completion credit"
            );
            Ok(())
        })?;

        db.update_cache_eyre(|tx| {
            store_signer_chunk_root(tx, target, addr, TxChunkOffset::from(1), hashes[1])?;
            Ok(())
        })?;
        db.view_cache_eyre(|tx| {
            let got: Vec<_> = complete_ingress_chunk_roots(tx.inner(), target, addr, 71, 32)?
                .unwrap()
                .into_iter()
                .map(|r| r.signer_chunk_root)
                .collect();
            assert_eq!(got, hashes[..3]);
            Ok(())
        })?;

        // Duplicate offset cannot change its hash.
        assert!(
            db.update_cache_eyre(|tx| {
                store_signer_chunk_root(tx, target, addr, TxChunkOffset::from(1), H256::random())
                    .map_err(eyre::Report::from)
            })
            .is_err()
        );

        // Sub-range query skips an earlier gap at offset 1 on a separate commitment.
        let gapped = DataCommitment(H256::random());
        db.update_cache_eyre(|tx| {
            for (offset, hash) in [
                (0, hashes[0]),
                (2, hashes[1]),
                (3, hashes[2]),
                (4, hashes[3]),
            ] {
                store_signer_chunk_root(tx, gapped, addr, TxChunkOffset::from(offset), hash)?;
            }
            Ok(())
        })?;
        db.view_cache_eyre(|tx| {
            let roots =
                complete_ingress_chunk_roots_in_range(tx.inner(), gapped, addr, 2, 5, 160, 32)?
                    .expect("widest range is complete");
            assert_eq!(roots.len(), 3);
            assert_eq!(roots[0].signer_chunk_root, hashes[1]);
            assert_eq!(roots[2].signer_chunk_root, hashes[3]);
            Ok(())
        })?;

        // Commitment-scoped deletion removes all signers for `target` and preserves `other_root`.
        db.update_cache_eyre(|tx| {
            store_signer_chunk_root(tx, target, other_addr, TxChunkOffset::from(1), hashes[0])?;
            store_signer_chunk_root(tx, other_root, addr, TxChunkOffset::from(0), hashes[0])?;
            assert_eq!(delete_ingress_chunk_roots_by_commitment(tx, target)?, 4);
            Ok(())
        })?;
        db.view_cache_eyre(|tx| {
            assert!(
                cached_ingress_chunk_root(tx.inner(), target, addr, TxChunkOffset::from(0))?
                    .is_none()
            );
            assert!(
                cached_ingress_chunk_root(tx.inner(), target, other_addr, TxChunkOffset::from(1))?
                    .is_none()
            );
            assert!(
                cached_ingress_chunk_root(tx.inner(), other_root, addr, TxChunkOffset::from(0))?
                    .is_some(),
                "deleting one root must preserve another root's leaves"
            );
            Ok(())
        })
    }

    #[test]
    fn compact_leaf_root_matches_chunk_verification_for_a_sub_range() -> eyre::Result<()> {
        let (_dir, db) = open_provider()?;
        let consensus = irys_types::ConsensusConfig::testing();
        let geometry = consensus.data_tree_geometry()?;
        let signer = IrysSigner::random_signer(&consensus);
        let chunks = [
            vec![1_u8; 32],
            vec![2_u8; 32],
            vec![3_u8; 32],
            vec![4_u8; 7],
        ];
        let (data_size, chunk_start, chunk_end) = (103, 1, 4);
        let data_root = DataRoot(H256::repeat_byte(7));
        let commitment = data_commitment(&geometry, data_root, data_size);

        db.update_cache_eyre(|tx| {
            for idx in chunk_start..chunk_end {
                store_signer_chunk_root(
                    tx,
                    commitment,
                    signer.address(),
                    TxChunkOffset::from(idx),
                    generate_signer_chunk_root(&geometry, &chunks[idx as usize], signer.address())?,
                )?;
            }
            Ok(())
        })?;

        let ingress_root = db.view_cache_eyre(|tx| {
            let roots = complete_ingress_chunk_roots_in_range(
                tx.inner(),
                commitment,
                signer.address(),
                chunk_start,
                chunk_end,
                data_size,
                geometry.chunk_size(),
            )?
            .expect("the persisted sub-range is complete");
            let mut builder = irys_data_tree::IngressTreeBuilder::new(
                geometry,
                commitment.into(),
                data_size,
                signer.address().0.0,
                chunk_start,
                chunk_end,
            )?;
            for (idx, root) in (chunk_start..chunk_end).zip(roots) {
                builder.push_signer_chunk_root(
                    root.signer_chunk_root.0.into(),
                    geometry.chunk_len(data_size, idx)?,
                )?;
            }
            Ok::<_, eyre::Report>(builder.finish()?.into())
        })?;

        let proof = generate_ingress_proof_from_root(
            &signer,
            H256::random(),
            data_root,
            data_size,
            chunk_start,
            chunk_end,
            ingress_root,
            consensus.chain_id,
            H256::repeat_byte(9),
        )?;
        assert_eq!(
            verify_ingress_proof_range(
                &proof,
                &chunks[1..],
                consensus.chain_id,
                &geometry,
                signer.address(),
            )?,
            signer.address()
        );
        Ok(())
    }

    #[test]
    fn startup_backfill_recovers_valid_bodies_idempotently_and_rejects_mismatched()
    -> eyre::Result<()> {
        let (_dir, db) = open_provider()?;
        let address = IrysAddress::random();
        let geometry = Geometry::TESTING;
        let tx_offset = TxChunkOffset::from(0);

        // Valid legacy cached body: backfilled and returned for retry idempotently.
        let valid_bytes = vec![7_u8; 8];
        let (valid_root, valid_path) = one_chunk_tree(&valid_bytes);
        let valid_chunk = UnpackedChunk {
            data_root: valid_root,
            data_size: 8,
            data_path: valid_path,
            bytes: Base64(valid_bytes),
            tx_offset,
        };
        let valid_commitment = valid_chunk.data_commitment(&geometry);
        let (proven_tx, missing_tx) = (H256::random(), H256::random());
        let mut proof = IngressProof::default();
        proof.tx_id = proven_tx;

        // Corrupted cached body (bytes don't match data_path): must be rejected.
        let (bad_root, bad_path) = one_chunk_tree(&[9_u8; 8]);
        let bad_chunk = UnpackedChunk {
            data_root: bad_root,
            data_size: 8,
            data_path: bad_path,
            bytes: Base64(vec![8_u8; 8]),
            tx_offset,
        };
        let bad_commitment = bad_chunk.data_commitment(&geometry);

        db.update_cache_eyre(|tx| {
            tx.put::<CachedDataRoots>(
                valid_commitment,
                CachedDataRoot {
                    data_size: 8,
                    data_root: valid_root,
                    txid_set: vec![proven_tx, missing_tx],
                    block_set: vec![H256::random()],
                    ..Default::default()
                },
            )?;
            tx.put::<IngressProofs>(
                proven_tx,
                CompactCachedIngressProof(CachedIngressProof { address, proof }),
            )?;
            cache_chunk(tx, &valid_chunk, &geometry)?;

            tx.put::<CachedDataRoots>(
                bad_commitment,
                CachedDataRoot {
                    data_size: 8,
                    data_root: bad_root,
                    block_set: vec![H256::random()],
                    ..Default::default()
                },
            )?;
            cache_chunk(tx, &bad_chunk, &geometry)?;
            Ok(())
        })?;

        assert_eq!(
            backfill_cached_ingress_chunk_roots(&db, address, &geometry)?,
            BTreeSet::from([valid_commitment])
        );
        let expected = generate_signer_chunk_root(&geometry, &valid_chunk.bytes.0, address)?;
        db.view_cache_eyre(|tx| {
            assert_eq!(
                cached_ingress_chunk_root(tx.inner(), valid_commitment, address, tx_offset)?
                    .expect("legacy cached body must be backfilled")
                    .signer_chunk_root,
                expected
            );
            assert!(
                cached_ingress_chunk_root(tx.inner(), bad_commitment, address, tx_offset)?
                    .is_none(),
                "an invalid cached body must not become ingress-proof input"
            );
            Ok(())
        })?;
        // A second startup sees the existing record and leaves it unchanged.
        assert_eq!(
            backfill_cached_ingress_chunk_roots(&db, address, &geometry)?,
            BTreeSet::from([valid_commitment])
        );
        Ok(())
    }

    #[test]
    fn cached_chunk_write_read_reclaimed_and_size_isolation() -> eyre::Result<()> {
        let (_dir, db) = open_provider()?;
        let geometry = Geometry::TESTING;
        let tx_offset = TxChunkOffset::from(0);
        let data_root = DataRoot(H256::random());
        let header = v1_tx_header(H256::random(), data_root, 32);
        let commitment = header.data_commitment(&geometry);
        let chunk = UnpackedChunk {
            data_root,
            data_size: 32,
            data_path: vec![1, 2, 3].into(),
            bytes: vec![9_u8; 32].into(),
            tx_offset,
        };
        let body_key = chunk_key(commitment, tx_offset);

        // Missing CDR -> DataRootGone, nothing written.
        assert_eq!(
            db.update_cache_eyre(|tx| cache_chunk_verified(tx, &chunk, &geometry))?,
            CacheChunkOutcome::DataRootGone
        );
        db.view_cache_eyre(|tx| {
            assert!(cached_chunk_meta_by_offset(tx, commitment, tx_offset)?.is_none());
            assert!(tx.get::<CachedChunks>(body_key)?.is_none());
            assert_eq!(tx.entries::<CachedChunksIndex>()?, 0);
            assert_eq!(tx.entries::<CachedChunks>()?, 0);
            Ok(())
        })?;

        // Seed CDR -> Written then Duplicate.
        db.update_cache_eyre(|tx| {
            cache_data_root(tx, &header, None, &geometry)?;
            Ok(())
        })?;
        assert_eq!(
            db.update_cache_eyre(|tx| cache_chunk_verified(tx, &chunk, &geometry))?,
            CacheChunkOutcome::Written
        );
        assert_eq!(
            db.update_cache_eyre(|tx| cache_chunk_verified(tx, &chunk, &geometry))?,
            CacheChunkOutcome::Duplicate
        );

        // `cached_unpacked_chunk` reads body + local metadata; misses on unknown commitment or OOB offset.
        let read = db
            .view_cache_eyre(|tx| cached_unpacked_chunk(tx, commitment, tx_offset, &geometry))?
            .expect("cached body");
        assert_eq!(
            (read.data_size, read.data_root, read.bytes.0, read.data_path),
            (32, data_root, vec![9_u8; 32], chunk.data_path)
        );
        assert!(
            db.view_cache_eyre(|tx| cached_unpacked_chunk(
                tx,
                DataCommitment(H256::random()),
                tx_offset,
                &geometry
            ))?
            .is_none()
        );
        assert!(
            db.view_cache_eyre(|tx| cached_unpacked_chunk(
                tx,
                commitment,
                TxChunkOffset::from(1),
                &geometry
            ))?
            .is_none()
        );

        // Reclaimed body (`chunk = None`) yields None.
        db.update_cache_eyre(|tx| {
            let mut row = tx.get::<CachedChunks>(body_key)?.expect("row");
            row.chunk = None;
            tx.put::<CachedChunks>(body_key, row)?;
            Ok(())
        })?;
        assert!(
            db.view_cache_eyre(|tx| cached_unpacked_chunk(tx, commitment, tx_offset, &geometry))?
                .is_none()
        );

        // Two commitments of one data root with identical data_path stay isolated across pruning.
        let shared_root = DataRoot(H256::repeat_byte(0x2A));
        let make_sized = |data_size: u64| UnpackedChunk {
            data_root: shared_root,
            data_size,
            data_path: Base64(vec![9_u8; 64]),
            bytes: Base64(vec![7_u8; 32]),
            tx_offset,
        };
        let (small, large) = (make_sized(64), make_sized(96));
        assert_eq!(small.data_path, large.data_path);
        let small_c = data_commitment(&geometry, shared_root, 64);
        let large_c = data_commitment(&geometry, shared_root, 96);
        assert_ne!(small_c, large_c);
        db.update_cache_eyre(|tx| {
            for (c, sz) in [(small_c, 64), (large_c, 96)] {
                tx.put::<CachedDataRoots>(
                    c,
                    CachedDataRoot {
                        data_size: sz,
                        data_root: shared_root,
                        ..Default::default()
                    },
                )?;
            }
            assert_eq!(
                cache_chunk_verified(tx, &small, &geometry)?,
                CacheChunkOutcome::Written
            );
            assert_eq!(
                cache_chunk_verified(tx, &large, &geometry)?,
                CacheChunkOutcome::Written
            );
            Ok(())
        })?;
        let read_pair = |c| db.view_cache_eyre(|tx| cached_chunk_by_chunk_offset(tx, c, tx_offset));
        let (s_meta, s_body) = read_pair(small_c)?.expect("small cached");
        let (l_meta, l_body) = read_pair(large_c)?.expect("large cached");
        assert_ne!(s_meta.chunk_key, l_meta.chunk_key);
        assert_eq!(s_body.chunk, Some(small.bytes));
        assert_eq!(l_body.chunk, Some(large.bytes.clone()));

        db.update_cache_eyre(|tx| delete_cached_chunks_by_data_commitment(tx, small_c))?;
        assert!(read_pair(small_c)?.is_none());
        assert_eq!(
            read_pair(large_c)?.expect("large survives").1.chunk,
            Some(large.bytes)
        );
        Ok(())
    }

    #[test]
    fn cached_chunk_announcement_and_is_held() -> eyre::Result<()> {
        let (_dir, db) = open_cache_db();
        let geometry = Geometry::TESTING;
        let chunk_size = geometry.chunk_size();
        let data_size = chunk_size * 2;
        let data_root = DataRoot(H256::random());
        let commitment = data_commitment(&geometry, data_root, data_size);
        let other_commitment = DataCommitment(H256::random());
        let index_only_commitment = DataCommitment(H256::random());
        let index_only_key = ChunkKey(H256::random());
        let missing_key = ChunkKey(H256::random());

        let header = v1_tx_header(H256::random(), data_root, data_size);
        let chunk0 = UnpackedChunk {
            data_root,
            data_size,
            data_path: Base64(vec![1, 2, 3, 4]),
            bytes: Base64(vec![0xAA; 32]),
            tx_offset: TxChunkOffset::from(0_u32),
        };
        let chunk0_key = chunk0.chunk_key(&geometry);

        let wtx = ScopedTxMut::<Cache>::new(db.tx_mut()?);
        cache_data_root(&wtx, &header, None, &geometry)?;
        cache_chunk(&wtx, &chunk0, &geometry)?;
        // Index-only row (no CachedChunks body) proves the fast path skips decoding the body.
        wtx.put::<CachedChunksIndex>(
            index_only_commitment,
            CachedChunkIndexEntry {
                index: TxChunkOffset::from(0_u32),
                meta: CachedChunkIndexMetadata {
                    chunk_key: index_only_key,
                    chunk_path_hash: H256::random(),
                    updated_at: UnixTimestamp::from_secs(1),
                },
            },
        )?;
        wtx.commit()?;

        let rtx = ScopedTx::<Cache>::new(db.tx()?);
        // Announcement hit + 3 miss classes (missing CDR, offset >= chunk_count, unindexed offset).
        let ann =
            cached_chunk_announcement(&rtx, commitment, TxChunkOffset::from(0_u32), &geometry)?
                .expect("cached offset 0 announcement");
        assert_eq!(
            (
                ann.data_root,
                ann.data_size,
                ann.tx_offset,
                ann.chunk_path_hash
            ),
            (
                data_root,
                data_size,
                TxChunkOffset::from(0_u32),
                chunk0.chunk_path_hash()
            )
        );
        for (c, off) in [(other_commitment, 0_u32), (commitment, 2), (commitment, 1)] {
            assert!(
                cached_chunk_announcement(&rtx, c, TxChunkOffset::from(off), &geometry)?.is_none()
            );
        }

        // `cached_chunk_is_held`: normal hit, index-only fast-path hit, wrong key on index hit,
        // fallback hit via body table under different coordinates, and true miss.
        assert!(cached_chunk_is_held(
            &rtx,
            commitment,
            TxChunkOffset::from(0_u32),
            &chunk0_key
        )?);
        assert!(cached_chunk_is_held(
            &rtx,
            index_only_commitment,
            TxChunkOffset::from(0_u32),
            &index_only_key
        )?);
        assert!(!cached_chunk_is_held(
            &rtx,
            index_only_commitment,
            TxChunkOffset::from(0_u32),
            &missing_key
        )?);
        assert!(cached_chunk_is_held(
            &rtx,
            other_commitment,
            TxChunkOffset::from(5_u32),
            &chunk0_key
        )?);
        assert!(!cached_chunk_is_held(
            &rtx,
            other_commitment,
            TxChunkOffset::from(0_u32),
            &missing_key
        )?);
        Ok(())
    }

    #[test]
    fn version_2_capacity_header_stores_no_poa_chunk_row() -> eyre::Result<()> {
        use crate::tables::IrysPoAChunks;
        use irys_types::{Base64, DataLedger, IrysBlockHeaderV1};
        use reth_db::transaction::{DbTx as _, DbTxMut as _};

        let path = irys_testing_utils::utils::TempDirBuilder::new().build();
        let open = || {
            open_or_create_db(
                path.path(),
                ConsensusTables::ALL,
                DatabaseArguments::irys_testing().unwrap(),
            )
            .unwrap()
        };
        let db = open();

        let mut capacity = IrysBlockHeader::V2(IrysBlockHeaderV1::new_mock_header());
        capacity.poa.chunk = None;
        capacity.poa.tx_path = None;
        capacity.poa.data_path = None;
        capacity.poa.ledger_id = None;
        capacity.block_hash = H256::repeat_byte(1);
        capacity.height = 3;
        db.update_eyre(|tx| insert_block_header(tx, &capacity))?;
        assert!(
            db.view_eyre(|tx| Ok(tx.get::<IrysPoAChunks>(capacity.block_hash)?))?
                .is_none()
        );
        db.update_eyre(|tx| {
            tx.put::<IrysPoAChunks>(capacity.block_hash, Base64(vec![9]).into())?;
            Ok(())
        })?;
        let full = db
            .view_eyre(|tx| block_header_by_hash(tx, &capacity.block_hash, true))?
            .expect("header");
        assert!(
            full.poa.chunk.is_none(),
            "a stale capacity row is not a chunk"
        );
        let stripped = db
            .view_eyre(|tx| block_header_by_hash(tx, &capacity.block_hash, false))?
            .expect("header");
        assert!(stripped.poa.chunk.is_none());

        let mut data = IrysBlockHeader::V2(IrysBlockHeaderV1::new_mock_header());
        data.poa.ledger_id = Some(DataLedger::Publish.into());
        data.poa.tx_path = Some(Base64(vec![1; 16]));
        data.poa.data_path = Some(Base64(vec![2; 16]));
        data.poa.chunk = Some(Base64(vec![7; 4]));
        data.block_hash = H256::repeat_byte(2);
        data.height = 4;
        db.update_eyre(|tx| insert_block_header(tx, &data))?;
        let with_chunk = db
            .view_eyre(|tx| block_header_by_hash(tx, &data.block_hash, true))?
            .expect("data header");
        assert_eq!(with_chunk.poa.chunk, data.poa.chunk);
        let without_chunk = db
            .view_eyre(|tx| block_header_by_hash(tx, &data.block_hash, false))?
            .expect("stripped data header");
        assert!(without_chunk.poa.chunk.is_none());
        assert!(
            db.view_eyre(|tx| Ok(tx.get::<IrysPoAChunks>(data.block_hash)?))?
                .is_some(),
            "a stripped read leaves the data row"
        );

        let mut missing = data.clone();
        missing.block_hash = H256::repeat_byte(3);
        missing.poa.chunk = None;
        missing.height = 5;
        db.update_eyre(|tx| insert_block_header(tx, &missing))?;
        assert!(
            db.view_eyre(|tx| Ok(tx.get::<IrysPoAChunks>(missing.block_hash)?))?
                .is_none()
        );
        let missing_read = db.view_eyre(|tx| block_header_by_hash(tx, &missing.block_hash, true));
        assert!(
            missing_read.is_err(),
            "a full version 2 data read needs the chunk row, got {missing_read:?}"
        );
        let missing_stripped = db
            .view_eyre(|tx| block_header_by_hash(tx, &missing.block_hash, false))?
            .expect("stripped data header");
        assert!(missing_stripped.poa.chunk.is_none());

        let mut v1 = IrysBlockHeader::new_mock_header();
        let v1_chunk = v1.poa.chunk.clone();
        v1.block_hash = H256::repeat_byte(4);
        v1.height = 6;
        assert!(v1_chunk.is_some());
        db.update_eyre(|tx| insert_block_header(tx, &v1))?;
        let v1_read = db
            .view_eyre(|tx| block_header_by_hash(tx, &v1.block_hash, true))?
            .expect("version 1 header");
        assert_eq!(v1_read.poa.chunk, v1_chunk);
        let mut v1_missing = IrysBlockHeader::new_mock_header();
        v1_missing.poa.chunk = None;
        v1_missing.block_hash = H256::repeat_byte(5);
        v1_missing.height = 7;
        db.update_eyre(|tx| insert_block_header(tx, &v1_missing))?;
        let v1_missing_read = db
            .view_eyre(|tx| block_header_by_hash(tx, &v1_missing.block_hash, true))?
            .expect("version 1 still returns a header when the chunk row is absent");
        assert!(v1_missing_read.poa.chunk.is_none());

        drop(db);
        let db = open();
        let reloaded = db
            .view_eyre(|tx| block_header_by_hash(tx, &capacity.block_hash, true))?
            .expect("reloaded capacity header");
        assert!(reloaded.poa.chunk.is_none());
        let v1_reloaded = db
            .view_eyre(|tx| block_header_by_hash(tx, &v1.block_hash, true))?
            .expect("reloaded version 1 header");
        assert_eq!(v1_reloaded.poa.chunk, v1_chunk);
        let missing_reloaded =
            db.view_eyre(|tx| block_header_by_hash(tx, &missing.block_hash, true));
        assert!(
            missing_reloaded.is_err(),
            "a restart keeps the full data read in error, got {missing_reloaded:?}"
        );
        Ok(())
    }

    #[test]
    fn finalized_block_record_only_advances() -> eyre::Result<()> {
        let (_dir, db) = open_consensus_db();
        assert_eq!(db.view_eyre(finalized_block)?, None);

        let first = FinalizedBlock {
            height: 5,
            block_hash: H256::random(),
        };
        db.update_eyre(|tx| advance_finalized_block(tx, &first))?;
        assert_eq!(db.view_eyre(finalized_block)?, Some(first));
        // Same block again is a no-op.
        db.update_eyre(|tx| advance_finalized_block(tx, &first))?;
        assert_eq!(db.view_eyre(finalized_block)?, Some(first));

        // Lower height or conflicting hash at same height is refused.
        for refused in [
            FinalizedBlock {
                height: 4,
                block_hash: H256::random(),
            },
            FinalizedBlock {
                height: 5,
                block_hash: H256::random(),
            },
        ] {
            assert!(
                db.update_eyre(|tx| advance_finalized_block(tx, &refused))
                    .is_err()
            );
            assert_eq!(db.view_eyre(finalized_block)?, Some(first));
        }

        let higher = FinalizedBlock {
            height: 6,
            block_hash: H256::random(),
        };
        db.update_eyre(|tx| advance_finalized_block(tx, &higher))?;
        assert_eq!(db.view_eyre(finalized_block)?, Some(higher));
        db.update_eyre(delete_finalized_block)?;
        assert_eq!(db.view_eyre(finalized_block)?, None);
        Ok(())
    }

    #[test]
    fn block_stream_log_append_read_bounds_and_prune() -> eyre::Result<()> {
        let (_dir, db) = open_consensus_db();

        // Empty log: no floor, bounds (0, 0), empty bounded range.
        assert_eq!(db.view_eyre(block_stream_lowest_seq)?, None);
        assert_eq!(db.view_eyre(block_stream_log_bounds)?, (0, 0));
        assert!(
            db.view_eyre(|tx| read_block_stream_range(tx, 0, 10))?
                .is_empty()
        );

        for (expected, payload) in [(0, b"a"), (1, b"b"), (2, b"c")] {
            assert_eq!(
                db.update_eyre(|tx| append_block_stream_event(tx, payload.to_vec()))?,
                expected
            );
        }
        assert_eq!(
            db.view_eyre(|tx| read_block_stream_from(tx, 1))?,
            vec![(1, b"b".to_vec()), (2, b"c".to_vec())]
        );
        assert_eq!(db.view_eyre(block_stream_lowest_seq)?, Some(0));
        assert_eq!(db.view_eyre(block_stream_log_bounds)?, (0, 3));

        // Bounded range honours from_seq and limit; limit 0 is an empty probe.
        let seqs: Vec<u64> = db
            .view_eyre(|tx| read_block_stream_range(tx, 1, 2))?
            .into_iter()
            .map(|(seq, _)| seq)
            .collect();
        assert_eq!(seqs, vec![1, 2]);
        assert!(
            db.view_eyre(|tx| read_block_stream_range(tx, 0, 0))?
                .is_empty()
        );

        // Cross the 0xFF byte boundary to prove numeric (big-endian) key ordering.
        for _ in 0..260 {
            db.update_eyre(|tx| append_block_stream_event(tx, b"x".to_vec()))?;
        }
        let all_seqs: Vec<u64> = db
            .view_eyre(|tx| read_block_stream_from(tx, 0))?
            .into_iter()
            .map(|(seq, _)| seq)
            .collect();
        assert!(all_seqs.windows(2).all(|w| w[0] < w[1]));
        assert_eq!(all_seqs.last().copied(), Some(262));

        // Pruning advances floor while logical_len (highest seq + 1) stays unchanged.
        db.update_eyre(|tx| prune_block_stream_below(tx, 260))?;
        let kept: Vec<u64> = db
            .view_eyre(|tx| read_block_stream_from(tx, 0))?
            .into_iter()
            .map(|(seq, _)| seq)
            .collect();
        assert_eq!(kept, vec![260, 261, 262]);
        assert_eq!(db.view_eyre(block_stream_lowest_seq)?, Some(260));
        assert_eq!(db.view_eyre(block_stream_log_bounds)?, (260, 263));
        Ok(())
    }

    #[test]
    fn insert_get_and_peer_list_lifecycle() -> eyre::Result<()> {
        let (_dir, db) = open_consensus_db();

        // Arbitrary DataTransactionHeader V1 roundtrip.
        let mut rng = rand::thread_rng();
        let (min, max) = DataTransactionMetadata::size_hint(0);
        let length = max.unwrap_or(min.saturating_mul(4).max(256));
        let bytes: Vec<u8> = (0..length).map(|_| rng.r#gen()).collect();
        let mut u = arbitrary::Unstructured::new(&bytes);
        let tx_header = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1::default(),
            metadata: DataTransactionMetadata::arbitrary(&mut u)?,
        });
        db.update_eyre(|tx| insert_tx_header(tx, &tx_header))?;
        let got_tx = db.view_eyre(|tx| tx_header_by_txid(tx, &tx_header.id))?;
        assert_eq!(
            got_tx.as_ref().and_then(|h| h.try_as_header_v1()),
            tx_header.try_as_header_v1()
        );

        // CommitmentTransaction V2 roundtrip.
        let commitment_tx = CommitmentTransaction::V2(irys_types::CommitmentV2WithMetadata {
            tx: irys_types::CommitmentTransactionV2 {
                id: H256::from([10_u8; 32]),
                ..Default::default()
            },
            metadata: Default::default(),
        });
        db.update_eyre(|tx| insert_commitment_tx(tx, &commitment_tx))?;
        assert_eq!(
            db.view_eyre(|tx| commitment_tx_by_txid(tx, &commitment_tx.id()))?,
            Some(commitment_tx)
        );

        // Block header with and without PoA chunk.
        let mut block_header = IrysBlockHeader::new_mock_header();
        block_header.block_hash.0[0] = 1;
        db.update_eyre(|tx| insert_block_header(tx, &block_header))?;
        assert_eq!(
            db.view_eyre(|tx| block_header_by_hash(tx, &block_header.block_hash, true))?,
            Some(block_header.clone())
        );
        let without_chunk = db
            .view_eyre(|tx| block_header_by_hash(tx, &block_header.block_hash, false))?
            .unwrap();
        block_header.poa.chunk = None;
        assert_eq!(without_chunk, block_header);

        // Peer list insert + delete.
        let peer_id = irys_types::IrysPeerId::from([7_u8; 20]);
        let peer = irys_types::PeerListItem {
            peer_id,
            mining_address: IrysAddress::from([7_u8; 20]),
            reputation_score: irys_types::PeerScore::new(irys_types::PeerScore::INITIAL),
            response_time: 10,
            address: irys_types::PeerAddress {
                gossip: "127.0.0.1:8000".parse().unwrap(),
                api: "127.0.0.1:9000".parse().unwrap(),
                execution: irys_types::RethPeerInfo::default(),
            },
            is_online: true,
            ..Default::default()
        };
        db.update_eyre(|tx| insert_peer_list_item(tx, &peer_id, &peer))?;
        assert!(db.view_eyre(|tx| Ok(tx.get::<PeerListItems>(peer_id)?.is_some()))?);
        assert!(db.update_eyre(|tx| delete_peer_list_item(tx, &peer_id))?);
        assert!(db.view_eyre(|tx| Ok(tx.get::<PeerListItems>(peer_id)?.is_none()))?);
        Ok(())
    }

    #[test]
    fn canonical_commitment_height_and_genesis_backfill() -> eyre::Result<()> {
        let (_dir, db) = open_provider()?;

        // Missing MigratedBlockHashes[0] at backfill time is a hard invariant violation.
        assert!(
            backfill_genesis_commitment_included_height(&db).is_err(),
            "missing MigratedBlockHashes[0] must fail loud"
        );

        // Genesis commitments lack a dedup row before backfill, resolve to 0 after, and stay idempotent.
        let (c0, c1) = (H256::random(), H256::random());
        let genesis = irys_testing_utils::mock_header_with_commitments(0, vec![c0, c1]);
        db.update_eyre(|tx| {
            insert_block_header(tx, &genesis)?;
            tx.put::<MigratedBlockHashes>(0, genesis.block_hash)?;
            Ok(())
        })?;
        assert_eq!(
            db.view_eyre(|tx| canonical_commitment_included_height(tx, &c0, u64::MAX))?,
            None
        );
        backfill_genesis_commitment_included_height(&db)?;
        for id in [c0, c1] {
            assert_eq!(
                db.view_eyre(|tx| canonical_commitment_included_height(tx, &id, u64::MAX))?,
                Some(0)
            );
        }
        backfill_genesis_commitment_included_height(&db)?;
        for id in [c0, c1] {
            assert_eq!(
                db.view_eyre(|tx| canonical_commitment_included_height(tx, &id, u64::MAX))?,
                Some(0)
            );
        }

        // Ordinary commitment inclusion requires MBH, consistent header, content match, and <= max_height.
        let txid = H256::random();
        db.update_eyre(|tx| Ok(set_commitment_tx_included_height(tx, &txid, 10)?))?;
        assert_eq!(
            db.view_eyre(|tx| canonical_commitment_included_height(tx, &txid, 100))?,
            None,
            "no MBH row yet"
        );

        // MBH without header -> cross-table Err.
        db.update_eyre(|tx| Ok(tx.put::<MigratedBlockHashes>(10, H256::random())?))?;
        assert!(
            db.view_eyre(|tx| canonical_commitment_included_height(tx, &txid, 100))
                .is_err()
        );

        // Stranded row: canonical header at height 10 carries different commitments -> None.
        let other_block = irys_testing_utils::mock_header_with_commitments(
            10,
            vec![H256::random(), H256::random()],
        );
        db.update_eyre(|tx| {
            insert_block_header(tx, &other_block)?;
            tx.put::<MigratedBlockHashes>(10, other_block.block_hash)?;
            Ok(())
        })?;
        assert_eq!(
            db.view_eyre(|tx| canonical_commitment_included_height(tx, &txid, 100))?,
            None
        );

        // Canonical header carrying txid -> Some(10), filtered when max_height < 10, unknown -> None.
        let including_block = irys_testing_utils::mock_header_with_commitments(10, vec![txid]);
        db.update_eyre(|tx| {
            insert_block_header(tx, &including_block)?;
            tx.put::<MigratedBlockHashes>(10, including_block.block_hash)?;
            Ok(())
        })?;
        assert_eq!(
            db.view_eyre(|tx| canonical_commitment_included_height(tx, &txid, 100))?,
            Some(10)
        );
        assert_eq!(
            db.view_eyre(|tx| canonical_commitment_included_height(tx, &txid, 5))?,
            None
        );
        assert_eq!(
            db.view_eyre(|tx| canonical_commitment_included_height(tx, &H256::random(), 100))?,
            None
        );
        Ok(())
    }

    #[test]
    fn ingress_proof_deletion_by_signer_and_cas() -> eyre::Result<()> {
        let (_dir, db) = open_provider()?;
        let tx_id = H256::random();
        let (addr_a, addr_b, addr_c) = (
            IrysAddress::random(),
            IrysAddress::random(),
            IrysAddress::random(),
        );
        let make_proof = |address, chunk_start, chunk_end, byte| {
            let mut p = IngressProof::default();
            p.tx_id = tx_id;
            p.chunk_start = chunk_start;
            p.chunk_end = chunk_end;
            p.ingress_root = irys_types::IngressRoot(H256::from([byte; 32]));
            CompactCachedIngressProof(CachedIngressProof { address, proof: p })
        };

        let p_a1 = make_proof(addr_a, 0, 2, 0xAA);
        let p_a1_refreshed = make_proof(addr_a, 0, 2, 0xBB);
        let p_a2 = make_proof(addr_a, 2, 4, 0xCC);
        let p_b = make_proof(addr_b, 0, 2, 0xDD);

        // Absent-key CAS returns false.
        assert!(!db.update_cache_eyre(|tx| {
            delete_ingress_proof_if_unchanged(tx, tx_id, p_a1.clone())
        })?);

        // Seed CDR + proofs for addr_a (two ranges) and addr_b.
        db.update_cache_eyre(|tx| {
            tx.put::<CachedDataRoots>(
                DataCommitment(H256::random()),
                CachedDataRoot {
                    data_size: 64,
                    txid_set: vec![tx_id],
                    ..Default::default()
                },
            )?;
            for p in [&p_a1, &p_a2, &p_b] {
                tx.put::<IngressProofs>(tx_id, p.clone())?;
            }
            Ok(())
        })?;
        assert_eq!(
            db.view_cache_eyre(|tx| ingress_proofs_by_tx(tx, tx_id))?
                .len(),
            3
        );

        // Refresh p_a1 -> p_a1_refreshed: stale CAS fails, matching CAS deletes only range [0,2).
        db.update_cache_eyre(|tx| {
            tx.delete::<IngressProofs>(tx_id, Some(p_a1.clone()))?;
            tx.put::<IngressProofs>(tx_id, p_a1_refreshed.clone())?;
            Ok(())
        })?;
        assert!(!db.update_cache_eyre(|tx| {
            delete_ingress_proof_if_unchanged(tx, tx_id, p_a1.clone())
        })?);
        assert!(db.update_cache_eyre(|tx| {
            delete_ingress_proof_if_unchanged(tx, tx_id, p_a1_refreshed.clone())
        })?);
        let remaining_a =
            db.view_cache_eyre(|tx| ingress_proofs_by_tx_signer(tx, tx_id, addr_a))?;
        assert_eq!(remaining_a.len(), 1);
        assert_eq!(remaining_a[0].proof, p_a2.proof);

        // Delete remaining addr_a by signer: leaves addr_b intact; second & absent signer return false.
        assert!(db.update_cache_eyre(|tx| delete_ingress_proof_by_signer(tx, tx_id, addr_a))?);
        assert!(
            db.view_cache_eyre(|tx| ingress_proofs_by_tx_signer(tx, tx_id, addr_a))?
                .is_empty()
        );
        assert_eq!(
            db.view_cache_eyre(|tx| ingress_proofs_by_tx_signer(tx, tx_id, addr_b))?
                .len(),
            1
        );
        assert!(!db.update_cache_eyre(|tx| delete_ingress_proof_by_signer(tx, tx_id, addr_a))?);
        assert!(!db.update_cache_eyre(|tx| delete_ingress_proof_by_signer(tx, tx_id, addr_c))?);
        Ok(())
    }

    mod ingress_proof_storage_tests {
        use super::*;
        use proptest::prelude::*;

        const MAX_PROOFS: u8 = MAX_STORED_INGRESS_PROOFS_PER_SIGNER;
        const MINIMUM_VALID_ANCHOR_HEIGHT: u64 = 50;
        const REANCHOR_MARGIN: u64 = 10;
        const TEN_CHUNK_DATA_SIZE: u64 = 320;
        const CAP_TEST_DATA_SIZE: u64 = 1024;

        fn test_tx_id() -> H256 {
            H256::repeat_byte(0x24)
        }

        fn open_cache_for_size(
            data_size: u64,
        ) -> eyre::Result<(tempfile::TempDir, DatabaseProvider)> {
            let (dir, db) = open_provider()?;
            let data_root = DataRoot(H256::repeat_byte(0x42));
            let commitment = data_commitment(&Geometry::TESTING, data_root, data_size);
            db.update_cache_eyre(|tx| {
                tx.put::<CachedDataRoots>(
                    commitment,
                    CachedDataRoot {
                        data_root,
                        data_size,
                        txid_set: vec![test_tx_id()],
                        ..Default::default()
                    },
                )?;
                Ok(())
            })?;
            Ok((dir, db))
        }

        fn proof_for_size(
            chunk_start: u32,
            chunk_end: u32,
            anchor_byte: u8,
            data_size: u64,
        ) -> IngressProof {
            let mut proof = IngressProof::default();
            proof.tx_id = test_tx_id();
            proof.data_root = DataRoot(H256::repeat_byte(0x42));
            proof.data_size = data_size;
            proof.chunk_start = chunk_start;
            proof.chunk_end = chunk_end;
            proof.anchor = H256::repeat_byte(anchor_byte);
            proof.ingress_root =
                irys_types::IngressRoot(H256::repeat_byte(anchor_byte.wrapping_add(1)));
            proof
        }

        fn proof(chunk_start: u32, chunk_end: u32, anchor_byte: u8) -> IngressProof {
            proof_for_size(chunk_start, chunk_end, anchor_byte, TEN_CHUNK_DATA_SIZE)
        }

        fn cap_proof(chunk_start: u32, chunk_end: u32, anchor_byte: u8) -> IngressProof {
            proof_for_size(chunk_start, chunk_end, anchor_byte, CAP_TEST_DATA_SIZE)
        }

        fn store_with(
            db: &DatabaseProvider,
            proof: &IngressProof,
            address: IrysAddress,
            new_anchor_height: Option<u64>,
            anchor_heights: &[(H256, u64)],
            from_peer: bool,
        ) -> eyre::Result<StoreOutcome> {
            db.update_cache_eyre(|tx| {
                store_ingress_proof_for_address_checked(
                    tx,
                    proof,
                    address,
                    &Geometry::TESTING,
                    new_anchor_height,
                    MINIMUM_VALID_ANCHOR_HEIGHT,
                    REANCHOR_MARGIN,
                    |anchor| {
                        Ok(anchor_heights
                            .iter()
                            .find_map(|(known, h)| (*known == anchor).then_some(*h)))
                    },
                    from_peer,
                )
            })
        }

        fn store(
            db: &DatabaseProvider,
            proof: &IngressProof,
            address: IrysAddress,
            new_anchor_height: Option<u64>,
            anchor_heights: &[(H256, u64)],
        ) -> eyre::Result<StoreOutcome> {
            store_with(db, proof, address, new_anchor_height, anchor_heights, true)
        }

        fn stored_proofs(
            db: &DatabaseProvider,
            address: IrysAddress,
        ) -> eyre::Result<Vec<CompactCachedIngressProof>> {
            db.view_cache_eyre(|tx| ingress_proofs_by_tx_signer(tx, test_tx_id(), address))
        }

        #[rstest]
        #[case::containing_newer_anchor((5, 10), Some(100), (0, 10), Some(101), true, StoreOutcome::Replaced)]
        #[case::equal_anchor_widening_doubles_whole((5, 10), Some(100), (0, 10), Some(100), true, StoreOutcome::Replaced)]
        #[case::same_anchor_widening_no_double_dropped((0, 4), Some(100), (0, 5), Some(100), true, StoreOutcome::DroppedAsDuplicate)]
        #[case::same_anchor_widening_to_whole_tx((0, 6), Some(100), (0, 10), Some(100), true, StoreOutcome::Replaced)]
        #[case::own_widening_without_doubling((0, 4), Some(100), (0, 5), Some(100), false, StoreOutcome::Replaced)]
        #[case::same_anchor_widening_doubles((0, 4), Some(100), (0, 8), Some(100), true, StoreOutcome::Replaced)]
        #[case::widening_past_reanchor_margin((0, 4), Some(100), (0, 5), Some(111), true, StoreOutcome::Replaced)]
        #[case::widening_within_reanchor_margin_dropped((0, 4), Some(100), (0, 5), Some(101), true, StoreOutcome::DroppedAsDuplicate)]
        #[case::older_anchor_widening_dropped((5, 10), Some(100), (0, 10), Some(99), true, StoreOutcome::DroppedAsDuplicate)]
        #[case::older_wider_dropped((0, 5), Some(150), (0, 10), Some(100), true, StoreOutcome::DroppedAsDuplicate)]
        #[case::expired_does_not_block_partial_overlap((0, 6), Some(49), (4, 10), Some(50), true, StoreOutcome::Replaced)]
        #[case::noncanonical_does_not_block_partial_overlap((0, 6), None, (4, 10), Some(100), true, StoreOutcome::Replaced)]
        #[case::equal_range_replaces_expired_inside_margin((0, 6), Some(49), (0, 6), Some(50), true, StoreOutcome::Replaced)]
        #[case::partial_overlap_newer_anchor_dropped((0, 6), Some(100), (5, 10), Some(101), true, StoreOutcome::DroppedAsDuplicate)]
        #[case::partial_overlap_equal_anchor_dropped((0, 6), Some(100), (5, 10), Some(100), true, StoreOutcome::DroppedAsDuplicate)]
        #[case::narrower_replaces_after_expiry((0, 10), Some(49), (5, 10), Some(50), true, StoreOutcome::Replaced)]
        #[case::disjoint_stored_side_by_side((0, 3), Some(100), (7, 10), Some(100), true, StoreOutcome::Stored)]
        fn single_proof_replacement_policy(
            #[case] first_range: (u32, u32),
            #[case] first_height: Option<u64>,
            #[case] second_range: (u32, u32),
            #[case] second_height: Option<u64>,
            #[case] from_peer: bool,
            #[case] expected: StoreOutcome,
        ) -> eyre::Result<()> {
            let (_dir, db) = open_cache_for_size(TEN_CHUNK_DATA_SIZE)?;
            let address = IrysAddress::random();
            let first = proof(first_range.0, first_range.1, 1);
            let second_anchor_byte = if first_height == second_height && first_height.is_some() {
                1
            } else {
                2
            };
            let second = proof(second_range.0, second_range.1, second_anchor_byte);
            store_with(&db, &first, address, first_height, &[], from_peer)?;
            let known: Vec<_> = first_height
                .into_iter()
                .map(|h| (first.anchor, h))
                .collect();

            assert_eq!(
                store_with(&db, &second, address, second_height, &known, from_peer)?,
                expected
            );
            let stored = stored_proofs(&db, address)?;
            match expected {
                StoreOutcome::Replaced => {
                    assert_eq!(stored.len(), 1);
                    assert_eq!(stored[0].proof, second);
                }
                StoreOutcome::DroppedAsDuplicate => {
                    assert_eq!(stored.len(), 1);
                    assert_eq!(stored[0].proof, first);
                }
                StoreOutcome::Stored => {
                    assert_eq!(stored.len(), 2);
                    assert_eq!(stored[0].proof, first);
                    assert_eq!(stored[1].proof, second);
                }
                StoreOutcome::RejectedOverLimit => unreachable!(),
            }
            Ok(())
        }

        #[test]
        fn equal_range_margin_noncanonical_widening_sequence_and_lookup_error() -> eyre::Result<()>
        {
            let (_dir, db) = open_cache_for_size(TEN_CHUNK_DATA_SIZE)?;

            // Equal-range re-anchor margin + noncanonical new anchor + off-canonical stored anchor.
            let addr1 = IrysAddress::random();
            let orig = proof(0, 4, 1);
            store(&db, &orig, addr1, Some(100), &[])?;
            assert_eq!(
                store(
                    &db,
                    &proof(0, 4, 2),
                    addr1,
                    Some(110),
                    &[(orig.anchor, 100)]
                )?,
                StoreOutcome::DroppedAsDuplicate
            );
            assert_eq!(
                store(&db, &proof(0, 4, 2), addr1, None, &[(orig.anchor, 100)])?,
                StoreOutcome::DroppedAsDuplicate
            );
            assert_eq!(
                store(&db, &proof(0, 6, 2), addr1, None, &[(orig.anchor, 100)])?,
                StoreOutcome::DroppedAsDuplicate
            );
            let past_margin = proof(0, 4, 3);
            assert_eq!(
                store(&db, &past_margin, addr1, Some(111), &[(orig.anchor, 100)])?,
                StoreOutcome::Replaced
            );
            let off_canonical = proof(0, 4, 4);
            assert_eq!(
                store(&db, &off_canonical, addr1, Some(112), &[])?,
                StoreOutcome::Replaced
            );
            let stored = stored_proofs(&db, addr1)?;
            assert_eq!(stored.len(), 1);
            assert_eq!(stored[0].proof, off_canonical);

            // Same-anchor widening sequence is logarithmically bounded: [1, 2, 4, 8, 10].
            let addr2 = IrysAddress::random();
            let anchor_heights = [(H256::repeat_byte(1), 100)];
            let mut stored_ends = Vec::new();
            let mut replacements = 0;
            for chunk_end in 1..=Geometry::TESTING.chunk_count(TEN_CHUNK_DATA_SIZE)? {
                let outcome = store(
                    &db,
                    &proof(0, chunk_end, 1),
                    addr2,
                    Some(100),
                    &anchor_heights,
                )?;
                if matches!(outcome, StoreOutcome::Stored | StoreOutcome::Replaced) {
                    stored_ends.push(chunk_end);
                }
                if outcome == StoreOutcome::Replaced {
                    replacements += 1;
                }
            }
            assert_eq!(stored_ends, [1, 2, 4, 8, 10]);
            assert_eq!(replacements, 4);
            let stored2 = stored_proofs(&db, addr2)?;
            assert_eq!(stored2.len(), 1);
            assert_eq!(
                (stored2[0].proof.chunk_start, stored2[0].proof.chunk_end),
                (0, 10)
            );

            // Anchor lookup error leaves existing stored proofs untouched.
            let addr3 = IrysAddress::random();
            let (first, second) = (proof(0, 2, 1), proof(2, 4, 2));
            store(&db, &first, addr3, Some(100), &[])?;
            store(&db, &second, addr3, Some(100), &[(first.anchor, 100)])?;
            db.update_cache_eyre(|tx| {
                let err = store_external_ingress_proof_checked(
                    tx,
                    &proof(0, 2, 3),
                    addr3,
                    &Geometry::TESTING,
                    Some(111),
                    MINIMUM_VALID_ANCHOR_HEIGHT,
                    REANCHOR_MARGIN,
                    |_| Err(eyre::eyre!("anchor lookup failed")),
                )
                .expect_err("anchor lookup error must propagate");
                assert!(err.to_string().contains("anchor lookup failed"));
                let stored = collect_ingress_proofs_by_tx_signer(tx.inner(), test_tx_id(), addr3)?;
                assert_eq!(stored.len(), 2);
                assert_eq!((&stored[0].proof, &stored[1].proof), (&first, &second));
                Ok(())
            })
        }

        #[rstest]
        #[case::replaces_oldest_live_with_newer_anchor([90, 90, 100, 100, 100, 100, 100, 100], Some(91), StoreOutcome::Replaced, Some(0))]
        #[case::equal_anchor_rejected([100; 8], Some(100), StoreOutcome::RejectedOverLimit, None)]
        #[case::live_replaces_lowest_dead([49; 8], Some(100), StoreOutcome::Replaced, Some(0))]
        #[case::live_replaces_dead_before_live([49, 100, 100, 100, 100, 100, 100, 100], Some(101), StoreOutcome::Replaced, Some(0))]
        #[case::dead_new_does_not_evict_dead([49; 8], None, StoreOutcome::RejectedOverLimit, None)]
        fn signer_at_limit_eviction_policy(
            #[case] heights: [u64; MAX_PROOFS as usize],
            #[case] new_height: Option<u64>,
            #[case] expected: StoreOutcome,
            #[case] evicted_start: Option<u32>,
        ) -> eyre::Result<()> {
            let (_dir, db) = open_cache_for_size(CAP_TEST_DATA_SIZE)?;
            let address = IrysAddress::random();
            let mut anchor_heights = Vec::new();
            let mut originals = Vec::new();
            for (index, &height) in heights.iter().enumerate() {
                let idx = index as u32;
                let p = cap_proof(idx * 2, idx * 2 + 1, (index + 1) as u8);
                store(&db, &p, address, Some(height), &anchor_heights)?;
                anchor_heights.push((p.anchor, height));
                originals.push(p);
            }
            let candidate = cap_proof(16, 17, 20);
            assert_eq!(
                store(&db, &candidate, address, new_height, &anchor_heights)?,
                expected
            );
            let stored = stored_proofs(&db, address)?;
            assert_eq!(stored.len(), usize::from(MAX_PROOFS));
            if let Some(evicted) = evicted_start {
                assert!(stored.iter().all(|s| s.proof.chunk_start != evicted));
                assert!(stored.iter().any(|s| s.proof == candidate));
                for live_start in (2..16).step_by(2) {
                    assert!(stored.iter().any(|s| s.proof.chunk_start == live_start));
                }
            } else {
                assert_eq!(
                    stored.into_iter().map(|s| s.0.proof).collect::<Vec<_>>(),
                    originals
                );
            }
            Ok(())
        }

        fn valid_proof_range(data_size: u64) -> impl Strategy<Value = (u32, u32)> {
            let chunk_count = Geometry::TESTING.chunk_count(data_size).unwrap();
            (0..chunk_count).prop_flat_map(move |s| (Just(s), s + 1..=chunk_count))
        }

        proptest! {
            #[test]
            fn stored_proofs_of_one_signer_never_overlap(
                stores in prop::collection::vec(
                    (valid_proof_range(CAP_TEST_DATA_SIZE), 0_u64..180, any::<bool>()),
                    1..48,
                )
            ) {
                let (_dir, db) = open_cache_for_size(CAP_TEST_DATA_SIZE).unwrap();
                let address = IrysAddress::random();
                let mut anchor_heights = Vec::new();
                for (index, ((start, end), height, is_canonical)) in stores.into_iter().enumerate() {
                    let candidate = cap_proof(start, end, (index + 1) as u8);
                    store(&db, &candidate, address, is_canonical.then_some(height), &anchor_heights).unwrap();
                    if is_canonical {
                        anchor_heights.push((candidate.anchor, height));
                    }
                    let stored = stored_proofs(&db, address).unwrap();
                    for (i, left) in stored.iter().enumerate() {
                        for right in &stored[i + 1..] {
                            prop_assert!(
                                left.proof.chunk_end <= right.proof.chunk_start
                                    || right.proof.chunk_end <= left.proof.chunk_start,
                                "overlapping ranges [{}, {}) and [{}, {})",
                                left.proof.chunk_start, left.proof.chunk_end,
                                right.proof.chunk_start, right.proof.chunk_end,
                            );
                        }
                    }
                }
            }
        }
    }

    mod canonical_height_tests {
        use super::*;

        fn insert_canonical_block(
            tx: &(impl DbTxMut + DbTx),
            height: u64,
            block_hash: H256,
            ledger: DataLedger,
            tx_ids: Vec<H256>,
        ) -> Result<(), DatabaseError> {
            let mut header = IrysBlockHeader::new_mock_header();
            header.height = height;
            header.block_hash = block_hash;
            header.data_ledgers = vec![DataTransactionLedger {
                ledger_id: ledger as u32,
                tx_root: H256::zero(),
                tx_ids: H256List(tx_ids),
                total_chunks: 0,
                expires: None,
                proofs: None,
                required_proof_count: None,
            }];
            insert_block_header(tx, &header).map_err(|e| DatabaseError::Other(e.to_string()))?;
            tx.put::<MigratedBlockHashes>(height, block_hash)?;
            Ok(())
        }

        #[rstest]
        #[case::submit_within_and_migrated(DataLedger::Submit, 5, 10, Some(true), Some(5))]
        #[case::submit_equals_max(DataLedger::Submit, 5, 5, Some(true), Some(5))]
        #[case::submit_exceeds_max(DataLedger::Submit, 5, 3, Some(true), None)]
        #[case::submit_unmigrated(DataLedger::Submit, 5, 10, None, None)]
        #[case::promoted_mbh_agrees(DataLedger::Publish, 7, 25_000, Some(true), Some(7))]
        #[case::promoted_mbh_absent_stranded(DataLedger::Publish, 24_688, 25_000, None, None)]
        #[case::promoted_canonical_block_lacks_tx(
            DataLedger::Publish,
            7,
            25_000,
            Some(false),
            None
        )]
        #[case::promoted_above_max_height(DataLedger::Publish, 10, 5, Some(true), None)]
        /// Covers bounds, MBH confirmation, and content-check neutralization of stranded hints
        /// (including the `BlockBoundsLookupError` / false `PublishTxAlreadyIncluded` regressions).
        fn canonical_height_lookup_rules(
            #[case] ledger: DataLedger,
            #[case] hint_height: u64,
            #[case] max_height: u64,
            #[case] migrated_carrying_tx: Option<bool>,
            #[case] expected: Option<u64>,
        ) -> eyre::Result<()> {
            let (_dir, db) = open_consensus_db();
            let tx_id = H256::random();
            let tx_header = v1_tx_header(tx_id, DataRoot::default(), 0);

            db.update(|tx| -> Result<(), DatabaseError> {
                insert_tx_header(tx, &tx_header)
                    .map_err(|e| DatabaseError::Other(e.to_string()))?;
                // For Publish tests, also seed a canonical Submit at height 3 to verify
                // Submit remains independently attested when Publish is stranded.
                if ledger == DataLedger::Publish {
                    set_data_tx_included_height(tx, &tx_id, 3)?;
                    insert_canonical_block(tx, 3, H256::random(), DataLedger::Submit, vec![tx_id])?;
                    set_data_tx_promoted_height(tx, &tx_id, hint_height)?;
                } else {
                    set_data_tx_included_height(tx, &tx_id, hint_height)?;
                }
                if let Some(carries_tx) = migrated_carrying_tx {
                    let ids = if carries_tx {
                        vec![tx_id]
                    } else {
                        vec![H256::random()]
                    };
                    insert_canonical_block(tx, hint_height, H256::random(), ledger, ids)?;
                }
                Ok(())
            })??;

            let got = db.view_eyre(|tx| match ledger {
                DataLedger::Submit => canonical_submit_height(tx, &tx_id, max_height),
                DataLedger::Publish => canonical_promoted_height(tx, &tx_id, max_height),
                other => unreachable!("unexpected ledger {other:?}"),
            })?;
            assert_eq!(got, expected);
            if ledger == DataLedger::Publish && max_height >= 3 {
                assert_eq!(
                    db.view_eyre(|tx| canonical_submit_height(tx, &tx_id, max_height))?,
                    Some(3)
                );
            }
            Ok(())
        }

        /// Band-cap invariant: a canonical row in the reorg-mutable band `(reorg_floor, parent]`
        /// is visible at `parent_height` but excluded once capped at or below `reorg_floor`.
        #[test]
        fn band_height_row_excluded_below_reorg_floor() -> eyre::Result<()> {
            let (_dir, db) = open_consensus_db();
            let tx_id = H256::random();
            let (band_height, parent_height, reorg_floor) = (95, 99, 92);
            db.update(|tx| -> Result<(), DatabaseError> {
                insert_tx_header(tx, &v1_tx_header(tx_id, DataRoot::default(), 0))
                    .map_err(|e| DatabaseError::Other(e.to_string()))?;
                set_data_tx_included_height(tx, &tx_id, band_height)?;
                insert_canonical_block(
                    tx,
                    band_height,
                    H256::random(),
                    DataLedger::Submit,
                    vec![tx_id],
                )
            })??;
            assert_eq!(
                db.view_eyre(|tx| canonical_submit_height(tx, &tx_id, parent_height))?,
                Some(band_height)
            );
            assert_eq!(
                db.view_eyre(|tx| canonical_submit_height(tx, &tx_id, reorg_floor))?,
                None
            );
            Ok(())
        }

        #[rstest]
        #[case::submit(DataLedger::Submit)]
        #[case::oneyear(DataLedger::OneYear)]
        #[case::thirtyday(DataLedger::ThirtyDay)]
        fn is_data_tx_canonically_migrated_rejects_orphaned_header_across_term_ledgers(
            #[case] ledger: DataLedger,
        ) -> eyre::Result<()> {
            let (_dir, db) = open_consensus_db();
            let tx_id = H256::random();

            // Bare header row without canonical metadata or MBH is NOT migrated.
            db.update(|tx| -> Result<(), DatabaseError> {
                insert_tx_header(tx, &v1_tx_header(tx_id, DataRoot::default(), 0))
                    .map_err(|e| DatabaseError::Other(e.to_string()))
            })??;
            assert!(!db.view_eyre(|tx| is_data_tx_canonically_migrated(tx, &tx_id))?);

            // Once canonical metadata + MBH + block content match, it IS migrated.
            db.update(|tx| -> Result<(), DatabaseError> {
                set_data_tx_included_height(tx, &tx_id, 5)?;
                insert_canonical_block(tx, 5, H256::random(), ledger, vec![tx_id])
            })??;
            assert!(db.view_eyre(|tx| is_data_tx_canonically_migrated(tx, &tx_id))?);

            // After MBH truncation (even if stale header + metadata remained), it is NOT migrated.
            db.update(|tx| -> Result<(), DatabaseError> {
                tx.delete::<MigratedBlockHashes>(5, None)?;
                Ok(())
            })??;
            assert!(!db.view_eyre(|tx| is_data_tx_canonically_migrated(tx, &tx_id))?);
            Ok(())
        }

        #[test]
        fn is_commitment_tx_canonically_migrated_rejects_orphaned_row() -> eyre::Result<()> {
            use irys_types::{
                CommitmentTransaction, CommitmentTransactionV2, CommitmentV2WithMetadata,
                SystemLedger, SystemTransactionLedger,
            };

            let (_dir, db) = open_consensus_db();
            let commit_tx =
                CommitmentTransaction::V2(CommitmentV2WithMetadata::new(CommitmentTransactionV2 {
                    id: H256::random(),
                    ..Default::default()
                }));
            let commit_id = commit_tx.id();

            // Bare IrysCommitments row without canonical metadata/MBH is NOT migrated.
            db.update(|tx| -> Result<(), DatabaseError> {
                insert_commitment_tx(tx, &commit_tx)
                    .map_err(|e| DatabaseError::Other(e.to_string()))
            })??;
            assert!(!db.view_eyre(|tx| is_commitment_tx_canonically_migrated(tx, &commit_id))?);

            // Canonical metadata + MBH + block header carrying the commitment IS migrated.
            db.update(|tx| -> Result<(), DatabaseError> {
                let mut header = IrysBlockHeader::new_mock_header();
                header.height = 3;
                header.block_hash = H256::random();
                header.system_ledgers = vec![SystemTransactionLedger {
                    ledger_id: u32::from(SystemLedger::Commitment),
                    tx_ids: H256List(vec![commit_id]),
                }];
                insert_block_header(tx, &header)
                    .map_err(|e| DatabaseError::Other(e.to_string()))?;
                tx.put::<MigratedBlockHashes>(3, header.block_hash)?;
                crate::db_index::set_commitment_tx_included_height(tx, &commit_id, 3)
            })??;
            assert!(db.view_eyre(|tx| is_commitment_tx_canonically_migrated(tx, &commit_id))?);

            // After MBH truncation, orphaned row is NOT migrated.
            db.update(|tx| -> Result<(), DatabaseError> {
                tx.delete::<MigratedBlockHashes>(3, None)?;
                Ok(())
            })??;
            assert!(!db.view_eyre(|tx| is_commitment_tx_canonically_migrated(tx, &commit_id))?);
            Ok(())
        }
    }

    mod data_root_block_set_helpers {
        use super::*;

        fn commitment_of(data_root: H256) -> DataCommitment {
            data_commitment(&Geometry::TESTING, DataRoot(data_root), 64)
        }

        fn seed_cdr(
            db: &DatabaseProvider,
            data_root: H256,
            initial_block_set: Vec<H256>,
            expiry: Option<u64>,
        ) -> eyre::Result<()> {
            let tx_header = v1_tx_header(H256::random(), DataRoot(data_root), 64);
            db.update_cache_eyre(|tx| {
                cache_data_root(tx, &tx_header, None, &Geometry::TESTING)?;
                let mut cdr = tx
                    .get::<CachedDataRoots>(commitment_of(data_root))?
                    .expect("CDR seeded");
                cdr.block_set = initial_block_set;
                cdr.expiry_height = expiry;
                tx.put::<CachedDataRoots>(commitment_of(data_root), cdr)?;
                Ok(())
            })
        }

        #[rstest]
        #[case::missing_cdr(false, false, None, false, vec![], None)]
        #[case::append_and_clear_expiry(true, false, Some(42), true, vec![1], None)]
        #[case::idempotent_present_no_expiry(true, true, None, false, vec![1], None)]
        #[case::clears_expiry_when_hash_present(true, true, Some(99), true, vec![1], None)]
        fn update_data_root_block_set_cases(
            #[case] seeded: bool,
            #[case] hash_present: bool,
            #[case] initial_expiry: Option<u64>,
            #[case] expect_modified: bool,
            #[case] expected_blocks: Vec<u8>,
            #[case] expected_expiry: Option<u64>,
        ) -> eyre::Result<()> {
            let (_dir, db) = open_provider()?;
            let data_root = H256::random();
            let h1 = H256::repeat_byte(1);
            if seeded {
                let init = if hash_present { vec![h1] } else { vec![] };
                seed_cdr(&db, data_root, init, initial_expiry)?;
            }
            let modified = db.update_cache_eyre(|tx| {
                update_data_root_block_set(tx, commitment_of(data_root), h1)
            })?;
            assert_eq!(modified, expect_modified);
            if seeded {
                let cdr = db
                    .view_cache_eyre(|tx| Ok(tx.get::<CachedDataRoots>(commitment_of(data_root))?))?
                    .expect("CDR present");
                let want: Vec<H256> = expected_blocks.into_iter().map(H256::repeat_byte).collect();
                assert_eq!(cdr.block_set, want);
                assert_eq!(cdr.expiry_height, expected_expiry);
            }
            Ok(())
        }

        #[rstest]
        #[case::missing_cdr(false, vec![], None, 1, false, vec![], None)]
        #[case::hash_absent(true, vec![2], Some(5), 1, false, vec![2], Some(5))]
        #[case::strips_target_preserves_other_and_expiry(true, vec![1, 2], Some(50), 1, true, vec![2], Some(50))]
        #[case::strips_last_hash_leaving_anomalous(true, vec![1], None, 1, true, vec![], None)]
        fn remove_data_root_block_set_cases(
            #[case] seeded: bool,
            #[case] initial_blocks: Vec<u8>,
            #[case] initial_expiry: Option<u64>,
            #[case] remove_byte: u8,
            #[case] expect_modified: bool,
            #[case] expected_blocks: Vec<u8>,
            #[case] expected_expiry: Option<u64>,
        ) -> eyre::Result<()> {
            let (_dir, db) = open_provider()?;
            let data_root = H256::random();
            if seeded {
                let init = initial_blocks.into_iter().map(H256::repeat_byte).collect();
                seed_cdr(&db, data_root, init, initial_expiry)?;
            }
            let modified = db.update_cache_eyre(|tx| {
                remove_data_root_block_set_entry(
                    tx,
                    commitment_of(data_root),
                    H256::repeat_byte(remove_byte),
                )
            })?;
            assert_eq!(modified, expect_modified);
            if seeded {
                let cdr = db
                    .view_cache_eyre(|tx| Ok(tx.get::<CachedDataRoots>(commitment_of(data_root))?))?
                    .expect("CDR present");
                let want: Vec<H256> = expected_blocks.into_iter().map(H256::repeat_byte).collect();
                assert_eq!(cdr.block_set, want);
                assert_eq!(cdr.expiry_height, expected_expiry);
            }
            Ok(())
        }
    }

    mod cached_chunk_reclaim {
        use super::*;

        const OLD: u64 = 100;
        const YOUNG: u64 = 300;
        const OLDER_THAN: u64 = 200;

        fn offset(value: u32) -> TxChunkOffset {
            TxChunkOffset::from(u64::from(value))
        }

        fn key_for(index: u32) -> ChunkKey {
            let mut bytes = [0_u8; 32];
            bytes[..4].copy_from_slice(&index.to_be_bytes());
            ChunkKey(H256::from(bytes))
        }

        fn seed(
            db: &DatabaseEnv,
            commitment: DataCommitment,
            address: IrysAddress,
            rows: &[(u32, u64, bool)],
        ) {
            let tx = db.tx_mut().unwrap();
            for &(index, updated_at, has_leaf) in rows {
                tx.put::<CachedChunksIndex>(
                    commitment,
                    CachedChunkIndexEntry {
                        index: offset(index),
                        meta: CachedChunkIndexMetadata {
                            chunk_key: key_for(index),
                            chunk_path_hash: key_for(index).0,
                            updated_at: UnixTimestamp::from_secs(updated_at),
                        },
                    },
                )
                .unwrap();
                if has_leaf {
                    tx.put::<CachedIngressChunkRoots>(
                        CachedIngressChunkRootKey {
                            data_commitment: commitment,
                            address,
                        },
                        CachedIngressChunkRoot {
                            tx_offset: offset(index),
                            signer_chunk_root: H256::random(),
                        },
                    )
                    .unwrap();
                }
            }
            tx.commit().unwrap();
        }

        fn remaining_offsets(db: &DatabaseEnv, commitment: DataCommitment) -> Vec<u32> {
            let tx = db.tx().unwrap();
            let mut cursor = tx.cursor_dup_read::<CachedChunksIndex>().unwrap();
            let mut walker = cursor.walk_dup(Some(commitment), None).unwrap();
            let mut out = Vec::new();
            while let Some((_, entry)) = walker.next().transpose().unwrap() {
                out.push(entry.index.0);
            }
            out
        }

        /// MDBX fails an internal assertion (`tree_rebalance: mc->tree->items > 0`) and aborts the
        /// process when a dupsort walk deletes through its cursor and the same table gets a write
        /// before the walk ends. Collect the changes and write them after the walk.
        #[test]
        #[ignore = "aborts the test process; kept as a reference for the MDBX behaviour"]
        fn put_during_delete_current_walk_aborts() {
            let (_dir, db) = open_cache_db();
            let commitment = DataCommitment(H256::random());
            let rows: Vec<_> = (0..200).map(|i| (i, YOUNG, false)).collect();
            seed(&db, commitment, IrysAddress::random(), &rows);

            let tx = db.tx_mut().unwrap();
            let mut cursor = tx.cursor_dup_write::<CachedChunksIndex>().unwrap();
            let mut walker = cursor.walk_dup(Some(commitment), None).unwrap();
            while let Some((_, mut entry)) = walker.next().transpose().unwrap() {
                walker.delete_current().unwrap();
                entry.meta.updated_at = UnixTimestamp::from_secs(OLD);
                tx.put::<CachedChunksIndex>(commitment, entry).unwrap();
            }
            drop(walker);
            tx.commit().unwrap();
            assert_eq!(
                remaining_offsets(&db, commitment),
                (0..200).collect::<Vec<u32>>()
            );
        }

        #[test]
        fn capacity_eviction_gates_and_interleaved_reclaim() -> eyre::Result<()> {
            // 1. Single-offset durability, ingress-hash, and age gates.
            let (_dir, provider) = open_provider()?;
            let addr = IrysAddress::random();
            let tx_offset = TxChunkOffset::from(0);
            let chunk = UnpackedChunk {
                data_root: DataRoot(H256::random()),
                data_size: 8,
                data_path: Base64::default(),
                bytes: Base64(vec![7_u8; 8]),
                tx_offset,
            };
            let geometry = Geometry::TESTING;
            let commitment = chunk.data_commitment(&geometry);
            provider.update_cache_eyre(|tx| {
                tx.put::<CachedDataRoots>(
                    commitment,
                    CachedDataRoot {
                        data_size: 8,
                        data_root: chunk.data_root,
                        ..Default::default()
                    },
                )?;
                cache_chunk(tx, &chunk, &geometry)?;
                Ok(())
            })?;
            let meta = provider
                .view_cache_eyre(|tx| cached_chunk_meta_by_offset(tx, commitment, tx_offset))?
                .expect("index meta");
            provider.update_cache_eyre(|tx| {
                tx.delete::<CachedChunksIndex>(commitment, None)?;
                tx.put::<CachedChunksIndex>(
                    commitment,
                    CachedChunkIndexEntry {
                        index: tx_offset,
                        meta: CachedChunkIndexMetadata {
                            updated_at: UnixTimestamp::from_secs(0),
                            ..meta
                        },
                    },
                )?;
                let durable = BTreeSet::from([tx_offset]);
                let empty = BTreeSet::new();
                let other = BTreeSet::from([TxChunkOffset::from(1)]);
                let reclaim = |dur: &BTreeSet<TxChunkOffset>, secs: u64| {
                    reclaim_cached_chunks_older_than(
                        tx,
                        commitment,
                        addr,
                        dur,
                        UnixTimestamp::from_secs(secs),
                    )
                };
                let del = |dur: &BTreeSet<TxChunkOffset>, secs: u64| {
                    delete_reclaimable_cached_chunks_older_than(
                        tx,
                        commitment,
                        addr,
                        dur,
                        UnixTimestamp::from_secs(secs),
                    )
                };

                // Durable without compact hash is not reclaimable.
                assert_eq!(
                    reclaim(&durable, 1)?,
                    ReclaimCounts {
                        no_ingress_hash: 1,
                        ..Default::default()
                    }
                );
                assert_eq!(del(&durable, 1)?, 0);

                // Validated hash without matching durable offset or age still retains the body.
                store_signer_chunk_root(tx, commitment, addr, tx_offset, H256::random())?;
                assert_eq!(del(&empty, 1)?, 0);
                assert_eq!(reclaim(&empty, 1)?, ReclaimCounts::default());
                assert_eq!(del(&other, 1)?, 0);
                assert_eq!(
                    reclaim(&durable, 0)?,
                    ReclaimCounts {
                        too_young: 1,
                        ..Default::default()
                    }
                );
                assert_eq!(del(&durable, 0)?, 0);

                // Durable + hash + older_than satisfied -> deletes body; leaf outlives body.
                assert_eq!(del(&durable, 1)?, 1);
                Ok(())
            })?;
            provider.view_cache_eyre(|tx| {
                assert!(cached_chunk_by_chunk_offset(tx, commitment, tx_offset)?.is_none());
                assert!(
                    cached_ingress_chunk_root(tx.inner(), commitment, addr, tx_offset)?.is_some()
                );
                Ok(())
            })?;

            // 2. Interleaved reclaim and unprotected delete on separate commitments.
            let (_dir2, db) = open_cache_db();
            let (c1, c2) = (
                DataCommitment(H256::random()),
                DataCommitment(H256::random()),
            );
            seed(
                &db,
                c1,
                addr,
                &[
                    (0, OLD, true),
                    (1, YOUNG, true),
                    (2, OLD, true),
                    (3, OLD, false),
                    (4, OLD, true),
                    (5, OLD, true),
                    (6, YOUNG, true),
                    (7, OLD, true),
                ],
            );
            seed(
                &db,
                c2,
                addr,
                &[
                    (0, OLD, false),
                    (1, YOUNG, false),
                    (2, OLD, false),
                    (3, OLD, false),
                    (4, OLD, false),
                    (5, YOUNG, false),
                    (6, OLD, false),
                    (7, OLD, false),
                ],
            );
            let durable: BTreeSet<_> = (0..7).map(offset).collect();
            let prune_set: BTreeSet<_> = [0, 1, 2, 4, 5, 6].into_iter().map(offset).collect();
            let tx = ScopedTxMut::<Cache>::new(db.tx_mut()?);
            let counts = reclaim_cached_chunks_older_than(
                &tx,
                c1,
                addr,
                &durable,
                UnixTimestamp::from_secs(OLDER_THAN),
            )?;
            let pruned = delete_unprotected_cached_chunks_older_than(
                &tx,
                c2,
                &prune_set,
                UnixTimestamp::from_secs(OLDER_THAN),
            )?;
            tx.commit()?;

            assert_eq!(
                counts,
                ReclaimCounts {
                    deleted: 4,
                    too_young: 2,
                    no_ingress_hash: 1,
                }
            );
            assert_eq!(remaining_offsets(&db, c1), vec![1, 3, 6, 7]);
            assert_eq!(pruned, 4);
            assert_eq!(remaining_offsets(&db, c2), vec![1, 3, 5, 7]);
            Ok(())
        }

        /// Enough dupsort values for the root's duplicates to spill out of a single page
        /// into a nested tree — covers both protected reclaim and unprotected deletion.
        #[rstest]
        #[case::reclaim(true)]
        #[case::delete_unprotected(false)]
        fn eviction_deletes_across_many_duplicates(#[case] protected: bool) -> eyre::Result<()> {
            const MANY: u32 = 5000;
            let (_dir, db) = open_cache_db();
            let commitment = DataCommitment(H256::random());
            let address = IrysAddress::random();
            let rows: Vec<_> = (0..MANY)
                .map(|i| (i, if i % 3 == 0 { YOUNG } else { OLD }, protected))
                .collect();
            seed(&db, commitment, address, &rows);
            let offsets: BTreeSet<_> = (0..MANY).map(offset).collect();
            let young: Vec<u32> = (0..MANY).filter(|i| i % 3 == 0).collect();
            let expected_deleted = u64::from(MANY) - young.len() as u64;

            let tx = ScopedTxMut::<Cache>::new(db.tx_mut()?);
            if protected {
                let counts = reclaim_cached_chunks_older_than(
                    &tx,
                    commitment,
                    address,
                    &offsets,
                    UnixTimestamp::from_secs(OLDER_THAN),
                )?;
                assert_eq!(
                    counts,
                    ReclaimCounts {
                        deleted: expected_deleted,
                        too_young: young.len() as u64,
                        no_ingress_hash: 0,
                    }
                );
            } else {
                let pruned = delete_unprotected_cached_chunks_older_than(
                    &tx,
                    commitment,
                    &offsets,
                    UnixTimestamp::from_secs(OLDER_THAN),
                )?;
                assert_eq!(pruned, expected_deleted);
            }
            tx.commit()?;
            assert_eq!(remaining_offsets(&db, commitment), young);
            Ok(())
        }
    }
}
