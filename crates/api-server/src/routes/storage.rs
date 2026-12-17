use crate::ApiState;
#[path = "storage_capacity.rs"]
pub mod capacity;
use crate::error::{ADMISSION_SATURATED_RETRY_AFTER, ApiError};
use crate::extract::{Json, Path, Query};
use crate::pagination::{
    OffsetRoute, PAGE_CURSOR_VERSION, PageCursor, decode_cursor, encode_cursor,
};
use crate::routes::parse_ledger_id;
use actix_web::web::Data;
use irys_actors::chunk_fetcher::{MAX_PERSISTED_QUERY_ENTRIES, PersistedQueryEntry};
use irys_domain::{ChunkType, StorageModule};
use irys_types::{
    DataCommitment, DataLedger, H256, PartitionChunkOffset, TxChunkOffset, ii,
    serialization::string_u64,
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::Arc;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Route path templates registered in [`crate::routes()`]. actix-web matches placeholders to
/// `Path`-extracted struct fields by their serde-visible names; a mismatch rejects every
/// request before it reaches the handler. The fields' JSON names must match the placeholders.
pub const INTERVALS_ROUTE: &str =
    "/storage/ledgers/{ledgerId}/slots/{slotIndex}/intervals/{chunkType}";
pub const COUNTS_ROUTE: &str = "/storage/ledgers/{ledgerId}/slots/{slotIndex}/counts";
pub const PARTITION_INTERVALS_ROUTE: &str =
    "/storage/partitions/{partitionHash}/intervals/{chunkType}";
pub const PERSISTED_ROUTE: &str = "/storage/ledgers/{ledgerId}/slots/{slotIndex}/persisted";

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[derive(utoipa::ToSchema)]
pub enum HttpChunkType {
    Data,
    Entropy,
}

impl From<HttpChunkType> for ChunkType {
    fn from(chunk_type: HttpChunkType) -> Self {
        match chunk_type {
            HttpChunkType::Data => Self::Data,
            HttpChunkType::Entropy => Self::Entropy,
        }
    }
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::IntoParams)]
pub struct StorageIntervalsParams {
    #[param(value_type = irys_types::openapi::LedgerId)]
    ledger_id: u32,
    slot_index: u32,
    chunk_type: HttpChunkType,
}

/// Window and page of an intervals read. `start` and `end` are
/// partition-relative and inclusive; by default they span the partition.
#[derive(Serialize, Deserialize, Debug, Default)]
#[serde(deny_unknown_fields)]
#[derive(utoipa::IntoParams)]
pub struct StorageIntervalsQuery {
    #[serde(skip_serializing_if = "Option::is_none")]
    start: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    end: Option<u32>,
    // A page size stays under 2^31, so the document uses int32.
    #[param(value_type = Option<u32>)]
    #[serde(skip_serializing_if = "Option::is_none")]
    limit: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cursor: Option<String>,
}

pub const MAX_INTERVALS_PER_PAGE: u64 = 1_000;
const DEFAULT_INTERVALS_PAGE_LIMIT: u64 = 100;

/// Stored label runs one page visits, runs of other chunk types included.
/// Without it a partition with many runs and few matches costs a full walk
/// under the interval lock for one short page.
const MAX_LABEL_RUNS_PER_PAGE: usize = 32_768;

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::ToSchema)]
pub struct ChunkInterval {
    start: u32,
    end: u32,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::ToSchema)]
pub struct StorageIntervalsResponse {
    #[schema(value_type = irys_types::openapi::LedgerId)]
    ledger_id: u32,
    slot_index: u32,
    chunk_type: HttpChunkType,
    /// Whether this node has a storage module for the ledger slot. Without
    /// it an empty list cannot be told apart from a slot with no chunks.
    assigned: bool,
    /// Last offset this page is complete through. A page can be short or
    /// empty and still have more to scan after it.
    scanned_end: u32,
    items: Vec<ChunkInterval>,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_cursor: Option<String>,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::IntoParams)]
pub struct ChunkCountsParams {
    #[param(value_type = irys_types::openapi::LedgerId)]
    ledger_id: u32,
    slot_index: u32,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::ToSchema)]
pub struct ChunkCountsResponse {
    #[schema(value_type = irys_types::openapi::LedgerId)]
    ledger_id: u32,
    slot_index: u32,
    #[schema(value_type = irys_types::openapi::DecimalString)]
    #[serde(with = "string_u64")]
    data_chunks: u64,
    #[schema(value_type = irys_types::openapi::DecimalString)]
    #[serde(with = "string_u64")]
    packed_chunks: u64,
}

impl ChunkCountsResponse {
    fn new(params: &ChunkCountsParams, data_chunks: u64, packed_chunks: u64) -> Self {
        Self {
            ledger_id: params.ledger_id,
            slot_index: params.slot_index,
            data_chunks,
            packed_chunks,
        }
    }
}

/// One page of the runs of `chunk_type` that overlap `[start, end]`, clipped
/// to it, with touching runs merged. Returns them with the last offset the
/// page is complete through: `end`, or less when a limit stopped the read.
///
/// Reads the stored label runs, so a body still in the pending-write buffer
/// shows up after its flush. Only the overlapping runs are visited.
fn module_intervals_page(
    sm: &StorageModule,
    chunk_type: ChunkType,
    start: u32,
    end: u32,
    max_items: usize,
    max_runs: usize,
) -> (Vec<ChunkInterval>, u32) {
    let Some(last_valid) = sm
        .partition_chunks()
        .checked_sub(1)
        .map(|v| u32::try_from(v).unwrap_or(u32::MAX))
        .filter(|last_valid| start <= *last_valid)
    else {
        return (Vec::new(), end);
    };
    let clamped_end = end.min(last_valid);
    let runs = sm.label_runs();
    let query = ii(
        PartitionChunkOffset::from(start),
        PartitionChunkOffset::from(clamped_end),
    );
    let mut intervals: Vec<ChunkInterval> = Vec::new();
    for (visited, (interval, kind)) in runs.overlapping(query).enumerate() {
        let run_start = (*interval.start()).max(start);
        let run_end = (*interval.end()).min(clamped_end);
        // Each stop below is after the first run, so `run_start` is above
        // `start` and the next page moves forward.
        if visited >= max_runs.max(1) {
            return (intervals, run_start - 1);
        }
        if *kind != chunk_type {
            continue;
        }
        if let Some(last) = intervals.last_mut()
            && last.end.checked_add(1) == Some(run_start)
        {
            last.end = run_end;
            continue;
        }
        if intervals.len() == max_items.max(1) {
            return (intervals, run_start - 1);
        }
        intervals.push(ChunkInterval {
            start: run_start,
            end: run_end,
        });
    }
    (intervals, end)
}

/// The resource an intervals cursor belongs to.
#[derive(Clone, Copy)]
struct IntervalsScope {
    route: OffsetRoute,
    ledger_id: Option<u32>,
    slot_index: Option<u32>,
    partition_hash: Option<H256>,
    chunk_type: HttpChunkType,
}

