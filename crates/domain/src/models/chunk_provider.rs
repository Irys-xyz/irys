use irys_database::DatabaseProvider;
use irys_database::cached_chunk_meta_by_offset;
use irys_database::cached_unpacked_chunk;
use irys_database::db::DatabaseProviderCacheExt as _;
use irys_database::db_cache::data_size_to_chunk_count;
use irys_database::submodule::tables::DataRootInfo;
use irys_database::tables::CachedChunks;
use irys_types::data_tree::data_commitment;
use irys_types::data_tree::verify_data_chunk_path;
use irys_types::{
    ChunkFormat, Config, DataCommitment, DataLedger, DataRoot, LedgerChunkOffset, LedgerChunkRange,
    PackedChunk, PartitionChunkOffset, RelativeChunkOffset, TxChunkOffset, UnpackedChunk,
};
use nodit::{InclusiveInterval as _, interval::ii};
use opentelemetry::{KeyValue, global, metrics::Counter};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{
    LazyLock,
    atomic::{AtomicU64, Ordering},
};
use std::time::{Duration, Instant};
use tracing::{debug, warn};

use crate::models::index_read_metrics::{
    self, SERVE_CHUNK_PATH, SERVE_DATA_ROOT, SERVE_LEDGER, SERVE_SPAN,
};
use crate::{
    ChunkMissingOnDisk, StorageModulesReadGuard, checked_add_i32_u64, get_storage_module_at_offset,
};

static CHUNK_READS: LazyLock<Counter<u64>> = LazyLock::new(|| {
    global::meter("irys-domain")
        .u64_counter("irys.chunk_read_total")
        .with_description(
            "Chunk body reads by caller (serve_ledger, serve_span), source (storage_module, cache), and outcome (hit, miss, error)",
        )
        .build()
});

/// `snapshot` was captured for a module selected to serve `ledger`.
fn snapshot_on_requested_ledger(snapshot: &crate::AssignmentSnapshot, ledger: DataLedger) -> bool {
    snapshot
        .assignment
        .and_then(|assignment| assignment.ledger_id)
        == Some(ledger as u32)
}

fn note_chunk_read(caller: &'static str, source: &'static str, outcome: &'static str) {
    CHUNK_READS.add(
        1,
        &[
            KeyValue::new("caller", caller),
            KeyValue::new("source", source),
            KeyValue::new("outcome", outcome),
        ],
    );
    #[cfg(test)]
    CHUNK_READ_NOTES.with(|notes| notes.borrow_mut().push((caller, source, outcome)));
}

/// One exhausted cache reader fails every hole in the span. Count each offset,
/// but log the first one and then at most once a second.
fn warn_omitted_cache_read(
    ledger_offset: LedgerChunkOffset,
    partition_offset: u32,
    error: &eyre::Report,
) {
    use std::sync::OnceLock;

    const INTERVAL: Duration = Duration::from_secs(1);
    static ORIGIN: OnceLock<Instant> = OnceLock::new();
    static LAST_MS: AtomicU64 = AtomicU64::new(0);

    let elapsed_ms = u64::try_from(ORIGIN.get_or_init(Instant::now).elapsed().as_millis())
        .unwrap_or(u64::MAX)
        .max(1);
    let previous = LAST_MS.load(Ordering::Relaxed);
    if previous != 0 && elapsed_ms.saturating_sub(previous) < INTERVAL.as_millis() as u64 {
        return;
    }
    LAST_MS.store(elapsed_ms, Ordering::Relaxed);
    warn!(
        error = %error,
        ledger.offset = *ledger_offset,
        partition.offset = partition_offset,
        "cache read failed; omitting offset from chunk span"
    );
}

#[cfg(test)]
thread_local! {
    static CACHE_READ_FAULT: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) };
    static PLACEMENT_READ_FAULT: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) };
    static MODULE_RANGE_READ_FAULT: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    static CHUNK_READ_NOTES: std::cell::RefCell<Vec<(&'static str, &'static str, &'static str)>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// Remaining `collect_data_root_infos` reads that fail before the database.
    static DATA_ROOT_INDEX_FAULTS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// `CachedChunks` rows read while collecting receipt paths. The row decode
    /// includes the chunk body, so this counts that cost.
    static CACHE_PATH_ROWS_READ: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// Placement index rows charged by `get_stored_chunk_paths` on this thread.
    static PLACEMENT_ROWS_CHARGED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn set_cache_read_fault(tx_offset: Option<u32>) {
    CACHE_READ_FAULT.with(|cell| cell.set(tx_offset));
}

#[cfg(test)]
fn set_placement_read_fault(partition_offset: Option<u32>) {
    PLACEMENT_READ_FAULT.with(|cell| cell.set(partition_offset));
}

#[cfg(test)]
fn set_module_range_read_fault(module_id: Option<usize>) {
    MODULE_RANGE_READ_FAULT.with(|cell| cell.set(module_id));
}

#[cfg(test)]
fn set_data_root_index_faults(count: u32) {
    DATA_ROOT_INDEX_FAULTS.with(|cell| cell.set(count));
}

/// `true` once. The next placement read fails and the count drops by one.
#[cfg(test)]
fn take_data_root_index_fault() -> bool {
    DATA_ROOT_INDEX_FAULTS.with(|cell| {
        let left = cell.get();
        if left == 0 {
            return false;
        }
        cell.set(left - 1);
        true
    })
}

#[cfg(test)]
fn take_chunk_read_notes() -> Vec<(&'static str, &'static str, &'static str)> {
    CHUNK_READ_NOTES.with(|notes| std::mem::take(&mut *notes.borrow_mut()))
}

/// Rows read since the last take. The next count starts at zero.
#[cfg(test)]
fn take_cache_path_rows_read() -> u64 {
    CACHE_PATH_ROWS_READ.with(|cell| cell.replace(0))
}

#[cfg(test)]
fn note_cache_path_row_read() {
    CACHE_PATH_ROWS_READ.with(|cell| cell.set(cell.get().saturating_add(1)));
}

#[cfg(test)]
fn note_placement_rows_charged(count: u32) {
    PLACEMENT_ROWS_CHARGED.with(|cell| {
        cell.set(cell.get().saturating_add(u64::from(count)));
    });
}

#[cfg(test)]
fn take_placement_rows_charged() -> u64 {
    PLACEMENT_ROWS_CHARGED.with(|cell| cell.replace(0))
}

/// `true` when `error` is a storage hole: the index names a body this file does not hold.
pub fn missing_on_disk(error: &eyre::Report) -> bool {
    error
        .chain()
        .any(|source| source.downcast_ref::<ChunkMissingOnDisk>().is_some())
}

/// Placements of `data_commitment` in one storage module.
fn read_data_root_placements(
    sm: &crate::StorageModule,
    data_commitment: DataCommitment,
) -> eyre::Result<Vec<DataRootInfo>> {
    #[cfg(test)]
    if take_data_root_index_fault() {
        return Err(eyre::eyre!("injected data root index error"));
    }
    Ok(sm.collect_data_root_infos(data_commitment)?.0)
}

fn read_snapshot_ledger_range(
    #[cfg_attr(not(test), expect(unused_variables))] module: &crate::StorageModule,
    snapshot: &crate::AssignmentSnapshot,
) -> eyre::Result<crate::LedgerRangeRead> {
    #[cfg(test)]
    if MODULE_RANGE_READ_FAULT.with(std::cell::Cell::get) == Some(module.id) {
        return Err(eyre::eyre!("injected storage module range read error"));
    }
    Ok(snapshot.ledger_range())
}

/// The overlap is known, so each of its ledger offsets is a failed read.
fn count_overlap_failed(
    failed: &mut BTreeSet<LedgerChunkOffset>,
    last_error: &mut Option<eyre::Report>,
    overlap: LedgerChunkRange,
    error: eyre::Report,
) {
    for offset in *overlap.start()..=*overlap.end() {
        failed.insert(LedgerChunkOffset::from(offset));
    }
    *last_error = Some(error);
}

fn read_placement(
    module: &crate::StorageModule,
    partition_offset: PartitionChunkOffset,
) -> eyre::Result<Option<(DataCommitment, DataRoot, TxChunkOffset)>> {
    #[cfg(test)]
    if PLACEMENT_READ_FAULT.with(std::cell::Cell::get) == Some(partition_offset.0) {
        return Err(eyre::eyre!("injected placement index error"));
    }
    module.data_root_and_tx_offset_at(partition_offset)
}

fn unpack_packed(config: &Config, packed: &PackedChunk) -> eyre::Result<UnpackedChunk> {
    let consensus = &config.consensus;
    irys_packing::unpack(packed, consensus.chunk_size as usize, consensus.chain_id)
}

/// Most chunks one receipt request may prove.
///
/// At the mainnet chunk size of 256 KiB this is 64 MiB of data. The lookup
/// stops when every requested chunk has a path. Placement rows are read in
/// pages, and a search that still has a missing path after
/// [`MAX_PLACEMENT_ROWS_PER_RECEIPT`] rows stops.
pub const MAX_CHUNK_RECEIPT_CHUNKS: u32 = 256;

/// Data-root index rows charged before a receipt search stops on this node.
/// The scan reads the next key and defers its value. A malformed row counts
/// toward this cap of 64. The deferred key does not. A shorter request can
/// still fail when the scan stops.
const MAX_PLACEMENT_ROWS_PER_RECEIPT: u32 = 64;

/// Rows in one placement page. The search stops inside a page once every slot is found.
const PLACEMENT_ROW_PAGE: usize = 32;

/// Most chunks one receipt request may read from the chunk cache.
///
/// A cache row decodes its chunk body before the path. A range that still
/// needs more than this after the storage modules are read is refused, and
/// the cache is not read. Ranges served from modules keep
/// [`MAX_CHUNK_RECEIPT_CHUNKS`].
pub const MAX_CACHED_CHUNK_RECEIPT_CHUNKS: u32 = 16;

/// More than [`MAX_CACHED_CHUNK_RECEIPT_CHUNKS`] chunks would be read from
/// the chunk cache. The cache was not read. A module error counts: that slot
/// is still read from the cache.
#[derive(Debug, thiserror::Error)]
#[error(
    "a request can read at most {MAX_CACHED_CHUNK_RECEIPT_CHUNKS} chunks from the chunk cache; ask for a shorter range"
)]
pub struct CachedChunkReceiptLimit;

/// The placement search hit its row bound before every copy was examined.
#[derive(Debug, thiserror::Error)]
#[error(
    "the placement search stopped before it finished; this node cannot serve this range now, try another node"
)]
pub struct PlacementSearchIncomplete;

struct PlacementScan {
    rows: u32,
    stopped_early: bool,
}

/// Provides chunks to `actix::web` front end (mostly)
#[derive(Debug, Clone)]
pub struct ChunkProvider {
    /// Collection of storage modules for distributing chunk data
    pub storage_modules_guard: StorageModulesReadGuard,
    /// Main node DB — used for cache-backed data_commitment fetches when no local SM
    /// has the body (upload/API / proof-generator nodes often lack a ledger
    /// assignment but still hold `CachedChunks` long enough to serve peers).
    pub db: DatabaseProvider,
    pub config: Config,
}

impl ChunkProvider {
    pub fn new(
        config: Config,
        storage_modules_guard: StorageModulesReadGuard,
        db: DatabaseProvider,
    ) -> Self {
        Self {
            config,
            storage_modules_guard,
            db,
        }
    }

    /// Packed chunk for one ledger offset.
    ///
    /// `Ok(None)` when no storage module covers the offset, or the module has
    /// no body on disk. This route does not read the chunk cache and does not
    /// compute packing entropy. `Err` is a real read failure, not a hole.
    pub fn get_chunk_by_ledger_offset(
        &self,
        ledger: DataLedger,
        ledger_offset: LedgerChunkOffset,
    ) -> eyre::Result<Option<PackedChunk>> {
        index_read_metrics::with_caller(SERVE_LEDGER, || {
            self.ledger_in_caller(ledger, ledger_offset)
        })
    }

    fn ledger_in_caller(
        &self,
        ledger: DataLedger,
        ledger_offset: LedgerChunkOffset,
    ) -> eyre::Result<Option<PackedChunk>> {
        let Some(module) =
            get_storage_module_at_offset(&self.storage_modules_guard, ledger, ledger_offset)
        else {
            note_chunk_read(SERVE_LEDGER, "storage_module", "miss");
            return Ok(None);
        };
        // Selected for `ledger`. The snapshot is not captured yet. A ledger
        // change here must not serve the new ledger at this offset.
        #[cfg(test)]
        module.wait_if_sync_paused(super::storage_module::SyncPausePoint::AfterServeModuleSelected);
        let snapshot = module.assignment_snapshot();
        if !snapshot_on_requested_ledger(&snapshot, ledger) {
            note_chunk_read(SERVE_LEDGER, "storage_module", "miss");
            return Ok(None);
        }
        // The module can move to another slot on this ledger after selection.
        // The captured slot then does not cover the offset: a miss, not an error.
        // A missing slot or a width change is the same. An end that does not
        // fit fails this read only when the offset is inside that slot.
        match snapshot.ledger_range() {
            crate::LedgerRangeRead::Ready(range) if !range.contains_point(ledger_offset) => {
                note_chunk_read(SERVE_LEDGER, "storage_module", "miss");
                return Ok(None);
            }
            crate::LedgerRangeRead::Ready(_) => {}
            read @ crate::LedgerRangeRead::EndOverflow { .. }
                if !read.contains_point(ledger_offset) =>
            {
                note_chunk_read(SERVE_LEDGER, "storage_module", "miss");
                return Ok(None);
            }
            crate::LedgerRangeRead::EndOverflow { .. } => {
                note_chunk_read(SERVE_LEDGER, "storage_module", "error");
                return Err(eyre::eyre!("ledger slot end overflow"));
            }
            crate::LedgerRangeRead::NoPartition
            | crate::LedgerRangeRead::NoSlot
            | crate::LedgerRangeRead::WidthChanged { .. }
            | crate::LedgerRangeRead::NotRepresentable(_) => {
                note_chunk_read(SERVE_LEDGER, "storage_module", "miss");
                return Ok(None);
            }
        }
        match module.generate_full_chunk_ledger_offset_for_assignment(ledger_offset, &snapshot) {
            Ok(Some(packed)) => {
                note_chunk_read(SERVE_LEDGER, "storage_module", "hit");
                Ok(Some(packed))
            }
            Ok(None) => {
                note_chunk_read(SERVE_LEDGER, "storage_module", "miss");
                Ok(None)
            }
            Err(error) if missing_on_disk(&error) => {
                debug!(
                    error = %error,
                    ledger.offset = *ledger_offset,
                    "ledger chunk indexed without a body"
                );
                note_chunk_read(SERVE_LEDGER, "storage_module", "miss");
                Ok(None)
            }
            Err(error) => {
                note_chunk_read(SERVE_LEDGER, "storage_module", "error");
                Err(error)
            }
        }
    }

    /// Unpacked chunks for the inclusive ledger span `[from, to]`, ordered by
    /// ledger offset, with one entry per offset. A storage read error is omitted
    /// when another offset is present or absent, and returned when every offset
    /// failed to read. Two modules can cover one offset during slot turnover:
    /// an offset fails only when no module served it. A slot move or a width
    /// change is not a failed read. A range whose end does not fit, or any
    /// other failed range read, fails the span when no offset was served.
    /// A partition-range read fails each offset in the overlap it already
    /// computed. A later module can still serve those offsets.
    pub fn get_unpacked_chunks_by_ledger_span(
        &self,
        ledger: DataLedger,
        from: LedgerChunkOffset,
        to: LedgerChunkOffset,
    ) -> eyre::Result<Vec<(LedgerChunkOffset, UnpackedChunk)>> {
        index_read_metrics::with_caller(SERVE_SPAN, || self.span_in_caller(ledger, from, to))
    }

    fn span_in_caller(
        &self,
        ledger: DataLedger,
        from: LedgerChunkOffset,
        to: LedgerChunkOffset,
    ) -> eyre::Result<Vec<(LedgerChunkOffset, UnpackedChunk)>> {
        let requested_len = (*to).saturating_sub(*from).saturating_add(1);
        let requested = LedgerChunkRange(ii(from, to));
        // One range read per module on this ledger. Selection must not drop a
        // stable overflow before this read: the start is a real offset.
        let modules = {
            let guard = self.storage_modules_guard.read();
            guard
                .iter()
                .filter(|module| {
                    module
                        .assignment_snapshot()
                        .assignment
                        .and_then(|assignment| assignment.ledger_id)
                        == Some(ledger as u32)
                })
                .cloned()
                .collect::<Vec<_>>()
        };
        let mut out = Vec::new();
        let mut failed_offsets = BTreeSet::new();
        let mut last_read_error: Option<eyre::Report> = None;
        // Set when a range read failed for an offset in the request. A slot
        // move or a width change does not set it.
        let mut range_read_error: Option<eyre::Report> = None;
        for module in modules {
            // Selected for `ledger`. The snapshot is not captured yet. A ledger
            // change here must not serve the new ledger at this offset.
            #[cfg(test)]
            module.wait_if_sync_paused(
                super::storage_module::SyncPausePoint::AfterServeModuleSelected,
            );
            // Captured before the translation. A slot move after this must
            // not label the new slot's bytes with this ledger range.
            let snapshot = module.assignment_snapshot();
            // The module was selected for `ledger`. The snapshot may name
            // another ledger. Skip it. This is not a failed read.
            if !snapshot_on_requested_ledger(&snapshot, ledger) {
                continue;
            }
            let module_range = match read_snapshot_ledger_range(&module, &snapshot) {
                Ok(crate::LedgerRangeRead::Ready(range)) => range,
                Ok(
                    crate::LedgerRangeRead::NoPartition
                    | crate::LedgerRangeRead::NoSlot
                    | crate::LedgerRangeRead::WidthChanged { .. }
                    | crate::LedgerRangeRead::NotRepresentable(_),
                ) => continue,
                Ok(crate::LedgerRangeRead::EndOverflow { start, chunks }) => {
                    let read = crate::LedgerRangeRead::EndOverflow { start, chunks };
                    if !read.overlaps(&requested) {
                        continue;
                    }
                    debug!(start, chunks, "storage module ledger range end overflow");
                    note_chunk_read(SERVE_SPAN, "storage_module", "error");
                    range_read_error = Some(eyre::eyre!("ledger slot end overflow"));
                    continue;
                }
                Err(error) => {
                    debug!(error = %error, "storage module ledger range read failed");
                    note_chunk_read(SERVE_SPAN, "storage_module", "error");
                    range_read_error = Some(error);
                    continue;
                }
            };
            let Some(overlap) = nodit::InclusiveInterval::intersection(&module_range, &requested)
            else {
                continue;
            };
            let partition_range = match snapshot.partition_range(overlap) {
                Ok(range) => range,
                Err(error) => {
                    debug!(error = %error, "storage module partition range read failed");
                    note_chunk_read(SERVE_SPAN, "storage_module", "error");
                    count_overlap_failed(&mut failed_offsets, &mut last_read_error, overlap, error);
                    continue;
                }
            };
            let start = partition_range.start();
            let end = partition_range.end();
            // Translation used the slot above. The body read has not started.
            // A slot move here must not label the new slot with this range.
            #[cfg(test)]
            module
                .wait_if_sync_paused(super::storage_module::SyncPausePoint::AfterLedgerTranslation);
            if !module.assignment_unchanged(&snapshot) {
                continue;
            }
            // A one-offset overlap errors when the index names a chunk the disk
            // does not hold. Read that module offset by offset and keep the rest.
            let mut batch = match module.generate_full_chunks_for_assignment(start, end, &snapshot)
            {
                Ok(packed) => {
                    if !module.assignment_unchanged(&snapshot) {
                        continue;
                    }
                    Some(packed)
                }
                Err(error) => {
                    if !module.assignment_unchanged(&snapshot) {
                        continue;
                    }
                    debug!(
                        error = %error,
                        "chunk span read failed; reading each offset"
                    );
                    None
                }
            };
            let ledger_start = *module_range.start();
            let mut cursor = start.0;
            loop {
                // A change after the batch must not label or fill from cache
                // under the old ledger offsets.
                if !module.assignment_unchanged(&snapshot) {
                    break;
                }
                let partition_offset = PartitionChunkOffset(cursor);
                let ledger_offset = LedgerChunkOffset::from(ledger_start + u64::from(cursor));
                // `Could not find chunk bytes on disk` is a hole: the index
                // names a body this file does not hold. Any other error is a
                // failed read.
                let mut read_failed: Option<eyre::Report> = None;
                let packed = if let Some(map) = batch.as_mut() {
                    map.remove(&partition_offset)
                } else {
                    match module
                        .generate_full_chunks_for_assignment(
                            partition_offset,
                            partition_offset,
                            &snapshot,
                        )
                        .map(|mut packed| packed.remove(&partition_offset))
                    {
                        Ok(chunk) => chunk,
                        Err(error) if missing_on_disk(&error) => {
                            debug!(
                                error = %error,
                                partition.offset = cursor,
                                "chunk offset has no body on disk"
                            );
                            note_chunk_read(SERVE_SPAN, "storage_module", "miss");
                            None
                        }
                        Err(error) => {
                            debug!(
                                error = %error,
                                partition.offset = cursor,
                                "chunk offset read failed"
                            );
                            note_chunk_read(SERVE_SPAN, "storage_module", "error");
                            read_failed = Some(error);
                            None
                        }
                    }
                };
                // The offset read can return an empty map when the assignment
                // changed. That looks like a hole, and a cache hit would
                // label these ledger offsets with another slot's bytes.
                if !module.assignment_unchanged(&snapshot) {
                    break;
                }
                if let Some(packed) = packed {
                    match unpack_packed(&self.config, &packed) {
                        Ok(unpacked) => {
                            note_chunk_read(SERVE_SPAN, "storage_module", "hit");
                            out.push((ledger_offset, unpacked));
                        }
                        Err(error) => {
                            note_chunk_read(SERVE_SPAN, "storage_module", "error");
                            failed_offsets.insert(ledger_offset);
                            last_read_error = Some(error);
                        }
                    }
                } else {
                    let read_error = read_failed.take();
                    // The batch path omitted a hole. The missing-body path
                    // already counted its read.
                    if batch.is_some() && read_error.is_none() {
                        note_chunk_read(SERVE_SPAN, "storage_module", "miss");
                    }
                    // The check above has returned. The cache lookup reads the
                    // live index. A slot move in this gap must not label the
                    // new slot's body with this ledger offset.
                    #[cfg(test)]
                    module.wait_if_sync_paused(
                        super::storage_module::SyncPausePoint::AfterSpanPreCacheCheck,
                    );
                    // A cache fault is this offset only. Single-offset callers
                    // still get the error from `get_chunk_from_cache`.
                    let cached = self.cached_unpacked_at(SERVE_SPAN, &module, partition_offset);
                    // The lookup resolved the data commitment through the live
                    // index. A change since the check above is the new slot.
                    if !module.assignment_unchanged(&snapshot) {
                        break;
                    }
                    match cached {
                        Ok(Some(cached)) => out.push((ledger_offset, cached)),
                        Ok(None) => {
                            if let Some(error) = read_error {
                                failed_offsets.insert(ledger_offset);
                                last_read_error = Some(error);
                            }
                        }
                        Err(cache_error) => {
                            warn_omitted_cache_read(ledger_offset, cursor, &cache_error);
                            failed_offsets.insert(ledger_offset);
                            last_read_error = Some(read_error.unwrap_or(cache_error));
                        }
                    }
                }
                if cursor == end.0 {
                    break;
                }
                cursor += 1;
            }
        }
        out.sort_by_key(|(offset, _)| *offset);
        // One entry per offset; two modules can cover one offset.
        out.dedup_by(|later, kept| later.0 == kept.0);
        for (offset, _) in &out {
            failed_offsets.remove(offset);
        }
        // Nothing was served. A failed range read must not look like absence,
        // including when another module overlapped and found no bytes.
        if requested_len > 0
            && out.is_empty()
            && let Some(error) = range_read_error
        {
            return Err(error);
        }
        if requested_len > 0 && failed_offsets.len() as u64 == requested_len {
            return Err(last_read_error.unwrap_or_else(|| eyre::eyre!("chunk span read failed")));
        }
        Ok(out)
    }

