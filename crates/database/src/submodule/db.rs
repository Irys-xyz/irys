// MDBX-SUBMODULE-INDEX: delete this MDBX table API with MdbxSubmoduleStore. Move engine-agnostic helpers (placement extent, span overlap) out before deleting the file. The consensus database is a different MDBX environment and stays.
use std::collections::HashSet;
use std::path::Path;

use irys_types::{
    ChunkDataPath, ChunkPathHash, DataCommitment, DataRoot, H256, PartitionChunkOffset, TxPath,
    TxPathHash, data_tree::Geometry,
};
use reth_db::{
    DatabaseEnv,
    cursor::DbCursorRO as _,
    mdbx::DatabaseArguments,
    table::Table,
    transaction::{DbTx, DbTxMut},
};

use crate::{
    metadata::MetadataKey,
    open_or_create_db,
    submodule::tables::{DataRootInfo, DataRootInfosByDataRoot},
};

use super::migrate;
pub use super::migrate::{
    DetectedSubmoduleSchema, MigrationStats, SubmoduleMigrationOptions,
    require_submodule_index_copy,
};

use super::interval::{
    IntervalEdit, IntervalRow, clear_coverage, coalesce_inclusive_spans, combine_hashes,
    coverage_gaps, dropped_tx_hashes, plan_coverage,
};
use super::tables::{
    ChunkDataPathByOffset, ChunkPathHashes, ChunkPathHashesByOffset, DataRootInfos, Metadata,
    PendingBodyMigration, PendingBodyMigrationsByOffset, SubmoduleTables, TxLeafBinding,
    TxLeafBindingByTxPathHash, TxPathByTxPathHash, TxPathInterval, TxPathIntervalByStart,
};

/// Creates or opens a *submodule* MDBX database with the given [`DatabaseArguments`].
///
/// The caller supplies fully-built args (sync mode, geometry, etc.) — typically
/// via [`crate::submodule_db_args`] — so DB tuning lives in one place instead of
/// being threaded through as individual parameters.
///
/// A schema v1 directory is migrated before this returns. The schema row is
/// written only when that migration has committed.
pub fn create_or_open_submodule_db<P: AsRef<Path>>(
    path: P,
    args: DatabaseArguments,
) -> eyre::Result<DatabaseEnv> {
    let (env, _) = open_submodule_index(path, args, SubmoduleMigrationOptions::default())?;
    Ok(env)
}

/// Opens the submodule index and returns what the schema check did.
///
/// [`SubmoduleMigrationOptions::fail_after_commits`] stops a migration after
/// that many committed transactions. Production passes
/// [`SubmoduleMigrationOptions::default`].
///
/// A v1 migration is opened with `MDBX_EXCLUSIVE` and that env is dropped
/// before this returns. The returned env uses `args` unchanged, so a current
/// index stays cooperative and another process can read it. A second migration
/// of the same directory gets `MDBX_BUSY` for the whole run.
// MDBX-SUBMODULE-INDEX: delete this open with the MDBX engine. It migrates a schema v1 directory in place before it returns.
pub fn open_submodule_index<P: AsRef<Path>>(
    path: P,
    args: DatabaseArguments,
    options: SubmoduleMigrationOptions,
) -> eyre::Result<(DatabaseEnv, MigrationStats)> {
    let path = path.as_ref();
    let env = open_or_create_db(path, SubmoduleTables::ALL, args.clone())?;
    if !migrate::migration_required(&env)? {
        let stats = migrate::ensure_mdbx_schema(&env, path, &options)?;
        return Ok((env, stats));
    }
    drop(env);
    let exclusive = open_or_create_db(
        path,
        SubmoduleTables::ALL,
        args.clone().with_exclusive(Some(true)),
    )?;
    let stats = migrate::ensure_mdbx_schema(&exclusive, path, &options)?;
    drop(exclusive);
    let env = open_or_create_db(path, SubmoduleTables::ALL, args)?;
    Ok((env, stats))
}

/// First `DataRootInfosByDataRoot` row: data root, data size, stored commitment.
///
/// One row. An empty info list is not a placement.
pub fn first_placement_identity<T: DbTx>(
    tx: &T,
) -> eyre::Result<Option<(DataRoot, u64, DataCommitment)>> {
    let mut cursor = tx.cursor_read::<DataRootInfosByDataRoot>()?;
    let Some((commitment, infos)) = cursor.first()? else {
        return Ok(None);
    };
    let Some(info) = infos.0.first() else {
        return Ok(None);
    };
    Ok(Some((info.data_root, info.data_size, commitment)))
}

/// Full data path stored at `offset`.
pub fn get_data_path_by_offset<T: DbTx>(
    tx: &T,
    offset: PartitionChunkOffset,
) -> eyre::Result<Option<ChunkDataPath>> {
    Ok(tx.get::<ChunkDataPathByOffset>(offset)?)
}

/// gets the full tx path for the chunk with the provided offset
pub fn get_tx_path_by_offset<T: DbTx>(
    tx: &T,
    offset: PartitionChunkOffset,
) -> eyre::Result<Option<TxPath>> {
    let Some(tx_path_hash) = tx_hash_at(tx, offset)? else {
        return Ok(None);
    };
    get_full_tx_path(tx, tx_path_hash)
}

pub fn get_path_hashes_by_offset<T: DbTx>(
    tx: &T,
    offset: PartitionChunkOffset,
) -> eyre::Result<Option<ChunkPathHashes>> {
    let stored = tx.get::<ChunkPathHashesByOffset>(offset)?;
    let tx_path_hash = tx_hash_at(tx, offset)?;
    // Schema v1 could leave a key whose hashes are both empty. v2 deletes that
    // key instead. The row has no interval, so keep the stored answer.
    if tx_path_hash.is_none()
        && stored
            .as_ref()
            .is_some_and(|hashes| hashes.data_path_hash.is_none() && hashes.tx_path_hash.is_none())
    {
        return Ok(stored);
    }
    Ok(combine_hashes(stored, tx_path_hash))
}

/// Data-path rows in `[start, end]`, in offset order, with the covering tx hash.
///
/// An offset with no data-path hash is absent. Tx coverage without a data path
/// is not a row here. Point reads still see that coverage.
pub fn path_hashes_in_inclusive_range<T: DbTx>(
    tx: &T,
    start: PartitionChunkOffset,
    end: PartitionChunkOffset,
) -> eyre::Result<Vec<(PartitionChunkOffset, ChunkPathHashes)>> {
    if start > end {
        return Ok(Vec::new());
    }
    let intervals = intervals_touching(tx, start, end)?;
    let mut cursor = tx.cursor_read::<ChunkPathHashesByOffset>()?;
    let mut rows = Vec::new();
    let mut index = 0;
    for row in cursor.walk_range(start..=end)? {
        let (offset, hashes) = row?;
        let Some(data_path_hash) = hashes.data_path_hash else {
            continue;
        };
        while index < intervals.len() && intervals[index].end < offset {
            index += 1;
        }
        let tx_path_hash = intervals.get(index).and_then(|interval| {
            (interval.start <= offset && interval.end >= offset).then_some(interval.tx_path_hash)
        });
        rows.push((
            offset,
            ChunkPathHashes {
                data_path_hash: Some(data_path_hash),
                tx_path_hash,
            },
        ));
    }
    Ok(rows)
}