impl IntervalsScope {
    fn cursor(self, range_start: u32, range_end: u32, next_offset: u32) -> PageCursor {
        PageCursor::Offset {
            version: PAGE_CURSOR_VERSION,
            route: self.route,
            ledger_id: self.ledger_id,
            partition_hash: self.partition_hash,
            slot_index: self.slot_index,
            range_start: range_start.into(),
            range_end: range_end.into(),
            next_offset: next_offset.into(),
            chunk_type: Some(self.chunk_type),
        }
    }

    /// First offset of the page `cursor` names. The cursor must be one this
    /// scope and range could have made.
    fn page_start(self, cursor: &str, range_start: u32, range_end: u32) -> Result<u32, ApiError> {
        let cursor = decode_cursor::<PageCursor>(cursor)?.require_current_version()?;
        let next_offset = match &cursor {
            PageCursor::Offset { next_offset, .. } => u32::try_from(*next_offset).ok(),
            PageCursor::EpochAssignments { .. } => None,
        };
        next_offset
            .filter(|next| (range_start..=range_end).contains(next))
            .filter(|next| self.cursor(range_start, range_end, *next) == cursor)
            .ok_or_else(|| ApiError::CursorInvalid {
                err: "cursor does not match this interval route and range".to_owned(),
            })
    }
}

struct IntervalsPage {
    items: Vec<ChunkInterval>,
    scanned_end: u32,
    next_cursor: Option<String>,
}

/// Reads the page of `module` that `query` asks for. Both interval routes use
/// it, so their semantics cannot drift apart.
fn read_intervals_page(
    module: Option<&StorageModule>,
    scope: IntervalsScope,
    query: &StorageIntervalsQuery,
) -> Result<IntervalsPage, ApiError> {
    let range_start = query.start.unwrap_or(0);
    let range_end = query.end.unwrap_or_else(|| {
        module
            .and_then(|module| module.partition_chunks().checked_sub(1))
            .and_then(|last_valid| u32::try_from(last_valid).ok())
            .unwrap_or(u32::MAX)
    });
    if range_start > range_end {
        return Err(ApiError::RangeInvalid {
            err: format!("interval window start {range_start} is above end {range_end}"),
        });
    }
    let page_start = match query.cursor.as_deref() {
        Some(cursor) => scope.page_start(cursor, range_start, range_end)?,
        None => range_start,
    };
    let limit = query
        .limit
        .unwrap_or(DEFAULT_INTERVALS_PAGE_LIMIT)
        .clamp(1, MAX_INTERVALS_PER_PAGE);
    let limit = usize::try_from(limit).map_err(|error| ApiError::Internal {
        err: format!("interval page limit does not fit usize: {error}"),
    })?;
    let (items, scanned_end) = match module {
        Some(module) => module_intervals_page(
            module,
            scope.chunk_type.into(),
            page_start,
            range_end,
            limit,
            MAX_LABEL_RUNS_PER_PAGE,
        ),
        None => (Vec::new(), range_end),
    };
    let next_cursor = (scanned_end < range_end)
        .then(|| encode_cursor(&scope.cursor(range_start, range_end, scanned_end + 1)))
        .transpose()?;
    Ok(IntervalsPage {
        items,
        scanned_end,
        next_cursor,
    })
}

#[utoipa::path(
    get,
    path = "/v1/storage/ledgers/{ledgerId}/slots/{slotIndex}/intervals/{chunkType}",
    params(StorageIntervalsParams, StorageIntervalsQuery),
    operation_id = "getStorageIntervals",
    summary = "Stored intervals",
    description = "One page of chunk intervals this node has stored for a slot.",
    responses(
        (status = 200, description = "One page of intervals.", body = StorageIntervalsResponse),
        (status = 400, description = "Problem (`INVALID_PATH_PARAMETER`, `INVALID_QUERY_PARAMETER`, `UNKNOWN_FIELD`, `CURSOR_INVALID`, `RANGE_INVALID`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 404, description = "Problem (`NOT_FOUND`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 415, description = "Problem (`UNSUPPORTED_MEDIA_TYPE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 500, description = "Problem (`INTERNAL`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 503, description = "Problem (`UNAVAILABLE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json", headers(("Retry-After" = String, description = "Seconds to wait before the next try.")))
    )
)]
pub async fn get_intervals(
    params: Path<StorageIntervalsParams>,
    query: Query<StorageIntervalsQuery>,
    app_state: Data<ApiState>,
) -> Result<Json<StorageIntervalsResponse>, ApiError> {
    let ledger = parse_ledger_id(params.ledger_id)?;
    let module = {
        let modules = app_state.chunk_provider.storage_modules_guard.read();
        slot_module(&modules, ledger, params.slot_index)
    };
    let assigned = module.is_some();
    let scope = IntervalsScope {
        route: OffsetRoute::StorageLedgerIntervals,
        ledger_id: Some(params.ledger_id),
        slot_index: Some(params.slot_index),
        partition_hash: None,
        chunk_type: params.chunk_type,
    };
    let query = query.into_inner();
    let page = app_state
        .blocking_pools
        .chunk
        .run(move || read_intervals_page(module.as_deref(), scope, &query))
        .await??;
    Ok(Json(StorageIntervalsResponse {
        ledger_id: params.ledger_id,
        slot_index: params.slot_index,
        chunk_type: params.chunk_type,
        assigned,
        scanned_end: page.scanned_end,
        items: page.items,
        next_cursor: page.next_cursor,
    }))
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::IntoParams)]
pub struct PersistedParams {
    #[param(value_type = irys_types::openapi::LedgerId)]
    ledger_id: u32,
    slot_index: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
#[derive(utoipa::ToSchema)]
pub struct PersistedRequest {
    #[schema(value_type = Vec<crate::openapi::PersistedQueryItem>)]
    items: Vec<PersistedQueryEntry>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::ToSchema)]
pub struct PersistedOffsetsResponse {
    #[schema(value_type = irys_types::openapi::LedgerId)]
    ledger_id: u32,
    slot_index: u32,
    assigned: bool,
    persisted: Vec<u32>,
}

fn check_persisted_query_size(entries: usize) -> Result<(), ApiError> {
    if entries > MAX_PERSISTED_QUERY_ENTRIES {
        return Err(ApiError::TooManyItems {
            err: format!(
                "persisted query has {entries} entries; the limit is {MAX_PERSISTED_QUERY_ENTRIES}"
            ),
            limit: MAX_PERSISTED_QUERY_ENTRIES as u64,
        });
    }
    Ok(())
}

/// Persisted lookups running at once on this node. Each one runs up to
/// `MAX_PERSISTED_QUERY_ENTRIES` index reads and `interval_disk` locks on the
/// blocking pool, and durable-point completion takes the same lock. Matches a
/// querying node's own `CoverageLimits::max_in_flight`.
pub const MAX_IN_FLIGHT_PERSISTED_QUERIES: usize = 8;