    fn cached_unpacked_at(
        &self,
        caller: &'static str,
        module: &crate::StorageModule,
        partition_offset: PartitionChunkOffset,
    ) -> eyre::Result<Option<UnpackedChunk>> {
        let placement = match read_placement(module, partition_offset) {
            Ok(placement) => placement,
            Err(error) => {
                debug!(
                    error = %error,
                    partition.offset = partition_offset.0,
                    "index lookup failed"
                );
                note_chunk_read(caller, "storage_module", "error");
                return Err(error);
            }
        };
        let Some((data_commitment, _data_root, tx_offset)) = placement else {
            return Ok(None);
        };
        self.cached_unpacked(caller, data_commitment, tx_offset)
    }

    fn cached_unpacked(
        &self,
        caller: &'static str,
        data_commitment: DataCommitment,
        tx_offset: TxChunkOffset,
    ) -> eyre::Result<Option<UnpackedChunk>> {
        match self.get_chunk_from_cache(data_commitment, tx_offset) {
            Ok(Some(ChunkFormat::Unpacked(chunk))) => {
                note_chunk_read(caller, "cache", "hit");
                Ok(Some(chunk))
            }
            Ok(Some(ChunkFormat::Packed(_)) | None) => {
                note_chunk_read(caller, "cache", "miss");
                Ok(None)
            }
            Err(error) => {
                note_chunk_read(caller, "cache", "error");
                Err(error)
            }
        }
    }

    /// Chunk of the data with `data_commitment` at a tx-relative offset.
    ///
    /// A point lookup: the data commitment fixes the root and the data size.
    /// Local storage modules for `ledger` are first and return packed bytes.
    /// The node chunk cache is the fallback and returns unpacked bytes, so a
    /// node with no assignment can still serve a body it cached.
    /// `Ok(None)` when the offset is outside `[0, chunk_count)` or the
    /// placement has no body. A stored chunk is returned only when the
    /// commitment of its `data_root` and `data_size`, and its `tx_offset`,
    /// are the requested placement.
    /// A storage read error is returned when no source holds the chunk.
    pub fn get_chunk_by_commitment(
        &self,
        ledger: DataLedger,
        data_commitment: DataCommitment,
        data_tx_offset: TxChunkOffset,
    ) -> eyre::Result<Option<ChunkFormat>> {
        index_read_metrics::with_caller(SERVE_DATA_ROOT, || {
            self.commitment_in_caller(ledger, data_commitment, data_tx_offset)
        })
    }

    /// Unpacked chunk of the data with `data_commitment` at a tx-relative offset.
    ///
    /// This uses the same storage-module and cache lookup as
    /// [`Self::get_chunk_by_commitment`]. A packed storage-module hit is
    /// unpacked before it is returned.
    pub fn get_unpacked_chunk_by_commitment(
        &self,
        ledger: DataLedger,
        data_commitment: DataCommitment,
        data_tx_offset: TxChunkOffset,
    ) -> eyre::Result<Option<UnpackedChunk>> {
        self.get_chunk_by_commitment(ledger, data_commitment, data_tx_offset)?
            .map(|chunk| match chunk {
                ChunkFormat::Unpacked(chunk) => Ok(chunk),
                ChunkFormat::Packed(chunk) => unpack_packed(&self.config, &chunk),
            })
            .transpose()
    }

    fn commitment_in_caller(
        &self,
        ledger: DataLedger,
        requested_commitment: DataCommitment,
        data_tx_offset: TxChunkOffset,
    ) -> eyre::Result<Option<ChunkFormat>> {
        debug!(
            "getting ledger: {:?}, data_commitment: {}, offset: {}",
            &ledger, &requested_commitment, &data_tx_offset
        );
        let chunk_size = self.config.consensus.chunk_size;
        let geometry = self.config.data_tree_geometry();
        let mut found: Option<ChunkFormat> = None;
        // map hashes to SMs
        let binding = self.storage_modules_guard.read();
        let sms = binding
            .iter()
            .filter(|sm| {
                sm.partition_assignment()
                    .and_then(|assignment| assignment.ledger_id)
                    == Some(ledger as u32)
            })
            .collect::<Vec<_>>();
        // A real read error is not a hole. That includes an index read.
        // A hit still wins. With no hit, the last error is returned.
        let mut disk_error: Option<eyre::Report> = None;

        'modules: for sm in sms {
            // One read of this commitment's placements. `generate_full_chunk`
            // stamps `data_root`, `data_size` and `tx_offset` from the interval
            // that holds the partition offset; those values are checked below.
            let data_root_infos = match read_data_root_placements(sm, requested_commitment) {
                Ok(infos) => infos,
                Err(error) => {
                    debug!(error = %error, "data_commitment index read failed");
                    disk_error = Some(error);
                    continue;
                }
            };
            for info in &data_root_infos {
                if !tx_offset_within_data_size(data_tx_offset, info.data_size, chunk_size) {
                    continue;
                }
                let Some(partition_offset) = partition_offset_for_placement(
                    info.start_offset,
                    data_tx_offset,
                    sm.partition_chunks(),
                ) else {
                    continue;
                };
                match sm.generate_full_chunk(partition_offset) {
                    Ok(Some(packed)) => {
                        let chunk_commitment =
                            data_commitment(&geometry, packed.data_root, packed.data_size);
                        if chunk_commitment != requested_commitment
                            || packed.tx_offset != data_tx_offset
                            || packed.data_size != info.data_size
                        {
                            debug!(
                                requested_commitment = %requested_commitment,
                                requested_tx_offset = %data_tx_offset,
                                %chunk_commitment,
                                chunk_tx_offset = %packed.tx_offset,
                                chunk_data_size = packed.data_size,
                                placement_data_size = info.data_size,
                                %partition_offset,
                                "data_commitment chunk does not match the requested placement"
                            );
                            continue;
                        }
                        found = Some(ChunkFormat::Packed(packed));
                        break 'modules;
                    }
                    // No body at this placement. A later placement or the cache
                    // may still hold it.
                    Ok(None) => continue,
                    Err(error) if missing_on_disk(&error) => continue,
                    Err(error) => {
                        debug!(
                            error = %error,
                            %partition_offset,
                            "data_commitment chunk read failed"
                        );
                        disk_error = Some(error);
                    }
                }
            }
        }
        drop(binding);

        // Fall back to the node chunk cache. Non-assignees often never have an SM
        // for this ledger/slot, but may still hold the body after POST /chunk
        // (long enough to generate an ingress proof and to serve residual holes).
        if found.is_none() {
            found = self.get_chunk_from_cache(requested_commitment, data_tx_offset)?;
        }
        match (found, disk_error) {
            (Some(chunk), _) => Ok(Some(chunk)),
            (None, Some(error)) => Err(error),
            (None, None) => Ok(None),
        }
    }

    /// Unpacked body from `CachedChunks` / `CachedDataRoots`.
    ///
    /// `Ok(None)` when the data commitment is missing, the offset is outside
    /// `[0, chunk_count(data_size))`, the offset is not indexed, or the body
    /// was pruned. The response `data_root`, `data_size`, and `tx_offset` are
    /// the index key and `CachedDataRoots`, which is what the count check uses.
    fn get_chunk_from_cache(
        &self,
        data_commitment: DataCommitment,
        data_tx_offset: TxChunkOffset,
    ) -> eyre::Result<Option<ChunkFormat>> {
        #[cfg(test)]
        if CACHE_READ_FAULT.with(std::cell::Cell::get) == Some(*data_tx_offset) {
            return Err(eyre::eyre!("injected cache read error"));
        }
        let geometry = self.config.data_tree_geometry();
        self.db
            .view_cache_eyre(|tx| {
                cached_unpacked_chunk(tx, data_commitment, data_tx_offset, &geometry)
            })
            .map(|maybe| maybe.map(ChunkFormat::Unpacked))
    }

    /// Ledger start offsets of the placements of `data_commitment`, from the
    /// first local storage module that has one.
    pub fn get_ledger_offsets_for_commitment(
        &self,
        ledger: DataLedger,
        data_commitment: DataCommitment,
    ) -> eyre::Result<Option<Vec<u64>>> {
        debug!(
            "getting ledger: {:?}, data_commitment: {}",
            &ledger, &data_commitment
        );

        // get all SMs for this ledger
        let binding = self.storage_modules_guard.read();
        let sms = binding
            .iter()
            .filter(|sm| {
                sm.partition_assignment()
                    .and_then(|assignment| assignment.ledger_id)
                    == Some(ledger as u32)
            })
            .collect::<Vec<_>>();

        // The commitment binds the data size, so every placement found here has it.

        // An index error is not proof the root is absent. A later module may
        // still hold it. Return that error only when none does. A module with
        // no ledger range cannot be translated, so it is skipped.
        let mut disk_error: Option<eyre::Report> = None;
        // find a SM that contains this commitment, return the start_offsets once we find it
        for sm in sms {
            let sm_range_start = match sm.get_storage_module_ledger_offsets() {
                Ok(range) => range.start(),
                Err(error) => {
                    debug!(
                        error = %error,
                        "storage module has no ledger range; skipping it"
                    );
                    continue;
                }
            };
            let data_root_infos = match read_data_root_placements(sm, data_commitment) {
                Ok(infos) => infos,
                Err(error) => {
                    debug!(error = %error, "data_commitment index read failed");
                    disk_error = Some(error);
                    continue;
                }
            };
            let mapped_offsets = data_root_infos
                .iter()
                .filter_map(|info| {
                    checked_add_i32_u64(*info.start_offset, sm_range_start.into())
                    // translate into ledger-relative space
                })
                .collect::<Vec<_>>();

            if !mapped_offsets.is_empty() {
                return Ok(Some(mapped_offsets));
            }
        }
        match disk_error {
            Some(error) => Err(error),
            None => Ok(None),
        }
    }

    /// Stored data paths for `[chunk_start, chunk_end)`, with no chunk body.
    ///
    /// A path depends only on the data, so every local storage module on any
    /// ledger can supply it. The chunk cache is read last, because its row
    /// also decodes the body. Each path is checked against the commitment: a
    /// damaged path is a miss, and an assignment change cannot give a wrong one.
    ///
    /// `Ok(None)` when the range is past `data_size`, or when a chunk has no
    /// path and no source failed for it. An error when each chunk with no path
    /// had a failed source, when the range is empty or longer than
    /// [`MAX_CHUNK_RECEIPT_CHUNKS`], or when more than
    /// [`MAX_CACHED_CHUNK_RECEIPT_CHUNKS`] chunks would be read from the chunk
    /// cache, including a slot a module failed to read
    /// ([`CachedChunkReceiptLimit`]), or when the placement
    /// search stops early and a requested path is still missing
    /// ([`PlacementSearchIncomplete`]).
    pub fn get_stored_chunk_paths(
        &self,
        data_commitment: DataCommitment,
        data_size: u64,
        chunk_start: u32,
        chunk_end: u32,
    ) -> eyre::Result<Option<Vec<Vec<u8>>>> {
        if chunk_end <= chunk_start {
            return Err(eyre::eyre!("chunk range is empty"));
        }
        let count = chunk_end - chunk_start;
        if count > MAX_CHUNK_RECEIPT_CHUNKS {
            return Err(eyre::eyre!(
                "chunk range is longer than {MAX_CHUNK_RECEIPT_CHUNKS} chunks"
            ));
        }
        let chunk_size = self.config.consensus.chunk_size;
        let Ok(chunk_count) = data_size_to_chunk_count(data_size, chunk_size) else {
            return Ok(None);
        };
        if chunk_end > chunk_count {
            return Ok(None);
        }

        let geometry = self.config.data_tree_geometry();
        let mut slots: Vec<_> = (0..count).map(|_| PathSlot::Missing).collect();
        // Clone the module list and drop the guard before any index read.
        let modules: Vec<_> = self.storage_modules_guard.read().iter().cloned().collect();
        let mut scan = PlacementScan {
            rows: 0,
            stopped_early: false,
        };
        index_read_metrics::with_caller(SERVE_CHUNK_PATH, || {
            for sm in &modules {
                if path_slots_full(&slots) || scan.stopped_early {
                    break;
                }
                self.fill_stored_paths_from_module(
                    sm,
                    data_commitment,
                    data_size,
                    chunk_start,
                    &geometry,
                    &mut slots,
                    &mut scan,
                );
            }
        });
        // Every slot without a path is read from the cache, including one a
        // module failed to read. If more than 16 are still missing, skip the
        // cache: a stopped search returns 503, a finished search returns 400.
        if cache_read_slots(&slots) > MAX_CACHED_CHUNK_RECEIPT_CHUNKS {
            return Err(if scan.stopped_early {
                PlacementSearchIncomplete.into()
            } else {
                CachedChunkReceiptLimit.into()
            });
        }
        if !path_slots_full(&slots) {
            self.fill_stored_paths_from_cache(
                data_commitment,
                data_size,
                chunk_start,
                &geometry,
                &mut slots,
            );
        }
        // A blocked slot that the cache did not fill is still missing. A
        // finished search keeps its read error.
        if scan.stopped_early && !path_slots_full(&slots) {
            return Err(PlacementSearchIncomplete.into());
        }
        paths_from_slots(slots)
    }

    /// Fill `slots` from one module. Pages of placements. Stop when every slot is found.
    fn fill_stored_paths_from_module(
        &self,
        sm: &crate::StorageModule,
        data_commitment: DataCommitment,
        data_size: u64,
        chunk_start: u32,
        geometry: &irys_types::data_tree::Geometry,
        slots: &mut [PathSlot],
        scan: &mut PlacementScan,
    ) {
        let partition_chunks = sm.partition_chunks();
        let mut seen_starts = BTreeSet::new();
        for submodule in 0..sm.submodule_count() {
            let mut after: Option<Vec<u8>> = None;
            loop {
                if path_slots_full(slots) || scan.stopped_early {
                    return;
                }
                let room = MAX_PLACEMENT_ROWS_PER_RECEIPT.saturating_sub(scan.rows);
                if room == 0 {
                    scan.stopped_early = true;
                    return;
                }
                let limit = usize::try_from(room)
                    .unwrap_or(usize::MAX)
                    .min(PLACEMENT_ROW_PAGE);
                let page = match sm.data_root_info_page_at(
                    submodule,
                    data_commitment,
                    after.as_deref(),
                    limit,
                ) {
                    Ok(Some(page)) => page,
                    Ok(None) => break,
                    Err(error) => {
                        debug!(error = %error, "data_commitment index read failed");
                        block_missing_slots(slots, error.to_string());
                        break;
                    }
                };
                for info in page.rows {
                    if path_slots_full(slots) {
                        return;
                    }
                    if info.data_size != data_size || !seen_starts.insert(info.start_offset.0) {
                        continue;
                    }
                    let mut offsets = Vec::new();
                    let mut by_offset = BTreeMap::new();
                    for (index, slot) in slots.iter().enumerate() {
                        if matches!(slot, PathSlot::Found(_)) {
                            continue;
                        }
                        let Some(tx_offset) = tx_offset_at(chunk_start, index) else {
                            continue;
                        };
                        let Some(partition_offset) = partition_offset_for_placement(
                            info.start_offset,
                            tx_offset,
                            partition_chunks,
                        ) else {
                            continue;
                        };
                        offsets.push(partition_offset);
                        by_offset.insert(partition_offset, (index, tx_offset));
                    }
                    if offsets.is_empty() {
                        continue;
                    }
                    let read = sm.read_data_paths_at(&offsets);
                    for (offset, path) in read.paths {
                        let Some(&(index, tx_offset)) = by_offset.get(&offset) else {
                            continue;
                        };
                        if verify_data_chunk_path(
                            geometry,
                            data_commitment,
                            data_size,
                            tx_offset,
                            &path,
                        )
                        .is_ok()
                        {
                            slots[index] = PathSlot::Found(path);
                        }
                    }
                    for (offset, error) in read.errors {
                        if let Some(&(index, _)) = by_offset.get(&offset) {
                            block_slot(&mut slots[index], error);
                        }
                    }
                }
                // The look-ahead key is not charged. The next page charges it
                // when that page reads it. A key or a value that does not
                // decode is still charged. A page error charges the rows
                // read before it.
                scan.rows = scan.rows.saturating_add(page.data_root_rows_read);
                #[cfg(test)]
                note_placement_rows_charged(page.data_root_rows_read);
                if let Some(error) = page.error {
                    debug!(error = %error, "data_commitment index read failed");
                    block_missing_slots(slots, error.to_string());
                    break;
                }
                if !page.more {
                    break;
                }
                // RocksDB sets the resume key whenever more rows exist,
                // including a page of only undecodable keys. An engine that
                // cannot name the next row stops here.
                let Some(resume_key) = page.resume_key else {
                    scan.stopped_early = true;
                    return;
                };
                after = Some(resume_key);
            }
        }
    }

    /// One cache read for every slot that is still missing.
    ///
    /// `CachedChunks` stores the optional body before the path, so a present
    /// body is decoded with the row and then ignored. A cache miss on a slot
    /// that no source failed for is decisive: the range is missing. A miss on
    /// a slot that already failed does not clear that error.
    fn fill_stored_paths_from_cache(
        &self,
        data_commitment: DataCommitment,
        data_size: u64,
        chunk_start: u32,
        geometry: &irys_types::data_tree::Geometry,
        slots: &mut [PathSlot],
    ) {
        let outcome = self.db.view_cache_eyre(|tx| {
            for (index, slot) in slots.iter_mut().enumerate() {
                if matches!(slot, PathSlot::Found(_)) {
                    continue;
                }
                let Some(tx_offset) = tx_offset_at(chunk_start, index) else {
                    continue;
                };
                #[cfg(test)]
                if CACHE_READ_FAULT.with(std::cell::Cell::get) == Some(*tx_offset) {
                    block_slot(slot, "injected cache read error".to_string());
                    continue;
                }
                let path = match cached_path_row(tx, data_commitment, tx_offset) {
                    Ok(path) => path,
                    Err(error) => {
                        debug!(error = %error, %tx_offset, "cached chunk path read failed");
                        block_slot(slot, error.to_string());
                        continue;
                    }
                };
                match path {
                    Some(path)
                        if verify_data_chunk_path(
                            geometry,
                            data_commitment,
                            data_size,
                            tx_offset,
                            &path,
                        )
                        .is_ok() =>
                    {
                        *slot = PathSlot::Found(path);
                    }
                    // The range is missing. Do not read the other rows.
                    _ if matches!(slot, PathSlot::Missing) => return Ok(()),
                    _ => {}
                }
            }
            Ok(())
        });
        if let Err(error) = outcome {
            debug!(error = %error, "cached chunk path transaction failed");
            block_missing_slots(slots, error.to_string());
        }
    }
}