/// First offset in half-open `[start, end)` with no tx-path interval.
///
/// A covered offset with no data-path row is indexed. Heal uses this coverage,
/// not the presence of a per-chunk key.
pub fn first_missing_path_hash_offset_in_tx<T: DbTx>(
    tx: &T,
    start: PartitionChunkOffset,
    end: PartitionChunkOffset,
) -> eyre::Result<Option<PartitionChunkOffset>> {
    Ok(missing_path_hash_ranges_in_tx(tx, start, end)?
        .into_iter()
        .next()
        .map(|(gap_start, _)| gap_start))
}

/// Half-open spans inside `[start, end)` that no tx-path interval covers.
///
/// Index heal re-migrates blocks that overlap these spans.
pub fn missing_path_hash_ranges_in_tx<T: DbTx>(
    tx: &T,
    start: PartitionChunkOffset,
    end: PartitionChunkOffset,
) -> eyre::Result<Vec<(PartitionChunkOffset, PartitionChunkOffset)>> {
    if start >= end {
        return Ok(Vec::new());
    }
    let intervals = intervals_touching(tx, start, PartitionChunkOffset(end.0 - 1))?;
    Ok(coverage_gaps(start, end, &intervals))
}

pub fn add_full_data_path<T: DbTxMut>(
    tx: &T,
    offset: PartitionChunkOffset,
    data_path: ChunkDataPath,
) -> eyre::Result<()> {
    tx.put::<ChunkDataPathByOffset>(offset, data_path)?;
    Ok(())
}

pub fn get_full_tx_path<T: DbTx>(tx: &T, path_hash: TxPathHash) -> eyre::Result<Option<TxPath>> {
    Ok(tx.get::<TxPathByTxPathHash>(path_hash)?)
}

pub fn add_full_tx_path<T: DbTxMut>(
    tx: &T,
    path_hash: TxPathHash,
    tx_path: TxPath,
) -> eyre::Result<()> {
    tx.put::<TxPathByTxPathHash>(path_hash, tx_path)?;
    Ok(())
}

/// Get the data identity and noted-tree claims for a tx_path hash.
pub fn get_tx_leaf_binding<T: DbTx>(
    tx: &T,
    path_hash: TxPathHash,
) -> eyre::Result<Option<TxLeafBinding>> {
    Ok(tx.get::<TxLeafBindingByTxPathHash>(path_hash)?)
}

/// Store the data identity and noted-tree claims for a tx_path hash.
pub fn add_tx_leaf_binding<T: DbTxMut>(
    tx: &T,
    path_hash: TxPathHash,
    binding: &TxLeafBinding,
    _geometry: &Geometry,
) -> eyre::Result<()> {
    tx.put::<TxLeafBindingByTxPathHash>(path_hash, binding.clone())?;
    Ok(())
}

pub fn add_data_path_hash_to_offset_index<T: DbTxMut + DbTx>(
    tx: &T,
    offset: PartitionChunkOffset,
    path_hash: Option<ChunkPathHash>,
) -> eyre::Result<()> {
    put_data_path_hash(tx, offset, path_hash)
}

pub fn add_tx_path_hash_to_offset_index<T: DbTxMut + DbTx>(
    tx: &T,
    offset: PartitionChunkOffset,
    path_hash: Option<TxPathHash>,
) -> eyre::Result<()> {
    assign_tx_interval(tx, offset, offset, path_hash)
}

/// Record one tx-path interval for the inclusive range `[start, end]`.
///
/// Only the same data commitment may overlap live coverage.
/// `None` removes coverage.
/// Data-path hashes already stored on those offsets stay.
pub fn add_tx_path_hash_to_offset_range<T: DbTxMut + DbTx>(
    tx: &T,
    start: PartitionChunkOffset,
    end: PartitionChunkOffset,
    path_hash: Option<TxPathHash>,
) -> eyre::Result<()> {
    assign_tx_interval(tx, start, end, path_hash)
}

/// Store each chunk's data path under its offset, and the hash on the offset row.
///
/// `updates` may arrive in any offset order. The tx-path interval is unchanged.
/// MDBX always stores every update. The returned list is empty. RocksDB v1
/// reports offsets it skipped from its own writer.
pub fn write_data_path_updates<T: DbTxMut + DbTx>(
    tx: &T,
    mut updates: Vec<(PartitionChunkOffset, ChunkPathHash, ChunkDataPath)>,
) -> eyre::Result<Vec<PartitionChunkOffset>> {
    updates.sort_by_key(|(offset, _, _)| *offset);
    for (offset, path_hash, data_path) in updates {
        add_full_data_path(tx, offset, data_path)?;
        put_data_path_hash(tx, offset, Some(path_hash))?;
    }
    Ok(Vec::new())
}

pub fn set_path_hashes_by_offset<T: DbTxMut + DbTx>(
    tx: &T,
    offset: PartitionChunkOffset,
    path_hashes: ChunkPathHashes,
) -> eyre::Result<()> {
    put_data_path_hash(tx, offset, path_hashes.data_path_hash)?;
    assign_tx_interval(tx, offset, offset, path_hashes.tx_path_hash)
}

/// Remove this offset's data-path hash, data-path bytes, and tx coverage.
pub fn del_path_hashes_by_offset<T: DbTxMut + DbTx>(
    tx: &T,
    offset: PartitionChunkOffset,
) -> eyre::Result<()> {
    clear_paths_in_inclusive_range(tx, offset, offset)
}

/// Drop tx coverage and per-chunk path rows in the inclusive range.
pub fn clear_paths_in_inclusive_range<T: DbTxMut + DbTx>(
    tx: &T,
    start: PartitionChunkOffset,
    end: PartitionChunkOffset,
) -> eyre::Result<()> {
    if start > end {
        return Ok(());
    }
    assign_tx_interval(tx, start, end, None)?;
    let _ = delete_offset_rows::<ChunkPathHashesByOffset, T>(tx, start, end)?;
    let _ = delete_offset_rows::<ChunkDataPathByOffset, T>(tx, start, end)?;
    Ok(())
}

/// `true` when a presence row's key lies in any inclusive span.
///
/// One cursor per presence family. It seeks to the next span and does not
/// walk keys that sit in the gaps. A new cursor per span would reopen the
/// table once per fragment.
pub(super) fn presence_in_ranges<T: DbTx>(
    tx: &T,
    ranges: &[(PartitionChunkOffset, PartitionChunkOffset)],
) -> eyre::Result<bool> {
    let spans = coalesce_inclusive_spans(ranges);
    if spans.is_empty() {
        return Ok(false);
    }
    if offset_key_in_spans::<ChunkPathHashesByOffset, T>(tx, &spans)? {
        return Ok(true);
    }
    offset_key_in_spans::<ChunkDataPathByOffset, T>(tx, &spans)
}

/// Delete presence rows in each inclusive span. Returns `(path-hash rows, data-path rows)`.
///
/// One cursor per family collects the keys, then the deletes run. A cursor
/// and a delete cannot share the table.
pub(super) fn delete_presence_in_ranges<T: DbTxMut + DbTx>(
    tx: &T,
    ranges: &[(PartitionChunkOffset, PartitionChunkOffset)],
) -> eyre::Result<(u64, u64)> {
    let spans = coalesce_inclusive_spans(ranges);
    if spans.is_empty() {
        return Ok((0, 0));
    }
    let path_hash_rows = u64::try_from(delete_offset_rows_in_spans::<ChunkPathHashesByOffset, T>(
        tx, &spans,
    )?)
    .unwrap_or(u64::MAX);
    let data_path_rows = u64::try_from(delete_offset_rows_in_spans::<ChunkDataPathByOffset, T>(
        tx, &spans,
    )?)
    .unwrap_or(u64::MAX);
    Ok((path_hash_rows, data_path_rows))
}