/// A permit for one persisted lookup, or 503 when every permit is taken. A
/// querying node that gets no answer attests nothing and keeps its bodies,
/// so shedding cannot cause a deletion.
fn admit_persisted_query(admission: &Arc<Semaphore>) -> Result<OwnedSemaphorePermit, ApiError> {
    Arc::clone(admission)
        .try_acquire_owned()
        .map_err(|_| ApiError::Unavailable {
            err: "too many persisted lookups in flight".to_owned(),
            retry_after: ADMISSION_SATURATED_RETRY_AFTER,
        })
}

/// First-seen exact `(offset, data_commitment, tx_offset)` triples, in request
/// order. Same offset with a different identity stays distinct.
fn unique_persisted_entries(entries: Vec<PersistedQueryEntry>) -> Vec<PersistedQueryEntry> {
    let mut seen = HashSet::with_capacity(entries.len());
    entries
        .into_iter()
        .filter(|entry| seen.insert(*entry))
        .collect()
}

/// Offsets of `entries` that hold a crash-safe placement of exactly the
/// requested chunk, ascending and unique. `persisted` is
/// `StorageModule::is_data_chunk_persisted_at`; `indexed` gives the data
/// commitment and tx offset of `StorageModule::data_root_and_tx_offset_at`.
/// A failed index read attests nothing.
fn persisted_offsets(
    entries: &[PersistedQueryEntry],
    persisted: impl Fn(PartitionChunkOffset) -> bool,
    indexed: impl Fn(PartitionChunkOffset) -> eyre::Result<Option<(DataCommitment, TxChunkOffset)>>,
) -> Vec<u32> {
    let mut offsets: Vec<u32> = entries
        .iter()
        .filter(|entry| {
            let offset = PartitionChunkOffset::from(entry.offset);
            let names_this_chunk = matches!(
                indexed(offset),
                Ok(Some((data_commitment, tx_offset)))
                    if data_commitment == entry.data_commitment && tx_offset == entry.tx_offset
            );
            names_this_chunk && persisted(offset)
        })
        .map(|entry| entry.offset)
        .collect();
    offsets.sort_unstable();
    offsets.dedup();
    offsets
}

/// The data commitment and tx offset the storage module indexes at `offset`.
fn indexed_commitment_and_tx_offset(
    module: &StorageModule,
    offset: PartitionChunkOffset,
) -> eyre::Result<Option<(DataCommitment, TxChunkOffset)>> {
    Ok(module
        .data_root_and_tx_offset_at(offset)?
        .map(|(data_commitment, _data_root, tx_offset)| (data_commitment, tx_offset)))
}

/// This node's storage module for `ledger` slot `slot_index`, if it is
/// assigned one.
fn slot_module(
    storage_modules: &[Arc<StorageModule>],
    ledger: DataLedger,
    slot_index: u32,
) -> Option<Arc<StorageModule>> {
    let slot_index = usize::try_from(slot_index).ok()?;
    storage_modules
        .iter()
        .find(|sm| {
            sm.partition_assignment().is_some_and(|pa| {
                pa.ledger_id == Some(ledger.into()) && pa.slot_index == Some(slot_index)
            })
        })
        .cloned()
}

/// Which requested chunks this node holds as crash-safe placements in its
/// storage module for the ledger slot. A node that accepted an upload asks
/// this of the slot's assignees before it deletes a body only it holds.
#[utoipa::path(
    post,
    path = "/v1/storage/ledgers/{ledgerId}/slots/{slotIndex}/persisted",
    params(PersistedParams),
    operation_id = "submitPersistedOffsets",
    summary = "Persisted placements",
    description = "Which of the requested chunks this node holds as durable placements.",
    responses(
        (status = 200, description = "Persisted offsets.", body = PersistedOffsetsResponse),
        (status = 400, description = "Problem (`INVALID_PATH_PARAMETER`, `MALFORMED_BODY`, `UNKNOWN_FIELD`, `TOO_MANY_ITEMS`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 404, description = "Problem (`NOT_FOUND`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 413, description = "Problem (`CONTENT_TOO_LARGE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 415, description = "Problem (`UNSUPPORTED_MEDIA_TYPE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 500, description = "Problem (`INTERNAL`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 503, description = "Problem (`UNAVAILABLE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json", headers(("Retry-After" = String, description = "Seconds to wait before the next try.")))
    )
)]
pub async fn post_persisted(
    params: Path<PersistedParams>,
    request: Json<PersistedRequest>,
    app_state: Data<ApiState>,
) -> Result<Json<PersistedOffsetsResponse>, ApiError> {
    let ledger = parse_ledger_id(params.ledger_id)?;
    let entries = request.into_inner().items;
    check_persisted_query_size(entries.len())?;
    let module = slot_module(
        &app_state.chunk_provider.storage_modules_guard.read(),
        ledger,
        params.slot_index,
    );
    let assigned = module.is_some();
    let persisted = match module {
        Some(module) => {
            let entries = unique_persisted_entries(entries);
            let permit = admit_persisted_query(&app_state.persisted_query_admission)?;
            // Up to one index point read per entry: keep them off the
            // actix worker. The blocking task owns the permit, because a
            // dropped request does not stop it.
            app_state
                .blocking_pools
                .chunk
                .run(move || {
                    let _permit = permit;
                    persisted_offsets(
                        &entries,
                        |offset| module.is_data_chunk_persisted_at(offset),
                        |offset| indexed_commitment_and_tx_offset(&module, offset),
                    )
                })
                .await?
        }
        None => Vec::new(),
    };
    Ok(Json(PersistedOffsetsResponse {
        ledger_id: params.ledger_id,
        slot_index: params.slot_index,
        assigned,
        persisted,
    }))
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::IntoParams)]
pub struct PartitionIntervalsParams {
    #[param(value_type = irys_types::H256)]
    // Kept as a String so a malformed hash maps to an explicit 400 instead
    // of the extractor's opaque 404
    partition_hash: String,
    chunk_type: HttpChunkType,
}

/// Response for `/storage/partitions/{partitionHash}/intervals/{chunkType}`:
/// the intervals this node has locally recorded for the partition. Works for
/// any locally hosted partition — including capacity partitions, which have
/// no ledger/slot coordinates and so cannot be addressed by
/// [`INTERVALS_ROUTE`].
#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::ToSchema)]
#[schema(
    description = "The chunk intervals this node has recorded for one partition it hosts. A capacity partition has no ledger or slot."
)]
pub struct PartitionIntervalsResponse {
    partition_hash: H256,
    chunk_type: HttpChunkType,
    /// Last offset this page is complete through.
    scanned_end: u32,
    items: Vec<ChunkInterval>,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_cursor: Option<String>,
}