/// One chunk of a range lookup. `Blocked` keeps the first error for that chunk.
enum PathSlot {
    Missing,
    Blocked(String),
    Found(Vec<u8>),
}

fn tx_offset_at(chunk_start: u32, index: usize) -> Option<TxChunkOffset> {
    let index = u32::try_from(index).ok()?;
    chunk_start.checked_add(index).map(TxChunkOffset::from)
}

fn path_slots_full(slots: &[PathSlot]) -> bool {
    slots.iter().all(|slot| matches!(slot, PathSlot::Found(_)))
}

/// Slots the cache fill would read. A module error still reads the cache.
fn cache_read_slots(slots: &[PathSlot]) -> u32 {
    u32::try_from(
        slots
            .iter()
            .filter(|slot| !matches!(slot, PathSlot::Found(_)))
            .count(),
    )
    .unwrap_or(u32::MAX)
}

/// Keep the first error. A slot that already failed is left as it is.
fn block_slot(slot: &mut PathSlot, error: String) {
    if matches!(slot, PathSlot::Missing) {
        *slot = PathSlot::Blocked(error);
    }
}

fn block_missing_slots(slots: &mut [PathSlot], error: String) {
    for slot in slots {
        block_slot(slot, error.clone());
    }
}

fn paths_from_slots(slots: Vec<PathSlot>) -> eyre::Result<Option<Vec<Vec<u8>>>> {
    if slots.iter().any(|slot| matches!(slot, PathSlot::Missing)) {
        return Ok(None);
    }
    if let Some(error) = slots.iter().find_map(|slot| match slot {
        PathSlot::Blocked(error) => Some(error.clone()),
        PathSlot::Missing | PathSlot::Found(_) => None,
    }) {
        return Err(eyre::eyre!(error));
    }
    Ok(Some(
        slots
            .into_iter()
            .map(|slot| match slot {
                PathSlot::Found(path) => path,
                PathSlot::Missing | PathSlot::Blocked(_) => {
                    unreachable!("missing and blocked slots returned above")
                }
            })
            .collect(),
    ))
}

fn cached_path_row(
    tx: &irys_database::scoped_tx::ScopedTx<irys_database::scoped_tx::Cache>,
    data_commitment: DataCommitment,
    tx_offset: TxChunkOffset,
) -> eyre::Result<Option<Vec<u8>>> {
    let Some(meta) = cached_chunk_meta_by_offset(tx, data_commitment, tx_offset)? else {
        return Ok(None);
    };
    // The body sits before the path in the row, so this get decodes it.
    #[cfg(test)]
    note_cache_path_row_read();
    let Some(row) = tx.get::<CachedChunks>(meta.chunk_key)? else {
        eyre::bail!(
            "missing cached chunk row for key {} at offset {}",
            meta.chunk_key,
            tx_offset
        );
    };
    if row.data_commitment != data_commitment || row.tx_offset != tx_offset {
        return Ok(None);
    }
    Ok(Some(row.data_path.0))
}

/// `data_tx_offset` is inside `[0, chunk_count(data_size))`.
///
/// `data_size == 0` and a chunk count that does not fit in `u32` are out of range.
fn tx_offset_within_data_size(
    data_tx_offset: TxChunkOffset,
    data_size: u64,
    chunk_size: u64,
) -> bool {
    let Ok(chunk_count) = data_size_to_chunk_count(data_size, chunk_size) else {
        return false;
    };
    *data_tx_offset < chunk_count
}

