use irys_database::DatabaseProvider;
use irys_database::cached_unpacked_chunk;
use irys_database::db::DatabaseProviderCacheExt as _;
use irys_database::db_cache::data_size_to_chunk_count;
use irys_database::submodule::tables::DataRootInfo;
use irys_types::data_tree::data_commitment;
use irys_types::{
    ChunkFormat, Config, DataCommitment, DataLedger, DataRoot, LedgerChunkOffset, LedgerChunkRange,
    PackedChunk, PartitionChunkOffset, RelativeChunkOffset, TxChunkOffset, UnpackedChunk,
};
use nodit::{InclusiveInterval as _, interval::ii};
use opentelemetry::{KeyValue, global, metrics::Counter};
use std::collections::BTreeSet;
use std::sync::{
    LazyLock,
    atomic::{AtomicU64, Ordering},
};
use std::time::{Duration, Instant};
use tracing::{debug, warn};

use crate::models::index_read_metrics::{self, SERVE_DATA_ROOT, SERVE_LEDGER, SERVE_SPAN};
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
        let sms = self.modules_for_ledger(ledger);
        // A real read error is not a hole. That includes an index read.
        // A hit still wins. With no hit, the last error is returned.
        let mut disk_error: Option<eyre::Report> = None;

        'modules: for sm in &sms {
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
        drop(sms);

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

    fn modules_for_ledger(&self, ledger: DataLedger) -> Vec<std::sync::Arc<crate::StorageModule>> {
        self.storage_modules_guard
            .read()
            .iter()
            .filter(|sm| {
                sm.partition_assignment().and_then(|pa| pa.ledger_id) == Some(ledger as u32)
            })
            .cloned()
            .collect()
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

        let sms = self.modules_for_ledger(ledger);

        // The commitment binds the data size, so every placement found here has it.

        // An index error is not proof the root is absent. A later module may
        // still hold it. Return that error only when none does. A module with
        // no ledger range cannot be translated, so it is skipped.
        let mut disk_error: Option<eyre::Report> = None;
        // find a SM that contains this commitment, return the start_offsets once we find it
        for sm in &sms {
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
    use std::time::Duration;

    use crate::models::storage_module::SyncPausePoint;
    use crate::{StorageModule, StorageModuleInfo};

    use super::*;
    use irys_database::{cache_chunk, cache_data_root};
    use irys_packing::unpack_with_entropy;
    use irys_testing_utils::utils::TempDirBuilder;
    use irys_types::DataRoot;
    use irys_types::{
        Base64, Config, ConsensusConfig, DataTransaction, DataTransactionHeader,
        DataTransactionLedger, H256, LedgerChunkOffset, LedgerChunkRange, NodeConfig,
        PartitionChunkOffset, UnpackedChunk, irys::IrysSigner, ledger_chunk_offset_ii,
        partition::PartitionAssignment, partition_chunk_offset_ie,
    };
    use nodit::interval::ii;
    use rand::Rng as _;
    use rstest::rstest;

    struct FaultGuard(fn());
    impl Drop for FaultGuard {
        fn drop(&mut self) {
            (self.0)();
        }
    }

    fn clear_cache_fault() -> FaultGuard {
        FaultGuard(|| set_cache_read_fault(None))
    }

    fn clear_placement_fault() -> FaultGuard {
        FaultGuard(|| set_placement_read_fault(None))
    }

    fn clear_module_range_fault() -> FaultGuard {
        FaultGuard(|| set_module_range_read_fault(None))
    }

    fn clear_index_fault() -> FaultGuard {
        FaultGuard(|| set_data_root_index_faults(0))
    }

    /// Run `read` on a worker thread until `sm` pauses at `point`, invoke
    /// `on_pause`, then release the pause and return `read`'s result.
    fn with_paused_sync<T: Send>(
        sm: &Arc<StorageModule>,
        point: SyncPausePoint,
        read: impl FnOnce() -> T + Send,
        on_pause: impl FnOnce(&StorageModule) -> eyre::Result<()>,
    ) -> eyre::Result<T> {
        struct Release<'a>(&'a StorageModule);
        impl Drop for Release<'_> {
            fn drop(&mut self) {
                self.0.release_sync_pause();
            }
        }
        sm.pause_next_sync_at(point);
        std::thread::scope(|scope| {
            let (done_tx, done_rx) = std::sync::mpsc::channel();
            scope.spawn(move || {
                let _ = done_tx.send(read());
            });
            let _release = Release(sm);
            eyre::ensure!(
                sm.wait_for_sync_pause(Duration::from_secs(5)),
                "did not pause at {point:?}"
            );
            on_pause(sm)?;
            sm.release_sync_pause();
            done_rx
                .recv_timeout(Duration::from_secs(5))
                .map_err(|_| eyre::eyre!("paused read did not finish"))
        })
    }

    fn opened_span(
        prefix: &str,
        chunks: u64,
    ) -> (irys_testing_utils::utils::tempfile::TempDir, Config) {
        let tmp = TempDirBuilder::new().prefix(prefix).with_tracing().build();
        let node_config = NodeConfig {
            consensus: irys_types::ConsensusOptions::Custom(ConsensusConfig {
                chunk_size: 32,
                num_chunks_in_partition: chunks,
                entropy_packing_iterations: 1,
                ..ConsensusConfig::testing()
            }),
            base_directory: tmp.path().to_path_buf(),
            ..NodeConfig::testing()
        };
        (tmp, Config::new_with_random_peer_id(node_config))
    }

    fn opened_publish(
        prefix: &str,
    ) -> eyre::Result<(
        irys_testing_utils::utils::tempfile::TempDir,
        Config,
        StorageModule,
    )> {
        let (tmp, config) = opened_span(prefix, 100);
        let info = StorageModuleInfo {
            id: 0,
            partition_assignment: Some(PartitionAssignment::default()),
            submodules: vec![
                (partition_chunk_offset_ie!(0, 50), "hdd0".into()),
                (partition_chunk_offset_ie!(50, 100), "hdd1".into()),
            ],
        };
        let sm = StorageModule::new(&info, &config)?;
        sm.pack_with_zeros();
        Ok((tmp, config, sm))
    }

    fn create_test_db(path: &std::path::Path) -> DatabaseProvider {
        use irys_database::DatabaseProviderTestExt as _;
        DatabaseProvider::for_testing(path, &path.join("cache")).unwrap()
    }

    fn make_provider(
        config: Config,
        modules: Vec<Arc<StorageModule>>,
        db: DatabaseProvider,
    ) -> ChunkProvider {
        ChunkProvider::new(
            config,
            StorageModulesReadGuard::new(Arc::new(RwLock::new(modules))),
            db,
        )
    }

    fn patterned_bytes(tag: u8, len: usize) -> Vec<u8> {
        (0..len)
            .map(|i| tag.wrapping_add((i % 251) as u8))
            .collect()
    }

    fn signed_tx(config: &Config, bytes: Vec<u8>) -> DataTransaction {
        let irys = IrysSigner::random_signer(&config.consensus);
        let tx = irys.create_transaction(bytes, H256::zero()).unwrap();
        irys.sign_transaction(tx).unwrap()
    }

    fn one_chunk(config: &Config, byte: u8) -> (DataTransaction, Vec<u8>) {
        let data = vec![byte; config.consensus.chunk_size as usize];
        (signed_tx(config, data.clone()), data)
    }

    fn index_header(
        sm: &StorageModule,
        header: &DataTransactionHeader,
        ledger_start: u64,
        chunks: u64,
        ledger: DataLedger,
    ) -> eyre::Result<()> {
        let mut header = header.clone();
        header.ledger_id = u32::from(ledger);
        let (_tx_root, proofs) = DataTransactionLedger::merklize_tx_root(
            header.ledger_id,
            std::slice::from_ref(&header),
            sm.config.consensus.chunk_size,
        )
        .expect("positive test tx size");
        let range = LedgerChunkRange(ledger_chunk_offset_ii!(
            ledger_start,
            ledger_start + chunks - 1
        ));
        sm.index_transaction_data(&header, &proofs[0].proof, range, 0, ledger)
    }

    fn index_placement(
        sm: &StorageModule,
        tx: &DataTransaction,
        ledger_start: u64,
    ) -> eyre::Result<()> {
        let chunk_count = tx.data_chunks().unwrap().len() as u64;
        index_header(
            sm,
            &tx.header,
            ledger_start,
            chunk_count,
            DataLedger::Publish,
        )
    }

    fn index_one(sm: &StorageModule, tx: &DataTransaction, ledger_offset: u64) {
        let ledger =
            DataLedger::try_from(sm.partition_assignment().unwrap().ledger_id.unwrap()).unwrap();
        index_header(sm, &tx.header, ledger_offset, 1, ledger).unwrap();
    }

    fn write_chunks(sm: &StorageModule, chunks: &[UnpackedChunk]) -> eyre::Result<()> {
        for chunk in chunks {
            sm.write_data_chunk(chunk)?;
        }
        Ok(())
    }

    fn write_one(sm: &StorageModule, tx: &DataTransaction, bytes: &[u8]) {
        sm.write_data_chunk(&UnpackedChunk {
            data_root: tx.header.data_root,
            data_size: tx.header.data_size,
            data_path: tx.chunk_proof(TxChunkOffset::from(0_u32)).unwrap(),
            bytes: Base64(bytes.to_vec()),
            tx_offset: TxChunkOffset::from(0_u32),
        })
        .expect("write stored chunk");
    }

    /// Name the chunk in the index without writing its bytes. A one-offset read
    /// then errors instead of reporting a hole.
    fn remember_data_path(
        sm: &StorageModule,
        partition_offset: PartitionChunkOffset,
        data_path: &Vec<u8>,
    ) {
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

    fn store_one(
        sm: &StorageModule,
        config: &Config,
        tx: &DataTransaction,
        part_offset: u32,
        ledger_offset: u64,
        bytes: &[u8],
    ) {
        pack_entropy(sm, config, part_offset);
        index_one(sm, tx, ledger_offset);
        write_one(sm, tx, bytes);
        sm.sync_pending_chunks().expect("sync");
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

    fn overflow_module(config: &Config, id: usize, name: &str) -> (StorageModule, u64) {
        let chunks = 4_u64;
        let slot = usize::try_from(u64::MAX / chunks).expect("slot index fits");
        let start = (slot as u64) * chunks;
        assert!(
            start.checked_add(chunks).is_none(),
            "the fixture must overflow the exclusive end"
        );
        let module = StorageModule::new(
            &StorageModuleInfo {
                id,
                partition_assignment: Some(PartitionAssignment {
                    slot_index: Some(slot),
                    partition_hash: H256::repeat_byte(9),
                    ..PartitionAssignment::default()
                }),
                submodules: vec![(partition_chunk_offset_ie!(0, 4), name.into())],
            },
            config,
        )
        .expect("module with an overflowing slot");
        (module, start)
    }

    fn lookup_size(
        provider: &ChunkProvider,
        ledger: DataLedger,
        data_root: DataRoot,
        data_size: u64,
        offset: u32,
    ) -> eyre::Result<Option<u64>> {
        let commitment =
            data_commitment(&provider.config.data_tree_geometry(), data_root, data_size);
        let chunk =
            provider.get_chunk_by_commitment(ledger, commitment, TxChunkOffset::from(offset))?;
        Ok(chunk.map(|c| match c {
            ChunkFormat::Packed(p) => p.data_size,
            ChunkFormat::Unpacked(u) => u.data_size,
        }))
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
        assert_eq!(
            UnpackedChunk {
                data_root: packed.data_root,
                data_size: packed.data_size,
                data_path: packed.data_path.clone(),
                bytes: Base64(unpacked_data),
                tx_offset: packed.tx_offset,
            },
            *expected
        );
        Ok(())
    }

    fn assert_offset_absent(
        provider: &ChunkProvider,
        commitment: DataCommitment,
        offset: u32,
    ) -> eyre::Result<()> {
        let served = provider.get_chunk_by_commitment(
            DataLedger::Publish,
            commitment,
            TxChunkOffset::from(offset),
        )?;
        eyre::ensure!(
            served.is_none(),
            "tx offset {offset} of {commitment} was served: {served:?}"
        );
        Ok(())
    }

    fn leaf_path(max_byte: u64) -> Vec<u8> {
        let mut path = vec![0_u8; 64];
        path[56..].copy_from_slice(&max_byte.to_be_bytes());
        path
    }

    #[test]
    fn missing_on_disk_matches_only_the_typed_hole() {
        let hole = eyre::Report::from(ChunkMissingOnDisk);
        assert!(missing_on_disk(&hole));
        assert!(missing_on_disk(&hole.wrap_err("outer context")));
        assert!(!missing_on_disk(&eyre::eyre!("some other failure")));
    }

    /// Packed serving and placement bounds across adjacent, partial-final,
    /// cross-submodule, and back-to-back duplicate placements in one module.
    #[test]
    fn storage_commitment_bounds_and_packed_serving() -> eyre::Result<()> {
        let (tmp, config, sm) = opened_publish("storage_bounds_and_serving")?;
        let cs = config.consensus.chunk_size as usize;
        let geo = config.data_tree_geometry();

        // 1. Adjacent placements: tx_a at 10..=11, tx_b at 12..=13.
        let tx_a = signed_tx(&config, patterned_bytes(0xA1, cs * 2));
        let tx_b = signed_tx(&config, patterned_bytes(0xB2, cs * 2));
        assert_ne!(tx_a.header.data_root, tx_b.header.data_root);
        index_placement(&sm, &tx_a, 10)?;
        index_placement(&sm, &tx_b, 12)?;

        // 2. Partial final chunk: tx_c at 20..=22 (2.5 chunks), tx_d at 23.
        let short_len = cs / 2;
        let tx_c = signed_tx(&config, patterned_bytes(0x11, cs * 2 + short_len));
        let tx_d = signed_tx(&config, patterned_bytes(0x22, cs));
        index_placement(&sm, &tx_c, 20)?;
        index_placement(&sm, &tx_d, 23)?;

        // 3. Same commitment back to back: tx_e at 30..=31 and 32..=33.
        let tx_e = signed_tx(&config, patterned_bytes(0x42, cs * 2));
        index_placement(&sm, &tx_e, 30)?;
        index_placement(&sm, &tx_e, 32)?;

        // 4. Random 2.5-chunk tx spanning submodule boundary (49..=51).
        let mut rand_bytes = vec![0_u8; (cs as f64 * 2.5).round() as usize];
        rand::thread_rng().fill(&mut rand_bytes[..]);
        let tx_cross = signed_tx(&config, rand_bytes);
        index_placement(&sm, &tx_cross, 49)?;

        let chunks_a = tx_a.data_chunks()?;
        let chunks_b = tx_b.data_chunks()?;
        let chunks_c = tx_c.data_chunks()?;
        let chunks_d = tx_d.data_chunks()?;
        let chunks_e = tx_e.data_chunks()?;
        let chunks_cross = tx_cross.data_chunks()?;
        assert_eq!(chunks_c[2].bytes.0.len(), short_len);
        for chunks in [
            &chunks_a,
            &chunks_b,
            &chunks_c,
            &chunks_d,
            &chunks_e,
            &chunks_cross,
        ] {
            write_chunks(&sm, chunks)?;
        }
        sm.sync_pending_chunks()?;

        let provider = make_provider(
            config.clone(),
            vec![Arc::new(sm)],
            create_test_db(&tmp.path().join("irys_db")),
        );

        // Adjacent: last chunk of A and first of B serve; offset 2 of A does not return B.
        assert_serves_packed(&provider, &config, &chunks_a[1])?;
        assert_serves_packed(&provider, &config, &chunks_b[0])?;
        assert_offset_absent(&provider, tx_a.header.data_commitment(&geo), 2)?;

        // Partial final chunk: chunk 2 of C and chunk 0 of D serve; offset 3 of C is absent.
        assert_serves_packed(&provider, &config, &chunks_c[2])?;
        assert_serves_packed(&provider, &config, &chunks_d[0])?;
        assert_offset_absent(&provider, tx_c.header.data_commitment(&geo), 3)?;

        // Back-to-back duplicate: offset 2 does not alias into second placement's chunk 0.
        assert_serves_packed(&provider, &config, &chunks_e[0])?;
        assert_serves_packed(&provider, &config, &chunks_e[1])?;
        let second = provider
            .get_chunk_by_ledger_offset(DataLedger::Publish, LedgerChunkOffset::from(32_u64))?
            .ok_or_else(|| eyre::eyre!("second placement was not stored"))?;
        assert_eq!(second.data_root, tx_e.header.data_root);
        assert_eq!(second.tx_offset, TxChunkOffset::from(0_u32));
        assert_offset_absent(&provider, tx_e.header.data_commitment(&geo), 2)?;

        // Cross-submodule 2.5-chunk tx serves every chunk packed.
        for chunk in &chunks_cross {
            assert_serves_packed(&provider, &config, chunk)?;
        }
        Ok(())
    }

    /// Cache-only commitment lookups without storage modules: normal chunks,
    /// out-of-range cached rows past `data_size`, and two sizes of one root.
    #[test]
    fn cache_commitment_serving_two_sizes_and_bounds() -> eyre::Result<()> {
        let (tmp, config) = opened_span("cache_commitment_all", 100);
        let cs = config.consensus.chunk_size as usize;
        let geo = config.data_tree_geometry();
        let db = create_test_db(&tmp.path().join("irys_db"));

        // 1. Standard 2.5-chunk upload served from cache with no storage module.
        let mut rand_bytes = vec![0_u8; (cs as f64 * 2.5).round() as usize];
        rand::thread_rng().fill(&mut rand_bytes[..]);
        let rand_tx = signed_tx(&config, rand_bytes);
        let rand_chunks = rand_tx.data_chunks()?;
        cache_chunks(&db, &config, &rand_tx, &rand_chunks);

        // 2. Two sizes of one data tree root are distinct commitments.
        let short_tx = signed_tx(&config, patterned_bytes(0x21, cs * 2));
        let short_chunks = short_tx.data_chunks()?;
        let data_root = short_tx.header.data_root;
        let short_size = short_tx.header.data_size;
        let mut long_header = short_tx.header.clone();
        long_header.id = H256::random();
        long_header.data_size = (cs * 3) as u64;
        let long_size = long_header.data_size;
        let mut long_chunks: Vec<UnpackedChunk> = short_chunks
            .iter()
            .cloned()
            .map(|c| UnpackedChunk {
                data_size: long_size,
                ..c
            })
            .collect();
        let tail = UnpackedChunk {
            data_root,
            data_size: long_size,
            data_path: Base64(vec![0x77; 4]),
            bytes: Base64(vec![0x5A; cs]),
            tx_offset: TxChunkOffset::from(2_u32),
        };
        long_chunks.push(tail.clone());
        assert_ne!(
            short_tx.header.data_commitment(&geo),
            long_header.data_commitment(&geo)
        );
        cache_chunks(&db, &config, &short_tx, &short_chunks);

        // 3. Cached body stored past `chunk_count(data_size)` must not be served.
        let bounded_tx = signed_tx(&config, patterned_bytes(0x7C, cs * 2));
        let bounded_chunks = bounded_tx.data_chunks()?;
        let past_end = TxChunkOffset::from(2_u32);
        cache_chunks(&db, &config, &bounded_tx, &bounded_chunks);
        db.update_cache_eyre(|wtx| {
            cache_data_root(wtx, &long_header, None, &geo)?;
            for chunk in &long_chunks {
                cache_chunk(wtx, chunk, &geo)?;
            }
            // Distinct data_path so the cache stores the out-of-range index entry.
            cache_chunk(
                wtx,
                &UnpackedChunk {
                    data_root: bounded_tx.header.data_root,
                    data_size: bounded_tx.header.data_size,
                    data_path: Base64(vec![0xEE, 0xEE, 0xEE, past_end.0 as u8]),
                    bytes: Base64(vec![0xFF; 4]),
                    tx_offset: past_end,
                },
                &geo,
            )?;
            Ok(())
        })?;

        let provider = make_provider(config, Vec::new(), db);
        let ledger = DataLedger::Submit;

        // Check standard cache-backed serving + miss.
        let rand_commitment = rand_tx.header.data_commitment(&geo);
        for expected in &rand_chunks {
            let served = provider
                .get_chunk_by_commitment(ledger, rand_commitment, expected.tx_offset)?
                .expect("cache-backed fetch should find body");
            assert_eq!(served.as_unpacked().expect("unpacked"), *expected);
        }
        assert!(
            provider
                .get_chunk_by_commitment(ledger, rand_commitment, TxChunkOffset::from(99_u32))?
                .is_none()
        );

        // Check two sizes of one root: each commitment serves only its own size & offsets.
        assert_eq!(
            lookup_size(&provider, ledger, data_root, short_size, 1)?,
            Some(short_size)
        );
        assert_eq!(
            lookup_size(&provider, ledger, data_root, long_size, 1)?,
            Some(long_size)
        );
        assert_eq!(
            provider
                .get_chunk_by_commitment(
                    ledger,
                    data_commitment(&geo, data_root, short_size),
                    TxChunkOffset::from(1_u32),
                )?
                .expect("short holds offset 1")
                .as_unpacked()
                .expect("unpacked"),
            short_chunks[1]
        );
        assert_eq!(
            lookup_size(&provider, ledger, data_root, long_size, 2)?,
            Some(long_size)
        );
        assert_eq!(
            lookup_size(&provider, ledger, data_root, short_size, 2)?,
            None
        );
        assert_eq!(
            provider
                .get_chunk_by_commitment(
                    ledger,
                    data_commitment(&geo, data_root, long_size),
                    TxChunkOffset::from(2_u32),
                )?
                .expect("long holds offset 2")
                .as_unpacked()
                .expect("unpacked"),
            tail
        );
        assert_eq!(
            lookup_size(&provider, ledger, data_root, long_size, 3)?,
            None
        );
        assert_eq!(
            lookup_size(&provider, ledger, data_root, short_size, 3)?,
            None
        );

        // Check cached offset past data_size is rejected while last valid offset serves.
        let bounded_commitment = bounded_tx.header.data_commitment(&geo);
        let last = provider
            .get_chunk_by_commitment(ledger, bounded_commitment, bounded_chunks[1].tx_offset)?
            .expect("last valid cached chunk");
        assert_eq!(last.as_unpacked().expect("unpacked"), bounded_chunks[1]);
        assert!(
            provider
                .get_chunk_by_commitment(ledger, bounded_commitment, past_end)?
                .is_none(),
            "cached offset past data_size must not be served"
        );
        Ok(())
    }

    /// Two sizes of one data tree root placed in a storage module. Each
    /// commitment is a point lookup of its own placement.
    #[test]
    fn get_by_commitment_from_storage_with_two_sizes_of_one_root() -> eyre::Result<()> {
        let (tmp, config, sm) = opened_publish("data_root_two_sizes_sm")?;
        let cs = config.consensus.chunk_size as usize;

        let long_tx = signed_tx(&config, patterned_bytes(0x63, cs * 3));
        let long_chunks = long_tx.data_chunks()?;
        let data_root = long_tx.header.data_root;
        let long_size = long_tx.header.data_size;
        let mut short_header = long_tx.header.clone();
        short_header.id = H256::random();
        short_header.data_size = (cs * 2) as u64;
        let short_size = short_header.data_size;
        let short_chunks: Vec<UnpackedChunk> = long_chunks[..2]
            .iter()
            .cloned()
            .map(|c| UnpackedChunk {
                data_size: short_size,
                ..c
            })
            .collect();

        index_header(&sm, &long_tx.header, 10, 3, DataLedger::Publish)?;
        index_header(&sm, &short_header, 20, 2, DataLedger::Publish)?;
        write_chunks(&sm, &long_chunks)?;
        write_chunks(&sm, &short_chunks)?;
        sm.sync_pending_chunks()?;

        let provider = make_provider(
            config,
            vec![Arc::new(sm)],
            create_test_db(&tmp.path().join("irys_db")),
        );
        let ledger = DataLedger::Publish;
        assert_eq!(
            lookup_size(&provider, ledger, data_root, short_size, 1)?,
            Some(short_size)
        );
        assert_eq!(
            lookup_size(&provider, ledger, data_root, long_size, 1)?,
            Some(long_size)
        );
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

    /// Missing module, cache fallback when SM has no body, indexed holes
    /// counted as misses (not errors), and cross-slot span recovery.
    #[test]
    fn span_and_ledger_fallback_with_missing_bodies_and_holes() {
        let (tmp, config) = opened_span("span-fallback-and-holes", 4);
        let empty_db = create_test_db(&tmp.path().join("empty"));

        // 1. No storage module => ledger point read is absent.
        let no_sm = make_provider(config.clone(), Vec::new(), empty_db.clone());
        assert!(
            no_sm
                .get_chunk_by_ledger_offset(DataLedger::Publish, LedgerChunkOffset::from(0))
                .unwrap()
                .is_none()
        );

        // 2. Indexed offset with no body uses cache for span, not ledger point read.
        let sm0 = assigned(&config, 0, 0, "hdd0", 4);
        let (tx0, data0) = one_chunk(&config, 7);
        index_one(&sm0, &tx0, 0);
        // Offset 3 on sm0 is an indexed hole with a data_path but no bytes on disk.
        let (hole_tx, hole_data) = one_chunk(&config, 3);
        index_one(&sm0, &hole_tx, 3);
        let hole_off = PartitionChunkOffset(3);
        remember_data_path(
            &sm0,
            hole_off,
            &hole_tx.chunk_proof(TxChunkOffset::from(0_u32)).unwrap().0,
        );
        let err = sm0
            .generate_full_chunks(hole_off, hole_off)
            .expect_err("indexed chunk with no bytes");
        assert!(
            err.to_string()
                .contains("Could not find chunk bytes on disk"),
            "{err}"
        );
        assert!(missing_on_disk(&err), "{err}");
        let sm0 = Arc::new(sm0);

        // With empty cache: offset 0 is None/empty; hole at 3 is a miss (not error).
        let uncached = make_provider(config.clone(), vec![Arc::clone(&sm0)], empty_db);
        assert!(
            uncached
                .get_chunk_by_ledger_offset(DataLedger::Publish, LedgerChunkOffset::from(0))
                .unwrap()
                .is_none()
        );
        assert!(
            uncached
                .get_unpacked_chunks_by_ledger_span(
                    DataLedger::Publish,
                    LedgerChunkOffset::from(0),
                    LedgerChunkOffset::from(0),
                )
                .unwrap()
                .is_empty()
        );
        let _ = take_chunk_read_notes();
        let hole_span = uncached
            .get_unpacked_chunks_by_ledger_span(
                DataLedger::Publish,
                LedgerChunkOffset::from(3),
                LedgerChunkOffset::from(3),
            )
            .expect("a hole is absent, not a failed span");
        assert!(hole_span.is_empty(), "{hole_span:?}");
        let notes = take_chunk_read_notes();
        assert!(notes.contains(&("serve_span", "storage_module", "miss")));
        assert!(!notes.contains(&("serve_span", "storage_module", "error")));

        // 3. Cache populates offset 0 and hole offset 3; slot 1 holds packed offset 4.
        let good = assigned(&config, 1, 1, "hdd1", 4);
        let (good_tx, good_data) = one_chunk(&config, 9);
        store_one(&good, &config, &good_tx, 0, 4, &good_data);
        let db = create_test_db(&tmp.path().join("db"));
        cache_one(&db, &config, &tx0, &data0);
        cache_one(&db, &config, &hole_tx, &hole_data);
        let provider = make_provider(config, vec![sm0, Arc::new(good)], db);

        for off in [0_u64, 3, 100] {
            assert!(
                provider
                    .get_chunk_by_ledger_offset(DataLedger::Publish, LedgerChunkOffset::from(off))
                    .unwrap()
                    .is_none(),
                "ledger route does not pack cached bodies (offset {off})"
            );
        }
        let span0 = provider
            .get_unpacked_chunks_by_ledger_span(
                DataLedger::Publish,
                LedgerChunkOffset::from(0),
                LedgerChunkOffset::from(0),
            )
            .unwrap();
        assert_eq!(span0.len(), 1);
        assert_eq!(span0[0].1.bytes.0, data0);

        let span34 = provider
            .get_unpacked_chunks_by_ledger_span(
                DataLedger::Publish,
                LedgerChunkOffset::from(3),
                LedgerChunkOffset::from(4),
            )
            .expect("a bad offset must not fail the span");
        assert_eq!(span34.len(), 2);
        assert_eq!(
            (*span34[0].0, span34[0].1.bytes.0.as_slice()),
            (3, hole_data.as_slice())
        );
        assert_eq!(
            (*span34[1].0, span34[1].1.bytes.0.as_slice()),
            (4, good_data.as_slice())
        );
    }

    /// One cache read error in a span is that offset only. A single-offset
    /// caller still receives the error.
    #[test]
    fn span_omits_one_cache_read_error() -> eyre::Result<()> {
        let _clear = clear_cache_fault();
        let (tmp, config) = opened_span("span-cache-read-error", 4);
        let cs = config.consensus.chunk_size as usize;
        let sm = assigned(&config, 0, 0, "hdd0", 4);
        let tx = signed_tx(&config, patterned_bytes(0x5A, cs * 3));
        index_placement(&sm, &tx, 0)?;
        let chunks = tx.data_chunks()?;
        let db = create_test_db(&tmp.path().join("db"));
        cache_chunks(&db, &config, &tx, &chunks);
        let provider = make_provider(config, vec![Arc::new(sm)], db);
        let commitment = tx
            .header
            .data_commitment(&provider.config.data_tree_geometry());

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
        assert_eq!((*span[0].0, &span[0].1.bytes.0), (0, &chunks[0].bytes.0));
        assert_eq!((*span[1].0, &span[1].1.bytes.0), (2, &chunks[2].bytes.0));

        let notes = take_chunk_read_notes();
        assert_eq!(
            notes
                .iter()
                .filter(|n| **n == ("serve_span", "cache", "error"))
                .count(),
            1
        );

        let span_err = provider
            .get_unpacked_chunks_by_ledger_span(
                DataLedger::Publish,
                LedgerChunkOffset::from(1),
                LedgerChunkOffset::from(1),
            )
            .expect_err("all-error cache span returns error");
        assert!(span_err.to_string().contains("injected cache read error"));

        let point_err = provider
            .get_chunk_by_commitment(DataLedger::Publish, commitment, TxChunkOffset::from(1))
            .expect_err("single-offset cache read still returns error");
        assert!(point_err.to_string().contains("injected cache read error"));

        let kept = provider
            .get_chunk_by_commitment(DataLedger::Publish, commitment, TxChunkOffset::from(0))?
            .expect("neighboring offset still served");
        assert_eq!(
            kept.as_unpacked().expect("unpacked").bytes.0,
            chunks[0].bytes.0
        );
        Ok(())
    }

    /// Placement index faults on single and overlapping slot-turnover modules,
    /// plus deduplication when two modules cover the same slot.
    #[test]
    fn span_placement_faults_and_overlapping_slots() -> eyre::Result<()> {
        let _clear = clear_placement_fault();
        let (tmp, config) = opened_span("span-placement-and-overlap", 4);
        let cs = config.consensus.chunk_size as usize;

        // 1. Single module: all-error span fails; partial span keeps readable neighbor.
        let sm_partial = assigned(&config, 0, 0, "hdd_partial", 4);
        let tx_pair = signed_tx(&config, patterned_bytes(0x6B, cs * 2));
        index_placement(&sm_partial, &tx_pair, 0)?;
        let pair_chunks = tx_pair.data_chunks()?;
        let db_pair = create_test_db(&tmp.path().join("db_pair"));
        cache_chunks(&db_pair, &config, &tx_pair, &pair_chunks);
        let p_partial = make_provider(config.clone(), vec![Arc::new(sm_partial)], db_pair);

        set_placement_read_fault(Some(0));
        let err = p_partial
            .get_unpacked_chunks_by_ledger_span(
                DataLedger::Publish,
                LedgerChunkOffset::from(0),
                LedgerChunkOffset::from(0),
            )
            .expect_err("all-error placement span fails");
        assert!(err.to_string().contains("injected placement index error"));
        let partial = p_partial.get_unpacked_chunks_by_ledger_span(
            DataLedger::Publish,
            LedgerChunkOffset::from(0),
            LedgerChunkOffset::from(1),
        )?;
        assert_eq!(partial.len(), 1);
        assert_eq!(
            (*partial[0].0, &partial[0].1.bytes.0),
            (1, &pair_chunks[1].bytes.0)
        );

        // 2. Two overlapping modules on slot 0: both failing -> error; one serving -> serves;
        //    both serving -> deduplicated to one entry.
        let m0 = Arc::new(assigned(&config, 1, 0, "hdd0", 4));
        let m1 = Arc::new(assigned(&config, 2, 0, "hdd1", 4));
        let db = create_test_db(&tmp.path().join("db_overlap"));
        let p_overlap = make_provider(config.clone(), vec![Arc::clone(&m0), Arc::clone(&m1)], db);

        let both_err = p_overlap
            .get_unpacked_chunks_by_ledger_span(
                DataLedger::Publish,
                LedgerChunkOffset::from(0),
                LedgerChunkOffset::from(0),
            )
            .expect_err("both overlapping modules failing returns error");
        assert!(
            both_err
                .to_string()
                .contains("injected placement index error")
        );

        let (tx, bytes) = one_chunk(&config, 5);
        store_one(&m0, &config, &tx, 0, 0, &bytes);
        let one_ok = p_overlap.get_unpacked_chunks_by_ledger_span(
            DataLedger::Publish,
            LedgerChunkOffset::from(0),
            LedgerChunkOffset::from(0),
        )?;
        assert_eq!(one_ok.len(), 1);
        assert_eq!(one_ok[0].1.bytes.0, bytes);

        set_placement_read_fault(None);
        store_one(&m1, &config, &tx, 0, 0, &bytes);
        let dedup = p_overlap.get_unpacked_chunks_by_ledger_span(
            DataLedger::Publish,
            LedgerChunkOffset::from(0),
            LedgerChunkOffset::from(0),
        )?;
        assert_eq!(dedup.len(), 1);
        assert_eq!(
            (dedup[0].0, &dedup[0].1.bytes.0),
            (LedgerChunkOffset::from(0), &bytes)
        );
        Ok(())
    }

    /// Module range-read faults: sole module fails, failing module beside an
    /// empty slot fails, failing module beside a healthy replica serves.
    #[test]
    fn span_module_range_read_faults() -> eyre::Result<()> {
        let _clear = clear_module_range_fault();
        let (tmp, config) = opened_span("span-module-range-faults", 4);
        let failing = Arc::new(assigned(&config, 0, 0, "hdd0", 4));
        let empty_next = Arc::new(assigned(&config, 1, 1, "hdd1", 4));
        let serving = Arc::new(assigned(&config, 2, 0, "hdd2", 4));
        let (tx, bytes) = one_chunk(&config, 5);
        store_one(&serving, &config, &tx, 0, 0, &bytes);
        let db = create_test_db(&tmp.path().join("db"));

        set_module_range_read_fault(Some(failing.id));
        for (modules, to, msg) in [
            (vec![Arc::clone(&failing)], 0_u64, "sole failing module"),
            (
                vec![empty_next, Arc::clone(&failing)],
                7,
                "failing module beside an empty slot",
            ),
        ] {
            let p = make_provider(config.clone(), modules, db.clone());
            let err = p
                .get_unpacked_chunks_by_ledger_span(
                    DataLedger::Publish,
                    LedgerChunkOffset::from(0),
                    LedgerChunkOffset::from(to),
                )
                .expect_err(msg);
            assert!(
                err.to_string()
                    .contains("injected storage module range read error"),
                "{msg}: {err}"
            );
        }

        let p_replica = make_provider(config, vec![serving, failing], db);
        let span = p_replica.get_unpacked_chunks_by_ledger_span(
            DataLedger::Publish,
            LedgerChunkOffset::from(0),
            LedgerChunkOffset::from(0),
        )?;
        assert_eq!(span.len(), 1);
        assert_eq!(span[0].1.bytes.0, bytes);
        Ok(())
    }

    /// Overflowing slot exclusive end fails both span (recording error metric)
    /// and point reads, while a healthy slot still serves its own copy.
    #[test]
    fn overflowing_slot_end_errors_unless_healthy_replica_serves() -> eyre::Result<()> {
        let (tmp, config) = opened_span("slot-end-overflow", 4);
        let (overflow, start) = overflow_module(&config, 0, "hdd0");
        let overflow = Arc::new(overflow);
        let db = create_test_db(&tmp.path().join("db"));

        let p_only = make_provider(config.clone(), vec![Arc::clone(&overflow)], db.clone());
        let _ = take_chunk_read_notes();
        let span_err = p_only
            .get_unpacked_chunks_by_ledger_span(
                DataLedger::Publish,
                LedgerChunkOffset::from(start),
                LedgerChunkOffset::from(start),
            )
            .expect_err("overflowing slot span fails");
        assert!(span_err.to_string().contains("ledger slot end overflow"));
        assert!(take_chunk_read_notes().contains(&("serve_span", "storage_module", "error")));

        let point_err = p_only
            .get_chunk_by_ledger_offset(DataLedger::Publish, LedgerChunkOffset::from(start))
            .expect_err("overflowing slot point read fails");
        assert!(point_err.to_string().contains("ledger slot end overflow"));

        let serving = assigned(&config, 1, 0, "hdd1", 4);
        let (tx, bytes) = one_chunk(&config, 5);
        store_one(&serving, &config, &tx, 0, 0, &bytes);
        let p_both = make_provider(config, vec![Arc::new(serving), overflow], db);
        let span = p_both.get_unpacked_chunks_by_ledger_span(
            DataLedger::Publish,
            LedgerChunkOffset::from(0),
            LedgerChunkOffset::from(0),
        )?;
        assert_eq!(span.len(), 1);
        assert_eq!(span[0].1.bytes.0, bytes);
        Ok(())
    }

    /// A module with no ledger slot is skipped without counting a read error
    /// and does not prevent a later module from answering offset scans.
    #[test]
    fn module_without_ledger_slot_is_skipped_without_error() -> eyre::Result<()> {
        let (tmp, config) = opened_span("no-ledger-slot", 4);
        let (tx, _data) = one_chunk(&config, 3);
        let commitment = tx.header.data_commitment(&config.data_tree_geometry());
        let skipped = assigned(&config, 0, 0, "hdd0", 4);
        let mut assignment = skipped.partition_assignment().expect("assigned");
        assignment.slot_index = None;
        skipped.set_memory_assignment(Some(assignment));
        let skipped = Arc::new(skipped);
        let good = assigned(&config, 1, 1, "hdd1", 4);
        index_one(&good, &tx, 4);
        let db = create_test_db(&tmp.path().join("db"));

        let alone = make_provider(config.clone(), vec![Arc::clone(&skipped)], db.clone());
        let _ = take_chunk_read_notes();
        let span = alone.get_unpacked_chunks_by_ledger_span(
            DataLedger::Publish,
            LedgerChunkOffset::from(0),
            LedgerChunkOffset::from(0),
        )?;
        assert!(span.is_empty());
        assert!(!take_chunk_read_notes().contains(&("serve_span", "storage_module", "error")));
        assert!(
            alone
                .get_ledger_offsets_for_commitment(DataLedger::Publish, commitment)?
                .is_none()
        );

        let both = make_provider(config, vec![skipped, Arc::new(good)], db);
        assert_eq!(
            both.get_ledger_offsets_for_commitment(DataLedger::Publish, commitment)?,
            Some(vec![4])
        );
        Ok(())
    }

    /// The tx offset comes from the placement. A stored leaf note of 0, or one
    /// past `u32::MAX` chunks, does not change it and does not drop the offset.
    #[test]
    fn span_takes_the_tx_offset_from_the_placement_not_the_leaf_note() -> eyre::Result<()> {
        let (_tmp, config) = opened_span("span-placement-offset", 8);
        let sm = assigned(&config, 0, 0, "hdd0", 8);
        let (zero_note, bytes_zero) = one_chunk(&config, 1);
        let (wide_note, bytes_wide) = one_chunk(&config, 3);
        store_one(&sm, &config, &zero_note, 0, 0, &bytes_zero);
        store_one(&sm, &config, &wide_note, 2, 2, &bytes_wide);

        let zero_path = leaf_path(0);
        let wide_max = (u64::from(u32::MAX) + 2) * config.consensus.chunk_size
            - config.consensus.chunk_size
            + 1;
        let wide_path = leaf_path(wide_max);
        remember_data_path(&sm, PartitionChunkOffset(0), &zero_path);
        remember_data_path(&sm, PartitionChunkOffset(2), &wide_path);

        let packed = sm.generate_full_chunks(PartitionChunkOffset(0), PartitionChunkOffset(2))?;
        assert_eq!(packed.keys().map(|o| o.0).collect::<Vec<_>>(), vec![0, 2]);
        for (offset, path) in [(0, &zero_path), (2, &wide_path)] {
            let chunk = &packed[&PartitionChunkOffset(offset)];
            assert_eq!(chunk.data_path.0, *path);
            assert_eq!(chunk.tx_offset, TxChunkOffset::from(0_u32));
        }
        Ok(())
    }

    /// Concurrent ledger change, same-ledger slot move, or move to an
    /// overflowing slot outside the offset before snapshot capture must miss.
    #[rstest]
    #[case::span_ledger_change(true, 0, None, false)]
    #[case::offset_ledger_change(false, 0, None, false)]
    #[case::offset_slot_0_to_1(false, 0, Some(1), false)]
    #[case::offset_slot_1_to_0(false, 1, Some(0), false)]
    #[case::offset_move_to_overflow_outside(false, 0, Some(usize::try_from(u64::MAX / 4).unwrap()), true)]
    fn assignment_change_before_snapshot_returns_nothing(
        #[case] span: bool,
        #[case] old_slot: usize,
        #[case] new_slot: Option<usize>,
        #[case] empty_module: bool,
    ) -> eyre::Result<()> {
        let (tmp, config) = opened_span("serve-assignment-change", 4);
        let ledger_offset = LedgerChunkOffset::from(old_slot as u64 * 4);
        let sm = assigned(&config, 0, old_slot, "hdd0", 4);
        let ledger = if empty_module {
            DataLedger::Publish
        } else {
            let mut submit = sm.partition_assignment().expect("assigned");
            submit.ledger_id = Some(DataLedger::Submit as u32);
            sm.set_memory_assignment(Some(submit));
            let (tx, bytes) = one_chunk(&config, 0x11);
            store_one(&sm, &config, &tx, 0, *ledger_offset, &bytes);
            DataLedger::Submit
        };
        let sm = Arc::new(sm);
        let before = sm.partition_assignment().expect("assigned");
        let provider = make_provider(
            config,
            vec![Arc::clone(&sm)],
            create_test_db(&tmp.path().join("db")),
        );

        if !empty_module {
            let preview_ok = if span {
                provider
                    .get_unpacked_chunks_by_ledger_span(ledger, ledger_offset, ledger_offset)?
                    .len()
                    == 1
            } else {
                provider
                    .get_chunk_by_ledger_offset(ledger, ledger_offset)?
                    .is_some()
            };
            eyre::ensure!(preview_ok, "chunk must be served before assignment change");
        }

        let served = with_paused_sync(
            &sm,
            SyncPausePoint::AfterServeModuleSelected,
            || {
                if span {
                    provider
                        .get_unpacked_chunks_by_ledger_span(ledger, ledger_offset, ledger_offset)
                        .map(|chunks| !chunks.is_empty())
                } else {
                    provider
                        .get_chunk_by_ledger_offset(ledger, ledger_offset)
                        .map(|chunk| chunk.is_some())
                }
            },
            |sm| {
                let mut moved = before;
                if let Some(slot) = new_slot {
                    moved.slot_index = Some(slot);
                } else {
                    moved.ledger_id = Some(DataLedger::Publish as u32);
                }
                eyre::ensure!(moved.entropy_identity() == before.entropy_identity());
                sm.set_memory_assignment(Some(moved));
                Ok(())
            },
        )??;
        eyre::ensure!(
            !served,
            "assignment change before snapshot must return a miss"
        );
        Ok(())
    }

    /// A same-identity slot move either between span translation and body read,
    /// or before the span cache lookup, must not return bytes under the old slot.
    #[test]
    fn slot_move_mid_span_read_or_cache_lookup_returns_nothing() -> eyre::Result<()> {
        // 1. Move between translation and body read.
        {
            let (tmp, config) = opened_span("span-slot-move", 8);
            let sm = assigned(&config, 0, 0, "hdd0", 8);
            let (tx, bytes) = one_chunk(&config, 1);
            store_one(&sm, &config, &tx, 0, 0, &bytes);
            let sm = Arc::new(sm);
            let before = sm.partition_assignment().expect("assigned");
            let provider = make_provider(
                config,
                vec![Arc::clone(&sm)],
                create_test_db(&tmp.path().join("db")),
            );
            let span = with_paused_sync(
                &sm,
                SyncPausePoint::AfterLedgerTranslation,
                || {
                    provider.get_unpacked_chunks_by_ledger_span(
                        DataLedger::Publish,
                        LedgerChunkOffset::from(0),
                        LedgerChunkOffset::from(0),
                    )
                },
                |sm| {
                    let mut moved = before;
                    moved.slot_index = Some(1);
                    eyre::ensure!(moved.entropy_identity() == before.entropy_identity());
                    sm.set_memory_assignment(Some(moved));
                    Ok(())
                },
            )??;
            eyre::ensure!(span.is_empty(), "slot move returned {span:?}");
        }

        // 2. Move before the span cache lookup (new tx indexed on slot 1).
        {
            let (tmp, config) = opened_span("span-cache-slot-move", 4);
            let sm = assigned(&config, 0, 0, "hdd0", 4);
            let (tx_a, bytes_a) = one_chunk(&config, 0xA1);
            let (tx_b, bytes_b) = one_chunk(&config, 0xB2);
            index_one(&sm, &tx_a, 0);
            let sm = Arc::new(sm);
            let before = sm.partition_assignment().expect("assigned");
            let db = create_test_db(&tmp.path().join("db"));
            cache_one(&db, &config, &tx_a, &bytes_a);
            cache_one(&db, &config, &tx_b, &bytes_b);
            let provider = make_provider(config, vec![Arc::clone(&sm)], db);
            let span = with_paused_sync(
                &sm,
                SyncPausePoint::AfterSpanPreCacheCheck,
                || {
                    provider.get_unpacked_chunks_by_ledger_span(
                        DataLedger::Publish,
                        LedgerChunkOffset::from(0),
                        LedgerChunkOffset::from(0),
                    )
                },
                |sm| {
                    let mut moved = before;
                    moved.slot_index = Some(1);
                    eyre::ensure!(moved.entropy_identity() == before.entropy_identity());
                    // Wipe A's rows, then register B on slot 1 (partition 0 => ledger 4).
                    sm.reset()?;
                    sm.set_memory_assignment(Some(moved));
                    index_header(sm, &tx_b.header, 4, 1, DataLedger::Publish)
                },
            )??;
            eyre::ensure!(span.is_empty(), "cache lookup returned {span:?}");
        }
        Ok(())
    }

    /// A storage read error is not a hole. A hole stays absent. A span fails
    /// only when every offset in the request failed to read.
    #[test]
    fn storage_read_error_is_not_a_missing_chunk() -> eyre::Result<()> {
        let (tmp, config) = opened_span("chunk-read-error", 4);
        let geo = config.data_tree_geometry();
        let broken = assigned(&config, 0, 0, "hdd0", 4);
        let (tx, data) = one_chunk(&config, 7);
        store_one(&broken, &config, &tx, 0, 0, &data);
        let (hole_tx, _) = one_chunk(&config, 3);
        index_one(&broken, &hole_tx, 1);

        let good = assigned(&config, 1, 1, "hdd1", 4);
        let (good_tx, good_data) = one_chunk(&config, 9);
        store_one(&good, &config, &good_tx, 0, 4, &good_data);

        let db = create_test_db(&tmp.path().join("db"));
        let provider = make_provider(config.clone(), vec![Arc::new(broken), Arc::new(good)], db);
        let tx_comm = tx.header.data_commitment(&geo);
        let hole_comm = hole_tx.header.data_commitment(&geo);

        assert!(
            provider
                .get_chunk_by_commitment(DataLedger::Publish, tx_comm, TxChunkOffset::from(0))?
                .is_some()
        );
        assert!(
            provider
                .get_chunk_by_commitment(DataLedger::Publish, hole_comm, TxChunkOffset::from(0))?
                .is_none()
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
            .get_chunk_by_commitment(DataLedger::Publish, tx_comm, TxChunkOffset::from(0))
            .expect_err("a disk read error is not a missing chunk");
        assert!(
            !err.to_string()
                .contains("Could not find chunk bytes on disk")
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
                .contains("Could not find chunk bytes on disk")
        );

        let mixed = provider.get_unpacked_chunks_by_ledger_span(
            DataLedger::Publish,
            LedgerChunkOffset::from(0),
            LedgerChunkOffset::from(4),
        )?;
        assert_eq!(mixed.len(), 1);
        assert_eq!((*mixed[0].0, &mixed[0].1.bytes.0), (4, &good_data));

        cache_one(&provider.db, &provider.config, &tx, &data);
        let cached = provider
            .get_chunk_by_commitment(DataLedger::Publish, tx_comm, TxChunkOffset::from(0))?
            .expect("a cache hit is served when the disk read fails");
        assert_eq!(cached.as_unpacked().expect("unpacked").bytes.0, data);
        Ok(())
    }

    /// After an index read error on the first module, commitment chunk lookups
    /// and ledger-offset scans still succeed via a later module or the cache,
    /// and return the error when no fallback holds the data.
    #[test]
    fn placement_scan_recovers_after_index_error() -> eyre::Result<()> {
        let _clear = clear_index_fault();
        let (tmp, config) = opened_span("placement-scan-recovery", 4);
        let geo = config.data_tree_geometry();
        let (tx, data) = one_chunk(&config, 7);
        let comm = tx.header.data_commitment(&geo);
        let broken = Arc::new(assigned(&config, 0, 0, "hdd0", 4));
        let good = assigned(&config, 1, 1, "hdd1", 4);
        store_one(&good, &config, &tx, 0, 4, &data);
        let good = Arc::new(good);
        let empty_db = create_test_db(&tmp.path().join("empty"));

        // Sole failing module + empty cache: both commitment chunk & offset scan error.
        let only = make_provider(config.clone(), vec![Arc::clone(&broken)], empty_db.clone());
        set_data_root_index_faults(1);
        let err = only
            .get_chunk_by_commitment(DataLedger::Publish, comm, TxChunkOffset::from(0))
            .expect_err("index error with no later module or cache");
        assert!(err.to_string().contains("injected data root index error"));
        set_data_root_index_faults(1);
        let off_err = only
            .get_ledger_offsets_for_commitment(DataLedger::Publish, comm)
            .expect_err("offset scan error with no later module");
        assert!(
            off_err
                .to_string()
                .contains("injected data root index error")
        );

        // Later module recovers both commitment chunk and ledger offsets.
        let both = make_provider(config.clone(), vec![Arc::clone(&broken), good], empty_db);
        set_data_root_index_faults(1);
        let packed = both
            .get_chunk_by_commitment(DataLedger::Publish, comm, TxChunkOffset::from(0))?
            .expect("later module holds chunk")
            .as_packed()
            .expect("storage module returns packed");
        let unpacked = unpack_packed(&config, &packed)?;
        assert_eq!(
            (&unpacked.bytes.0, unpacked.data_root, *unpacked.tx_offset),
            (&data, tx.header.data_root, 0)
        );
        set_data_root_index_faults(1);
        assert_eq!(
            both.get_ledger_offsets_for_commitment(DataLedger::Publish, comm)?,
            Some(vec![4])
        );

        // Cache recovers commitment chunk when only the failing module is present.
        let cached_db = create_test_db(&tmp.path().join("cached"));
        cache_one(&cached_db, &config, &tx, &data);
        let with_cache = make_provider(config, vec![broken], cached_db);
        set_data_root_index_faults(1);
        let served = with_cache
            .get_chunk_by_commitment(DataLedger::Publish, comm, TxChunkOffset::from(0))?
            .expect("cache holds chunk");
        assert_eq!(served.as_unpacked().expect("unpacked").bytes.0, data);
        Ok(())
    }
}