fn parse_partition_hash(raw: &str) -> Result<H256, ApiError> {
    H256::from_base58_result(raw).map_err(|e| ApiError::InvalidPathParameter {
        name: "partition_hash",
        err: format!("'{raw}': {e}"),
    })
}

/// Resolves the one local storage module hosting `partition_hash` from the
/// node's authoritative in-memory module registry.
///
/// `Ok(None)` means the partition is not hosted by this node. More than one
/// module claiming the same hash is a storage-registry invariant violation
/// and surfaces as an error rather than silently answering from an
/// arbitrary module.
fn find_module_by_partition_hash(
    modules: &[Arc<StorageModule>],
    partition_hash: H256,
) -> Result<Option<Arc<StorageModule>>, ApiError> {
    let mut matches = modules.iter().filter(|sm| {
        sm.partition_assignment()
            .is_some_and(|pa| pa.partition_hash == partition_hash)
    });
    let first = matches.next().cloned();
    let extra = matches.count();
    if extra > 0 {
        return Err(ApiError::Internal {
            err: format!(
                "{} local storage modules claim partition hash {partition_hash}; \
                 the storage-module registry violates its one-module-per-partition invariant",
                extra + 1
            ),
        });
    }
    Ok(first)
}

#[utoipa::path(
    get,
    path = "/v1/storage/partitions/{partitionHash}/intervals/{chunkType}",
    params(PartitionIntervalsParams, StorageIntervalsQuery),
    operation_id = "getPartitionIntervals",
    summary = "Partition intervals",
    description = "One page of chunk intervals this node has stored for a partition.",
    responses(
        (status = 200, description = "One page of intervals.", body = PartitionIntervalsResponse),
        (status = 400, description = "Problem (`INVALID_PATH_PARAMETER`, `INVALID_QUERY_PARAMETER`, `UNKNOWN_FIELD`, `CURSOR_INVALID`, `RANGE_INVALID`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 404, description = "Problem (`NOT_FOUND`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 415, description = "Problem (`UNSUPPORTED_MEDIA_TYPE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 500, description = "Problem (`INTERNAL`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 503, description = "Problem (`UNAVAILABLE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json", headers(("Retry-After" = String, description = "Seconds to wait before the next try.")))
    )
)]
pub async fn get_partition_intervals(
    params: Path<PartitionIntervalsParams>,
    query: Query<StorageIntervalsQuery>,
    app_state: Data<ApiState>,
) -> Result<Json<PartitionIntervalsResponse>, ApiError> {
    let partition_hash = parse_partition_hash(&params.partition_hash)?;

    // Clone the module Arc out of the registry lock; the interval read below
    // only takes the module's own intervals read lock
    let module = {
        let storage_modules = app_state.chunk_provider.storage_modules_guard.read();
        find_module_by_partition_hash(&storage_modules, partition_hash)?
    };
    let Some(module) = module else {
        return Err(ApiError::ErrNoId {
            id: partition_hash.to_string(),
            err: "partition is not hosted by this node".to_owned(),
        });
    };

    let scope = IntervalsScope {
        route: OffsetRoute::StoragePartitionIntervals,
        ledger_id: None,
        slot_index: None,
        partition_hash: Some(partition_hash),
        chunk_type: params.chunk_type,
    };
    let query = query.into_inner();
    let page = app_state
        .blocking_pools
        .chunk
        .run(move || read_intervals_page(Some(&module), scope, &query))
        .await??;
    Ok(Json(PartitionIntervalsResponse {
        partition_hash,
        chunk_type: params.chunk_type,
        scanned_end: page.scanned_end,
        items: page.items,
        next_cursor: page.next_cursor,
    }))
}