/// Partition offset of one placement, or `None` when that sum falls outside the module.
///
/// `start_offset` is negative when the transaction began in an earlier partition.
fn partition_offset_for_placement(
    start_offset: RelativeChunkOffset,
    data_tx_offset: TxChunkOffset,
    num_chunks_in_partition: u64,
) -> Option<PartitionChunkOffset> {
    let relative = i64::from(start_offset.0) + i64::from(*data_tx_offset);
    let relative = u64::try_from(relative).ok()?;
    if relative >= num_chunks_in_partition {
        return None;
    }
    u32::try_from(relative).ok().map(PartitionChunkOffset::from)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, RwLock};

    use crate::{StorageModule, StorageModuleInfo};

    use super::*;
    use irys_database::{cache_chunk, cache_data_root};
    use irys_packing::unpack_with_entropy;
    use irys_testing_utils::utils::TempDirBuilder;
    use irys_types::DataRoot;
    use irys_types::{
        Base64, Config, ConsensusConfig, DataTransaction, DataTransactionHeader,
        DataTransactionLedger, H256, LedgerChunkOffset, LedgerChunkRange, NodeConfig,
        PartitionChunkOffset, UnixTimestamp, UnpackedChunk, irys::IrysSigner,
        ledger_chunk_offset_ii, partition::PartitionAssignment, partition_chunk_offset_ie,
    };
    use nodit::interval::ii;
    use rand::Rng as _;

    #[test]
    fn missing_on_disk_matches_only_the_typed_hole() {
        let hole = eyre::Report::from(ChunkMissingOnDisk);
        assert!(missing_on_disk(&hole));
        assert!(missing_on_disk(&hole.wrap_err("outer context")));
        assert!(!missing_on_disk(&eyre::eyre!("some other failure")));
    }

    #[test]
    fn get_by_data_tx_offset_test() -> eyre::Result<()> {
        let (tmp_dir, config, storage_module) = opened_publish("get_by_data_tx_offset_test")?;
        let data_size = (config.consensus.chunk_size as f64 * 2.5).round() as usize;
        let mut data_bytes = vec![0_u8; data_size];
        rand::thread_rng().fill(&mut data_bytes[..]);
        let tx = signed_tx(&config, data_bytes.clone());
        index_placement(&storage_module, &tx, 49)?;
        let chunks = tx.data_chunks().unwrap();
        write_chunks(&storage_module, &chunks)?;
        storage_module.sync_pending_chunks()?;
        let provider = provider(
            config.clone(),
            storage_module,
            &tmp_dir.path().join("irys_db"),
        );
        for chunk in &chunks {
            assert_serves_packed(&provider, &config, chunk)?;
        }
        Ok(())
    }

    /// A node with no storage module still serves a cached body by data commitment.
    #[test]
    fn get_by_data_root_serves_from_chunk_cache_without_sm() -> eyre::Result<()> {
        let (tmp_dir, config) = opened_config("get_by_data_root_cache_test");
        let data_size = (config.consensus.chunk_size as f64 * 2.5).round() as usize;
        let mut data_bytes = vec![0_u8; data_size];
        rand::thread_rng().fill(&mut data_bytes[..]);
        let tx = signed_tx(&config, data_bytes.clone());
        let chunks = tx.data_chunks().unwrap();
        let data_commitment = tx.header.data_commitment(&config.data_tree_geometry());
        let db = create_test_db(&tmp_dir.path().join("irys_db"));
        cache_chunks(&db, &config, &tx, &chunks);
        let chunk_provider = make_provider(config, Vec::new(), db);

        for expected in &chunks {
            let served = chunk_provider
                .get_chunk_by_commitment(DataLedger::Submit, data_commitment, expected.tx_offset)?
                .expect("cache-backed data_root fetch should find body");
            let unpacked = served
                .as_unpacked()
                .expect("cache path returns ChunkFormat::Unpacked");
            assert_eq!(unpacked, *expected);
        }

        let missing = TxChunkOffset::from(99_u32);
        assert!(
            chunk_provider
                .get_chunk_by_commitment(DataLedger::Submit, data_commitment, missing)?
                .is_none()
        );
        Ok(())
    }

    /// The data size of a served chunk.
    fn served_size(chunk: &ChunkFormat) -> u64 {
        match chunk {
            ChunkFormat::Packed(packed) => packed.data_size,
            ChunkFormat::Unpacked(unpacked) => unpacked.data_size,
        }
    }

    /// The data size served at `offset` for the commitment of `data_root` and
    /// `data_size`, `None` for a miss.
    fn lookup_size(
        provider: &ChunkProvider,
        ledger: DataLedger,
        data_root: DataRoot,
        data_size: u64,
        offset: u32,
    ) -> eyre::Result<Option<u64>> {
        let data_commitment =
            data_commitment(&provider.config.data_tree_geometry(), data_root, data_size);
        let chunk = provider.get_chunk_by_commitment(
            ledger,
            data_commitment,
            TxChunkOffset::from(offset),
        )?;
        Ok(chunk.as_ref().map(served_size))
    }

    /// Two sizes of one data tree root are two data commitments. From the
    /// cache: each commitment serves its own size and its own chunks only.
    #[test]
    fn get_by_commitment_from_the_cache_with_two_sizes_of_one_root() -> eyre::Result<()> {
        let (tmp_dir, config) = opened_config("get_by_data_root_two_sizes");
        let chunk_size = config.consensus.chunk_size as usize;
        let bytes = patterned_bytes(0x21, chunk_size * 2);
        let short_tx = signed_tx(&config, bytes);
        let short_chunks = short_tx.data_chunks().unwrap();
        let data_root = short_tx.header.data_root;
        let short_size = short_tx.header.data_size;

        // Same root, one more chunk: a different commitment. Offsets 0 and 1
        // carry the same data_path as the short upload.
        let mut long_header = short_tx.header.clone();
        long_header.id = H256::random();
        long_header.data_size = (chunk_size * 3) as u64;
        let long_size = long_header.data_size;
        let mut long_chunks: Vec<UnpackedChunk> = short_chunks
            .iter()
            .cloned()
            .map(|chunk| UnpackedChunk {
                data_size: long_size,
                ..chunk
            })
            .collect();
        let tail = UnpackedChunk {
            data_root,
            data_size: long_size,
            data_path: Base64(vec![0x77; 4]),
            bytes: Base64(vec![0x5A; chunk_size]),
            tx_offset: TxChunkOffset::from(2_u32),
        };
        long_chunks.push(tail.clone());
        let geometry = config.data_tree_geometry();
        assert_ne!(
            short_tx.header.data_commitment(&geometry),
            long_header.data_commitment(&geometry)
        );

        let db = create_test_db(&tmp_dir.path().join("irys_db"));
        cache_chunks(&db, &config, &short_tx, &short_chunks);
        db.update_cache_eyre(|wtx| {
            cache_data_root(wtx, &long_header, None, &geometry)?;
            for chunk in &long_chunks {
                cache_chunk(wtx, chunk, &geometry)?;
            }
            Ok(())
        })?;
        let provider = make_provider(config, Vec::new(), db);
        let ledger = DataLedger::Submit;

        // An offset both sizes hold: each commitment serves its own size.
        assert_eq!(
            lookup_size(&provider, ledger, data_root, short_size, 1)?,
            Some(short_size)
        );
        assert_eq!(
            lookup_size(&provider, ledger, data_root, long_size, 1)?,
            Some(long_size)
        );
        let served = provider
            .get_chunk_by_commitment(
                ledger,
                data_commitment(&geometry, data_root, short_size),
                TxChunkOffset::from(1_u32),
            )?
            .expect("the short upload holds offset 1");
        assert_eq!(
            served.as_unpacked().expect("cache serves unpacked"),
            short_chunks[1]
        );

        // An offset only the long size holds.
        assert_eq!(
            lookup_size(&provider, ledger, data_root, long_size, 2)?,
            Some(long_size)
        );
        assert_eq!(
            lookup_size(&provider, ledger, data_root, short_size, 2)?,
            None
        );
        let served = provider
            .get_chunk_by_commitment(
                ledger,
                data_commitment(&geometry, data_root, long_size),
                TxChunkOffset::from(2_u32),
            )?
            .expect("the long upload holds offset 2");
        assert_eq!(served.as_unpacked().expect("cache serves unpacked"), tail);

        // No size holds offset 3.
        assert_eq!(
            lookup_size(&provider, ledger, data_root, long_size, 3)?,
            None
        );
        assert_eq!(
            lookup_size(&provider, ledger, data_root, short_size, 3)?,
            None
        );
        Ok(())
    }

    /// Two sizes of one data tree root placed in a storage module. Each
    /// commitment is a point lookup of its own placement.
    #[test]
    fn get_by_commitment_from_storage_with_two_sizes_of_one_root() -> eyre::Result<()> {
        let (tmp_dir, config, storage_module) = opened_publish("data_root_two_sizes_sm")?;
        let chunk_size = config.consensus.chunk_size as usize;

        // The real tree has three chunks. The short header claims the same
        // root with two chunks; its chunks 0 and 1 carry the same data_path.
        let bytes = patterned_bytes(0x63, chunk_size * 3);
        let long_tx = signed_tx(&config, bytes);
        let long_chunks = long_tx.data_chunks().unwrap();
        let data_root = long_tx.header.data_root;
        let long_size = long_tx.header.data_size;
        let mut short_header = long_tx.header.clone();
        short_header.id = H256::random();
        short_header.data_size = (chunk_size * 2) as u64;
        let short_size = short_header.data_size;
        let short_chunks: Vec<UnpackedChunk> = long_chunks[..2]
            .iter()
            .cloned()
            .map(|chunk| UnpackedChunk {
                data_size: short_size,
                ..chunk
            })
            .collect();

        let index_header = |header: &DataTransactionHeader, ledger_start: u64, chunks: u64| {
            let (_tx_root, proofs) = DataTransactionLedger::merklize_tx_root(
                header.ledger_id,
                std::slice::from_ref(header),
                config.consensus.chunk_size,
            )
            .expect("positive test tx size");
            let range = LedgerChunkRange(ledger_chunk_offset_ii!(
                ledger_start,
                ledger_start + chunks - 1
            ));
            storage_module.index_transaction_data(
                header,
                &proofs[0].proof,
                range,
                0,
                DataLedger::Publish,
            )
        };
        index_header(&long_tx.header, 10, 3)?;
        index_header(&short_header, 20, 2)?;
        write_chunks(&storage_module, &long_chunks)?;
        write_chunks(&storage_module, &short_chunks)?;
        storage_module.sync_pending_chunks()?;

        let provider = provider(config, storage_module, &tmp_dir.path().join("irys_db"));
        let ledger = DataLedger::Publish;

        // An offset both placements hold: each commitment serves its own size.
        assert_eq!(
            lookup_size(&provider, ledger, data_root, short_size, 1)?,
            Some(short_size)
        );
        assert_eq!(
            lookup_size(&provider, ledger, data_root, long_size, 1)?,
            Some(long_size)
        );

        // An offset only the long placement holds.
        assert_eq!(
            lookup_size(&provider, ledger, data_root, long_size, 2)?,
            Some(long_size)
        );
        assert_eq!(
            lookup_size(&provider, ledger, data_root, short_size, 2)?,
            None
        );
        Ok(())
    }

    /// Two adjacent placements. `data_tx_offset == chunk_count` of the first tx
    /// is the first byte of the next tx. That offset must not be served.
    #[test]
    fn out_of_range_data_tx_offset_does_not_serve_the_next_placement() -> eyre::Result<()> {
        let (tmp_dir, config, storage_module) = opened_publish("data_root_next_placement")?;
        let chunk_size = config.consensus.chunk_size as usize;

        let bytes_a = patterned_bytes(0xA1, chunk_size * 2);
        let bytes_b = patterned_bytes(0xB2, chunk_size * 2);
        let tx_a = signed_tx(&config, bytes_a.clone());
        let tx_b = signed_tx(&config, bytes_b);
        assert_ne!(tx_a.header.data_root, tx_b.header.data_root);
        assert_eq!(tx_a.data_chunks().unwrap().len(), 2);
        assert_eq!(tx_a.header.data_size, bytes_a.len() as u64);

        // First tx occupies ledger offsets 10..=11. The next tx starts at 12,
        // which is `start_offset + chunk_count` for the first tx.
        index_placement(&storage_module, &tx_a, 10)?;
        index_placement(&storage_module, &tx_b, 12)?;
        let chunks_a = tx_a.data_chunks().unwrap();
        let chunks_b = tx_b.data_chunks().unwrap();
        write_chunks(&storage_module, &chunks_a)?;
        write_chunks(&storage_module, &chunks_b)?;
        storage_module.sync_pending_chunks()?;

        let provider = provider(
            config.clone(),
            storage_module,
            &tmp_dir.path().join("irys_db"),
        );

        // Last valid chunk, and the neighbor's first chunk, are both stored.
        assert_serves_packed(&provider, &config, &chunks_a[1])?;
        assert_serves_packed(&provider, &config, &chunks_b[0])?;
        // First invalid offset of the first tx must not return the neighbor.
        assert_offset_absent(
            &provider,
            tx_a.header.data_commitment(&config.data_tree_geometry()),
            2,
        )?;

        Ok(())
    }

    /// `data_size` is not a multiple of `chunk_size`. The short final chunk is
    /// in range. The next offset is the following placement.
    #[test]
    fn partial_final_chunk_is_in_range_and_the_next_offset_is_not() -> eyre::Result<()> {
        let (tmp_dir, config, storage_module) = opened_publish("data_root_partial_chunk")?;
        let chunk_size = config.consensus.chunk_size as usize;
        let short_len = chunk_size / 2;
        let bytes_a = patterned_bytes(0x11, chunk_size * 2 + short_len);
        let bytes_b = patterned_bytes(0x22, chunk_size);
        let tx_a = signed_tx(&config, bytes_a.clone());
        let tx_b = signed_tx(&config, bytes_b);
        assert_eq!(tx_a.data_chunks().unwrap().len(), 3);
        assert_eq!(tx_a.header.data_size, bytes_a.len() as u64);

        // Offsets 20..=22 are the three chunks of A (the last is short).
        // Offset 23 is B, which `start + chunk_count` names.
        index_placement(&storage_module, &tx_a, 20)?;
        index_placement(&storage_module, &tx_b, 23)?;
        let chunks_a = tx_a.data_chunks().unwrap();
        let chunks_b = tx_b.data_chunks().unwrap();
        assert_eq!(chunks_a[2].bytes.0.len(), short_len);
        write_chunks(&storage_module, &chunks_a)?;
        write_chunks(&storage_module, &chunks_b)?;
        storage_module.sync_pending_chunks()?;

        let provider = provider(
            config.clone(),
            storage_module,
            &tmp_dir.path().join("irys_db"),
        );

        assert_serves_packed(&provider, &config, &chunks_a[2])?;
        assert_serves_packed(&provider, &config, &chunks_b[0])?;
        assert_offset_absent(
            &provider,
            tx_a.header.data_commitment(&config.data_tree_geometry()),
            3,
        )?;

        Ok(())
    }

    /// The same data commitment stored twice, back to back. An offset past
    /// `chunk_count` names the second placement's first chunk and must not
    /// be returned as if it were that offset.
    #[test]
    fn same_data_root_second_placement_does_not_extend_chunk_count() -> eyre::Result<()> {
        let (tmp_dir, config, storage_module) = opened_publish("data_root_two_placements")?;
        let chunk_size = config.consensus.chunk_size as usize;

        let bytes = patterned_bytes(0x42, chunk_size * 2);
        let tx = signed_tx(&config, bytes);
        assert_eq!(tx.data_chunks().unwrap().len(), 2);

        // Placements at 30..=31 and 32..=33. Offset 2 of the first placement
        // is partition offset 32, the second placement's chunk 0.
        index_placement(&storage_module, &tx, 30)?;
        index_placement(&storage_module, &tx, 32)?;
        let chunks = tx.data_chunks().unwrap();
        write_chunks(&storage_module, &chunks)?;
        storage_module.sync_pending_chunks()?;

        let data_root = tx.header.data_root;
        let provider = provider(
            config.clone(),
            storage_module,
            &tmp_dir.path().join("irys_db"),
        );

        assert_serves_packed(&provider, &config, &chunks[0])?;
        assert_serves_packed(&provider, &config, &chunks[1])?;
        let second_placement = provider
            .get_chunk_by_ledger_offset(DataLedger::Publish, LedgerChunkOffset::from(32_u64))?
            .ok_or_else(|| eyre::eyre!("second placement was not stored"))?;
        assert_eq!(second_placement.data_root, data_root);
        assert_eq!(second_placement.tx_offset, TxChunkOffset::from(0_u32));
        assert_offset_absent(
            &provider,
            tx.header.data_commitment(&config.data_tree_geometry()),
            2,
        )?;

        Ok(())
    }

    /// A cached body stored past `chunk_count(data_size)` is not served.
    /// The cache key is `(data_commitment, tx_offset)`, so this does not alias into
    /// another tx; the bound is the data size on `CachedDataRoots`.
    #[test]
    fn cache_does_not_serve_offset_past_data_size() -> eyre::Result<()> {
        let (tmp_dir, config) = opened_config("data_root_cache_bounds");
        let chunk_size = config.consensus.chunk_size as usize;
        let bytes = patterned_bytes(0x7C, chunk_size * 2);
        let tx = signed_tx(&config, bytes.clone());
        assert_eq!(tx.data_chunks().unwrap().len(), 2);
        let data_root = tx.header.data_root;
        let data_commitment = tx.header.data_commitment(&config.data_tree_geometry());
        let chunks = tx.data_chunks().unwrap();
        let past_end = TxChunkOffset::from(2_u32);

        let db = create_test_db(&tmp_dir.path().join("irys_db"));
        cache_chunks(&db, &config, &tx, &chunks);
        // Distinct data_path so the cache does not treat this as a duplicate
        // of a real chunk and skip the out-of-range index entry.
        db.update_cache_eyre(|wtx| {
            cache_chunk(
                wtx,
                &UnpackedChunk {
                    data_root,
                    data_size: bytes.len() as u64,
                    data_path: Base64(vec![0xEE, 0xEE, 0xEE, past_end.0 as u8]),
                    bytes: Base64(vec![0xFF; 4]),
                    tx_offset: past_end,
                },
                &config.data_tree_geometry(),
            )?;
            Ok(())
        })?;
        let chunk_provider = make_provider(config, Vec::new(), db);

        let last = chunk_provider
            .get_chunk_by_commitment(DataLedger::Submit, data_commitment, chunks[1].tx_offset)?
            .ok_or_else(|| eyre::eyre!("last valid cached chunk missing"))?;
        assert_eq!(
            last.as_unpacked().expect("cache returns unpacked"),
            chunks[1]
        );

        let served = chunk_provider.get_chunk_by_commitment(
            DataLedger::Submit,
            data_commitment,
            past_end,
        )?;
        if let Some(chunk) = served {
            eyre::bail!("cached offset {past_end} past data_size was served: {chunk:?}");
        }

        Ok(())
    }

    fn opened_config(prefix: &str) -> (irys_testing_utils::utils::tempfile::TempDir, Config) {
        let tmp = TempDirBuilder::new().prefix(prefix).with_tracing().build();
        let config = bounds_testing_config(tmp.path().to_path_buf());
        (tmp, config)
    }

    fn opened_publish(
        prefix: &str,
    ) -> eyre::Result<(
        irys_testing_utils::utils::tempfile::TempDir,
        Config,
        StorageModule,
    )> {
        let (tmp, config) = opened_config(prefix);
        let storage_module = testing_publish_module(&config)?;
        Ok((tmp, config, storage_module))
    }

    fn opened_span(
        prefix: &str,
        chunks: u64,
    ) -> (irys_testing_utils::utils::tempfile::TempDir, Config) {
        let tmp = TempDirBuilder::new().prefix(prefix).with_tracing().build();
        let config = testing_config(tmp.path().to_path_buf(), chunks);
        (tmp, config)
    }

    fn bounds_testing_config(base_path: std::path::PathBuf) -> Config {
        let node_config = NodeConfig {
            consensus: irys_types::ConsensusOptions::Custom(ConsensusConfig {
                chunk_size: 32,
                num_chunks_in_partition: 100,
                ..ConsensusConfig::testing()
            }),
            base_directory: base_path,
            ..NodeConfig::testing()
        };
        Config::new_with_random_peer_id(node_config)
    }

    fn testing_publish_module(config: &Config) -> eyre::Result<StorageModule> {
        let info = StorageModuleInfo {
            id: 0,
            partition_assignment: Some(PartitionAssignment::default()),
            submodules: vec![
                (partition_chunk_offset_ie!(0, 50), "hdd0".into()),
                (partition_chunk_offset_ie!(50, 100), "hdd1".into()),
            ],
        };
        let storage_module = StorageModule::new(&info, config)?;
        storage_module.pack_with_zeros();
        Ok(storage_module)
    }

    fn patterned_bytes(tag: u8, len: usize) -> Vec<u8> {
        (0..len)
            .map(|i| tag.wrapping_add((i % 251) as u8))
            .collect()
    }

    fn signed_tx(config: &Config, bytes: Vec<u8>) -> irys_types::DataTransaction {
        let irys = IrysSigner::random_signer(&config.consensus);
        let tx = irys.create_transaction(bytes, H256::zero()).unwrap();
        irys.sign_transaction(tx).unwrap()
    }

    fn index_placement(
        storage_module: &StorageModule,
        tx: &irys_types::DataTransaction,
        ledger_start: u64,
    ) -> eyre::Result<()> {
        let (_tx_root, proofs) = DataTransactionLedger::merklize_tx_root(
            tx.header.ledger_id,
            std::slice::from_ref(&tx.header),
            storage_module.config.consensus.chunk_size,
        )
        .expect("positive test tx size");
        let chunk_count = tx.data_chunks().unwrap().len() as u64;
        let range = LedgerChunkRange(ledger_chunk_offset_ii!(
            ledger_start,
            ledger_start + chunk_count - 1
        ));
        storage_module.index_transaction_data(
            &tx.header,
            &proofs[0].proof,
            range,
            0,
            DataLedger::Publish,
        )
    }

    fn unpacked_chunks_for(tx: &irys_types::DataTransaction) -> eyre::Result<Vec<UnpackedChunk>> {
        tx.data_chunks()
    }

    fn write_chunks(storage_module: &StorageModule, chunks: &[UnpackedChunk]) -> eyre::Result<()> {
        for chunk in chunks {
            storage_module.write_data_chunk(chunk)?;
        }
        Ok(())
    }

    fn provider(
        config: Config,
        storage_module: StorageModule,
        db_path: &std::path::Path,
    ) -> ChunkProvider {
        make_provider(
            config,
            vec![Arc::new(storage_module)],
            create_test_db(db_path),
        )
    }

    fn assert_serves_packed(
        provider: &ChunkProvider,
        config: &Config,
        expected: &UnpackedChunk,
    ) -> eyre::Result<()> {
        let Some(chunk) = provider.get_chunk_by_commitment(
            DataLedger::Publish,
            expected.data_commitment(&config.data_tree_geometry()),
            expected.tx_offset,
        )?
        else {
            eyre::bail!("missing chunk at tx offset {}", expected.tx_offset);
        };
        let packed = chunk
            .as_packed()
            .ok_or_else(|| eyre::eyre!("storage module path must return a packed chunk"))?;
        let unpacked_data = unpack_with_entropy(
            &packed,
            vec![0_u8; config.consensus.chunk_size as usize],
            config.consensus.chunk_size as usize,
        )?;
        let unpacked = UnpackedChunk {
            data_root: packed.data_root,
            data_size: packed.data_size,
            data_path: packed.data_path.clone(),
            bytes: Base64(unpacked_data),
            tx_offset: packed.tx_offset,
        };
        assert_eq!(&unpacked, expected);
        Ok(())
    }

    fn assert_offset_absent(
        provider: &ChunkProvider,
        data_commitment: DataCommitment,
        offset: u32,
    ) -> eyre::Result<()> {
        let served = provider.get_chunk_by_commitment(
            DataLedger::Publish,
            data_commitment,
            TxChunkOffset::from(offset),
        )?;
        if let Some(chunk) = served {
            eyre::bail!("tx offset {offset} of {data_commitment} was served: {chunk:?}");
        }
        Ok(())
    }

    fn create_test_db(path: &std::path::Path) -> DatabaseProvider {
        use irys_database::DatabaseProviderTestExt as _;

        DatabaseProvider::for_testing(path, &path.join("cache")).unwrap()
    }

    fn testing_config(base: std::path::PathBuf, num_chunks: u64) -> Config {
        let node_config = NodeConfig {
            consensus: irys_types::ConsensusOptions::Custom(ConsensusConfig {
                chunk_size: 32,
                num_chunks_in_partition: num_chunks,
                entropy_packing_iterations: 1,
                ..ConsensusConfig::testing()
            }),
            base_directory: base,
            ..NodeConfig::testing()
        };
        Config::new_with_random_peer_id(node_config)
    }

    fn one_chunk(config: &Config, byte: u8) -> (DataTransaction, Vec<u8>) {
        let data = vec![byte; config.consensus.chunk_size as usize];
        let signer = IrysSigner::random_signer(&config.consensus);
        let tx = signer
            .create_transaction(data.clone(), H256::zero())
            .unwrap();
        let tx = signer.sign_transaction(tx).unwrap();
        (tx, data)
    }

    fn index_one(sm: &StorageModule, tx: &DataTransaction, ledger_offset: u64) {
        // The path leaf must name the module ledger, not the header default.
        let ledger =
            DataLedger::try_from(sm.partition_assignment().unwrap().ledger_id.unwrap()).unwrap();
        let mut header = tx.header.clone();
        header.ledger_id = u32::from(ledger);
        let (_root, proofs) = DataTransactionLedger::merklize_tx_root(
            header.ledger_id,
            std::slice::from_ref(&header),
            sm.config.consensus.chunk_size,
        )
        .expect("positive test tx size");
        sm.index_transaction_data(
            &header,
            &proofs[0].proof,
            LedgerChunkRange(ledger_chunk_offset_ii!(ledger_offset, ledger_offset)),
            0,
            ledger,
        )
        .unwrap();
    }

    /// Name the chunk in the index without writing its bytes. A one-offset read
    /// then errors instead of reporting a hole.
    fn remember_data_path(
        sm: &StorageModule,
        partition_offset: PartitionChunkOffset,
        data_path: &Vec<u8>,
    ) {
        use irys_database::submodule::SubmoduleStore as _;

        let path_hash = UnpackedChunk::hash_data_path(data_path);
        let (_, submodule) = sm.get_submodule_for_offset(partition_offset).unwrap();
        submodule
            .db
            .update(|tx| {
                tx.write_data_path_updates(vec![(partition_offset, path_hash, data_path.clone())])
            })
            .unwrap();
    }

    fn cache_chunks(
        db: &DatabaseProvider,
        config: &Config,
        tx: &DataTransaction,
        chunks: &[UnpackedChunk],
    ) {
        let geometry = config.data_tree_geometry();
        db.update_cache_eyre(|wtx| {
            cache_data_root(wtx, &tx.header, None, &geometry)?;
            for chunk in chunks {
                cache_chunk(wtx, chunk, &geometry)?;
            }
            Ok(())
        })
        .unwrap();
    }

    fn cache_one(db: &DatabaseProvider, config: &Config, tx: &DataTransaction, data: &[u8]) {
        cache_chunks(
            db,
            config,
            tx,
            &[UnpackedChunk {
                data_root: tx.header.data_root,
                data_size: tx.header.data_size,
                data_path: tx.chunk_proof(TxChunkOffset::from(0_u32)).unwrap(),
                bytes: Base64(data.to_vec()),
                tx_offset: TxChunkOffset::from(0_u32),
            }],
        );
    }

    fn pack_entropy(sm: &StorageModule, config: &Config, offset: u32) {
        let chunk_size = config.consensus.chunk_size as usize;
        // The reader unpacks with the assignment's miner and packing.
        let assignment = sm.partition_assignment().expect("assigned partition");
        let mut entropy = Vec::with_capacity(chunk_size);
        irys_packing::capacity_single::compute_entropy_chunk(
            assignment.miner_address,
            u64::from(offset),
            assignment.partition_hash.0,
            assignment.packing.iterations(),
            chunk_size,
            &mut entropy,
            config.consensus.chain_id,
        );
        assert!(sm.write_chunk(
            PartitionChunkOffset::from(offset),
            entropy,
            crate::models::ChunkType::Entropy,
        ));
        sm.sync_pending_chunks().expect("entropy durable");
    }

    fn assigned(
        config: &Config,
        id: usize,
        slot: usize,
        name: &str,
        num_chunks: u32,
    ) -> StorageModule {
        let assignment = PartitionAssignment {
            slot_index: Some(slot),
            partition_hash: H256::repeat_byte(u8::try_from(slot).unwrap_or(1) + 1),
            ..PartitionAssignment::default()
        };
        let info = StorageModuleInfo {
            id,
            partition_assignment: Some(assignment),
            submodules: vec![(partition_chunk_offset_ie!(0, num_chunks), name.into())],
        };
        StorageModule::new(&info, config).unwrap()
    }

    fn make_provider(
        config: Config,
        modules: Vec<Arc<StorageModule>>,
        db: DatabaseProvider,
    ) -> ChunkProvider {
        let guard = StorageModulesReadGuard::new(Arc::new(RwLock::new(modules)));
        ChunkProvider::new(config, guard, db)
    }

    #[test]
    fn ledger_offset_without_a_storage_module_is_absent() {
        let (tmp, config) = opened_span("ledger-no-sm", 4);
        let db = create_test_db(&tmp.path().join("db"));
        let provider = make_provider(config, Vec::new(), db);

        let chunk = provider
            .get_chunk_by_ledger_offset(DataLedger::Publish, LedgerChunkOffset::from(0))
            .unwrap();
        assert!(chunk.is_none());
    }

    #[test]
    fn span_uses_the_cache_when_the_module_has_no_body() {
        let (tmp, config) = opened_span("ledger-cache-fallback", 4);
        let sm = assigned(&config, 0, 0, "hdd0", 4);
        let (tx, data) = one_chunk(&config, 7);
        index_one(&sm, &tx, 0);
        let sm = Arc::new(sm);

        let db = create_test_db(&tmp.path().join("db"));
        cache_one(&db, &config, &tx, &data);
        let provider = make_provider(config.clone(), vec![Arc::clone(&sm)], db);
        assert!(
            provider
                .get_chunk_by_ledger_offset(DataLedger::Publish, LedgerChunkOffset::from(0))
                .unwrap()
                .is_none(),
            "the ledger route does not pack a cached body"
        );

        let span = provider
            .get_unpacked_chunks_by_ledger_span(
                DataLedger::Publish,
                LedgerChunkOffset::from(0),
                LedgerChunkOffset::from(0),
            )
            .unwrap();
        assert_eq!(span.len(), 1);
        assert_eq!(span[0].1.bytes.0, data);

        let empty = create_test_db(&tmp.path().join("empty"));
        let provider = make_provider(config, vec![sm], empty);
        assert!(
            provider
                .get_chunk_by_ledger_offset(DataLedger::Publish, LedgerChunkOffset::from(0))
                .unwrap()
                .is_none()
        );
        assert!(
            provider
                .get_unpacked_chunks_by_ledger_span(
                    DataLedger::Publish,
                    LedgerChunkOffset::from(0),
                    LedgerChunkOffset::from(0),
                )
                .unwrap()
                .is_empty()
        );
    }

    /// An indexed offset with no body is a hole. The span omits it and
    /// counts a miss. A failed read stays an error.
    #[test]
    fn span_hole_is_a_miss() {
        let (tmp, config) = opened_span("span-hole-miss", 4);
        let sm = assigned(&config, 0, 0, "hdd0", 4);
        let (tx, _data) = one_chunk(&config, 3);
        index_one(&sm, &tx, 0);
        let offset = PartitionChunkOffset(0);
        remember_data_path(
            &sm,
            offset,
            &tx.chunk_proof(TxChunkOffset::from(0_u32)).unwrap().0,
        );
        let err = sm
            .generate_full_chunks(offset, offset)
            .expect_err("indexed chunk with no bytes");
        assert!(
            err.to_string()
                .contains("Could not find chunk bytes on disk"),
            "{err}"
        );
        assert!(missing_on_disk(&err), "{err}");

        let db = create_test_db(&tmp.path().join("db"));
        let provider = make_provider(config, vec![Arc::new(sm)], db);
        let _ = take_chunk_read_notes();
        let span = provider
            .get_unpacked_chunks_by_ledger_span(
                DataLedger::Publish,
                LedgerChunkOffset::from(0),
                LedgerChunkOffset::from(0),
            )
            .expect("a hole is absent, not a failed span");
        assert!(span.is_empty(), "{span:?}");
        let notes = take_chunk_read_notes();
        assert!(
            notes.contains(&("serve_span", "storage_module", "miss")),
            "a span hole was not a miss: {notes:?}"
        );
        assert!(
            !notes.contains(&("serve_span", "storage_module", "error")),
            "a span hole was counted as a read error: {notes:?}"
        );
    }

    #[test]
    fn span_skips_a_module_error_and_keeps_the_other_chunk() {
        let (tmp, config) = opened_span("span-skip-module-error", 4);
        let (hole_tx, hole_data) = one_chunk(&config, 3);
        let (good_tx, good_data) = one_chunk(&config, 9);

        let hole = assigned(&config, 0, 0, "hdd0", 4);
        index_one(&hole, &hole_tx, 3);
        let hole_offset = PartitionChunkOffset(3);
        remember_data_path(
            &hole,
            hole_offset,
            &hole_tx.chunk_proof(TxChunkOffset::from(0_u32)).unwrap().0,
        );
        let err = hole
            .generate_full_chunks(hole_offset, hole_offset)
            .expect_err("indexed chunk with no bytes");
        assert!(
            err.to_string()
                .contains("Could not find chunk bytes on disk"),
            "{err}"
        );

        let good = assigned(&config, 1, 1, "hdd1", 4);
        // Zero-fill packing does not match the entropy `unpack` recomputes.
        pack_entropy(&good, &config, 0);
        index_one(&good, &good_tx, 4);
        write_one(&good, &good_tx, &good_data);
        good.sync_pending_chunks().expect("sync");

        let db = create_test_db(&tmp.path().join("db"));
        cache_one(&db, &config, &hole_tx, &hole_data);
        let provider = make_provider(config, vec![Arc::new(hole), Arc::new(good)], db);
        let span = provider
            .get_unpacked_chunks_by_ledger_span(
                DataLedger::Publish,
                LedgerChunkOffset::from(3),
                LedgerChunkOffset::from(4),
            )
            .expect("a bad offset must not fail the span");
        assert_eq!(span.len(), 2);
        assert_eq!(*span[0].0, 3);
        assert_eq!(span[0].1.bytes.0, hole_data);
        assert_eq!(*span[1].0, 4);
        assert_eq!(span[1].1.bytes.0, good_data);

        assert!(
            provider
                .get_chunk_by_ledger_offset(DataLedger::Publish, LedgerChunkOffset::from(100))
                .unwrap()
                .is_none()
        );
        assert!(
            provider
                .get_chunk_by_ledger_offset(DataLedger::Publish, LedgerChunkOffset::from(3))
                .unwrap()
                .is_none(),
            "the ledger route does not pack a cached body"
        );
    }

    /// One cache read error in a span is that offset only. A single-offset
    /// caller still receives the error.
    #[test]
    fn span_omits_one_cache_read_error() -> eyre::Result<()> {
        struct ClearFault;
        impl Drop for ClearFault {
            fn drop(&mut self) {
                set_cache_read_fault(None);
            }
        }
        let _clear = ClearFault;

        let (tmp, config) = opened_span("span-cache-read-error", 4);
        let chunk_size = config.consensus.chunk_size as usize;
        let sm = assigned(&config, 0, 0, "hdd0", 4);
        let bytes = patterned_bytes(0x5A, chunk_size * 3);
        let tx = signed_tx(&config, bytes);
        assert_eq!(tx.data_chunks().unwrap().len(), 3);
        index_placement(&sm, &tx, 0)?;
        let chunks = tx.data_chunks().unwrap();

        let db = create_test_db(&tmp.path().join("db"));
        cache_chunks(&db, &config, &tx, &chunks);
        let provider = make_provider(config, vec![Arc::new(sm)], db);

        let _ = take_chunk_read_notes();
        set_cache_read_fault(Some(1));
        let span = provider
            .get_unpacked_chunks_by_ledger_span(
                DataLedger::Publish,
                LedgerChunkOffset::from(0),
                LedgerChunkOffset::from(2),
            )
            .expect("one cache fault must not fail the span");
        assert_eq!(span.len(), 2, "{span:?}");
        assert_eq!(*span[0].0, 0);
        assert_eq!(span[0].1.bytes.0, chunks[0].bytes.0);
        assert_eq!(*span[1].0, 2);
        assert_eq!(span[1].1.bytes.0, chunks[2].bytes.0);

        let notes = take_chunk_read_notes();
        assert!(
            notes.contains(&("serve_span", "cache", "error")),
            "cache/error was not recorded: {notes:?}"
        );
        assert_eq!(
            notes
                .iter()
                .filter(|note| **note == ("serve_span", "cache", "error"))
                .count(),
            1
        );

        let span_error = provider
            .get_unpacked_chunks_by_ledger_span(
                DataLedger::Publish,
                LedgerChunkOffset::from(1),
                LedgerChunkOffset::from(1),
            )
            .expect_err("a span whose only cache lookup fails returns the error");
        assert!(
            span_error.to_string().contains("injected cache read error"),
            "{span_error}"
        );

        let error = provider
            .get_chunk_by_commitment(
                DataLedger::Publish,
                tx.header
                    .data_commitment(&provider.config.data_tree_geometry()),
                TxChunkOffset::from(1),
            )
            .expect_err("a single-offset cache read still returns the error");
        assert!(
            error.to_string().contains("injected cache read error"),
            "{error}"
        );
        let kept = provider
            .get_chunk_by_commitment(
                DataLedger::Publish,
                tx.header
                    .data_commitment(&provider.config.data_tree_geometry()),
                TxChunkOffset::from(0),
            )?
            .expect("the neighboring offset is still served");
        assert_eq!(
            kept.as_unpacked().expect("cache returns unpacked").bytes.0,
            chunks[0].bytes.0
        );

        Ok(())
    }

    /// A placement-index error is not absence. An all-error span fails, while
    /// a span with a readable neighboring offset keeps that partial result.
    #[test]
    fn span_propagates_placement_index_errors() -> eyre::Result<()> {
        struct ClearFault;
        impl Drop for ClearFault {
            fn drop(&mut self) {
                set_placement_read_fault(None);
            }
        }
        let _clear = ClearFault;

        let (tmp, config) = opened_span("span-placement-read-error", 4);
        let chunk_size = config.consensus.chunk_size as usize;
        let sm = assigned(&config, 0, 0, "hdd0", 4);
        let bytes = patterned_bytes(0x6B, chunk_size * 2);
        let tx = signed_tx(&config, bytes);
        index_placement(&sm, &tx, 0)?;
        let chunks = unpacked_chunks_for(&tx)?;

        let db = create_test_db(&tmp.path().join("db"));
        cache_chunks(&db, &config, &tx, &chunks);
        let provider = make_provider(config, vec![Arc::new(sm)], db);

        set_placement_read_fault(Some(0));
        let error = provider
            .get_unpacked_chunks_by_ledger_span(
                DataLedger::Publish,
                LedgerChunkOffset::from(0),
                LedgerChunkOffset::from(0),
            )
            .expect_err("a span whose only placement lookup fails returns the error");
        assert!(
            error.to_string().contains("injected placement index error"),
            "{error}"
        );

        let partial = provider.get_unpacked_chunks_by_ledger_span(
            DataLedger::Publish,
            LedgerChunkOffset::from(0),
            LedgerChunkOffset::from(1),
        )?;
        assert_eq!(partial.len(), 1, "{partial:?}");
        assert_eq!(*partial[0].0, 1);
        assert_eq!(partial[0].1.bytes.0, chunks[1].bytes.0);

        Ok(())
    }

    /// During slot turnover two modules cover one ledger offset. Two failed
    /// reads of that one offset are one failed offset, so the span errors.
    #[test]
    fn span_errors_when_both_overlapping_modules_fail_one_offset() -> eyre::Result<()> {
        struct ClearFault;
        impl Drop for ClearFault {
            fn drop(&mut self) {
                set_placement_read_fault(None);
            }
        }
        let _clear = ClearFault;

        let (tmp, config) = opened_span("span-overlap-both-fail", 4);
        let old = assigned(&config, 0, 0, "hdd0", 4);
        let new = assigned(&config, 1, 0, "hdd1", 4);
        let db = create_test_db(&tmp.path().join("db"));
        let provider = make_provider(config, vec![Arc::new(old), Arc::new(new)], db);

        set_placement_read_fault(Some(0));
        let error = provider
            .get_unpacked_chunks_by_ledger_span(
                DataLedger::Publish,
                LedgerChunkOffset::from(0),
                LedgerChunkOffset::from(0),
            )
            .expect_err("an offset that no module could read returns the error");
        assert!(
            error.to_string().contains("injected placement index error"),
            "{error}"
        );
        Ok(())
    }

    /// During slot turnover two modules cover one ledger offset. When one
    /// module serves it, the other module's failed read does not fail the span.
    #[test]
    fn span_serves_an_offset_that_one_overlapping_module_reads() -> eyre::Result<()> {
        struct ClearFault;
        impl Drop for ClearFault {
            fn drop(&mut self) {
                set_placement_read_fault(None);
            }
        }
        let _clear = ClearFault;

        let (tmp, config) = opened_span("span-overlap-one-serves", 4);
        let serving = assigned(&config, 0, 0, "hdd0", 4);
        let failing = assigned(&config, 1, 0, "hdd1", 4);
        let (tx, bytes) = one_chunk(&config, 5);
        pack_entropy(&serving, &config, 0);
        index_one(&serving, &tx, 0);
        write_one(&serving, &tx, &bytes);
        serving.sync_pending_chunks()?;

        let db = create_test_db(&tmp.path().join("db"));
        let provider = make_provider(config, vec![Arc::new(serving), Arc::new(failing)], db);

        set_placement_read_fault(Some(0));
        let span = provider
            .get_unpacked_chunks_by_ledger_span(
                DataLedger::Publish,
                LedgerChunkOffset::from(0),
                LedgerChunkOffset::from(0),
            )
            .expect("the serving module's chunk is returned");
        assert_eq!(span.len(), 1, "{span:?}");
        assert_eq!(span[0].1.bytes.0, bytes);
        Ok(())
    }

    #[test]
    fn two_modules_on_one_slot_return_one_entry_per_offset() -> eyre::Result<()> {
        let (tmp, config) = opened_span("span-overlap-dedup", 4);
        let first = assigned(&config, 0, 0, "hdd0", 4);
        let second = assigned(&config, 1, 0, "hdd1", 4);
        let (tx, bytes) = one_chunk(&config, 5);
        for module in [&first, &second] {
            pack_entropy(module, &config, 0);
            index_one(module, &tx, 0);
            write_one(module, &tx, &bytes);
            module.sync_pending_chunks()?;
        }

        let db = create_test_db(&tmp.path().join("db"));
        let provider = make_provider(config, vec![Arc::new(first), Arc::new(second)], db);
        let span = provider.get_unpacked_chunks_by_ledger_span(
            DataLedger::Publish,
            LedgerChunkOffset::from(0),
            LedgerChunkOffset::from(0),
        )?;
        assert_eq!(span.len(), 1);
        assert_eq!(span[0].0, LedgerChunkOffset::from(0));
        assert_eq!(span[0].1.bytes.0, bytes);
        Ok(())
    }

    /// The only module that covers the span cannot read its ledger range.
    /// The span returns that error.
    #[test]
    fn span_errors_when_only_module_range_read_fails() {
        struct ClearFault;
        impl Drop for ClearFault {
            fn drop(&mut self) {
                set_module_range_read_fault(None);
            }
        }
        let _clear = ClearFault;

        let (tmp, config) = opened_span("span-module-range-read-error", 4);
        let module = assigned(&config, 0, 0, "hdd0", 4);
        set_module_range_read_fault(Some(module.id));
        let db = create_test_db(&tmp.path().join("db"));
        let provider = make_provider(config, vec![Arc::new(module)], db);

        let error = provider
            .get_unpacked_chunks_by_ledger_span(
                DataLedger::Publish,
                LedgerChunkOffset::from(0),
                LedgerChunkOffset::from(0),
            )
            .expect_err("a span whose only module range read fails returns the error");
        assert!(
            error
                .to_string()
                .contains("injected storage module range read error"),
            "{error}"
        );
    }

    /// One module cannot read its ledger range. The other module holds the
    /// offset and the span returns that copy.
    #[test]
    fn span_serves_an_offset_when_another_module_range_read_fails() -> eyre::Result<()> {
        struct ClearFault;
        impl Drop for ClearFault {
            fn drop(&mut self) {
                set_module_range_read_fault(None);
            }
        }
        let _clear = ClearFault;

        let (tmp, config) = opened_span("span-module-range-healthy-replica", 4);
        let serving = assigned(&config, 0, 0, "hdd0", 4);
        let failing = assigned(&config, 1, 0, "hdd1", 4);
        let (tx, bytes) = one_chunk(&config, 5);
        pack_entropy(&serving, &config, 0);
        index_one(&serving, &tx, 0);
        write_one(&serving, &tx, &bytes);
        serving.sync_pending_chunks()?;
        set_module_range_read_fault(Some(failing.id));

        let db = create_test_db(&tmp.path().join("db"));
        let provider = make_provider(config, vec![Arc::new(serving), Arc::new(failing)], db);
        let span = provider.get_unpacked_chunks_by_ledger_span(
            DataLedger::Publish,
            LedgerChunkOffset::from(0),
            LedgerChunkOffset::from(0),
        )?;

        assert_eq!(span.len(), 1, "{span:?}");
        assert_eq!(span[0].1.bytes.0, bytes);
        Ok(())
    }

    /// Four chunks at `u64::MAX / 4`: the start fits, the exclusive end does not.
    /// That offset is a failed read, not an empty span.
    #[test]
    fn span_errors_when_the_slot_end_overflows() {
        let (tmp, config) = opened_span("span-slot-end-overflow", 4);
        let chunks = 4_u64;
        let slot = usize::try_from(u64::MAX / chunks).expect("slot index fits");
        let start = (slot as u64) * chunks;
        assert!(
            start.checked_add(chunks).is_none(),
            "the fixture must overflow the exclusive end"
        );
        let module = StorageModule::new(
            &StorageModuleInfo {
                id: 0,
                partition_assignment: Some(PartitionAssignment {
                    slot_index: Some(slot),
                    partition_hash: H256::repeat_byte(9),
                    ..PartitionAssignment::default()
                }),
                submodules: vec![(partition_chunk_offset_ie!(0, 4), "hdd0".into())],
            },
            &config,
        )
        .expect("module with an overflowing slot");
        let db = create_test_db(&tmp.path().join("db"));
        let provider = make_provider(config, vec![Arc::new(module)], db);
        let _ = take_chunk_read_notes();

        let error = provider
            .get_unpacked_chunks_by_ledger_span(
                DataLedger::Publish,
                LedgerChunkOffset::from(start),
                LedgerChunkOffset::from(start),
            )
            .expect_err("a slot whose end overflows is a failed read");
        assert!(
            error.to_string().contains("ledger slot end overflow"),
            "{error}"
        );
        let notes = take_chunk_read_notes();
        assert!(
            notes.contains(&("serve_span", "storage_module", "error")),
            "an overflowing slot end was not a read error: {notes:?}"
        );
    }

    /// The requested offset sits in the overflowing slot. That read fails.
    #[test]
    fn point_read_of_an_offset_inside_an_overflowing_slot_is_an_error() {
        let (tmp, config) = opened_span("point-slot-end-overflow", 4);
        let chunks = 4_u64;
        let slot = usize::try_from(u64::MAX / chunks).expect("slot index fits");
        let start = (slot as u64) * chunks;
        assert!(
            start.checked_add(chunks).is_none(),
            "the fixture must overflow the exclusive end"
        );
        let module = StorageModule::new(
            &StorageModuleInfo {
                id: 0,
                partition_assignment: Some(PartitionAssignment {
                    slot_index: Some(slot),
                    partition_hash: H256::repeat_byte(9),
                    ..PartitionAssignment::default()
                }),
                submodules: vec![(partition_chunk_offset_ie!(0, 4), "hdd0".into())],
            },
            &config,
        )
        .expect("module with an overflowing slot");
        let db = create_test_db(&tmp.path().join("db"));
        let provider = make_provider(config, vec![Arc::new(module)], db);

        let error = provider
            .get_chunk_by_ledger_offset(DataLedger::Publish, LedgerChunkOffset::from(start))
            .expect_err("a point read inside an overflowing slot is a failed read");
        assert!(
            error.to_string().contains("ledger slot end overflow"),
            "{error}"
        );
    }

    /// Selection sees slot 0. The snapshot then shows a slot whose end does
    /// not fit and whose start is above the requested offset. That is a miss.
    #[test]
    fn point_read_misses_when_the_slot_moves_to_an_overflow_outside_the_offset() -> eyre::Result<()>
    {
        let (tmp, config) = opened_span("point-overflow-outside-offset", 4);
        let sm = Arc::new(assigned(&config, 0, 0, "hdd0", 4));
        let before = sm.partition_assignment().expect("assigned");
        let db = create_test_db(&tmp.path().join("db"));
        let provider = make_provider(config, vec![Arc::clone(&sm)], db);
        sm.pause_next_sync_at(
            crate::models::storage_module::SyncPausePoint::AfterServeModuleSelected,
        );
        let reading = Arc::clone(&sm);
        let overflow_slot = usize::try_from(u64::MAX / 4).expect("slot index fits");
        let result = std::thread::scope(|scope| {
            let (done_tx, done_rx) = std::sync::mpsc::channel();
            scope.spawn(move || {
                let result = provider
                    .get_chunk_by_ledger_offset(DataLedger::Publish, LedgerChunkOffset::from(0));
                let _ = done_tx.send(result);
            });
            struct Release<'a>(&'a StorageModule);
            impl Drop for Release<'_> {
                fn drop(&mut self) {
                    self.0.release_sync_pause();
                }
            }
            let _release = Release(&reading);
            assert!(
                reading.wait_for_sync_pause(std::time::Duration::from_secs(5)),
                "point read did not pause before the snapshot"
            );
            let mut moved = before;
            moved.slot_index = Some(overflow_slot);
            reading.set_memory_assignment(Some(moved));
            reading.release_sync_pause();
            done_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("point read finished")
        });
        match result {
            Ok(None) => Ok(()),
            other => {
                eyre::bail!(
                    "a slot move to an overflowing slot outside the offset must be a miss, got {other:?}"
                )
            }
        }
    }

    /// The overflowing slot is present. A different slot that holds the chunk
    /// still serves it.
    #[test]
    fn span_serves_a_healthy_copy_when_another_slot_end_overflows() -> eyre::Result<()> {
        let (tmp, config) = opened_span("span-overflow-healthy-replica", 4);
        let serving = assigned(&config, 0, 0, "hdd0", 4);
        let (tx, bytes) = one_chunk(&config, 5);
        pack_entropy(&serving, &config, 0);
        index_one(&serving, &tx, 0);
        write_one(&serving, &tx, &bytes);
        serving.sync_pending_chunks()?;

        let slot = usize::try_from(u64::MAX / 4).expect("slot index fits");
        let overflow = StorageModule::new(
            &StorageModuleInfo {
                id: 1,
                partition_assignment: Some(PartitionAssignment {
                    slot_index: Some(slot),
                    partition_hash: H256::repeat_byte(9),
                    ..PartitionAssignment::default()
                }),
                submodules: vec![(partition_chunk_offset_ie!(0, 4), "hdd1".into())],
            },
            &config,
        )
        .expect("module with an overflowing slot");
        let db = create_test_db(&tmp.path().join("db"));
        let provider = make_provider(config, vec![Arc::new(serving), Arc::new(overflow)], db);
        let span = provider.get_unpacked_chunks_by_ledger_span(
            DataLedger::Publish,
            LedgerChunkOffset::from(0),
            LedgerChunkOffset::from(0),
        )?;
        assert_eq!(span.len(), 1, "{span:?}");
        assert_eq!(span[0].1.bytes.0, bytes);
        Ok(())
    }

    /// One slot covers the start of the span and has no bytes. The next slot
    /// cannot read its range. An empty span would hide that read.
    #[test]
    fn span_errors_when_a_range_read_fails_beside_an_empty_slot() {
        struct ClearFault;
        impl Drop for ClearFault {
            fn drop(&mut self) {
                set_module_range_read_fault(None);
            }
        }
        let _clear = ClearFault;

        let (tmp, config) = opened_span("span-range-beside-empty", 4);
        let empty = assigned(&config, 0, 0, "hdd0", 4);
        let failing = assigned(&config, 1, 1, "hdd1", 4);
        set_module_range_read_fault(Some(failing.id));
        let db = create_test_db(&tmp.path().join("db"));
        let provider = make_provider(config, vec![Arc::new(empty), Arc::new(failing)], db);

        let error = provider
            .get_unpacked_chunks_by_ledger_span(
                DataLedger::Publish,
                LedgerChunkOffset::from(0),
                LedgerChunkOffset::from(7),
            )
            .expect_err("a range read beside an empty slot is not an empty span");
        assert!(
            error
                .to_string()
                .contains("injected storage module range read error"),
            "{error}"
        );
    }

    /// A module with no ledger slot is absent. That is not a failed range read.
    #[test]
    fn span_does_not_count_a_missing_slot_as_a_read_error() {
        let (tmp, config) = opened_span("span-no-slot-metric", 4);
        let module = assigned(&config, 0, 0, "hdd0", 4);
        let mut assignment = module.partition_assignment().expect("assigned");
        assignment.slot_index = None;
        module.set_memory_assignment(Some(assignment));
        let db = create_test_db(&tmp.path().join("db"));
        let provider = make_provider(config, vec![Arc::new(module)], db);
        let _ = take_chunk_read_notes();

        let span = provider
            .get_unpacked_chunks_by_ledger_span(
                DataLedger::Publish,
                LedgerChunkOffset::from(0),
                LedgerChunkOffset::from(0),
            )
            .expect("a missing slot is not a failed span");
        assert!(span.is_empty(), "{span:?}");
        let notes = take_chunk_read_notes();
        assert!(
            !notes.contains(&("serve_span", "storage_module", "error")),
            "a missing slot was counted as a read error: {notes:?}"
        );
    }

    /// The tx offset comes from the placement. A stored leaf note of 0, or one
    /// past `u32::MAX` chunks, does not change it and does not drop the offset.
    #[test]
    fn span_takes_the_tx_offset_from_the_placement_not_the_leaf_note() -> eyre::Result<()> {
        let (_tmp, config) = opened_span("span-placement-offset", 8);
        let sm = assigned(&config, 0, 0, "hdd0", 8);
        let (zero_note, bytes_zero) = one_chunk(&config, 1);
        let (wide_note, bytes_wide) = one_chunk(&config, 3);

        pack_entropy(&sm, &config, 0);
        pack_entropy(&sm, &config, 2);
        index_one(&sm, &zero_note, 0);
        index_one(&sm, &wide_note, 2);
        write_one(&sm, &zero_note, &bytes_zero);
        write_one(&sm, &wide_note, &bytes_wide);
        sm.sync_pending_chunks()?;

        let zero_path = leaf_path(0);
        let wide_path = leaf_path(leaf_byte_past_u32_chunks(config.consensus.chunk_size));
        remember_data_path(&sm, PartitionChunkOffset(0), &zero_path);
        remember_data_path(&sm, PartitionChunkOffset(2), &wide_path);

        let packed = sm.generate_full_chunks(PartitionChunkOffset(0), PartitionChunkOffset(2))?;
        let offsets: Vec<u32> = packed.keys().map(|offset| offset.0).collect();
        assert_eq!(offsets, vec![0, 2]);
        for (offset, path) in [(0, &zero_path), (2, &wide_path)] {
            let chunk = &packed[&PartitionChunkOffset(offset)];
            assert_eq!(
                chunk.data_path.0, *path,
                "offset {offset} serves its stored path"
            );
            assert_eq!(
                chunk.tx_offset,
                TxChunkOffset::from(0_u32),
                "offset {offset} is chunk 0 of its one-chunk placement"
            );
        }
        Ok(())
    }

    /// The span translates the ledger range, then reads. A same-identity slot
    /// move in that gap must not return the old slot's bytes under the old
    /// ledger offset.
    #[test]
    fn a_slot_move_between_span_translation_and_the_read_returns_nothing() -> eyre::Result<()> {
        let (tmp, config) = opened_span("span-slot-move", 8);
        let sm = assigned(&config, 0, 0, "hdd0", 8);
        let (tx, bytes) = one_chunk(&config, 1);
        pack_entropy(&sm, &config, 0);
        index_one(&sm, &tx, 0);
        write_one(&sm, &tx, &bytes);
        sm.sync_pending_chunks()?;
        let sm = Arc::new(sm);
        let before = sm.partition_assignment().expect("assigned");
        sm.pause_next_sync_at(
            crate::models::storage_module::SyncPausePoint::AfterLedgerTranslation,
        );
        let db = create_test_db(&tmp.path().join("db"));
        let provider = make_provider(config, vec![Arc::clone(&sm)], db);
        let reading = Arc::clone(&sm);
        let span = std::thread::scope(|scope| {
            let (tx, rx) = std::sync::mpsc::channel();
            scope.spawn(move || {
                let span = provider.get_unpacked_chunks_by_ledger_span(
                    DataLedger::Publish,
                    LedgerChunkOffset::from(0),
                    LedgerChunkOffset::from(0),
                );
                let _ = tx.send(span);
            });
            struct Release<'a>(&'a StorageModule);
            impl Drop for Release<'_> {
                fn drop(&mut self) {
                    self.0.release_sync_pause();
                }
            }
            // The assert panics on timeout. Drop releases a reader that pauses during the join.
            let _release = Release(&reading);
            assert!(
                reading.wait_for_sync_pause(std::time::Duration::from_secs(5)),
                "span did not pause after the ledger translation"
            );
            let mut moved = before;
            moved.slot_index = Some(1);
            assert_eq!(moved.entropy_identity(), before.entropy_identity());
            reading.set_memory_assignment(Some(moved));
            reading.release_sync_pause();
            rx.recv_timeout(std::time::Duration::from_secs(5))
                .expect("span finished")
        })?;
        eyre::ensure!(
            span.is_empty(),
            "a slot move between translation and the read returned {span:?}"
        );
        Ok(())
    }

    /// The cache lookup reads the live index after the assignment check.
    /// A slot move in that gap must not return the new slot's cached body
    /// under the old ledger offset.
    #[test]
    fn a_slot_move_before_the_span_cache_lookup_returns_nothing() -> eyre::Result<()> {
        let (tmp, config) = opened_span("span-cache-slot-move", 4);
        let sm = assigned(&config, 0, 0, "hdd0", 4);
        let (tx_a, bytes_a) = one_chunk(&config, 0xA1);
        let (tx_b, bytes_b) = one_chunk(&config, 0xB2);
        index_one(&sm, &tx_a, 0);
        let sm = Arc::new(sm);
        let before = sm.partition_assignment().expect("assigned");
        sm.pause_next_sync_at(
            crate::models::storage_module::SyncPausePoint::AfterSpanPreCacheCheck,
        );

        let db = create_test_db(&tmp.path().join("db"));
        cache_one(&db, &config, &tx_a, &bytes_a);
        cache_one(&db, &config, &tx_b, &bytes_b);
        let chunk_size = config.consensus.chunk_size;
        let provider = make_provider(config, vec![Arc::clone(&sm)], db);
        let reading = Arc::clone(&sm);
        let span = std::thread::scope(|scope| -> eyre::Result<_> {
            let (done_tx, done_rx) = std::sync::mpsc::channel();
            scope.spawn(move || {
                let span = provider.get_unpacked_chunks_by_ledger_span(
                    DataLedger::Publish,
                    LedgerChunkOffset::from(0),
                    LedgerChunkOffset::from(0),
                );
                let _ = done_tx.send(span);
            });
            struct Release<'a>(&'a StorageModule);
            impl Drop for Release<'_> {
                fn drop(&mut self) {
                    self.0.release_sync_pause();
                }
            }
            let _release = Release(&reading);
            eyre::ensure!(
                reading.wait_for_sync_pause(std::time::Duration::from_secs(5)),
                "span did not pause before the cache lookup"
            );
            let mut moved = before;
            moved.slot_index = Some(1);
            eyre::ensure!(
                moved.entropy_identity() == before.entropy_identity(),
                "the slot move changed the entropy identity"
            );
            // The index refuses a second data commitment on the same partition
            // offset. Wipe A's rows, then register B on slot 1. Partition
            // offset 0 of that slot is ledger offset 4.
            reading.reset()?;
            reading.set_memory_assignment(Some(moved));
            let (_root, proofs) = DataTransactionLedger::merklize_tx_root(
                DataLedger::Publish.get_id(),
                std::slice::from_ref(&tx_b.header),
                chunk_size,
            )?;
            reading.index_transaction_data(
                &tx_b.header,
                &proofs[0].proof,
                LedgerChunkRange(ledger_chunk_offset_ii!(4, 4)),
                0,
                DataLedger::Publish,
            )?;
            reading.release_sync_pause();
            done_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .map_err(|_| eyre::eyre!("span did not finish"))?
                .map_err(|error| eyre::eyre!("span failed: {error}"))
        })?;
        eyre::ensure!(
            span.is_empty(),
            "a slot move before the cache lookup returned a body under slot A's ledger offset: {span:?}"
        );
        Ok(())
    }

    /// The module is selected for Submit, then its ledger becomes Publish
    /// before the snapshot is captured. The same slot still covers the offset.
    /// Neither serve route may return that body for the Submit offset.
    #[test]
    fn a_ledger_change_before_the_span_snapshot_returns_nothing() -> eyre::Result<()> {
        let served = served_after_ledger_change(true, None)?;
        eyre::ensure!(
            !served,
            "span returned a body for the submit offset after the ledger change"
        );
        Ok(())
    }

    /// The single-offset route, same ledger change as the span test.
    #[test]
    fn a_ledger_change_before_the_offset_snapshot_returns_nothing() -> eyre::Result<()> {
        let served = served_after_ledger_change(false, None)?;
        eyre::ensure!(
            !served,
            "the offset route returned a body for the submit offset after the ledger change"
        );
        Ok(())
    }

    /// A slot move before the snapshot must return a miss on the same ledger.
    #[rstest::rstest]
    #[case(0, 1)]
    #[case(1, 0)]
    fn a_slot_move_on_the_same_ledger_before_the_offset_snapshot_returns_nothing(
        #[case] old_slot: usize,
        #[case] new_slot: usize,
    ) -> eyre::Result<()> {
        let served = served_after_ledger_change(false, Some((old_slot, new_slot)))?;
        eyre::ensure!(
            !served,
            "the offset route returned a body after the slot move"
        );
        Ok(())
    }

    /// `span` selects the span route. Otherwise the single-offset route.
    /// `slot_move` moves the slot on the same ledger instead of changing ledgers.
    fn served_after_ledger_change(
        span: bool,
        slot_move: Option<(usize, usize)>,
    ) -> eyre::Result<bool> {
        let (tmp, config) = opened_span("serve-ledger-change", 4);
        let old_slot = slot_move.map_or(0, |(old_slot, _)| old_slot);
        let ledger_offset = LedgerChunkOffset::from(old_slot as u64 * 4);
        let sm = assigned(&config, 0, old_slot, "hdd0", 4);
        let mut submit = sm.partition_assignment().expect("assigned");
        submit.ledger_id = Some(DataLedger::Submit as u32);
        sm.set_memory_assignment(Some(submit));
        let (tx, bytes) = one_chunk(&config, 0x11);
        pack_entropy(&sm, &config, 0);
        index_one(&sm, &tx, *ledger_offset);
        write_one(&sm, &tx, &bytes);
        sm.sync_pending_chunks()?;
        let sm = Arc::new(sm);
        let before = sm.partition_assignment().expect("assigned");
        let db = create_test_db(&tmp.path().join("db"));
        let provider = make_provider(config, vec![Arc::clone(&sm)], db);

        if span {
            let preview = provider.get_unpacked_chunks_by_ledger_span(
                DataLedger::Submit,
                ledger_offset,
                ledger_offset,
            )?;
            eyre::ensure!(
                preview.len() == 1 && preview[0].1.bytes.0 == bytes,
                "span did not serve the submit chunk before the ledger change: {preview:?}"
            );
        } else {
            let preview = provider.get_chunk_by_ledger_offset(DataLedger::Submit, ledger_offset)?;
            eyre::ensure!(
                preview.is_some(),
                "the offset route did not serve the submit chunk before the ledger change"
            );
        }

        sm.pause_next_sync_at(
            crate::models::storage_module::SyncPausePoint::AfterServeModuleSelected,
        );
        let reading = Arc::clone(&sm);
        std::thread::scope(|scope| -> eyre::Result<bool> {
            let (done_tx, done_rx) = std::sync::mpsc::channel();
            scope.spawn(move || {
                let served = if span {
                    provider
                        .get_unpacked_chunks_by_ledger_span(
                            DataLedger::Submit,
                            ledger_offset,
                            ledger_offset,
                        )
                        .map(|chunks| !chunks.is_empty())
                } else {
                    provider
                        .get_chunk_by_ledger_offset(DataLedger::Submit, ledger_offset)
                        .map(|chunk| chunk.is_some())
                };
                let _ = done_tx.send(served);
            });
            struct Release<'a>(&'a StorageModule);
            impl Drop for Release<'_> {
                fn drop(&mut self) {
                    self.0.release_sync_pause();
                }
            }
            let _release = Release(&reading);
            eyre::ensure!(
                reading.wait_for_sync_pause(std::time::Duration::from_secs(5)),
                "serve did not pause before the snapshot capture"
            );
            let mut moved = before;
            if let Some((_, new_slot)) = slot_move {
                moved.slot_index = Some(new_slot);
            } else {
                moved.ledger_id = Some(DataLedger::Publish as u32);
            }
            eyre::ensure!(
                moved.entropy_identity() == before.entropy_identity(),
                "the assignment change moved the entropy identity"
            );
            reading.set_memory_assignment(Some(moved));
            reading.release_sync_pause();
            done_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .map_err(|_| eyre::eyre!("serve did not finish"))?
                .map_err(|error| eyre::eyre!("serve failed: {error}"))
        })
    }

    /// A storage read error is not a hole. A hole stays absent. A span fails
    /// only when every offset in the request failed to read.
    #[test]
    fn storage_read_error_is_not_a_missing_chunk() -> eyre::Result<()> {
        let (tmp, config) = opened_span("chunk-read-error", 4);
        let broken = assigned(&config, 0, 0, "hdd0", 4);
        let (tx, data) = one_chunk(&config, 7);
        pack_entropy(&broken, &config, 0);
        index_one(&broken, &tx, 0);
        write_one(&broken, &tx, &data);
        broken.sync_pending_chunks()?;

        let (hole_tx, _) = one_chunk(&config, 3);
        index_one(&broken, &hole_tx, 1);

        let good = assigned(&config, 1, 1, "hdd1", 4);
        let (good_tx, good_data) = one_chunk(&config, 9);
        pack_entropy(&good, &config, 0);
        index_one(&good, &good_tx, 4);
        write_one(&good, &good_tx, &good_data);
        good.sync_pending_chunks()?;

        let db = create_test_db(&tmp.path().join("db"));
        let provider = make_provider(config.clone(), vec![Arc::new(broken), Arc::new(good)], db);

        assert!(
            provider
                .get_chunk_by_commitment(
                    DataLedger::Publish,
                    tx.header.data_commitment(&config.data_tree_geometry()),
                    TxChunkOffset::from(0),
                )?
                .is_some(),
            "the durable chunk is readable before the file is truncated"
        );
        assert!(
            provider
                .get_chunk_by_commitment(
                    DataLedger::Publish,
                    hole_tx.header.data_commitment(&config.data_tree_geometry()),
                    TxChunkOffset::from(0),
                )?
                .is_none(),
            "an indexed chunk with no body is a hole"
        );

        let chunks_path = config
            .node_config
            .base_directory
            .join("hdd0")
            .join("chunks.dat");
        std::fs::OpenOptions::new()
            .write(true)
            .open(&chunks_path)?
            .set_len(0)?;

        let err = provider
            .get_chunk_by_commitment(
                DataLedger::Publish,
                tx.header.data_commitment(&config.data_tree_geometry()),
                TxChunkOffset::from(0),
            )
            .expect_err("a disk read error is not a missing chunk");
        assert!(
            !err.to_string()
                .contains("Could not find chunk bytes on disk"),
            "{err}"
        );

        let span_err = provider
            .get_unpacked_chunks_by_ledger_span(
                DataLedger::Publish,
                LedgerChunkOffset::from(0),
                LedgerChunkOffset::from(0),
            )
            .expect_err("a span whose only offset failed to read");
        assert!(
            !span_err
                .to_string()
                .contains("Could not find chunk bytes on disk"),
            "{span_err}"
        );

        let mixed = provider.get_unpacked_chunks_by_ledger_span(
            DataLedger::Publish,
            LedgerChunkOffset::from(0),
            LedgerChunkOffset::from(4),
        )?;
        assert_eq!(mixed.len(), 1, "{mixed:?}");
        assert_eq!(*mixed[0].0, 4);
        assert_eq!(mixed[0].1.bytes.0, good_data);

        cache_one(&provider.db, &provider.config, &tx, &data);
        let cached = provider
            .get_chunk_by_commitment(
                DataLedger::Publish,
                tx.header.data_commitment(&config.data_tree_geometry()),
                TxChunkOffset::from(0),
            )?
            .expect("a cache hit is served when the disk read fails");
        assert_eq!(
            cached
                .as_unpacked()
                .expect("cache returns unpacked")
                .bytes
                .0,
            data
        );
        Ok(())
    }

    struct ClearIndexFault;
    impl Drop for ClearIndexFault {
        fn drop(&mut self) {
            set_data_root_index_faults(0);
        }
    }

    /// The first module's index read fails. The second holds the data commitment, so
    /// the chunk is served. With only the failing module, the error is returned.
    #[test]
    fn placement_scan_serves_a_later_module_after_an_index_error() -> eyre::Result<()> {
        let _clear = ClearIndexFault;
        let (tmp, config) = opened_span("placement-scan-later-module", 4);
        let (tx, data) = one_chunk(&config, 7);
        let broken = assigned(&config, 0, 0, "hdd0", 4);
        let good = assigned(&config, 1, 1, "hdd1", 4);
        pack_entropy(&good, &config, 0);
        index_one(&good, &tx, 4);
        write_one(&good, &tx, &data);
        good.sync_pending_chunks()?;
        let broken = Arc::new(broken);
        let good = Arc::new(good);

        set_data_root_index_faults(1);
        let only = make_provider(
            config.clone(),
            vec![Arc::clone(&broken)],
            create_test_db(&tmp.path().join("empty")),
        );
        let error = only
            .get_chunk_by_commitment(
                DataLedger::Publish,
                tx.header.data_commitment(&config.data_tree_geometry()),
                TxChunkOffset::from(0),
            )
            .expect_err("an index error with no later module and no cache is returned");
        assert!(
            error.to_string().contains("injected data root index error"),
            "{error}"
        );

        set_data_root_index_faults(1);
        let both = make_provider(
            config.clone(),
            vec![broken, good],
            create_test_db(&tmp.path().join("db")),
        );
        let served = both
            .get_chunk_by_commitment(
                DataLedger::Publish,
                tx.header.data_commitment(&config.data_tree_geometry()),
                TxChunkOffset::from(0),
            )
            .expect("a later module is tried after an index error")
            .expect("the later module holds the chunk");
        let packed = served
            .as_packed()
            .expect("a storage module returns packed bytes");
        let unpacked = unpack_packed(&config, &packed)?;
        assert_eq!(unpacked.bytes.0, data);
        assert_eq!(unpacked.data_root, tx.header.data_root);
        assert_eq!(*unpacked.tx_offset, 0);
        Ok(())
    }

    /// An index error is not a hole. The cache is still tried, and a hit is served.
    #[test]
    fn placement_scan_serves_the_cache_after_an_index_error() -> eyre::Result<()> {
        let _clear = ClearIndexFault;
        let (tmp, config) = opened_span("placement-scan-cache", 4);
        let (tx, data) = one_chunk(&config, 11);
        let broken = Arc::new(assigned(&config, 0, 0, "hdd0", 4));
        let db = create_test_db(&tmp.path().join("db"));
        cache_one(&db, &config, &tx, &data);
        let provider = make_provider(config, vec![broken], db);

        set_data_root_index_faults(1);
        let served = provider
            .get_chunk_by_commitment(
                DataLedger::Publish,
                tx.header
                    .data_commitment(&provider.config.data_tree_geometry()),
                TxChunkOffset::from(0),
            )
            .expect("the cache is tried after an index error")
            .expect("the cache holds the chunk");
        assert_eq!(
            served
                .as_unpacked()
                .expect("cache returns unpacked")
                .bytes
                .0,
            data
        );
        Ok(())
    }

    /// The first module's index read fails. A later module still reports the
    /// ledger offsets. With only the failing module, the error is returned.
    #[test]
    fn placement_scan_returns_later_ledger_offsets_after_an_index_error() -> eyre::Result<()> {
        let _clear = ClearIndexFault;
        let (tmp, config) = opened_span("placement-scan-offsets", 4);
        let (tx, _data) = one_chunk(&config, 9);
        let data_commitment = tx.header.data_commitment(&config.data_tree_geometry());
        let broken = Arc::new(assigned(&config, 0, 0, "hdd0", 4));
        let good = assigned(&config, 1, 1, "hdd1", 4);
        index_one(&good, &tx, 4);
        let good = Arc::new(good);

        set_data_root_index_faults(1);
        let only = make_provider(
            config.clone(),
            vec![Arc::clone(&broken)],
            create_test_db(&tmp.path().join("empty")),
        );
        let error = only
            .get_ledger_offsets_for_commitment(DataLedger::Publish, data_commitment)
            .expect_err("an index error with no later module is returned");
        assert!(
            error.to_string().contains("injected data root index error"),
            "{error}"
        );

        set_data_root_index_faults(1);
        let both = make_provider(
            config,
            vec![broken, good],
            create_test_db(&tmp.path().join("db")),
        );
        let offsets = both
            .get_ledger_offsets_for_commitment(DataLedger::Publish, data_commitment)
            .expect("a later module is tried after an index error");
        assert_eq!(offsets, Some(vec![4]));
        Ok(())
    }

    /// A module whose assignment has no ledger slot is skipped. A later module
    /// still answers. A scan of only that module is a miss, not a panic.
    #[test]
    fn placement_scan_skips_a_module_with_no_ledger_slot() -> eyre::Result<()> {
        let (tmp, config) = opened_span("placement-scan-no-slot", 4);
        let (tx, _data) = one_chunk(&config, 3);
        let data_commitment = tx.header.data_commitment(&config.data_tree_geometry());
        let skipped = assigned(&config, 0, 0, "hdd0", 4);
        {
            let mut assignment = skipped.partition_assignment().expect("assigned");
            assignment.slot_index = None;
            skipped.set_memory_assignment(Some(assignment));
        }
        let good = assigned(&config, 1, 1, "hdd1", 4);
        index_one(&good, &tx, 4);
        let skipped = Arc::new(skipped);
        let good = Arc::new(good);

        let alone = make_provider(
            config.clone(),
            vec![Arc::clone(&skipped)],
            create_test_db(&tmp.path().join("empty")),
        );
        let missing =
            alone.get_ledger_offsets_for_commitment(DataLedger::Publish, data_commitment)?;
        assert!(missing.is_none(), "{missing:?}");

        let both = make_provider(
            config,
            vec![skipped, good],
            create_test_db(&tmp.path().join("db")),
        );
        let offsets =
            both.get_ledger_offsets_for_commitment(DataLedger::Publish, data_commitment)?;
        assert_eq!(offsets, Some(vec![4]));
        Ok(())
    }

    fn leaf_path(max_byte: u64) -> Vec<u8> {
        let mut path = vec![0_u8; 64];
        path[56..].copy_from_slice(&max_byte.to_be_bytes());
        path
    }

    /// Smallest leaf note whose chunk index is `u32::MAX + 1`.
    fn leaf_byte_past_u32_chunks(chunk_size: u64) -> u64 {
        let chunks = u64::from(u32::MAX) + 2;
        chunks * chunk_size - chunk_size + 1
    }

    fn write_one(sm: &StorageModule, tx: &irys_types::DataTransaction, bytes: &[u8]) {
        sm.write_data_chunk(&UnpackedChunk {
            data_root: tx.header.data_root,
            data_size: tx.header.data_size,
            data_path: tx.chunk_proof(TxChunkOffset::from(0_u32)).unwrap(),
            bytes: Base64(bytes.to_vec()),
            tx_offset: TxChunkOffset::from(0_u32),
        })
        .expect("write stored chunk");
    }

    fn paths_of(tx: &DataTransaction, start: u32, end: u32) -> Vec<Vec<u8>> {
        (start..end)
            .map(|index| {
                tx.chunk_proof(TxChunkOffset::from(index))
                    .expect("chunk proof")
                    .0
            })
            .collect()
    }

    fn tx_of_chunks(config: &Config, chunks: usize) -> DataTransaction {
        let chunk = config.consensus.chunk_size as usize;
        signed_tx(config, patterned_bytes(9, chunks * chunk))
    }

    fn module_ledger(sm: &StorageModule) -> DataLedger {
        DataLedger::try_from(sm.partition_assignment().unwrap().ledger_id.unwrap()).unwrap()
    }

    fn index_tx_on(sm: &StorageModule, tx: &DataTransaction, ledger_start: u64) {
        let chunk_count = tx.data_chunks().unwrap().len() as u64;
        let last = ledger_start + chunk_count - 1;
        let (_root, proofs) = DataTransactionLedger::merklize_tx_root(
            tx.header.ledger_id,
            std::slice::from_ref(&tx.header),
            sm.config.consensus.chunk_size,
        )
        .expect("positive test tx size");
        sm.index_transaction_data(
            &tx.header,
            &proofs[0].proof,
            LedgerChunkRange(ledger_chunk_offset_ii!(ledger_start, last)),
            0,
            module_ledger(sm),
        )
        .unwrap();
    }

    /// Index the tx and store data paths for `indexes`. No chunk body is written.
    fn store_paths_at(
        sm: &StorageModule,
        tx: &DataTransaction,
        ledger_start: u64,
        indexes: &[u32],
    ) {
        index_tx_on(sm, tx, ledger_start);
        let width = sm.partition_chunks();
        let slot = sm.partition_assignment().unwrap().slot_index.unwrap() as u64;
        let module_start = slot * width;
        for index in indexes {
            let ledger_offset = ledger_start + u64::from(*index);
            if ledger_offset < module_start || ledger_offset >= module_start + width {
                continue;
            }
            let partition_offset =
                PartitionChunkOffset::from(u32::try_from(ledger_offset - module_start).unwrap());
            let path = tx.chunk_proof(TxChunkOffset::from(*index)).unwrap();
            remember_data_path(sm, partition_offset, &path.0);
        }
    }

    fn store_slot_paths(sm: &StorageModule, tx: &DataTransaction, ledger_start: u64) {
        let chunk_count = u32::try_from(tx.data_chunks().unwrap().len()).unwrap();
        store_paths_at(sm, tx, ledger_start, &(0..chunk_count).collect::<Vec<_>>());
    }

    fn set_module_ledger(sm: &StorageModule, ledger: DataLedger) {
        let mut assignment = sm.partition_assignment().expect("assigned");
        assignment.ledger_id = Some(ledger.get_id());
        sm.set_memory_assignment(Some(assignment));
    }

    /// Cache the path only. The row has no chunk body.
    fn cache_paths_without_bodies(
        db: &DatabaseProvider,
        config: &Config,
        tx: &DataTransaction,
        offsets: &[u32],
    ) {
        use irys_database::db_cache::{
            CachedChunk, CachedChunkIndexEntry, CachedChunkIndexMetadata,
        };
        use irys_database::tables::{CachedChunks, CachedChunksIndex};
        use irys_types::data_tree::chunk_key;

        let geometry = config.data_tree_geometry();
        let commitment = tx.header.data_commitment(&geometry);
        db.update_cache_eyre(|wtx| {
            cache_data_root(wtx, &tx.header, None, &geometry)?;
            for offset in offsets {
                let tx_offset = TxChunkOffset::from(*offset);
                let data_path = tx.chunk_proof(tx_offset)?;
                let key = chunk_key(commitment, tx_offset);
                wtx.put::<CachedChunksIndex>(
                    commitment,
                    CachedChunkIndexEntry {
                        index: tx_offset,
                        meta: CachedChunkIndexMetadata {
                            chunk_key: key,
                            chunk_path_hash: UnpackedChunk::hash_data_path(&data_path.0),
                            updated_at: UnixTimestamp::from_secs(1),
                        },
                    },
                )?;
                wtx.put::<CachedChunks>(
                    key,
                    CachedChunk {
                        data_commitment: commitment,
                        tx_offset,
                        chunk: None,
                        data_path,
                    },
                )?;
            }
            Ok(())
        })
        .unwrap();
    }

    /// Flip the last byte of one cached path. The index key stays the same.
    fn damage_cached_path(
        db: &DatabaseProvider,
        config: &Config,
        tx: &DataTransaction,
        offset: u32,
    ) {
        use irys_database::tables::CachedChunks;
        use irys_types::data_tree::chunk_key;

        let geometry = config.data_tree_geometry();
        let commitment = tx.header.data_commitment(&geometry);
        let tx_offset = TxChunkOffset::from(offset);
        let key = chunk_key(commitment, tx_offset);
        db.update_cache_eyre(|wtx| {
            let mut row = wtx.get::<CachedChunks>(key)?.expect("cached path row");
            let last = row.data_path.0.len() - 1;
            row.data_path.0[last] ^= 0xff;
            wtx.put::<CachedChunks>(key, row)?;
            Ok(())
        })
        .unwrap();
    }

    struct StoredPathsFixture {
        _tmp: irys_testing_utils::utils::tempfile::TempDir,
        config: Config,
        tx: DataTransaction,
        commitment: DataCommitment,
        modules: Vec<Arc<StorageModule>>,
        db: DatabaseProvider,
    }

    impl StoredPathsFixture {
        fn new(prefix: &str, partition_chunks: u64, tx_chunks: usize) -> Self {
            let (tmp, config) = opened_span(prefix, partition_chunks);
            let tx = tx_of_chunks(&config, tx_chunks);
            let commitment = tx.header.data_commitment(&config.data_tree_geometry());
            let db = create_test_db(&tmp.path().join("db"));
            Self {
                _tmp: tmp,
                config,
                tx,
                commitment,
                modules: Vec::new(),
                db,
            }
        }

        fn add_module(&mut self, slot: usize, name: &str) -> Arc<StorageModule> {
            let chunks = u32::try_from(self.config.consensus.num_chunks_in_partition).unwrap();
            let sm = Arc::new(assigned(
                &self.config,
                self.modules.len(),
                slot,
                name,
                chunks,
            ));
            self.modules.push(Arc::clone(&sm));
            sm
        }

        fn provider(&self) -> ChunkProvider {
            make_provider(self.config.clone(), self.modules.clone(), self.db.clone())
        }

        fn get(&self, start: u32, end: u32) -> eyre::Result<Option<Vec<Vec<u8>>>> {
            self.provider().get_stored_chunk_paths(
                self.commitment,
                self.tx.header.data_size,
                start,
                end,
            )
        }

        fn expected(&self, start: u32, end: u32) -> Vec<Vec<u8>> {
            paths_of(&self.tx, start, end)
        }

        fn insert_copies(
            &self,
            sm: &StorageModule,
            starts: std::ops::Range<u32>,
        ) -> eyre::Result<()> {
            let (_, sub) = sm.get_submodule_for_offset(PartitionChunkOffset::from(0))?;
            sub.db.insert_data_root_copies(
                &self.commitment,
                &self.tx.header.data_root,
                self.tx.header.data_size,
                starts,
            )
        }

        fn insert_malformed_keys(
            &self,
            sm: &StorageModule,
            starts: std::ops::Range<u32>,
        ) -> eyre::Result<()> {
            let (_, sub) = sm.get_submodule_for_offset(PartitionChunkOffset::from(0))?;
            for start in starts {
                sub.db.insert_raw_data_root_key(
                    &malformed_placement_key(&self.commitment, start),
                    &[0_u8; 4],
                )?;
            }
            Ok(())
        }
    }

    fn assert_incomplete(result: eyre::Result<Option<Vec<Vec<u8>>>>) {
        let error = result.expect_err("expected PlacementSearchIncomplete");
        assert!(
            error
                .downcast_ref::<super::PlacementSearchIncomplete>()
                .is_some(),
            "{error}"
        );
    }

    fn assert_cache_limit(result: eyre::Result<Option<Vec<Vec<u8>>>>) {
        let error = result.expect_err("expected CachedChunkReceiptLimit");
        assert!(
            error
                .downcast_ref::<super::CachedChunkReceiptLimit>()
                .is_some(),
            "{error}"
        );
    }

    /// A stored data path is enough. The chunk body is not on disk.
    #[test]
    fn stored_chunk_paths_do_not_need_the_chunk_body() -> eyre::Result<()> {
        let mut f = StoredPathsFixture::new("stored-paths-no-body", 4, 2);
        let sm = f.add_module(0, "hdd0");
        store_slot_paths(&sm, &f.tx, 0);
        let provider = f.provider();

        for offset in [0, 1] {
            assert!(
                provider
                    .get_chunk_by_commitment(
                        DataLedger::Publish,
                        f.commitment,
                        TxChunkOffset::from(offset),
                    )?
                    .is_none()
            );
        }
        assert_eq!(f.get(0, 2)?, Some(f.expected(0, 2)));
        assert!(f.get(0, 3)?.is_none(), "a range past the tx is missing");
        Ok(())
    }

    /// The path is in the index and the body is on disk. The lookup does not read the file.
    #[test]
    fn stored_chunk_paths_do_not_read_the_packed_file() -> eyre::Result<()> {
        let (tmp, config) = opened_span("stored-paths-no-disk-read", 4);
        let sm = Arc::new(assigned(&config, 0, 0, "hdd0", 4));
        let (tx, data) = one_chunk(&config, 7);
        pack_entropy(&sm, &config, 0);
        index_one(&sm, &tx, 0);
        write_one(&sm, &tx, &data);
        sm.sync_pending_chunks()?;
        let before = sm.source_pread_count();
        let commitment = tx.header.data_commitment(&config.data_tree_geometry());
        let provider = make_provider(
            config,
            vec![Arc::clone(&sm)],
            create_test_db(&tmp.path().join("db")),
        );

        assert_eq!(
            provider.get_stored_chunk_paths(commitment, tx.header.data_size, 0, 1)?,
            Some(paths_of(&tx, 0, 1))
        );
        assert_eq!(
            sm.source_pread_count(),
            before,
            "a path lookup read the packed file"
        );
        Ok(())
    }

    /// The path depends on the data, so a Submit module serves it.
    #[test]
    fn stored_chunk_paths_come_from_another_ledgers_module() -> eyre::Result<()> {
        let mut f = StoredPathsFixture::new("stored-paths-other-ledger", 4, 1);
        let _publish = f.add_module(0, "hdd0");
        assert!(f.get(0, 1)?.is_none());

        let submit = f.add_module(0, "hdd1");
        set_module_ledger(&submit, DataLedger::Submit);
        store_slot_paths(&submit, &f.tx, 0);
        assert_eq!(f.get(0, 1)?, Some(f.expected(0, 1)));
        Ok(())
    }

    /// Chunks 0..4 are on slot 0. Chunks 4..6 are on slot 1.
    #[test]
    fn stored_chunk_paths_span_two_modules() -> eyre::Result<()> {
        let mut f = StoredPathsFixture::new("stored-paths-two-modules", 4, 6);
        let slot0 = f.add_module(0, "hdd0");
        let slot1 = f.add_module(1, "hdd1");
        store_slot_paths(&slot0, &f.tx, 0);
        store_slot_paths(&slot1, &f.tx, 0);

        assert_eq!(f.get(0, 6)?, Some(f.expected(0, 6)));
        assert_eq!(f.get(4, 6)?, Some(f.expected(4, 6)));
        Ok(())
    }

    /// Cache-only paths (without bodies) and module+cache mixed ranges both resolve.
    #[test]
    fn stored_chunk_paths_read_from_cache_alone_and_with_a_module() -> eyre::Result<()> {
        let f_cache = StoredPathsFixture::new("stored-paths-cache", 4, 2);
        cache_paths_without_bodies(&f_cache.db, &f_cache.config, &f_cache.tx, &[0, 1]);
        assert_eq!(f_cache.get(0, 2)?, Some(f_cache.expected(0, 2)));

        let mut f_mix = StoredPathsFixture::new("stored-paths-mix", 4, 2);
        let sm = f_mix.add_module(0, "hdd0");
        store_paths_at(&sm, &f_mix.tx, 0, &[0]);
        cache_paths_without_bodies(&f_mix.db, &f_mix.config, &f_mix.tx, &[1]);
        assert_eq!(f_mix.get(0, 2)?, Some(f_mix.expected(0, 2)));
        Ok(())
    }

    /// Damaged module and cache paths are ignored; another module or the cache
    /// still fills the damaged slot while keeping valid siblings.
    #[test]
    fn stored_chunk_paths_skip_damaged_module_and_cache_paths() -> eyre::Result<()> {
        let mut f = StoredPathsFixture::new("stored-paths-damaged", 4, 2);
        let damaged = f.add_module(0, "hdd0");
        index_tx_on(&damaged, &f.tx, 0);
        let mut bad = f.tx.chunk_proof(TxChunkOffset::from(0)).unwrap().0;
        *bad.last_mut().unwrap() ^= 0xff;
        remember_data_path(&damaged, PartitionChunkOffset::from(0), &bad);
        let good_1 = f.tx.chunk_proof(TxChunkOffset::from(1)).unwrap();
        remember_data_path(&damaged, PartitionChunkOffset::from(1), &good_1.0);

        assert!(f.get(0, 1)?.is_none(), "a damaged module path is a miss");

        // Cache holds a damaged copy of chunk 0: still a miss.
        cache_paths_without_bodies(&f.db, &f.config, &f.tx, &[0]);
        damage_cached_path(&f.db, &f.config, &f.tx, 0);
        assert!(f.get(0, 1)?.is_none(), "a damaged cache path is a miss");

        // Good cache copy of chunk 0 combines with good sibling chunk 1 on the module.
        cache_paths_without_bodies(&f.db, &f.config, &f.tx, &[0]);
        assert_eq!(f.get(0, 2)?, Some(f.expected(0, 2)));

        // A second healthy module also supersedes the damaged module without cache.
        let mut f2 = StoredPathsFixture::new("stored-paths-damaged-mod2", 4, 1);
        let bad_mod = f2.add_module(0, "hdd0");
        index_tx_on(&bad_mod, &f2.tx, 0);
        let mut bad0 = f2.tx.chunk_proof(TxChunkOffset::from(0)).unwrap().0;
        *bad0.last_mut().unwrap() ^= 0xff;
        remember_data_path(&bad_mod, PartitionChunkOffset::from(0), &bad0);
        let good_mod = f2.add_module(0, "hdd1");
        store_slot_paths(&good_mod, &f2.tx, 0);
        assert_eq!(f2.get(0, 1)?, Some(f2.expected(0, 1)));
        Ok(())
    }

    /// One hole makes the whole range missing. The chunks that exist still resolve alone.
    #[test]
    fn one_missing_chunk_makes_the_stored_path_range_missing() -> eyre::Result<()> {
        let mut f = StoredPathsFixture::new("stored-paths-hole", 4, 3);
        let sm = f.add_module(0, "hdd0");
        store_paths_at(&sm, &f.tx, 0, &[0, 2]);

        assert!(f.get(0, 3)?.is_none());
        assert_eq!(f.get(0, 1)?, Some(f.expected(0, 1)));
        assert_eq!(f.get(2, 3)?, Some(f.expected(2, 3)));
        Ok(())
    }

    /// Empty, inverted, and >256 ranges are rejected; 256 chunks succeed.
    #[test]
    fn stored_chunk_paths_enforce_range_bounds_and_256_cap() -> eyre::Result<()> {
        let mut f = StoredPathsFixture::new("stored-paths-cap", 256, 256);
        let sm = f.add_module(0, "hdd0");
        store_slot_paths(&sm, &f.tx, 0);

        for (start, end) in [(3, 3), (4, 3), (0, 257)] {
            assert!(f.get(start, end).is_err(), "range {start}..{end}");
        }
        let paths = f.get(0, 256)?.expect("256 paths");
        assert_eq!(paths.len(), 256);
        assert_eq!(paths, f.expected(0, 256));
        Ok(())
    }

    /// An index error on one module does not hide a path on the next.
    /// The same error is returned when no module and no cache row has the path.
    #[test]
    fn stored_chunk_paths_return_an_index_error_only_when_no_source_has_the_chunk()
    -> eyre::Result<()> {
        let _clear = ClearIndexFault;
        let _clear_page = ClearPageFaults;
        let mut f = StoredPathsFixture::new("stored-paths-index-error", 4, 1);
        let _broken = f.add_module(0, "hdd0");

        crate::models::storage_module::set_data_root_page_faults([
            crate::models::storage_module::DataRootPageFault::Fail,
        ]);
        let error = f
            .get(0, 1)
            .expect_err("an index error with no other source is returned");
        assert!(
            error.to_string().contains("injected data root index error"),
            "{error}"
        );

        let good = f.add_module(1, "hdd1");
        store_slot_paths(&good, &f.tx, 4);
        crate::models::storage_module::set_data_root_page_faults([
            crate::models::storage_module::DataRootPageFault::Fail,
        ]);
        assert_eq!(f.get(0, 1)?, Some(f.expected(0, 1)));
        Ok(())
    }

    struct ClearCacheFault;
    impl Drop for ClearCacheFault {
        fn drop(&mut self) {
            set_cache_read_fault(None);
        }
    }

    /// The same data is placed three times. The first placement fills the range,
    /// so the later placements are not read.
    #[test]
    fn stored_chunk_paths_do_not_read_later_placements_after_the_range_is_full() -> eyre::Result<()>
    {
        let mut f = StoredPathsFixture::new("stored-paths-later-placements", 8, 1);
        let sm = f.add_module(0, "hdd0");
        for start in [0_u64, 2, 4] {
            store_slot_paths(&sm, &f.tx, start);
        }
        let before = sm.index_view_count();
        assert_eq!(f.get(0, 1)?, Some(f.expected(0, 1)));
        assert_eq!(
            sm.index_view_count() - before,
            1,
            "a full range stops before the other placements"
        );
        Ok(())
    }

    /// Many copies share one commitment. The first holds the path.
    ///
    /// The scan reads the next key and defers its value. One page is 32 rows.
    /// The first page reads 32 values. It reads key 33 but does not count that row.
    #[test]
    fn stored_chunk_paths_read_one_page_when_the_first_copy_is_enough() -> eyre::Result<()> {
        const COPIES: u32 = 200;
        let mut f = StoredPathsFixture::new("stored-paths-many-copies", u64::from(COPIES), 1);
        let sm = f.add_module(0, "hdd0");
        store_slot_paths(&sm, &f.tx, 0);
        f.insert_copies(&sm, 1..COPIES)?;
        let _ = irys_database::submodule::take_data_root_rows_read();

        assert_eq!(f.get(0, 1)?, Some(f.expected(0, 1)));
        let rows = irys_database::submodule::take_data_root_rows_read();
        assert_eq!(
            rows,
            u64::try_from(super::PLACEMENT_ROW_PAGE).expect("page size"),
            "the first copy fills the range, but {rows} placement rows were read"
        );
        Ok(())
    }

    /// Copies with no path: exceeding the row cap stops the search; one pathless
    /// copy finishes cleanly as `None`.
    #[test]
    fn stored_chunk_paths_stop_when_placement_rows_exceed_the_search_bound() -> eyre::Result<()> {
        const COPIES: u32 = 200;
        let mut f = StoredPathsFixture::new("stored-paths-unbounded-miss", u64::from(COPIES), 1);
        let sm = f.add_module(0, "hdd0");
        f.insert_copies(&sm, 0..COPIES)?;
        let _ = irys_database::submodule::take_data_root_rows_read();

        assert_incomplete(f.get(0, 1));
        assert_eq!(
            irys_database::submodule::take_data_root_rows_read(),
            u64::from(super::MAX_PLACEMENT_ROWS_PER_RECEIPT),
        );

        let mut f_one = StoredPathsFixture::new("stored-paths-one-miss", 4, 1);
        let one = f_one.add_module(0, "hdd0");
        f_one.insert_copies(&one, 0..1)?;
        assert!(f_one.get(0, 1)?.is_none());
        Ok(())
    }

    /// Row 64 is inside the placement cap (and tests falling through pathless
    /// placements); row 65 is past the cap and stops the search.
    #[test]
    fn stored_chunk_paths_enforce_64_row_placement_cap() -> eyre::Result<()> {
        let mut f64 = StoredPathsFixture::new("stored-paths-row-64", 64, 1);
        let sm64 = f64.add_module(0, "hdd0");
        store_slot_paths(&sm64, &f64.tx, 63);
        f64.insert_copies(&sm64, 0..63)?;
        assert_eq!(f64.get(0, 1)?, Some(f64.expected(0, 1)));

        let mut f65 = StoredPathsFixture::new("stored-paths-row-65", 65, 1);
        let sm65 = f65.add_module(0, "hdd0");
        store_slot_paths(&sm65, &f65.tx, 64);
        f65.insert_copies(&sm65, 0..64)?;
        assert_incomplete(f65.get(0, 1));
        Ok(())
    }

    /// A bad placement value does not drop the good row already read, and bad
    /// values still count toward the 64-row cap.
    #[test]
    fn stored_chunk_paths_skip_and_charge_malformed_placement_values() -> eyre::Result<()> {
        let mut f_good = StoredPathsFixture::new("stored-paths-bad-value", 4, 1);
        let sm = f_good.add_module(0, "hdd0");
        store_slot_paths(&sm, &f_good.tx, 0);
        let (_, sub) = sm.get_submodule_for_offset(PartitionChunkOffset::from(0))?;
        sub.db
            .insert_raw_data_root_value(&f_good.commitment, 1, &[0_u8; 4])?;
        assert_eq!(f_good.get(0, 1)?, Some(f_good.expected(0, 1)));

        const BAD: u32 = 65;
        let mut f_cap = StoredPathsFixture::new("stored-paths-bad-cap", u64::from(BAD) + 1, 1);
        let sm_cap = f_cap.add_module(0, "hdd0");
        store_slot_paths(&sm_cap, &f_cap.tx, u64::from(BAD));
        let (_, sub_cap) = sm_cap.get_submodule_for_offset(PartitionChunkOffset::from(0))?;
        for start in 0..BAD {
            sub_cap
                .db
                .insert_raw_data_root_value(&f_cap.commitment, start, &[0_u8; 4])?;
        }
        let _ = irys_database::submodule::take_data_root_rows_read();
        assert_incomplete(f_cap.get(0, 1));
        assert_eq!(
            irys_database::submodule::take_data_root_rows_read(),
            u64::from(super::MAX_PLACEMENT_ROWS_PER_RECEIPT)
        );
        Ok(())
    }

    /// Malformed keys cost budget without reading values: 32 bad keys still
    /// serve row 33, while 64 bad keys stop before row 65.
    #[test]
    fn stored_chunk_paths_malformed_keys_charge_against_the_cap() -> eyre::Result<()> {
        let mut f32 = StoredPathsFixture::new("stored-paths-32-bad-keys", 33, 1);
        let sm32 = f32.add_module(0, "hdd0");
        store_slot_paths(&sm32, &f32.tx, 32);
        f32.insert_malformed_keys(&sm32, 0..32)?;
        let _ = super::take_placement_rows_charged();
        let _ = irys_database::submodule::take_data_root_rows_read();
        assert_eq!(f32.get(0, 1)?, Some(f32.expected(0, 1)));
        assert_eq!(super::take_placement_rows_charged(), 33);
        assert_eq!(irys_database::submodule::take_data_root_rows_read(), 1);

        let mut f64 = StoredPathsFixture::new("stored-paths-64-bad-keys", 65, 1);
        let sm64 = f64.add_module(0, "hdd0");
        store_slot_paths(&sm64, &f64.tx, 64);
        f64.insert_malformed_keys(&sm64, 0..64)?;
        let _ = super::take_placement_rows_charged();
        let _ = irys_database::submodule::take_data_root_rows_read();
        assert_incomplete(f64.get(0, 1));
        assert_eq!(
            super::take_placement_rows_charged(),
            u64::from(super::MAX_PLACEMENT_ROWS_PER_RECEIPT)
        );
        assert_eq!(irys_database::submodule::take_data_root_rows_read(), 0);
        Ok(())
    }

    /// One page of `(rows charged, tx starts)`. The cursor is the page's own
    /// resume value, passed back with nothing added.
    fn placement_page_charges(
        db: &irys_database::submodule::store::SubmoduleIndex,
        commitment: DataCommitment,
    ) -> Vec<(u32, Vec<i32>)> {
        let mut after: Option<Vec<u8>> = None;
        let mut pages = Vec::new();
        for _ in 0..6 {
            let page = db
                .data_root_info_page(commitment, after.as_deref(), super::PLACEMENT_ROW_PAGE)
                .expect("placement page");
            let starts = page.rows.iter().map(|info| info.start_offset.0).collect();
            let more = page.more;
            pages.push((page.data_root_rows_read, starts));
            if !more {
                return pages;
            }
            after = page.resume_key;
            assert!(
                after.is_some(),
                "a page with more rows resumes at the first unread key; pages={pages:?}"
            );
        }
        panic!("placement pages did not end: {pages:?}");
    }

    fn malformed_placement_key(commitment: &DataCommitment, start: u32) -> Vec<u8> {
        let mut key = commitment.0.0.to_vec();
        key.extend_from_slice(&start.to_be_bytes());
        key.push(0xff);
        key
    }

    /// Starts 0–30, a malformed key built from start 31, then 32–63.
    /// The only path is at 63. Each index row is charged once, so the path is served.
    #[test]
    fn stored_chunk_paths_charge_a_malformed_key_between_valid_keys_once() -> eyre::Result<()> {
        let mut f = StoredPathsFixture::new("stored-paths-malformed-between", 64, 1);
        let sm = f.add_module(0, "hdd0");
        store_slot_paths(&sm, &f.tx, 63);
        f.insert_copies(&sm, 0..31)?;
        f.insert_copies(&sm, 32..63)?;
        f.insert_malformed_keys(&sm, 31..32)?;
        let (_, submodule) = sm.get_submodule_for_offset(PartitionChunkOffset::from(0))?;
        let pages = placement_page_charges(&submodule.db, f.commitment);
        assert_eq!(pages.len(), 2, "{pages:?}");
        assert_eq!(pages[0], (32, (0..31).collect()));
        assert_eq!(pages[1], (32, (32..64).collect()));

        let _ = irys_database::submodule::take_data_root_rows_read();
        assert_eq!(f.get(0, 1)?, Some(f.expected(0, 1)));
        assert_eq!(irys_database::submodule::take_data_root_rows_read(), 63);
        Ok(())
    }

    /// Same index, plus a valid start 31. The malformed key is the look-ahead
    /// of the first page, so the next page must charge it. The path at 63 is
    /// then past the 64-row cap.
    #[test]
    fn stored_chunk_paths_charge_a_malformed_lookahead_key() -> eyre::Result<()> {
        let mut f = StoredPathsFixture::new("stored-paths-malformed-lookahead", 65, 1);
        let sm = f.add_module(0, "hdd0");
        store_slot_paths(&sm, &f.tx, 63);
        f.insert_copies(&sm, 0..63)?;
        f.insert_malformed_keys(&sm, 31..32)?;
        let (_, submodule) = sm.get_submodule_for_offset(PartitionChunkOffset::from(0))?;
        let pages = placement_page_charges(&submodule.db, f.commitment);
        assert_eq!(pages.len(), 3, "{pages:?}");
        assert_eq!(pages[0], (32, (0..32).collect()));
        assert_eq!(pages[1], (32, (32..63).collect()));
        assert_eq!(pages[2], (1, vec![63]));

        let _ = irys_database::submodule::take_data_root_rows_read();
        assert_incomplete(f.get(0, 1));
        assert_eq!(irys_database::submodule::take_data_root_rows_read(), 63);
        Ok(())
    }

    struct ClearPageFaults;
    impl Drop for ClearPageFaults {
        fn drop(&mut self) {
            crate::models::storage_module::set_data_root_page_faults([]);
        }
    }

    /// The first read fails. The next page holds one path the request needs
    /// and then fails. The following submodule holds the other path. The
    /// three rows on that partial page leave 61 of the 64 slots, so the
    /// index row after the second path is not read.
    #[test]
    fn stored_chunk_paths_read_the_next_submodule_after_an_index_error() -> eyre::Result<()> {
        let _clear = ClearPageFaults;
        let (tmp, config) = opened_span("stored-paths-submodule-fault", 200);
        let info = StorageModuleInfo {
            id: 0,
            partition_assignment: Some(PartitionAssignment {
                slot_index: Some(0),
                partition_hash: H256::repeat_byte(1),
                ..PartitionAssignment::default()
            }),
            submodules: vec![
                (partition_chunk_offset_ie!(0, 50), "sub0".into()),
                (partition_chunk_offset_ie!(50, 100), "sub1".into()),
                (partition_chunk_offset_ie!(100, 200), "sub2".into()),
            ],
        };
        let sm = StorageModule::new(&info, &config)?;
        let tx = tx_of_chunks(&config, 2);
        let commitment = tx.header.data_commitment(&config.data_tree_geometry());
        // Chunk 0 is only on the partial page. Two pathless rows share that page.
        store_paths_at(&sm, &tx, 50, &[0]);
        let (_, partial) = sm.get_submodule_for_offset(PartitionChunkOffset::from(50))?;
        partial.db.insert_data_root_copies(
            &commitment,
            &tx.header.data_root,
            tx.header.data_size,
            0..2,
        )?;
        // Chunk 1 is the 61st row of the next submodule. One more row sits past the cap.
        store_paths_at(&sm, &tx, 100, &[1]);
        let (_, next) = sm.get_submodule_for_offset(PartitionChunkOffset::from(100))?;
        // Skip start 50: that tx start is the partial page's chunk-0 path.
        for range in [0..50, 51..61, 101..102] {
            next.db.insert_data_root_copies(
                &commitment,
                &tx.header.data_root,
                tx.header.data_size,
                range,
            )?;
        }
        let provider = make_provider(
            config,
            vec![Arc::new(sm)],
            create_test_db(&tmp.path().join("db")),
        );
        crate::models::storage_module::set_data_root_page_faults([
            crate::models::storage_module::DataRootPageFault::Fail,
            crate::models::storage_module::DataRootPageFault::ErrorAfterRows,
        ]);
        let _ = irys_database::submodule::take_data_root_rows_read();

        assert_eq!(
            provider.get_stored_chunk_paths(commitment, tx.header.data_size, 0, 2)?,
            Some(paths_of(&tx, 0, 2))
        );
        assert_eq!(
            irys_database::submodule::take_data_root_rows_read(),
            64,
            "three earlier reads leave 61 of 64 slots; the following index row is not read"
        );
        Ok(())
    }

    /// A stopped search with >16 missing paths (including blocked slots) returns
    /// PlacementSearchIncomplete without reading the cache; a finished search
    /// with >16 missing paths returns CachedChunkReceiptLimit.
    #[test]
    fn stored_chunk_paths_report_stopped_search_before_cache_cap() -> eyre::Result<()> {
        const CHUNKS: u32 = 17;
        let mut f = StoredPathsFixture::new("stored-paths-stopped-before-cache", 200, 17);
        let sm = f.add_module(0, "hdd0");
        f.insert_copies(&sm, 0..200)?;
        let _ = super::take_cache_path_rows_read();
        assert_incomplete(f.get(0, CHUNKS));
        assert_eq!(super::take_cache_path_rows_read(), 0);

        // One blocked slot + 16 missing slots + stopped search still returns Incomplete.
        let mut fb = StoredPathsFixture::new("stored-paths-stopped-blocked", 200, 17);
        let blocked = fb.add_module(0, "hdd0");
        index_tx_on(&blocked, &fb.tx, 0);
        let (_, blocked_sub) = blocked.get_submodule_for_offset(PartitionChunkOffset::from(0))?;
        blocked_sub
            .db
            .write_raw_data_paths([(PartitionChunkOffset::from(0), vec![1, 0])])?;
        let heavy = fb.add_module(1, "hdd1");
        fb.insert_copies(&heavy, 0..80)?;
        cache_bodies(&fb.db, &fb.config, &fb.tx);
        let _ = super::take_cache_path_rows_read();
        assert_incomplete(fb.get(0, CHUNKS));
        assert_eq!(super::take_cache_path_rows_read(), 0);

        // Finished search with >16 missing paths refuses via cache cap.
        let mut ff = StoredPathsFixture::new("stored-paths-finished-cache-cap", 200, 17);
        let finished = ff.add_module(0, "hdd0");
        ff.insert_copies(&finished, 0..1)?;
        assert_cache_limit(ff.get(0, CHUNKS));
        Ok(())
    }

    /// One chunk. Rows 1–32 are malformed keys, row 33 has a corrupt offset
    /// record, rows 34–64 have no path, row 65 has the path. With an empty
    /// cache the stopped search returns 503; with the cache populated it succeeds.
    #[test]
    fn stored_chunk_paths_stopped_with_a_blocked_slot_returns_incomplete() -> eyre::Result<()> {
        const BAD_KEYS: u32 = 32;
        const CORRUPT_START: u32 = 32;
        const PATH_START: u32 = 64;
        let mut f = StoredPathsFixture::new(
            "stored-paths-stopped-blocked-row",
            u64::from(PATH_START) + 1,
            1,
        );
        let sm = f.add_module(0, "hdd0");
        store_slot_paths(&sm, &f.tx, u64::from(PATH_START));
        f.insert_malformed_keys(&sm, 0..BAD_KEYS)?;
        f.insert_copies(&sm, CORRUPT_START..PATH_START)?;
        let (_, sub) = sm.get_submodule_for_offset(PartitionChunkOffset::from(0))?;
        sub.db
            .write_raw_data_paths([(PartitionChunkOffset::from(CORRUPT_START), vec![1, 0])])?;

        let _ = super::take_placement_rows_charged();
        assert_incomplete(f.get(0, 1));
        assert_eq!(
            super::take_placement_rows_charged(),
            u64::from(super::MAX_PLACEMENT_ROWS_PER_RECEIPT)
        );

        cache_paths_without_bodies(&f.db, &f.config, &f.tx, &[0]);
        assert_eq!(f.get(0, 1)?, Some(f.expected(0, 1)));
        Ok(())
    }

    #[test]
    fn stored_chunk_paths_reports_missing_cached_chunk_row_as_error() -> eyre::Result<()> {
        use irys_database::db::DatabaseProviderCacheExt as _;
        use irys_database::tables::{CachedChunks, CachedChunksIndex};

        let f = StoredPathsFixture::new("stored-paths-missing-cached-chunk-row", 4, 1);
        assert_eq!(f.get(0, 1)?, None);

        // Index entry without its CachedChunks row is a cache read error.
        cache_paths_without_bodies(&f.db, &f.config, &f.tx, &[0]);
        f.db.update_cache_eyre(|wtx| {
            let entry = wtx
                .get::<CachedChunksIndex>(f.commitment)?
                .expect("index entry seeded");
            assert!(wtx.delete::<CachedChunks>(entry.meta.chunk_key, None)?);
            Ok(())
        })?;
        let error = f
            .get(0, 1)
            .expect_err("an index entry without its CachedChunks row must error");
        assert!(
            error.to_string().contains("missing cached chunk row"),
            "{error}"
        );
        Ok(())
    }

    /// The scan finishes. One offset record does not decode. The cache is empty.
    /// The result is that read error, which the route returns as 500.
    #[test]
    fn stored_chunk_paths_finished_read_error_is_not_an_incomplete_search() -> eyre::Result<()> {
        let mut f = StoredPathsFixture::new("stored-paths-finished-bad-offset", 4, 1);
        let sm = f.add_module(0, "hdd0");
        f.insert_copies(&sm, 0..1)?;
        let (_, sub) = sm.get_submodule_for_offset(PartitionChunkOffset::from(0))?;
        sub.db
            .write_raw_data_paths([(PartitionChunkOffset::from(0), vec![1, 0])])?;

        let error = f
            .get(0, 1)
            .expect_err("a finished search returns the offset read error");
        assert!(
            error
                .downcast_ref::<super::PlacementSearchIncomplete>()
                .is_none()
        );
        assert!(
            error
                .downcast_ref::<super::CachedChunkReceiptLimit>()
                .is_none()
        );
        assert!(error.to_string().contains("offset row"), "{error}");
        Ok(())
    }

    /// One range crosses the boundary between two submodules of one module.
    #[test]
    fn stored_chunk_paths_span_two_submodules() -> eyre::Result<()> {
        let (tmp, config) = opened_span("stored-paths-two-submodules", 4);
        let info = StorageModuleInfo {
            id: 0,
            partition_assignment: Some(PartitionAssignment {
                slot_index: Some(0),
                partition_hash: H256::repeat_byte(1),
                ..PartitionAssignment::default()
            }),
            submodules: vec![
                (partition_chunk_offset_ie!(0, 2), "sub0".into()),
                (partition_chunk_offset_ie!(2, 4), "sub1".into()),
            ],
        };
        let sm = Arc::new(StorageModule::new(&info, &config)?);
        let tx = tx_of_chunks(&config, 4);
        store_slot_paths(&sm, &tx, 0);
        let commitment = tx.header.data_commitment(&config.data_tree_geometry());
        let before = sm.index_view_count();
        let provider = make_provider(
            config,
            vec![Arc::clone(&sm)],
            create_test_db(&tmp.path().join("db")),
        );

        let paths = provider
            .get_stored_chunk_paths(commitment, tx.header.data_size, 0, 4)?
            .expect("both submodules");
        assert_eq!(paths, paths_of(&tx, 0, 4));
        assert_eq!(
            sm.index_view_count() - before,
            2,
            "one view per submodule, including a duplicate start"
        );
        Ok(())
    }

    /// Offset 0 has a bad format byte. Offset 1 is valid. The cache holds path 0.
    /// One bad row must not hide the valid neighbour.
    #[test]
    fn stored_chunk_paths_return_the_valid_offset_when_its_neighbour_row_is_corrupt()
    -> eyre::Result<()> {
        use irys_database::submodule::{SubmoduleStore as _, encode_offset_meta};

        let mut f = StoredPathsFixture::new("stored-paths-bad-neighbour", 4, 2);
        let sm = f.add_module(0, "hdd0");
        store_slot_paths(&sm, &f.tx, 0);
        let (_, sub) = sm.get_submodule_for_offset(PartitionChunkOffset::from(0))?;
        let meta = sub
            .db
            .view(|tx| tx.get_offset_meta(PartitionChunkOffset::from(0)))?
            .expect("offset 0 has a path row");
        let mut bytes = encode_offset_meta(&meta)?;
        *bytes.last_mut().expect("format byte") = 0;
        sub.db
            .write_raw_data_paths([(PartitionChunkOffset::from(0), bytes)])?;
        cache_paths_without_bodies(&f.db, &f.config, &f.tx, &[0]);

        assert_eq!(f.get(0, 2)?, Some(f.expected(0, 2)));
        Ok(())
    }

    /// The last chunk is shorter than the chunk size. Its path is still returned.
    #[test]
    fn stored_chunk_paths_include_a_partial_last_chunk() -> eyre::Result<()> {
        let (tmp, config) = opened_span("stored-paths-partial", 4);
        let chunk = config.consensus.chunk_size as usize;
        let tx = signed_tx(&config, patterned_bytes(9, chunk + chunk / 2));
        assert_eq!(tx.data_chunks()?.len(), 2);
        let sm = assigned(&config, 0, 0, "hdd0", 4);
        store_slot_paths(&sm, &tx, 0);
        let commitment = tx.header.data_commitment(&config.data_tree_geometry());
        let provider = make_provider(
            config,
            vec![Arc::new(sm)],
            create_test_db(&tmp.path().join("db")),
        );

        assert_eq!(
            provider.get_stored_chunk_paths(commitment, tx.header.data_size, 0, 2)?,
            Some(paths_of(&tx, 0, 2))
        );
        assert_eq!(
            provider.get_stored_chunk_paths(commitment, tx.header.data_size, 1, 2)?,
            Some(paths_of(&tx, 1, 2))
        );
        Ok(())
    }

    /// Chunk 0's cache read fails. Chunk 1 is absent. The range is missing.
    #[test]
    fn a_clean_miss_is_missing_even_when_another_chunk_errors() -> eyre::Result<()> {
        let _clear = ClearCacheFault;
        let f = StoredPathsFixture::new("stored-paths-clean-miss", 4, 2);
        set_cache_read_fault(Some(0));
        assert!(f.get(0, 2)?.is_none());
        Ok(())
    }

    fn cache_bodies(db: &DatabaseProvider, config: &Config, tx: &DataTransaction) {
        cache_chunks(db, config, tx, &tx.data_chunks().expect("chunks"));
    }

    fn assert_paths_verify(
        geometry: &irys_types::data_tree::Geometry,
        commitment: DataCommitment,
        data_size: u64,
        start: u32,
        paths: &[Vec<u8>],
    ) {
        for (index, path) in paths.iter().enumerate() {
            let offset = start + u32::try_from(index).expect("index fits");
            verify_data_chunk_path(
                geometry,
                commitment,
                data_size,
                TxChunkOffset::from(offset),
                path,
            )
            .unwrap_or_else(|error| panic!("chunk {offset} path does not verify: {error}"));
        }
    }

    /// 17 cached chunks (whether missing from modules or blocked by a module
    /// fault) are refused without decoding a single cache row.
    #[test]
    fn stored_chunk_paths_refuse_seventeen_cache_reads_without_reading_cache() -> eyre::Result<()> {
        let _clear = ClearIndexFault;
        let _clear_page = ClearPageFaults;

        for with_failing_module in [false, true] {
            let mut f = StoredPathsFixture::new("stored-paths-cache-cap", 32, 17);
            if with_failing_module {
                let _sm = f.add_module(0, "hdd0");
                crate::models::storage_module::set_data_root_page_faults([
                    crate::models::storage_module::DataRootPageFault::Fail,
                ]);
            }
            cache_bodies(&f.db, &f.config, &f.tx);
            let _ = take_cache_path_rows_read();
            assert_cache_limit(f.get(0, 17));
            assert_eq!(take_cache_path_rows_read(), 0, "the cache was read");
        }
        Ok(())
    }

    /// 16 cached chunks (with bodies) verify both alone and alongside 20 module chunks.
    #[test]
    fn stored_chunk_paths_serve_sixteen_cached_chunks_alone_and_with_a_module() -> eyre::Result<()>
    {
        let f_only = StoredPathsFixture::new("stored-paths-cache-16", 32, 16);
        cache_bodies(&f_only.db, &f_only.config, &f_only.tx);
        let _ = take_cache_path_rows_read();
        let paths = f_only.get(0, 16)?.expect("16 cache paths");
        assert_eq!(paths, f_only.expected(0, 16));
        assert_paths_verify(
            &f_only.config.data_tree_geometry(),
            f_only.commitment,
            f_only.tx.header.data_size,
            0,
            &paths,
        );
        assert_eq!(take_cache_path_rows_read(), 16);

        let mut f_mix = StoredPathsFixture::new("stored-paths-module-and-cache-cap", 36, 36);
        let sm = f_mix.add_module(0, "hdd0");
        store_paths_at(&sm, &f_mix.tx, 0, &(0..20).collect::<Vec<_>>());
        cache_bodies_at(&f_mix.db, &f_mix.config, &f_mix.tx, 20, 36);
        let _ = take_cache_path_rows_read();
        let mix_paths = f_mix.get(0, 36)?.expect("module paths plus 16 cache paths");
        assert_eq!(mix_paths, f_mix.expected(0, 36));
        assert_paths_verify(
            &f_mix.config.data_tree_geometry(),
            f_mix.commitment,
            f_mix.tx.header.data_size,
            0,
            &mix_paths,
        );
        assert_eq!(take_cache_path_rows_read(), 16);
        Ok(())
    }

    #[test]
    fn stored_chunk_paths_handle_zero_data_size_and_mismatched_cache_row() -> eyre::Result<()> {
        let f = StoredPathsFixture::new("stored-paths-zero-and-mismatch", 4, 2);
        assert_eq!(
            f.provider().get_stored_chunk_paths(f.commitment, 0, 0, 1)?,
            None
        );
        assert!(!tx_offset_within_data_size(
            TxChunkOffset::from(0),
            0,
            f.config.consensus.chunk_size,
        ));

        cache_bodies_at(&f.db, &f.config, &f.tx, 0, 1);
        f.db.update_cache_eyre(|tx| {
            let meta = tx
                .get::<irys_database::tables::CachedChunksIndex>(f.commitment)?
                .expect("cached index")
                .meta;
            let mut row = tx
                .get::<irys_database::tables::CachedChunks>(meta.chunk_key)?
                .expect("cached chunk");
            row.tx_offset = TxChunkOffset::from(99);
            tx.put::<irys_database::tables::CachedChunks>(meta.chunk_key, row)?;
            Ok(())
        })?;
        assert_eq!(f.get(0, 1)?, None);
        Ok(())
    }

    fn cache_bodies_at(
        db: &DatabaseProvider,
        config: &Config,
        tx: &DataTransaction,
        start: u32,
        end: u32,
    ) {
        let chunks: Vec<_> = tx
            .data_chunks()
            .expect("chunks")
            .into_iter()
            .filter(|chunk| {
                chunk.tx_offset >= TxChunkOffset::from(start)
                    && chunk.tx_offset < TxChunkOffset::from(end)
            })
            .collect();
        cache_chunks(db, config, tx, &chunks);
    }
}