/// `true` when any key of `OffsetTable` lies in a coalesced span.
///
/// `spans` must be sorted and disjoint. The cursor seeks across a gap.
fn offset_key_in_spans<OffsetTable, T>(
    tx: &T,
    spans: &[(PartitionChunkOffset, PartitionChunkOffset)],
) -> eyre::Result<bool>
where
    OffsetTable: Table<Key = PartitionChunkOffset>,
    T: DbTx,
{
    if spans.is_empty() {
        return Ok(false);
    }
    let mut cursor = tx.cursor_read::<OffsetTable>()?;
    let mut span_index = 0_usize;
    let mut current = cursor.seek(spans[0].0)?;
    while let Some((offset, _)) = current {
        while span_index < spans.len() && offset > spans[span_index].1 {
            span_index += 1;
        }
        if span_index >= spans.len() {
            return Ok(false);
        }
        if offset < spans[span_index].0 {
            current = cursor.seek(spans[span_index].0)?;
            continue;
        }
        return Ok(true);
    }
    Ok(false)
}

/// get DataRootInfos for the `data_commitment`
pub fn get_data_root_infos_for_commitment<T: DbTx>(
    tx: &T,
    data_commitment: DataCommitment,
) -> eyre::Result<Option<DataRootInfos>> {
    Ok(tx.get::<DataRootInfosByDataRoot>(data_commitment)?)
}

/// set (overwrite) the DataRootInfos for the `data_commitment`
///
/// An empty list deletes the row. A missing row is an empty list.
pub fn set_data_root_infos_for_commitment<T: DbTxMut>(
    tx: &T,
    data_commitment: DataCommitment,
    infos: DataRootInfos,
) -> eyre::Result<()> {
    if infos.0.is_empty() {
        tx.delete::<DataRootInfosByDataRoot>(data_commitment, None)?;
        return Ok(());
    }
    Ok(tx.put::<DataRootInfosByDataRoot>(data_commitment, infos)?)
}

/// Track the start_offset and data_size metadata for the `data_commitment`
pub fn add_data_root_info<T: DbTxMut + DbTx>(
    tx: &T,
    data_commitment: DataCommitment,
    info: &DataRootInfo,
) -> eyre::Result<()> {
    let mut data_root_infos =
        get_data_root_infos_for_commitment(tx, data_commitment)?.unwrap_or_default();
    if !data_root_infos.0.contains(info) {
        data_root_infos.0.push(info.clone());
    }
    set_data_root_infos_for_commitment(tx, data_commitment, data_root_infos)?;
    Ok(())
}

/// Record that `data_commitment`'s placement whose clipped range starts at `offset`
/// still owes this submodule its chunk bodies.
///
/// Must run inside the same txn as the index writes for that tx (see
/// `StorageModule::index_transaction_data`) so a row can never exist without
/// its index, nor an index without its row.
pub fn add_pending_body_migration<T: DbTxMut>(
    tx: &T,
    offset: PartitionChunkOffset,
    job: &PendingBodyMigration,
) -> eyre::Result<()> {
    tx.put::<PendingBodyMigrationsByOffset>(offset, job.clone())?;
    Ok(())
}

pub fn get_pending_body_migration<T: DbTx>(
    tx: &T,
    offset: PartitionChunkOffset,
) -> eyre::Result<Option<PendingBodyMigration>> {
    Ok(tx.get::<PendingBodyMigrationsByOffset>(offset)?)
}

/// Remove a resolved (every offset durable) or retired (unsourceable) job.
/// Returns whether a row existed at `offset`.
pub fn del_pending_body_migration<T: DbTxMut>(
    tx: &T,
    offset: PartitionChunkOffset,
) -> eyre::Result<bool> {
    Ok(tx.delete::<PendingBodyMigrationsByOffset>(offset, None)?)
}

/// Outstanding body-migration jobs at or after `start` (all of them for
/// `None`), in ascending offset order — the order the body worker drains them so
/// disk access stays sequential.
///
/// `limit` stops the cursor after that many rows. `None` reads the rest.
/// The body worker pages with a limit so a pass that still has write budget
/// does not load every job.
pub fn pending_body_migrations_from<T: DbTx>(
    tx: &T,
    start: Option<PartitionChunkOffset>,
    limit: Option<usize>,
) -> eyre::Result<Vec<(PartitionChunkOffset, PendingBodyMigration)>> {
    let mut cursor = tx.cursor_read::<PendingBodyMigrationsByOffset>()?;
    let walker = cursor.walk(start)?;
    let rows = match limit {
        Some(limit) => walker.take(limit).collect::<Result<Vec<_>, _>>()?,
        None => walker.collect::<Result<Vec<_>, _>>()?,
    };
    Ok(rows)
}

/// Delete every job whose key (clipped tx start) lies in `[start, end]`. Used
/// by network-partition recovery when those offsets are unassigned: the bodies
/// they owed belong to txs that are no longer canonical. Returns the number of
/// rows removed.
///
/// The key is the offset. `walk_range` stops at `end`. MDBX yields the value
/// with the key. The value is not used to find the row.
pub fn del_pending_body_migrations_in_range<T: DbTxMut + DbTx>(
    tx: &T,
    start: PartitionChunkOffset,
    end: PartitionChunkOffset,
) -> eyre::Result<usize> {
    del_pending_body_migrations_in_ranges(tx, &[(start, end)])
}

/// Delete jobs whose keys lie in any span. Touching spans are one range.
///
/// One cursor seeks from span to span. Recovery should call this once with
/// the whole list. A loop of [`del_pending_body_migrations_in_range`] opens
/// a cursor per fragment.
pub fn del_pending_body_migrations_in_ranges<T: DbTxMut + DbTx>(
    tx: &T,
    ranges: &[(PartitionChunkOffset, PartitionChunkOffset)],
) -> eyre::Result<usize> {
    let spans = coalesce_inclusive_spans(ranges);
    let orphaned = collect_keys_in_spans::<PendingBodyMigrationsByOffset, T>(tx, &spans)?;
    for offset in &orphaned {
        tx.delete::<PendingBodyMigrationsByOffset>(*offset, None)?;
    }
    Ok(orphaned.len())
}

pub(super) fn has_pending_in_inclusive_range<T: DbTx>(
    tx: &T,
    start: PartitionChunkOffset,
    end: PartitionChunkOffset,
) -> eyre::Result<bool> {
    has_pending_in_ranges(tx, &[(start, end)])
}

/// `true` when a pending-job key lies in any span. One cursor for the list.
pub fn has_pending_in_ranges<T: DbTx>(
    tx: &T,
    ranges: &[(PartitionChunkOffset, PartitionChunkOffset)],
) -> eyre::Result<bool> {
    let spans = coalesce_inclusive_spans(ranges);
    offset_key_in_spans::<PendingBodyMigrationsByOffset, T>(tx, &spans)
}

pub(super) fn tx_interval_overlaps<T: DbTx>(
    tx: &T,
    start: PartitionChunkOffset,
    end: PartitionChunkOffset,
) -> eyre::Result<bool> {
    tx_intervals_overlap_ranges(tx, &[(start, end)])
}