#[utoipa::path(
    get,
    path = "/v1/storage/ledgers/{ledgerId}/slots/{slotIndex}/counts",
    params(ChunkCountsParams),
    operation_id = "getStorageCounts",
    summary = "Stored chunk counts",
    description = "How many data and packed chunks this node has in a slot.",
    responses(
        (status = 200, description = "Chunk counts.", body = ChunkCountsResponse),
        (status = 400, description = "Problem (`INVALID_PATH_PARAMETER`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 404, description = "Problem (`NOT_FOUND`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 415, description = "Problem (`UNSUPPORTED_MEDIA_TYPE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 500, description = "Problem (`INTERNAL`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 503, description = "Problem (`UNAVAILABLE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json", headers(("Retry-After" = String, description = "Seconds to wait before the next try.")))
    )
)]
pub async fn get_chunk_counts(
    params: Path<ChunkCountsParams>,
    app_state: Data<ApiState>,
) -> Result<Json<ChunkCountsResponse>, ApiError> {
    let ledger = parse_ledger_id(params.ledger_id)?;
    let storage_module = {
        let modules = app_state.chunk_provider.storage_modules_guard.read();
        slot_module(&modules, ledger, params.slot_index)
    };

    let (data_chunks, packed_chunks) = app_state
        .blocking_pools
        .chunk
        .run(move || {
            if let Some(sm) = storage_module {
                let data_intervals = sm.get_intervals(ChunkType::Data);
                let packed_intervals = sm.get_intervals(ChunkType::Entropy);

                let data_count: u64 = data_intervals
                    .iter()
                    .map(|interval| {
                        let start: u32 = interval.start().into();
                        let end: u32 = interval.end().into();
                        u64::from(end) - u64::from(start) + 1
                    })
                    .sum();

                let packed_count: u64 = packed_intervals
                    .iter()
                    .map(|interval| {
                        let start: u32 = interval.start().into();
                        let end: u32 = interval.end().into();
                        u64::from(end) - u64::from(start) + 1
                    })
                    .sum();

                (data_count, packed_count)
            } else {
                (0, 0)
            }
        })
        .await?;

    Ok(Json(ChunkCountsResponse::new(
        &params,
        data_chunks,
        packed_chunks,
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::dev::{Service as _, ServiceResponse};
    use actix_web::http::StatusCode;
    use actix_web::{App, test, web};

    // The real handlers need a full `ApiState`, which is too heavy to construct in a unit
    // test. Mounting the shared route templates with stub handlers that use the same
    // `Path` extractors still exercises what regressed: placeholder names resolving to the
    // serde-visible field names of the param structs.
    async fn echo_intervals(params: Path<StorageIntervalsParams>) -> Json<StorageIntervalsParams> {
        Json(params.into_inner())
    }

    async fn echo_counts(params: Path<ChunkCountsParams>) -> Json<ChunkCountsParams> {
        Json(params.into_inner())
    }

    async fn echo_partition_intervals(
        params: Path<PartitionIntervalsParams>,
    ) -> Json<PartitionIntervalsParams> {
        Json(params.into_inner())
    }

    async fn call(uri: &str) -> ServiceResponse {
        let app = test::init_service(
            App::new().service(
                web::scope(crate::API_VERSION)
                    .route(INTERVALS_ROUTE, web::get().to(echo_intervals))
                    .route(COUNTS_ROUTE, web::get().to(echo_counts))
                    .route(
                        PARTITION_INTERVALS_ROUTE,
                        web::get().to(echo_partition_intervals),
                    ),
            ),
        )
        .await;
        let req = test::TestRequest::get().uri(uri).to_request();
        app.call(req).await.expect("route call failed")
    }

    async fn assert_extracted(uri: &str, expected: serde_json::Value) {
        let resp = call(uri).await;
        let status = resp.status();
        let body = test::read_body(resp).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "path extraction failed for {uri}: {}",
            String::from_utf8_lossy(&body)
        );
        let parsed: serde_json::Value = serde_json::from_slice(&body).expect("JSON body");
        assert_eq!(parsed, expected, "extracted params drifted for {uri}");
    }

    #[actix_web::test]
    async fn data_intervals_path_reaches_handler() {
        assert_extracted(
            "/v1/storage/ledgers/10/slots/0/intervals/DATA",
            serde_json::json!({"ledgerId": 10, "slotIndex": 0, "chunkType": "DATA"}),
        )
        .await;
    }

    #[actix_web::test]
    async fn entropy_intervals_path_reaches_handler() {
        assert_extracted(
            "/v1/storage/ledgers/1/slots/3/intervals/ENTROPY",
            serde_json::json!({"ledgerId": 1, "slotIndex": 3, "chunkType": "ENTROPY"}),
        )
        .await;
    }

    #[actix_web::test]
    async fn counts_path_reaches_handler() {
        assert_extracted(
            "/v1/storage/ledgers/10/slots/7/counts",
            serde_json::json!({"ledgerId": 10, "slotIndex": 7}),
        )
        .await;
    }

    #[actix_web::test]
    async fn intervals_response_serialises_camel_case_keys() {
        let intervals: Vec<ChunkInterval> = serde_json::from_value(serde_json::json!([
            {"start": 0, "end": 3}
        ]))
        .expect("intervals");
        let body = StorageIntervalsResponse {
            ledger_id: 10,
            slot_index: 2,
            chunk_type: HttpChunkType::Data,
            assigned: true,
            scanned_end: 9,
            items: intervals,
            next_cursor: None,
        };
        let value = serde_json::to_value(&body).expect("serialise");
        let object = value.as_object().expect("object");
        assert!(
            object.contains_key("slotIndex") && !object.contains_key("slot_index"),
            "expected camelCase slotIndex, got keys {:?}",
            object.keys().collect::<Vec<_>>()
        );
        assert!(
            object.contains_key("chunkType") && !object.contains_key("chunk_type"),
            "expected camelCase chunkType, got keys {:?}",
            object.keys().collect::<Vec<_>>()
        );
        assert_eq!(object["slotIndex"], 2);
        assert_eq!(object["chunkType"], "DATA");
        assert_eq!(object["items"][0]["start"], 0);
        assert_eq!(object["items"][0]["end"], 3);
    }

    #[actix_web::test]
    async fn window_query_parses_alongside_the_path() {
        async fn echo_query(query: Query<StorageIntervalsQuery>) -> Json<StorageIntervalsQuery> {
            Json(query.into_inner())
        }
        let app = test::init_service(App::new().service(
            web::scope(crate::API_VERSION).route(INTERVALS_ROUTE, web::get().to(echo_query)),
        ))
        .await;
        let req = test::TestRequest::get()
            .uri("/v1/storage/ledgers/20/slots/0/intervals/DATA?start=10&end=20")
            .to_request();
        let body = test::read_body(app.call(req).await.expect("call")).await;
        let parsed: serde_json::Value = serde_json::from_slice(&body).expect("JSON");
        assert_eq!(parsed, serde_json::json!({"start": 10, "end": 20}));
    }

    #[core::prelude::v1::test]
    fn intervals_cursor_is_bound_to_its_scope_and_range() {
        let scope = IntervalsScope {
            route: OffsetRoute::StorageLedgerIntervals,
            ledger_id: Some(20),
            slot_index: Some(3),
            partition_hash: None,
            chunk_type: HttpChunkType::Data,
        };
        let cursor = encode_cursor(&scope.cursor(10, 20, 15)).unwrap();
        assert_eq!(scope.page_start(&cursor, 10, 20).unwrap(), 15);

        let other_route = IntervalsScope {
            route: OffsetRoute::StoragePartitionIntervals,
            ..scope
        };
        let other_slot = IntervalsScope {
            slot_index: Some(4),
            ..scope
        };
        let other_type = IntervalsScope {
            chunk_type: HttpChunkType::Entropy,
            ..scope
        };
        let outside = encode_cursor(&scope.cursor(10, 20, 21)).unwrap();
        for (name, result) in [
            ("route", other_route.page_start(&cursor, 10, 20)),
            ("slot", other_slot.page_start(&cursor, 10, 20)),
            ("chunk type", other_type.page_start(&cursor, 10, 20)),
            ("range", scope.page_start(&cursor, 10, 21)),
            (
                "offset outside the range",
                scope.page_start(&outside, 10, 20),
            ),
        ] {
            assert!(
                matches!(result, Err(ApiError::CursorInvalid { .. })),
                "a cursor with another {name} must be invalid"
            );
        }
    }

    /// The data-sync client parses this route's answers with its own copy of
    /// the wire shape. A renamed field here must fail a test, not quietly
    /// leave every peer's coverage unknown.
    #[actix_web::test]
    async fn data_sync_parses_what_this_route_serves() {
        use irys_actors::chunk_fetcher::parse_data_intervals;

        let windowed = StorageIntervalsResponse {
            ledger_id: 20,
            slot_index: 0,
            chunk_type: HttpChunkType::Data,
            assigned: true,
            scanned_end: 18,
            items: vec![
                ChunkInterval { start: 12, end: 14 },
                ChunkInterval { start: 17, end: 17 },
            ],
            next_cursor: None,
        };
        let body = serde_json::to_vec(&windowed).expect("serialise");
        let page = parse_data_intervals(&body, DataLedger::ThirtyDay, 0, 10, 20)
            .expect("the client parses a windowed answer");
        assert_eq!(page.intervals, vec![(12, 14), (17, 17)]);
        assert_eq!((page.end, page.assigned), (18, true));
    }

    #[actix_web::test]
    async fn windowed_intervals_clip_merge_and_stop_at_the_cap() {
        let tmp_dir = TempDirBuilder::new().prefix("windowed_intervals").build();
        let config = storage_test_config(tmp_dir.path().to_path_buf());
        let module =
            module_with_assignment(0, &config, capacity_assignment_for(&config, H256::random()));
        module.pack_with_zeros();
        for offset in [2_u32, 3, 4, 8, 9, 15, 16, 17] {
            module.write_chunk(
                PartitionChunkOffset::from(offset),
                vec![0xd4; 32],
                ChunkType::Data,
            );
        }
        module.force_sync_pending_chunks().expect("sync");
        let pairs = |intervals: &[ChunkInterval]| -> Vec<(u32, u32)> {
            intervals.iter().map(|i| (i.start, i.end)).collect()
        };

        let (all, end) = module_intervals_page(&module, ChunkType::Data, 3, 16, 8, 100);
        assert_eq!(pairs(&all), vec![(3, 4), (8, 9), (15, 16)]);
        assert_eq!(end, 16);

        let (short, end) = module_intervals_page(&module, ChunkType::Data, 0, 19, 8, 1);
        assert!(short.is_empty());
        assert_eq!(end, 1, "the entropy run below offset 2 uses the run limit");

        let (capped, end) = module_intervals_page(&module, ChunkType::Data, 0, 19, 2, 100);
        assert_eq!(pairs(&capped), vec![(2, 4), (8, 9)]);
        assert_eq!(end, 14, "complete up to the run that did not fit");
    }

    /// Following the cursor gives the same runs as one read, whatever limit
    /// stops a page.
    #[actix_web::test]
    async fn interval_pages_add_up_to_one_read() {
        let tmp_dir = TempDirBuilder::new().prefix("interval_pages").build();
        let config = storage_test_config(tmp_dir.path().to_path_buf());
        let module =
            module_with_assignment(0, &config, capacity_assignment_for(&config, H256::random()));
        module.pack_with_zeros();
        for offset in [2_u32, 3, 4, 8, 9, 15, 16, 17] {
            module.write_chunk(
                PartitionChunkOffset::from(offset),
                vec![0xd4; 32],
                ChunkType::Data,
            );
        }
        module.force_sync_pending_chunks().expect("sync");
        let (whole, _) = module_intervals_page(&module, ChunkType::Data, 0, 19, 100, 100);

        for (max_items, max_runs) in [(1, 100), (2, 100), (100, 1), (100, 2), (1, 1)] {
            let mut joined = Vec::new();
            let mut start = 0;
            loop {
                let (mut page, end) =
                    module_intervals_page(&module, ChunkType::Data, start, 19, max_items, max_runs);
                joined.append(&mut page);
                if end == 19 {
                    break;
                }
                start = end + 1;
            }
            assert_eq!(joined, whole, "limits {max_items} items, {max_runs} runs");
        }
    }

    // === Partition-hash-keyed intervals ===

    use actix_web::ResponseError as _;
    use irys_domain::StorageModuleInfo;
    use irys_testing_utils::utils::TempDirBuilder;
    use irys_types::{
        Config, ConsensusConfig, ConsensusOptions, NodeConfig, PartitionChunkOffset, ii,
        partition::PartitionAssignment, partition_chunk_offset_ii,
    };

    const PARTITION_CHUNKS: u64 = 20;

    fn module_intervals(module: &StorageModule, chunk_type: ChunkType) -> Vec<ChunkInterval> {
        module_intervals_page(module, chunk_type, 0, u32::MAX, usize::MAX, usize::MAX).0
    }

    fn storage_test_config(base_path: std::path::PathBuf) -> Config {
        let mut node_config = NodeConfig::testing();
        node_config.consensus = ConsensusOptions::Custom(ConsensusConfig {
            chunk_size: 32,
            num_chunks_in_partition: PARTITION_CHUNKS,
            entropy_packing_iterations: 1,
            ..node_config.consensus_config()
        });
        node_config.base_directory = base_path;
        Config::new_with_random_peer_id(node_config)
    }

    fn capacity_assignment_for(config: &Config, partition_hash: H256) -> PartitionAssignment {
        PartitionAssignment {
            partition_hash,
            miner_address: config.node_config.miner_address(),
            ledger_id: None,
            slot_index: None,
            packing: irys_types::partition_packing::PartitionPacking::legacy(&config.consensus),
        }
    }

    fn module_with_assignment(
        id: usize,
        config: &Config,
        assignment: PartitionAssignment,
    ) -> Arc<StorageModule> {
        let info = StorageModuleInfo {
            id,
            partition_assignment: Some(assignment),
            submodules: vec![(
                partition_chunk_offset_ii!(0, PARTITION_CHUNKS as u32 - 1),
                format!("submodule_{id}").into(),
            )],
        };
        Arc::new(StorageModule::new(&info, config).expect("test storage module"))
    }

    #[actix_web::test]
    async fn partition_intervals_path_reaches_handler() {
        assert_extracted(
            "/v1/storage/partitions/2fu2ar8SLem6ykDT8k7pjWM74qxiFEr4X2vBBjJHnLR/intervals/ENTROPY",
            serde_json::json!({
                "partitionHash": "2fu2ar8SLem6ykDT8k7pjWM74qxiFEr4X2vBBjJHnLR",
                "chunkType": "ENTROPY",
            }),
        )
        .await;
    }

    #[actix_web::test]
    async fn parse_partition_hash_maps_malformed_input_to_bad_request() {
        // Invalid base58 alphabet, valid base58 of the wrong length, empty
        for raw in ["!!!not-base58!!!", "abc", ""] {
            let err = parse_partition_hash(raw).expect_err("must reject malformed hash");
            assert_eq!(
                err.status_code(),
                StatusCode::BAD_REQUEST,
                "wrong status for input {raw:?}"
            );
        }
        // The API's own base58 rendering round-trips
        let hash = H256::random();
        assert_eq!(parse_partition_hash(&hash.to_string()).unwrap(), hash);
    }

    /// Full lifecycle against a real capacity-assigned storage module (no
    /// ledger id, no slot index): resolvable by hash, empty before packing,
    /// real coalesced intervals when partially packed, full inclusive range
    /// when fully packed.
    #[actix_web::test]
    async fn capacity_partition_entropy_intervals_lifecycle() {
        let tmp_dir = TempDirBuilder::new()
            .prefix("partition_intervals_api")
            .build();
        let config = storage_test_config(tmp_dir.path().to_path_buf());
        let capacity_hash = H256::random();
        let module =
            module_with_assignment(0, &config, capacity_assignment_for(&config, capacity_hash));
        let modules = vec![module];

        // Capacity assignments carry no ledger/slot coordinates yet still
        // resolve by hash
        let found = find_module_by_partition_hash(&modules, capacity_hash)
            .expect("single module cannot violate the registry invariant")
            .expect("locally hosted capacity partition must resolve");
        let assignment = found.partition_assignment().expect("assignment");
        assert!(assignment.ledger_id.is_none() && assignment.slot_index.is_none());

        // Known but unpacked: empty interval list, not an error
        assert!(module_intervals(&found, ChunkType::Entropy).is_empty());

        // Partially packed, written out of order: intervals come back sorted
        // by start with touching chunks coalesced and inclusive ends
        for offset in [5_u32, 2, 0, 1] {
            found.write_chunk(
                PartitionChunkOffset::from(offset),
                vec![0xff; 32],
                ChunkType::Entropy,
            );
        }
        found.force_sync_pending_chunks().expect("sync chunks");
        let partial: Vec<(u32, u32)> = module_intervals(&found, ChunkType::Entropy)
            .iter()
            .map(|i| (i.start, i.end))
            .collect();
        assert_eq!(partial, vec![(0, 2), (5, 5)]);

        // Fully packed: one interval spanning the whole partition,
        // 0 ..= num_chunks_in_partition - 1
        found.pack_with_zeros();
        found.force_sync_pending_chunks().expect("sync chunks");
        let full: Vec<(u32, u32)> = module_intervals(&found, ChunkType::Entropy)
            .iter()
            .map(|i| (i.start, i.end))
            .collect();
        assert_eq!(full, vec![(0, PARTITION_CHUNKS as u32 - 1)]);

        // A logical Fission shrink before finality clips the
        // answer to the active partition bound.
        found.set_partition_chunks(4).expect("shrink logical bound");
        assert_eq!(
            module_intervals(&found, ChunkType::Entropy),
            vec![ChunkInterval { start: 0, end: 3 }]
        );
        assert_eq!(
            module_intervals_page(&found, ChunkType::Entropy, 4, u32::MAX, 16, 16),
            (Vec::new(), u32::MAX)
        );

        // A valid hash this node does not host resolves to None (→ 404)
        assert!(
            find_module_by_partition_hash(&modules, H256::random())
                .unwrap()
                .is_none()
        );
    }

    #[actix_web::test]
    async fn duplicate_partition_hash_is_an_invariant_violation() {
        let tmp_dir = TempDirBuilder::new()
            .prefix("partition_intervals_dup")
            .build();
        let config = storage_test_config(tmp_dir.path().to_path_buf());
        let hash = H256::random();
        let modules = vec![
            module_with_assignment(0, &config, capacity_assignment_for(&config, hash)),
            module_with_assignment(1, &config, capacity_assignment_for(&config, hash)),
        ];

        let err = find_module_by_partition_hash(&modules, hash)
            .expect_err("duplicate hash claims must not silently pick a module");
        assert_eq!(err.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
        let message = err.to_string();
        assert!(
            message.contains("2 local storage modules") && message.contains("invariant"),
            "unexpected error message: {message}"
        );
    }

    #[actix_web::test]
    async fn partition_intervals_response_serialises_camel_case_keys() {
        let empty = PartitionIntervalsResponse {
            partition_hash: H256::from([7; 32]),
            chunk_type: HttpChunkType::Entropy,
            scanned_end: PARTITION_CHUNKS as u32 - 1,
            items: vec![],
            next_cursor: None,
        };
        let value = serde_json::to_value(&empty).expect("serialise");
        let object = value.as_object().expect("object");
        assert!(
            object.contains_key("partitionHash") && !object.contains_key("partition_hash"),
            "expected camelCase partitionHash, got keys {:?}",
            object.keys().collect::<Vec<_>>()
        );
        assert_eq!(object["partitionHash"], H256::from([7; 32]).to_string());
        assert_eq!(object["chunkType"], "ENTROPY");
        // Known-but-unpacked serialises an explicit empty array
        assert_eq!(object["items"], serde_json::json!([]));

        // Same ChunkInterval wire shape as the ledger/slot endpoint,
        // inclusive end included
        let full = PartitionIntervalsResponse {
            partition_hash: H256::from([7; 32]),
            chunk_type: HttpChunkType::Entropy,
            scanned_end: PARTITION_CHUNKS as u32 - 1,
            items: vec![ChunkInterval {
                start: 0,
                end: 2138,
            }],
            next_cursor: None,
        };
        let value = serde_json::to_value(&full).expect("serialise");
        assert_eq!(value["items"][0]["start"], 0);
        assert_eq!(value["items"][0]["end"], 2138);
    }

    #[actix_web::test]
    async fn counts_response_serialises_camel_case_keys() {
        let params: ChunkCountsParams = serde_json::from_value(serde_json::json!({
            "ledgerId": 1,
            "slotIndex": 5,
        }))
        .expect("params");
        let body = ChunkCountsResponse::new(&params, 10, 20);
        let value = serde_json::to_value(&body).expect("serialise");
        let object = value.as_object().expect("object");
        let keys: Vec<&str> = object.keys().map(String::as_str).collect();
        for snake in ["slot_index", "data_chunks", "packed_chunks"] {
            assert!(
                !keys.contains(&snake),
                "response must not emit snake_case {snake}, got {keys:?}"
            );
        }
        assert_eq!(object["slotIndex"], 5);
        assert_eq!(object["dataChunks"], "10");
        assert_eq!(object["packedChunks"], "20");
        assert_eq!(object["ledgerId"], 1);
    }
    // === Persisted-placement attestation ===

    fn asked(offset: u32, data_commitment: DataCommitment, tx_offset: u32) -> PersistedQueryEntry {
        PersistedQueryEntry {
            offset,
            data_commitment,
            tx_offset: TxChunkOffset::from(tx_offset),
        }
    }

    /// Offset 0 is persisted and indexed as asked. Offset 1 is indexed as
    /// asked but not persisted (live only, or mid-write). Offset 2 is
    /// persisted but the index names another chunk. Offset 3 has no index
    /// row. Offset 4's index read fails. Only offset 0 is attested.
    #[core::prelude::v1::test]
    fn persisted_offsets_lists_only_persisted_placements_of_the_asked_chunk() {
        let root = DataCommitment(H256::repeat_byte(1));
        let other = DataCommitment(H256::repeat_byte(2));
        let persisted = |offset: PartitionChunkOffset| *offset != 1;
        let indexed =
            |offset: PartitionChunkOffset| -> eyre::Result<Option<(DataCommitment, TxChunkOffset)>> {
                match *offset {
                    0 | 1 => Ok(Some((root, TxChunkOffset::from(*offset)))),
                    2 => Ok(Some((other, TxChunkOffset::from(2)))),
                    3 => Ok(None),
                    _ => Err(eyre::eyre!("index read failed")),
                }
            };
        let query = [
            asked(4, root, 4),
            asked(0, root, 0),
            asked(1, root, 1),
            asked(2, root, 2),
            asked(3, root, 3),
            asked(0, root, 0),
        ];
        assert_eq!(persisted_offsets(&query, persisted, indexed), vec![0]);
        assert!(
            persisted_offsets(&[asked(0, root, 5)], persisted, indexed).is_empty(),
            "the right root at the wrong tx offset is another chunk"
        );
    }

    #[core::prelude::v1::test]
    fn unique_persisted_entries_keeps_first_seen_identity() {
        let root = DataCommitment(H256::repeat_byte(1));
        let other = DataCommitment(H256::repeat_byte(2));
        let first = asked(0, root, 0);
        let same_offset_other_chunk = asked(0, other, 0);
        let dup = asked(0, root, 0);
        let later = asked(1, root, 1);
        assert_eq!(
            unique_persisted_entries(vec![first, same_offset_other_chunk, dup, later]),
            vec![first, same_offset_other_chunk, later]
        );
    }

    /// Against a real ledger-assigned module: a persisted, indexed chunk is
    /// attested; the same offset asked as another chunk is not; an indexed
    /// offset whose body was never written is not.
    #[actix_web::test]
    async fn persisted_offsets_reads_a_real_storage_module() -> eyre::Result<()> {
        use irys_types::{
            DataTransactionLedger, LedgerChunkOffset, LedgerChunkRange, irys::IrysSigner,
            ledger_chunk_offset_ii,
        };

        let tmp_dir = TempDirBuilder::new()
            .prefix("persisted_offsets_api")
            .build();
        let mut node_config = NodeConfig::testing();
        node_config.consensus = ConsensusOptions::Custom(ConsensusConfig {
            chunk_size: 32,
            num_chunks_in_partition: PARTITION_CHUNKS,
            entropy_packing_iterations: 1,
            ..node_config.consensus_config()
        });
        node_config.base_directory = tmp_dir.path().to_path_buf();
        let config = Config::new_with_random_peer_id(node_config);
        let module = module_with_assignment(
            0,
            &config,
            PartitionAssignment {
                partition_hash: H256::random(),
                miner_address: config.node_config.miner_address(),
                ledger_id: Some(DataLedger::Submit.into()),
                slot_index: Some(0),
                packing: irys_types::partition_packing::PartitionPacking::legacy(&config.consensus),
            },
        );
        module.pack_with_zeros();

        let signer = IrysSigner::random_signer(&config.consensus);
        let tx = signer
            .sign_transaction(signer.create_transaction(vec![9_u8; 64], H256::repeat_byte(1))?)?;
        let chunks = tx.data_chunks()?;
        let (_, paths) = DataTransactionLedger::merklize_tx_root(std::slice::from_ref(&tx.header));
        module.index_transaction_data(
            &tx.header,
            &paths[0].proof,
            LedgerChunkRange(ledger_chunk_offset_ii!(0, 1)),
            1,
        )?;
        module.write_data_chunk(&chunks[0])?;
        module.force_sync_pending_chunks()?;
        assert!(module.is_data_chunk_persisted_at(PartitionChunkOffset::from(0)));
        assert!(!module.is_data_chunk_persisted_at(PartitionChunkOffset::from(1)));

        let root = tx.header.data_commitment(&config.data_tree_geometry());
        let read = |query: &[PersistedQueryEntry]| {
            persisted_offsets(
                query,
                |offset| module.is_data_chunk_persisted_at(offset),
                |offset| indexed_commitment_and_tx_offset(&module, offset),
            )
        };
        assert_eq!(read(&[asked(0, root, 0), asked(1, root, 1)]), vec![0]);
        assert!(read(&[asked(0, DataCommitment(H256::repeat_byte(7)), 0)]).is_empty());
        assert!(
            read(&[asked(0, DataCommitment(tx.header.data_root.0), 0)]).is_empty(),
            "the bare data tree root is not the commitment"
        );
        Ok(())
    }

    #[core::prelude::v1::test]
    fn a_full_persisted_query_fits_the_json_limit_and_one_more_is_rejected() {
        let widest = asked(u32::MAX, DataCommitment(H256::repeat_byte(0xff)), u32::MAX);
        let full = vec![widest; MAX_PERSISTED_QUERY_ENTRIES];
        let bytes = serde_json::to_vec(&full).expect("serialise").len();
        assert!(
            bytes < 1024 * 1024,
            "a full query is {bytes} bytes; the API's JSON limit is 1 MiB"
        );
        assert!(check_persisted_query_size(MAX_PERSISTED_QUERY_ENTRIES).is_ok());
        let err = check_persisted_query_size(MAX_PERSISTED_QUERY_ENTRIES + 1)
            .expect_err("one entry over the limit");
        assert_eq!(err.status_code(), StatusCode::BAD_REQUEST);
    }

    #[core::prelude::v1::test]
    fn persisted_admission_sheds_when_full_and_recovers_on_release() {
        let admission = Arc::new(Semaphore::new(1));
        let held = admit_persisted_query(&admission).expect("first lookup is admitted");
        let err = admit_persisted_query(&admission).expect_err("a full gate sheds");
        assert_eq!(err.status_code(), StatusCode::SERVICE_UNAVAILABLE);
        drop(held);
        assert!(admit_persisted_query(&admission).is_ok());
    }

    #[actix_web::test]
    async fn persisted_path_reaches_handler() {
        async fn echo_persisted(params: Path<PersistedParams>) -> Json<PersistedParams> {
            Json(params.into_inner())
        }
        let app = test::init_service(App::new().service(
            web::scope(crate::API_VERSION).route(PERSISTED_ROUTE, web::post().to(echo_persisted)),
        ))
        .await;
        let req = test::TestRequest::post()
            .uri("/v1/storage/ledgers/20/slots/4/persisted")
            .set_json(serde_json::json!({"items": []}))
            .to_request();
        let resp = app.call(req).await.expect("call");
        assert_eq!(resp.status(), StatusCode::OK);
        let parsed: serde_json::Value =
            serde_json::from_slice(&test::read_body(resp).await).expect("JSON");
        assert_eq!(parsed, serde_json::json!({"ledgerId": 20, "slotIndex": 4}));
    }

    /// Only the module assigned to exactly this ledger slot answers. Any other
    /// slot gets `assigned: false` and no offsets.
    #[core::prelude::v1::test]
    fn only_the_module_for_this_ledger_slot_answers() {
        let tmp_dir = TempDirBuilder::new()
            .prefix("persisted_slot_module")
            .build();
        let config = storage_test_config(tmp_dir.path().to_path_buf());
        let assigned = |id, ledger: DataLedger, slot_index| {
            module_with_assignment(
                id,
                &config,
                PartitionAssignment {
                    partition_hash: H256::random(),
                    miner_address: config.node_config.miner_address(),
                    ledger_id: Some(ledger.into()),
                    slot_index: Some(slot_index),
                    packing: irys_types::partition_packing::PartitionPacking::legacy(
                        &config.consensus,
                    ),
                },
            )
        };
        let modules = vec![
            assigned(0, DataLedger::Submit, 0),
            assigned(1, DataLedger::ThirtyDay, 1),
            module_with_assignment(2, &config, capacity_assignment_for(&config, H256::random())),
        ];

        let found = slot_module(&modules, DataLedger::ThirtyDay, 1).expect("assigned slot");
        assert!(Arc::ptr_eq(&found, &modules[1]));
        assert!(slot_module(&modules, DataLedger::ThirtyDay, 0).is_none());
        assert!(slot_module(&modules, DataLedger::Publish, 1).is_none());
    }
}