/// `true` when any interval overlaps any span.
///
/// One cursor. A span whose floor row ends before the span seeks to the span
/// start instead of walking every interval in the gap.
pub fn tx_intervals_overlap_ranges<T: DbTx>(
    tx: &T,
    ranges: &[(PartitionChunkOffset, PartitionChunkOffset)],
) -> eyre::Result<bool> {
    let spans = coalesce_inclusive_spans(ranges);
    if spans.is_empty() {
        return Ok(false);
    }
    let mut cursor = tx.cursor_read::<TxPathIntervalByStart>()?;
    for (start, end) in spans {
        let landed = cursor.seek(start)?;
        // `seek` is the first key `>= start`. `None` means every key is lower,
        // so the last row is the floor. The same miss is `cursor.last()` in
        // `intervals_touching_spans`.
        let floor = match landed {
            Some((key, _)) if key > start => match cursor.prev()? {
                Some(previous) => Some(previous),
                None => cursor.seek(start)?,
            },
            None => cursor.last()?,
            Some(pair) => Some(pair),
        };
        let Some((key, value)) = floor else {
            continue;
        };
        if key <= end && value.end >= start {
            return Ok(true);
        }
        if key < start
            && let Some((next_key, _)) = cursor.seek(start)?
            && next_key <= end
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Every data-commitment row.
///
/// The key is a hash. It has no offset order. The value lists placements, so
/// a span check has to read it.
pub fn list_data_root_infos<T: DbTx>(tx: &T) -> eyre::Result<Vec<(DataCommitment, DataRootInfos)>> {
    let mut cursor = tx.cursor_read::<DataRootInfosByDataRoot>()?;
    Ok(cursor.walk(None)?.collect::<Result<Vec<_>, _>>()?)
}

/// Inclusive extent `[start_offset, start_offset + ceil(data_size / chunk_size) - 1]`.
///
/// `chunk_size` must be non-zero. The chunk count must fit in `i32`.
pub(super) fn placement_extent(info: &DataRootInfo, chunk_size: u64) -> eyre::Result<(i32, i32)> {
    let extent_start = info.start_offset.0;
    let extent_chunks = i32::try_from(info.data_size.div_ceil(chunk_size))
        .map_err(|_| eyre::eyre!("chunk count does not fit in i32"))?;
    let extent_end = extent_start
        .checked_add(extent_chunks)
        .ok_or_else(|| eyre::eyre!("placement extent does not fit in i32"))?
        .saturating_sub(1);
    Ok((extent_start, extent_end))
}

/// `true` when the placement extent overlaps the inclusive span.
///
/// Extent is `[start_offset, start_offset + ceil(data_size / chunk_size) - 1]`.
/// A zero `chunk_size` overlaps, so the placement is not kept. The chunk
/// count and both span offsets must fit in `i32`.
pub fn placement_overlaps_inclusive_span(
    info: &DataRootInfo,
    start: PartitionChunkOffset,
    end: PartitionChunkOffset,
    chunk_size: u64,
) -> eyre::Result<bool> {
    if chunk_size == 0 {
        return Ok(true);
    }
    let (extent_start, extent_end) = placement_extent(info, chunk_size)?;
    let span_start = i32::try_from(start.0)
        .map_err(|_| eyre::eyre!("partition offset {} does not fit in i32", start.0))?;
    let span_end = i32::try_from(end.0)
        .map_err(|_| eyre::eyre!("partition offset {} does not fit in i32", end.0))?;
    Ok(!(extent_end < span_start || extent_start > span_end))
}

/// `true` when `info` overlaps one coalesced span.
///
/// `spans` is sorted and disjoint. The rightmost span that starts at or
/// before the extent end is the only candidate: an earlier span ends before
/// that one starts, so a miss there is a miss for the rest.
pub(super) fn info_overlaps_coalesced_spans(
    info: &DataRootInfo,
    spans: &[(PartitionChunkOffset, PartitionChunkOffset)],
    chunk_size: u64,
) -> eyre::Result<bool> {
    if chunk_size == 0 {
        return Ok(true);
    }
    if spans.is_empty() {
        return Ok(false);
    }
    let (_, extent_end) = placement_extent(info, chunk_size)?;
    if extent_end < 0 {
        return Ok(false);
    }
    let extent_end_u = extent_end as u32;
    let idx = spans.partition_point(|(start, _)| start.0 <= extent_end_u);
    let Some(index) = idx.checked_sub(1) else {
        return Ok(false);
    };
    placement_overlaps_inclusive_span(info, spans[index].0, spans[index].1, chunk_size)
}

/// Every span offset must fit in `i32`, matching [`placement_overlaps_inclusive_span`].
pub(super) fn ensure_span_offsets_fit_i32(
    spans: &[(PartitionChunkOffset, PartitionChunkOffset)],
) -> eyre::Result<()> {
    for (start, end) in spans {
        i32::try_from(start.0)
            .map_err(|_| eyre::eyre!("partition offset {} does not fit in i32", start.0))?;
        i32::try_from(end.0)
            .map_err(|_| eyre::eyre!("partition offset {} does not fit in i32", end.0))?;
    }
    Ok(())
}

/// Durable row written before a reset clears the index.
pub fn put_reset_marker<T: DbTxMut>(tx: &T) -> eyre::Result<()> {
    tx.put::<Metadata>(MetadataKey::SubmoduleResetInProgress, vec![1_u8])?;
    Ok(())
}

pub fn delete_reset_marker<T: DbTxMut>(tx: &T) -> eyre::Result<()> {
    tx.delete::<Metadata>(MetadataKey::SubmoduleResetInProgress, None)?;
    Ok(())
}

pub(super) fn read_schema_bytes<T: DbTx>(tx: &T) -> eyre::Result<Option<Vec<u8>>> {
    Ok(tx.get::<Metadata>(MetadataKey::DBSchemaVersion)?)
}

pub(super) fn write_schema_bytes<T: DbTxMut>(tx: &T, bytes: &[u8]) -> eyre::Result<()> {
    tx.put::<Metadata>(MetadataKey::DBSchemaVersion, bytes.to_vec())?;
    Ok(())
}

/// `true` when the reset row is present.
///
/// A value that will not decode still counts. Open then finishes the reset.
pub fn read_reset_marker<T: DbTx>(tx: &T) -> eyre::Result<bool> {
    match tx.get::<Metadata>(MetadataKey::SubmoduleResetInProgress) {
        Ok(value) => Ok(value.is_some()),
        Err(reth_db::DatabaseError::Decode) => Ok(true),
        Err(err) => Err(eyre::eyre!("read reset marker: {err}")),
    }
}

pub fn clear_submodule_database<T: DbTxMut>(tx: &T) -> eyre::Result<()> {
    tx.clear::<ChunkPathHashesByOffset>()?;
    tx.clear::<ChunkDataPathByOffset>()?;
    tx.clear::<TxPathIntervalByStart>()?;
    tx.clear::<TxPathByTxPathHash>()?;
    tx.clear::<DataRootInfosByDataRoot>()?;
    tx.clear::<TxLeafBindingByTxPathHash>()?;
    tx.clear::<PendingBodyMigrationsByOffset>()?;
    Ok(())
}

fn put_data_path_hash<T: DbTxMut>(
    tx: &T,
    offset: PartitionChunkOffset,
    path_hash: Option<ChunkPathHash>,
) -> eyre::Result<()> {
    match path_hash {
        Some(data_path_hash) => {
            tx.put::<ChunkPathHashesByOffset>(
                offset,
                ChunkPathHashes {
                    data_path_hash: Some(data_path_hash),
                    tx_path_hash: None,
                },
            )?;
        }
        None => {
            tx.delete::<ChunkPathHashesByOffset>(offset, None)?;
        }
    }
    Ok(())
}

fn tx_hash_at<T: DbTx>(tx: &T, offset: PartitionChunkOffset) -> eyre::Result<Option<H256>> {
    Ok(tx_interval_at(tx, offset)?.map(|row| row.tx_path_hash))
}

/// Interval that covers `offset`, if one does.
pub(super) fn tx_interval_at<T: DbTx>(
    tx: &T,
    offset: PartitionChunkOffset,
) -> eyre::Result<Option<IntervalRow>> {
    let Some(row) = floor_interval(tx, offset)? else {
        return Ok(None);
    };
    Ok((row.start <= offset && row.end >= offset).then_some(row))
}

/// Intervals that overlap the inclusive span. A neighbor that only touches
/// `start - 1` or `end + 1` is not included.
pub(super) fn tx_intervals_in_range<T: DbTx>(
    tx: &T,
    start: PartitionChunkOffset,
    end: PartitionChunkOffset,
) -> eyre::Result<Vec<IntervalRow>> {
    if start > end {
        return Ok(Vec::new());
    }
    let rows = intervals_touching(tx, start, end)?;
    Ok(rows
        .into_iter()
        .filter(|row| row.start <= end && row.end >= start)
        .collect())
}

fn floor_interval<T: DbTx>(
    tx: &T,
    offset: PartitionChunkOffset,
) -> eyre::Result<Option<IntervalRow>> {
    let mut cursor = tx.cursor_read::<TxPathIntervalByStart>()?;
    let positioned = match cursor.seek(offset)? {
        Some((key, _)) if key > offset => cursor.prev()?,
        Some(pair) => Some(pair),
        None => cursor.last()?,
    };
    Ok(positioned.map(|(start, value)| IntervalRow {
        start,
        end: value.end,
        tx_path_hash: value.tx_path_hash,
    }))
}

/// Rows that overlap a span or touch it on either side.
///
/// The floor row can start far below the span. The cursor seeks to that floor
/// and then to the next span. It does not `next` across the gap.
fn intervals_touching_spans<T: DbTx>(
    tx: &T,
    spans: &[(PartitionChunkOffset, PartitionChunkOffset)],
) -> eyre::Result<Vec<IntervalRow>> {
    if spans.is_empty() {
        return Ok(Vec::new());
    }
    let mut cursor = tx.cursor_read::<TxPathIntervalByStart>()?;
    let mut rows = Vec::new();
    for &(start, end) in spans {
        let right_limit = end.0.saturating_add(1);
        let mut current = match cursor.seek(start)? {
            Some((key, _)) if key > start => cursor.prev()?,
            Some(pair) => Some(pair),
            None => cursor.last()?,
        };
        if current.is_none() {
            current = cursor.seek(start)?;
        }
        while let Some((key, value)) = current {
            if key.0 > right_limit {
                break;
            }
            if value.end.0.saturating_add(1) < start.0 && key < start {
                current = cursor.seek(start)?;
                continue;
            }
            let touches = key.0 <= right_limit && value.end.0.saturating_add(1) >= start.0;
            if touches && rows.last().is_none_or(|row: &IntervalRow| row.start != key) {
                rows.push(IntervalRow {
                    start: key,
                    end: value.end,
                    tx_path_hash: value.tx_path_hash,
                });
            }
            if key.0 >= right_limit {
                break;
            }
            current = cursor.next()?;
        }
    }
    Ok(rows)
}

fn intervals_touching<T: DbTx>(
    tx: &T,
    start: PartitionChunkOffset,
    end: PartitionChunkOffset,
) -> eyre::Result<Vec<IntervalRow>> {
    let mut cursor = tx.cursor_read::<TxPathIntervalByStart>()?;
    // `seek` lands on the first start >= the edit. That row's left neighbor
    // is one key lower, including when the hit is exact.
    let mut current = match cursor.seek(start)? {
        Some(_) => match cursor.prev()? {
            Some(previous) => Some(previous),
            None => cursor.seek(start)?,
        },
        None => cursor.last()?,
    };
    let left_limit = start.0.saturating_sub(1);
    let right_limit = end.0.saturating_add(1);
    let mut rows = Vec::new();
    while let Some((key, value)) = current {
        if value.end.0 < left_limit && key < start {
            current = cursor.next()?;
            continue;
        }
        if key.0 > right_limit {
            break;
        }
        rows.push(IntervalRow {
            start: key,
            end: value.end,
            tx_path_hash: value.tx_path_hash,
        });
        if key.0 >= right_limit {
            break;
        }
        current = cursor.next()?;
    }
    Ok(rows)
}

fn assign_tx_interval<T: DbTxMut + DbTx>(
    tx: &T,
    start: PartitionChunkOffset,
    end: PartitionChunkOffset,
    tx_path_hash: Option<H256>,
) -> eyre::Result<()> {
    if start > end {
        return Ok(());
    }
    let existing = intervals_touching(tx, start, end)?;
    if let Some(hash) = tx_path_hash {
        for row in &existing {
            if row.start > end || row.end < start || row.tx_path_hash == hash {
                continue;
            }
            let incoming = get_tx_leaf_binding(tx, hash)?
                .ok_or_else(|| eyre::eyre!("incoming interval has no data-root binding"))?;
            let existing = get_tx_leaf_binding(tx, row.tx_path_hash)?
                .ok_or_else(|| eyre::eyre!("live interval has no data-root binding"))?;
            if incoming.data_root != existing.data_root || incoming.data_size != existing.data_size
            {
                tracing::error!(
                    %start,
                    %end,
                    incoming_root = %incoming.data_root,
                    incoming_size = incoming.data_size,
                    existing_root = %existing.data_root,
                    existing_size = existing.data_size,
                    "refusing placement over different data"
                );
                eyre::bail!(
                    "placement [{start}, {end}] overlaps live data with another root or size"
                );
            }
        }
    }
    let edit = plan_coverage(&existing, start, end, tx_path_hash);
    for key in &edit.delete {
        tx.delete::<TxPathIntervalByStart>(*key, None)?;
    }
    for row in &edit.put {
        tx.put::<TxPathIntervalByStart>(
            row.start,
            TxPathInterval {
                end: row.end,
                tx_path_hash: row.tx_path_hash,
            },
        )?;
    }
    drop_unreferenced_tx_paths(tx, &existing, &edit)
}

/// Delete a tx path and its leaf binding when no interval names that hash.
///
/// The candidate set is the hashes that left the edit window. An empty set
/// skips the scan. A hash that another interval still names stays.
fn drop_unreferenced_tx_paths<T: DbTxMut + DbTx>(
    tx: &T,
    existing: &[IntervalRow],
    edit: &IntervalEdit,
) -> eyre::Result<()> {
    let mut dropped: HashSet<H256> = dropped_tx_hashes(existing, edit).into_iter().collect();
    if dropped.is_empty() {
        return Ok(());
    }
    let mut cursor = tx.cursor_read::<TxPathIntervalByStart>()?;
    for row in cursor.walk(None)? {
        let (_, interval) = row?;
        dropped.remove(&interval.tx_path_hash);
        if dropped.is_empty() {
            return Ok(());
        }
    }
    for hash in dropped {
        tx.delete::<TxPathByTxPathHash>(hash, None)?;
        tx.delete::<TxLeafBindingByTxPathHash>(hash, None)?;
    }
    Ok(())
}

/// Clear tx-path coverage for every span, then drop unreferenced paths once.
///
/// One cursor loads the rows that touch the spans. A per-span assign would
/// open that cursor again for each fragment and scan the path table each time.
pub(super) fn clear_tx_intervals_in_ranges<T: DbTxMut + DbTx>(
    tx: &T,
    ranges: &[(PartitionChunkOffset, PartitionChunkOffset)],
) -> eyre::Result<()> {
    let spans = coalesce_inclusive_spans(ranges);
    if spans.is_empty() {
        return Ok(());
    }
    let existing = intervals_touching_spans(tx, &spans)?;
    let edit = clear_coverage(&existing, &spans);
    for key in &edit.delete {
        tx.delete::<TxPathIntervalByStart>(*key, None)?;
    }
    for row in &edit.put {
        tx.put::<TxPathIntervalByStart>(
            row.start,
            TxPathInterval {
                end: row.end,
                tx_path_hash: row.tx_path_hash,
            },
        )?;
    }
    drop_unreferenced_tx_paths(tx, &existing, &edit)
}

fn collect_keys_in_spans<OffsetTable, T>(
    tx: &T,
    spans: &[(PartitionChunkOffset, PartitionChunkOffset)],
) -> eyre::Result<Vec<PartitionChunkOffset>>
where
    OffsetTable: Table<Key = PartitionChunkOffset>,
    T: DbTx,
{
    if spans.is_empty() {
        return Ok(Vec::new());
    }
    let mut cursor = tx.cursor_read::<OffsetTable>()?;
    let mut keys = Vec::new();
    let mut span_index = 0_usize;
    let mut current = cursor.seek(spans[0].0)?;
    while let Some((offset, _)) = current {
        while span_index < spans.len() && offset > spans[span_index].1 {
            span_index += 1;
        }
        if span_index >= spans.len() {
            break;
        }
        if offset < spans[span_index].0 {
            current = cursor.seek(spans[span_index].0)?;
            continue;
        }
        keys.push(offset);
        current = cursor.next()?;
    }
    Ok(keys)
}

fn delete_offset_rows_in_spans<OffsetTable, T>(
    tx: &T,
    spans: &[(PartitionChunkOffset, PartitionChunkOffset)],
) -> eyre::Result<usize>
where
    OffsetTable: Table<Key = PartitionChunkOffset>,
    T: DbTxMut + DbTx,
{
    let keys = collect_keys_in_spans::<OffsetTable, T>(tx, spans)?;
    let removed = keys.len();
    for key in keys {
        tx.delete::<OffsetTable>(key, None)?;
    }
    Ok(removed)
}

fn delete_offset_rows<OffsetTable, T>(
    tx: &T,
    start: PartitionChunkOffset,
    end: PartitionChunkOffset,
) -> eyre::Result<usize>
where
    OffsetTable: Table<Key = PartitionChunkOffset>,
    T: DbTxMut + DbTx,
{
    delete_offset_rows_in_spans::<OffsetTable, T>(tx, &[(start, end)])
}

#[cfg(test)]
mod tests {
    use crate::db::IrysDatabaseExt as _;
    use crate::submodule::tables::DataRootInfos;
    use crate::submodule::{
        add_data_root_info, get_data_root_infos_for_commitment, set_data_root_infos_for_commitment,
    };
    use crate::submodule::{
        add_pending_body_migration, clear_submodule_database, del_pending_body_migration,
        del_pending_body_migrations_in_range, get_pending_body_migration,
        pending_body_migrations_from, tables::PendingBodyMigration,
    };
    use crate::{
        IrysDatabaseArgs as _, open_or_create_db,
        submodule::tables::{DataRootInfo, SubmoduleTables, TxLeafBinding},
    };
    use irys_types::H256;
    use irys_types::PartitionChunkOffset;
    use irys_types::RelativeChunkOffset;
    use irys_types::data_tree::Geometry;
    use irys_types::{DataCommitment, DataRoot};
    use reth_db::Database as _;
    use reth_db::mdbx::DatabaseArguments;
    use reth_db::transaction::DbTx as _;

    #[test]
    fn placement_extent_above_i32_max_is_an_error() {
        let info = DataRootInfo {
            start_offset: RelativeChunkOffset(0),
            data_size: (i32::MAX as u64) + 1,
            data_root: DataRoot::default(),
        };
        let err = super::placement_overlaps_inclusive_span(
            &info,
            PartitionChunkOffset(0),
            PartitionChunkOffset(1),
            1,
        )
        .expect_err("chunk count above i32::MAX");
        assert!(err.to_string().contains("does not fit in i32"), "{err}");

        let narrow = DataRootInfo {
            start_offset: RelativeChunkOffset(0),
            data_size: 1,
            data_root: DataRoot::default(),
        };
        let err = super::placement_overlaps_inclusive_span(
            &narrow,
            PartitionChunkOffset((i32::MAX as u32) + 1),
            PartitionChunkOffset((i32::MAX as u32) + 1),
            1,
        )
        .expect_err("span offset above i32::MAX");
        assert!(err.to_string().contains("does not fit in i32"), "{err}");
    }

    #[test]
    fn placement_extent_overlap_uses_the_chunk_count() -> eyre::Result<()> {
        let info = DataRootInfo {
            start_offset: RelativeChunkOffset(0),
            data_size: 10,
            data_root: DataRoot::default(),
        };
        assert!(super::placement_overlaps_inclusive_span(
            &info,
            PartitionChunkOffset(0),
            PartitionChunkOffset(0),
            8,
        )?);
        assert!(!super::placement_overlaps_inclusive_span(
            &info,
            PartitionChunkOffset(2),
            PartitionChunkOffset(3),
            8,
        )?);
        assert!(super::placement_overlaps_inclusive_span(
            &info,
            PartitionChunkOffset(9),
            PartitionChunkOffset(9),
            0,
        )?);
        let negative = DataRootInfo {
            start_offset: RelativeChunkOffset(-2),
            data_size: 3,
            data_root: DataRoot::default(),
        };
        assert!(super::placement_overlaps_inclusive_span(
            &negative,
            PartitionChunkOffset(0),
            PartitionChunkOffset(0),
            1,
        )?);
        assert!(!super::placement_overlaps_inclusive_span(
            &negative,
            PartitionChunkOffset(1),
            PartitionChunkOffset(1),
            1,
        )?);
        Ok(())
    }

    #[test]
    fn db_compact_dataroot_info() -> eyre::Result<()> {
        let tmpdir = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix("irys-datarootinfo-")
            .keep()
            .build();

        let db = open_or_create_db(
            tmpdir,
            SubmoduleTables::ALL,
            DatabaseArguments::irys_testing()?,
        )?;
        let write_tx = db.tx_mut()?;
        let infos = vec![
            DataRootInfo {
                start_offset: RelativeChunkOffset(0),
                data_size: 0,
                data_root: DataRoot::default(),
            },
            DataRootInfo {
                start_offset: RelativeChunkOffset(-20),
                data_size: 100,
                data_root: DataRoot::default(),
            },
            DataRootInfo {
                start_offset: RelativeChunkOffset(10000),
                data_size: 4000,
                data_root: DataRoot::default(),
            },
            DataRootInfo {
                start_offset: RelativeChunkOffset(i32::MIN),
                data_size: u64::MAX,
                data_root: DataRoot::default(),
            },
            DataRootInfo {
                start_offset: RelativeChunkOffset(i32::MAX),
                data_size: u64::MAX,
                data_root: DataRoot::default(),
            },
        ];
        let data_root = H256::zero();
        set_data_root_infos_for_commitment(
            &write_tx,
            DataCommitment(data_root),
            DataRootInfos(infos.clone()),
        )?;
        write_tx.commit()?;

        let infos2 = db
            .view_eyre(|tx| get_data_root_infos_for_commitment(tx, DataCommitment(data_root)))?
            .unwrap();

        assert_eq!(infos, infos2.0);

        // add a DataRootInfo to existing DataRootInfos
        let new_data_root_info = DataRootInfo {
            start_offset: RelativeChunkOffset(1),
            data_size: 100,
            data_root: DataRoot(data_root),
        };

        db.update_eyre(|tx| {
            add_data_root_info(tx, DataCommitment(data_root), &new_data_root_info)
        })?;

        let infos3 = db
            .view_eyre(|tx| get_data_root_infos_for_commitment(tx, DataCommitment(data_root)))?
            .unwrap();

        assert_eq!(infos3.0.len(), 6);
        assert_eq!(*infos3.0.last().unwrap(), new_data_root_info);

        let random_data_commitment = H256::random();
        let missing_infos = db.view_eyre(|tx| {
            get_data_root_infos_for_commitment(tx, DataCommitment(random_data_commitment))
        })?;

        assert!(missing_infos.is_none());

        Ok(())
    }

    fn open_test_submodule_db(prefix: &str) -> eyre::Result<reth_db::DatabaseEnv> {
        let tmpdir = irys_testing_utils::utils::TempDirBuilder::new()
            .prefix(prefix)
            .build();
        open_or_create_db(
            tmpdir,
            SubmoduleTables::ALL,
            DatabaseArguments::irys_testing()?,
        )
    }

    fn job(data_root: H256, start_offset: i32, block_height: u64) -> PendingBodyMigration {
        PendingBodyMigration {
            data_commitment: DataCommitment(data_root),
            data_root: DataRoot(data_root),
            data_size: 4_430_000_000,
            start_offset: RelativeChunkOffset(start_offset),
            block_height,
            attempts: 0,
        }
    }

    /// Compact round-trip (including a negative unclipped start_offset and the
    /// extreme values) plus the ascending cursor walk the worker relies on.
    #[test]
    fn pending_body_migration_roundtrip_and_ascending_walk() -> eyre::Result<()> {
        let db = open_test_submodule_db("irys-pending-body-")?;

        let a = job(H256::random(), -20, 29_875);
        let b = PendingBodyMigration {
            data_commitment: DataCommitment(H256::random()),
            data_root: DataRoot(H256::random()),
            data_size: u64::MAX,
            start_offset: RelativeChunkOffset(i32::MIN),
            block_height: u64::MAX,
            attempts: u32::MAX,
        };
        let c = job(H256::random(), 0, 29_876);

        // Insert out of order; the walk must come back sorted by key.
        db.update_eyre(|tx| {
            add_pending_body_migration(tx, PartitionChunkOffset::from(100), &a)?;
            add_pending_body_migration(tx, PartitionChunkOffset::from(0), &b)?;
            add_pending_body_migration(tx, PartitionChunkOffset::from(7), &c)?;
            Ok(())
        })?;

        let all = db.view_eyre(|tx| pending_body_migrations_from(tx, None, None))?;
        assert_eq!(
            all,
            vec![
                (PartitionChunkOffset::from(0), b.clone()),
                (PartitionChunkOffset::from(7), c.clone()),
                (PartitionChunkOffset::from(100), a.clone()),
            ]
        );

        // Resumable drain: walking from a key starts at that key, inclusive.
        let from_seven = db.view_eyre(|tx| {
            pending_body_migrations_from(tx, Some(PartitionChunkOffset::from(7)), None)
        })?;
        let first_only = db.view_eyre(|tx| pending_body_migrations_from(tx, None, Some(1)))?;
        assert_eq!(first_only, vec![(PartitionChunkOffset::from(0), b)]);
        let one_from_seven = db.view_eyre(|tx| {
            pending_body_migrations_from(tx, Some(PartitionChunkOffset::from(7)), Some(1))
        })?;
        assert_eq!(
            one_from_seven,
            vec![(PartitionChunkOffset::from(7), c.clone())]
        );
        assert_eq!(
            from_seven,
            vec![
                (PartitionChunkOffset::from(7), c),
                (PartitionChunkOffset::from(100), a.clone()),
            ]
        );

        assert_eq!(
            db.view_eyre(|tx| get_pending_body_migration(tx, PartitionChunkOffset::from(100)))?,
            Some(a)
        );
        assert_eq!(
            db.view_eyre(|tx| get_pending_body_migration(tx, PartitionChunkOffset::from(1)))?,
            None
        );

        // Resolve one job; the rest are untouched.
        db.update_eyre(|tx| del_pending_body_migration(tx, PartitionChunkOffset::from(7)))?;
        let remaining = db.view_eyre(|tx| pending_body_migrations_from(tx, None, None))?;
        assert_eq!(remaining.len(), 2);
        assert!(
            remaining
                .iter()
                .all(|(offset, _)| *offset != PartitionChunkOffset::from(7))
        );

        Ok(())
    }

    /// Partition recovery unassigns an offset range; only jobs keyed inside it go.
    #[test]
    fn pending_body_migrations_purged_by_key_range() -> eyre::Result<()> {
        let db = open_test_submodule_db("irys-pending-body-range-")?;
        db.update_eyre(|tx| {
            for offset in [3_u32, 10, 20, 21, 40] {
                add_pending_body_migration(
                    tx,
                    PartitionChunkOffset::from(offset),
                    &job(H256::random(), offset as i32, 9),
                )?;
            }
            Ok(())
        })?;

        // Inclusive on both ends; keys outside are untouched.
        let removed = db.update_eyre(|tx| {
            del_pending_body_migrations_in_range(
                tx,
                PartitionChunkOffset::from(10),
                PartitionChunkOffset::from(21),
            )
        })?;
        assert_eq!(removed, 3);
        let remaining: Vec<_> = db
            .view_eyre(|tx| pending_body_migrations_from(tx, None, None))?
            .into_iter()
            .map(|(offset, _)| *offset)
            .collect();
        assert_eq!(remaining, vec![3, 40]);

        // An empty range is a no-op.
        let removed = db.update_eyre(|tx| {
            del_pending_body_migrations_in_range(
                tx,
                PartitionChunkOffset::from(11),
                PartitionChunkOffset::from(19),
            )
        })?;
        assert_eq!(removed, 0);
        Ok(())
    }

    /// A submodule reset must not leave jobs aimed at offsets that now belong to
    /// another partition's data.
    #[test]
    fn clear_submodule_database_clears_pending_body_migrations() -> eyre::Result<()> {
        let db = open_test_submodule_db("irys-pending-body-clear-")?;

        db.update_eyre(|tx| {
            add_pending_body_migration(
                tx,
                PartitionChunkOffset::from(1),
                &job(H256::random(), 1, 1),
            )
        })?;
        assert_eq!(
            db.view_eyre(|tx| pending_body_migrations_from(tx, None, None))?
                .len(),
            1
        );

        db.update_eyre(clear_submodule_database)?;
        assert!(
            db.view_eyre(|tx| pending_body_migrations_from(tx, None, None))?
                .is_empty()
        );

        Ok(())
    }

    fn o(v: u32) -> irys_types::PartitionChunkOffset {
        irys_types::PartitionChunkOffset::from(v)
    }

    fn sample_hashes() -> super::ChunkPathHashes {
        super::ChunkPathHashes {
            data_path_hash: Some(H256::random()),
            tx_path_hash: Some(H256::random()),
        }
    }

    fn put_path_hashes(db: &reth_db::DatabaseEnv, offsets: &[u32]) -> eyre::Result<()> {
        use super::{add_tx_leaf_binding, set_path_hashes_by_offset};
        let path_hashes = sample_hashes();
        let tx_path_hash = path_hashes.tx_path_hash.expect("sample tx path hash");
        let tx = db.tx_mut()?;
        add_tx_leaf_binding(
            &tx,
            tx_path_hash,
            &TxLeafBinding {
                data_root: tx_path_hash,
                data_size: 1,
                ..Default::default()
            },
            &Geometry::TESTING,
        )?;
        for off in offsets {
            set_path_hashes_by_offset(&tx, o(*off), path_hashes.clone())?;
        }
        tx.commit()?;
        Ok(())
    }

    #[test]
    fn first_missing_path_hash_offset_cursor_finds_middle_hole() -> eyre::Result<()> {
        use super::first_missing_path_hash_offset_in_tx;

        let db = open_test_submodule_db("path_hash_gap")?;
        // indexed 0,1 and 5..9 — hole at 2
        put_path_hashes(&db, &[0, 1, 5, 6, 7, 8, 9])?;

        let gap = db.view_eyre(|tx| first_missing_path_hash_offset_in_tx(tx, o(0), o(10)))?;
        assert_eq!(gap, Some(o(2)));

        let none = db.view_eyre(|tx| first_missing_path_hash_offset_in_tx(tx, o(5), o(10)))?;
        assert_eq!(none, None);

        let head = db.view_eyre(|tx| first_missing_path_hash_offset_in_tx(tx, o(0), o(5)))?;
        assert_eq!(head, Some(o(2)));

        Ok(())
    }

    #[test]
    fn first_missing_path_hash_offset_density_fast_path_no_gap() -> eyre::Result<()> {
        use super::first_missing_path_hash_offset_in_tx;

        let db = open_test_submodule_db("path_hash_dense")?;
        put_path_hashes(&db, &(0..10).collect::<Vec<_>>())?;

        // Dense [0, 10). A complete window is not a hole.
        let none = db.view_eyre(|tx| first_missing_path_hash_offset_in_tx(tx, o(0), o(10)))?;
        assert_eq!(none, None);

        // Keys outside the window do not fill a hole inside it, and there is none.
        let none_mid = db.view_eyre(|tx| first_missing_path_hash_offset_in_tx(tx, o(3), o(7)))?;
        assert_eq!(none_mid, None);

        Ok(())
    }

    /// Keys below `start` must not pad `entries()` while a hole sits in-range.
    /// With `seek(start)` + whole-table count, {0,5,6,7,9} over [5,10) looked dense.
    #[test]
    fn first_missing_path_hash_offset_density_not_fooled_by_keys_below_start() -> eyre::Result<()> {
        use super::first_missing_path_hash_offset_in_tx;

        let db = open_test_submodule_db("path_hash_pad")?;
        // 5 keys total; expected_len([5,10))=5. Hole at 8 inside the range.
        put_path_hashes(&db, &[0, 5, 6, 7, 9])?;

        let gap = db.view_eyre(|tx| first_missing_path_hash_offset_in_tx(tx, o(5), o(10)))?;
        assert_eq!(gap, Some(o(8)), "must not treat padded entries() as dense");

        Ok(())
    }

    /// Deleting a path-hash entry must make the offset look missing to both
    /// a direct lookup and the gap scan — not present-with-`None` fields.
    #[test]
    fn del_path_hashes_by_offset_makes_offset_a_gap() -> eyre::Result<()> {
        use super::{
            del_path_hashes_by_offset, first_missing_path_hash_offset_in_tx,
            get_path_hashes_by_offset,
        };

        let db = open_test_submodule_db("path_hash_delete")?;
        put_path_hashes(&db, &(0..10).collect::<Vec<_>>())?;

        db.update_eyre(|tx| del_path_hashes_by_offset(tx, o(3)))?;

        let entry = db.view_eyre(|tx| get_path_hashes_by_offset(tx, o(3)))?;
        assert_eq!(entry, None);

        let gap = db.view_eyre(|tx| first_missing_path_hash_offset_in_tx(tx, o(0), o(10)))?;
        assert_eq!(gap, Some(o(3)));

        Ok(())
    }

    /// A tip range is appended. A later write of the same offsets keeps the
    /// data-path hash, and a batch of data paths lands in one transaction.
    #[test]
    fn offset_range_keeps_data_paths_and_batches_updates() -> eyre::Result<()> {
        use super::{
            add_tx_path_hash_to_offset_range, get_data_path_by_offset, get_path_hashes_by_offset,
            path_hashes_in_inclusive_range, write_data_path_updates,
        };
        use irys_types::H256;

        let db = open_test_submodule_db("path_hash_range")?;

        let tx_hash_1 = H256::from([1_u8; 32]);
        let tx_hash_2 = H256::from([2_u8; 32]);
        let tx_hash_3 = H256::from([3_u8; 32]);
        let data_hash_3 = H256::from([4_u8; 32]);
        let data_hash_2 = H256::from([5_u8; 32]);
        let data_hash_7 = H256::from([6_u8; 32]);

        db.update_eyre(|tx| add_tx_path_hash_to_offset_range(tx, o(2), o(4), Some(tx_hash_1)))?;
        db.update_eyre(|tx| write_data_path_updates(tx, vec![(o(3), data_hash_3, vec![3, 3, 3])]))?;
        db.update_eyre(|tx| add_tx_path_hash_to_offset_range(tx, o(2), o(4), None))?;
        db.update_eyre(|tx| add_tx_path_hash_to_offset_range(tx, o(2), o(4), Some(tx_hash_2)))?;
        db.update_eyre(|tx| add_tx_path_hash_to_offset_range(tx, o(6), o(7), Some(tx_hash_3)))?;
        db.update_eyre(|tx| {
            write_data_path_updates(
                tx,
                vec![
                    (o(7), data_hash_7, vec![7, 7]),
                    (o(2), data_hash_2, vec![2, 2]),
                ],
            )
        })?;

        let rows = db.view_eyre(|tx| path_hashes_in_inclusive_range(tx, o(0), o(7)))?;
        let offsets: Vec<u32> = rows.iter().map(|(offset, _)| offset.0).collect();
        assert_eq!(offsets, vec![2, 3, 7]);

        let at = |offset: u32| {
            db.view_eyre(|tx| get_path_hashes_by_offset(tx, o(offset)))
                .map(|row| row.unwrap())
        };
        assert_eq!(at(2)?.tx_path_hash, Some(tx_hash_2));
        assert_eq!(at(2)?.data_path_hash, Some(data_hash_2));
        assert_eq!(at(3)?.tx_path_hash, Some(tx_hash_2));
        assert_eq!(at(3)?.data_path_hash, Some(data_hash_3));
        assert_eq!(at(4)?.tx_path_hash, Some(tx_hash_2));
        assert_eq!(at(4)?.data_path_hash, None);
        assert_eq!(at(6)?.tx_path_hash, Some(tx_hash_3));
        assert_eq!(at(7)?.data_path_hash, Some(data_hash_7));
        assert_eq!(
            db.view_eyre(|tx| get_data_path_by_offset(tx, o(2)))?,
            Some(vec![2, 2])
        );
        assert_eq!(
            db.view_eyre(|tx| get_data_path_by_offset(tx, o(3)))?,
            Some(vec![3, 3, 3])
        );
        Ok(())
    }
}
