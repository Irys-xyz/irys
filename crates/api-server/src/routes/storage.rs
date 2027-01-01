use crate::ApiState;
#[path = "storage_capacity.rs"]
pub mod capacity;
use crate::error::ApiError;
use actix_web::http::StatusCode;
use actix_web::web::{self, Data, Json, Path, Query};
use irys_actors::chunk_fetcher::{
    MAX_PERSISTED_QUERY_ENTRIES, PersistedOffsetsResponse, PersistedQueryEntry,
};
use irys_domain::{AssignmentSnapshot, ChunkType, PersistedChunkAt, StorageModule};
use irys_types::{DataLedger, H256, PartitionChunkOffset, ii};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::Arc;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Route path templates registered in [`crate::routes()`]. actix-web matches placeholders to
/// `Path`-extracted struct fields by their serde-visible names; a mismatch rejects every
/// request with a 404 ("missing field" in the body) before it reaches the handler. Keep the
/// params structs below free of `#[serde(rename_all)]` so these snake_case placeholders stay
/// correct — the camelCase JSON contract lives on the `*Response` structs.
pub const INTERVALS_ROUTE: &str = "/storage/intervals/{ledger}/{slot_index}/{chunk_type}";
pub const COUNTS_ROUTE: &str = "/storage/counts/{ledger}/{slot_index}";
pub const PARTITION_INTERVALS_ROUTE: &str =
    "/storage/partition/{partition_hash}/intervals/{chunk_type}";

pub const PERSISTED_ROUTE: &str = "/storage/persisted/{ledger}/{slot_index}";

#[derive(Serialize, Deserialize, Debug)]
pub struct StorageIntervalsParams {
    ledger: DataLedger,
    slot_index: usize,
    chunk_type: ChunkType,
}

/// Optional window for [`INTERVALS_ROUTE`]. Both bounds are partition-relative
/// and inclusive. With neither set the route returns the whole list, as it
/// always has. Data sync on a peer reads a window ahead of its scan cursor.
#[derive(Serialize, Deserialize, Debug, Default)]
pub struct StorageIntervalsQuery {
    start: Option<u32>,
    end: Option<u32>,
}

/// Most intervals one windowed response carries. Past this the response
/// stops early and [`StorageIntervalsResponse::range`] says how far it got,
/// so the caller asks for the rest from there.
pub const MAX_INTERVALS_PER_WINDOW: usize = 32_768;

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ChunkInterval {
    start: u32,
    end: u32,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct StorageIntervalsResponse {
    ledger: DataLedger,
    slot_index: usize,
    chunk_type: ChunkType,
    intervals: Vec<ChunkInterval>,
    /// Windowed requests only: the span this answer is complete for. Its end
    /// is below the requested end when [`MAX_INTERVALS_PER_WINDOW`] cut it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    range: Option<ChunkInterval>,
    /// Windowed requests only: whether this node has a storage module for
    /// the ledger slot. Without it an empty list cannot be told apart from a
    /// node that is not assigned the slot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    assigned: Option<bool>,
}

impl StorageIntervalsResponse {
    fn new(params: &StorageIntervalsParams, intervals: Vec<ChunkInterval>) -> Self {
        Self {
            ledger: params.ledger,
            slot_index: params.slot_index,
            chunk_type: params.chunk_type,
            intervals,
            range: None,
            assigned: None,
        }
    }
}

#[derive(Serialize, Deserialize, Debug)]
pub struct ChunkCountsParams {
    ledger: DataLedger,
    slot_index: usize,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ChunkCountsResponse {
    ledger: DataLedger,
    slot_index: usize,
    data_chunks: usize,
    packed_chunks: usize,
}

impl ChunkCountsResponse {
    fn new(params: &ChunkCountsParams, data_chunks: usize, packed_chunks: usize) -> Self {
        Self {
            ledger: params.ledger,
            slot_index: params.slot_index,
            data_chunks,
            packed_chunks,
        }
    }
}

/// Maps a storage module's coalesced interval set for one [`ChunkType`] to
/// the wire shape. Bounds are partition-relative chunk offsets with an
/// INCLUSIVE `end` (a fully covered 10-chunk partition reads `[0, 9]`);
/// touching/overlapping runs arrive already merged and sorted from
/// [`StorageModule::get_intervals`]. Both interval endpoints go through
/// here so their semantics cannot drift apart.
fn module_intervals(sm: &StorageModule, chunk_type: ChunkType) -> Vec<ChunkInterval> {
    sm.get_intervals(chunk_type)
        .into_iter()
        .map(|interval| ChunkInterval {
            start: interval.start().into(),
            end: interval.end().into(),
        })
        .collect()
}

/// Intervals of `chunk_type` that overlap `[start, end]`, clipped to it, with
/// touching runs merged. Returns them with the last offset the answer is
/// complete through: `end`, or less when `max` intervals were reached.
///
/// Reads the stored label runs, so a body still in the pending-write buffer
/// shows up after its flush. Only the overlapping runs are visited.
fn module_intervals_in_window(
    sm: &StorageModule,
    chunk_type: ChunkType,
    start: u32,
    end: u32,
    max: usize,
) -> (Vec<ChunkInterval>, u32) {
    // At least one, so a capped answer always reports a run and moves forward.
    let max = max.max(1);
    let Some(last_valid) = sm
        .partition_chunks()
        .checked_sub(1)
        .map(|v| u32::try_from(v).unwrap_or(u32::MAX))
    else {
        return (Vec::new(), end);
    };
    if start > last_valid {
        return (Vec::new(), end);
    }
    let clamped_end = end.min(last_valid);
    let runs = sm.label_runs();
    let query = ii(
        PartitionChunkOffset::from(start),
        PartitionChunkOffset::from(clamped_end),
    );
    let mut intervals: Vec<ChunkInterval> = Vec::new();
    for (interval, kind) in runs.overlapping(query) {
        if *kind != chunk_type {
            continue;
        }
        let run_start = (*interval.start()).max(start);
        let run_end = (*interval.end()).min(clamped_end);
        if let Some(last) = intervals.last_mut()
            && last.end.checked_add(1) == Some(run_start)
        {
            last.end = run_end;
            continue;
        }
        if intervals.len() == max {
            // Everything up to the previous run is reported. The caller
            // resumes from here.
            return (intervals, run_start - 1);
        }
        intervals.push(ChunkInterval {
            start: run_start,
            end: run_end,
        });
    }
    (intervals, end)
}

pub async fn get_intervals(
    params: Path<StorageIntervalsParams>,
    query: Query<StorageIntervalsQuery>,
    app_state: Data<ApiState>,
) -> Result<Json<StorageIntervalsResponse>, ApiError> {
    let storage_modules = app_state.chunk_provider.storage_modules_guard.read();

    let storage_module = storage_modules.iter().find(|sm| {
        sm.partition_assignment()
            .map(|pa| {
                pa.ledger_id == Some(params.ledger.into())
                    && pa.slot_index == Some(params.slot_index)
            })
            .unwrap_or(false)
    });

    if query.start.is_none() && query.end.is_none() {
        let intervals = storage_module
            .map(|sm| module_intervals(sm, params.chunk_type))
            .unwrap_or_default();
        return Ok(Json(StorageIntervalsResponse::new(&params, intervals)));
    }

    let start = query.start.unwrap_or(0);
    let end = query.end.unwrap_or(u32::MAX);
    if start > end {
        return Err(ApiError::CustomWithStatus(
            format!("interval window start {start} is above end {end}"),
            StatusCode::BAD_REQUEST,
        ));
    }
    let (intervals, covered_end) = storage_module
        .map(|sm| {
            module_intervals_in_window(sm, params.chunk_type, start, end, MAX_INTERVALS_PER_WINDOW)
        })
        .unwrap_or((Vec::new(), end));
    let mut response = StorageIntervalsResponse::new(&params, intervals);
    response.range = Some(ChunkInterval {
        start,
        end: covered_end,
    });
    response.assigned = Some(storage_module.is_some());
    Ok(Json(response))
}

#[derive(Serialize, Deserialize, Debug)]
pub struct PersistedParams {
    ledger: DataLedger,
    slot_index: usize,
}

fn check_persisted_query_size(entries: usize) -> Result<(), ApiError> {
    if entries > MAX_PERSISTED_QUERY_ENTRIES {
        return Err(ApiError::CustomWithStatus(
            format!(
                "persisted query has {entries} entries; the limit is {MAX_PERSISTED_QUERY_ENTRIES}"
            ),
            StatusCode::BAD_REQUEST,
        ));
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
    Arc::clone(admission).try_acquire_owned().map_err(|_| {
        ApiError::from((
            "Too many persisted lookups in flight. Please try again later.",
            StatusCode::SERVICE_UNAVAILABLE,
        ))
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

/// Placements of `entries` that hold a crash-safe copy of exactly the
/// requested `(data_commitment, tx_offset)` under one assignment generation,
/// ascending and unique.
///
/// `lookup` performs an atomic durability + placement read bound to the
/// captured [`AssignmentSnapshot`]. Any `AssignmentChanged` aborts the whole
/// batch and attests nothing; a failed index read attests nothing for that
/// entry.
fn persisted_entries(
    entries: &[PersistedQueryEntry],
    lookup: impl Fn(PartitionChunkOffset) -> eyre::Result<PersistedChunkAt>,
) -> Vec<PersistedQueryEntry> {
    let mut attested = Vec::new();
    for entry in entries {
        let offset = PartitionChunkOffset::from(entry.offset);
        match lookup(offset) {
            Ok(PersistedChunkAt::AssignmentChanged) => return Vec::new(),
            Ok(PersistedChunkAt::Persisted {
                placement: Some((data_commitment, tx_offset)),
            }) if data_commitment == entry.data_commitment && tx_offset == entry.tx_offset => {
                attested.push(*entry);
            }
            Ok(PersistedChunkAt::NotPersisted | PersistedChunkAt::Persisted { .. }) | Err(_) => {}
        }
    }
    attested.sort_unstable();
    attested.dedup();
    attested
}

/// Unique ascending offsets derived from identity-bound `attested` entries.
fn offsets_from_entries(entries: &[PersistedQueryEntry]) -> Vec<u32> {
    let mut offsets: Vec<u32> = entries.iter().map(|entry| entry.offset).collect();
    offsets.sort_unstable();
    offsets.dedup();
    offsets
}

/// This node's storage module for `ledger` slot `slot_index` together with the
/// [`AssignmentSnapshot`] that witnessed that assignment.
fn slot_module_with_snapshot(
    storage_modules: &[Arc<StorageModule>],
    ledger: DataLedger,
    slot_index: usize,
) -> Option<(Arc<StorageModule>, AssignmentSnapshot)> {
    let ledger_id = Some(ledger.into());
    for sm in storage_modules {
        let snapshot = sm.assignment_snapshot();
        if snapshot
            .assignment
            .is_some_and(|pa| pa.ledger_id == ledger_id && pa.slot_index == Some(slot_index))
        {
            return Some((Arc::clone(sm), snapshot));
        }
    }
    None
}

/// Which requested chunks this node holds as crash-safe placements in its
/// storage module for the ledger slot. A node that accepted an upload asks
/// this of the slot's assignees before it deletes a body only it holds.
pub async fn post_persisted(
    params: Path<PersistedParams>,
    entries: Json<Vec<PersistedQueryEntry>>,
    app_state: Data<ApiState>,
) -> Result<Json<PersistedOffsetsResponse>, ApiError> {
    check_persisted_query_size(entries.len())?;
    let module_and_snapshot = slot_module_with_snapshot(
        &app_state.chunk_provider.storage_modules_guard.read(),
        params.ledger,
        params.slot_index,
    );
    let (assigned, attested) = match module_and_snapshot {
        Some((module, snapshot)) => {
            let entries = unique_persisted_entries(entries.into_inner());
            let permit = admit_persisted_query(&app_state.persisted_query_admission)?;
            let ledger = params.ledger;
            let slot_index = params.slot_index;
            // Up to one index point read per entry: keep them off the
            // actix worker. The blocking task owns the permit, because a
            // dropped request does not stop it.
            web::block(move || {
                let _permit = permit;
                let mut attested = persisted_entries(&entries, |offset| {
                    module.persisted_chunk_at_for_assignment(offset, &snapshot)
                });
                // A reset or reassignment that landed during or right after
                // the batch invalidates every attestation from `snapshot`.
                let still_same_snapshot = module.assignment_unchanged(&snapshot);
                if !still_same_snapshot {
                    attested.clear();
                }
                let assigned = still_same_snapshot
                    || module.partition_assignment().is_some_and(|pa| {
                        pa.ledger_id == Some(ledger.into()) && pa.slot_index == Some(slot_index)
                    });
                (assigned, attested)
            })
            .await
            .map_err(|error| {
                ApiError::CustomWithStatus(
                    format!("persisted lookup failed: {error}"),
                    StatusCode::INTERNAL_SERVER_ERROR,
                )
            })?
        }
        None => (false, Vec::new()),
    };
    let persisted = offsets_from_entries(&attested);
    Ok(Json(PersistedOffsetsResponse {
        ledger: params.ledger,
        slot_index: params.slot_index,
        assigned,
        persisted,
        attested: Some(attested),
    }))
}

#[derive(Serialize, Deserialize, Debug)]
pub struct PartitionIntervalsParams {
    // Kept as a String so a malformed hash maps to an explicit 400 instead
    // of the extractor's opaque 404
    partition_hash: String,
    chunk_type: ChunkType,
}

/// Response for `/storage/partition/{partition_hash}/intervals/{chunk_type}`:
/// the intervals this node has locally recorded for the partition. Works for
/// any locally hosted partition — including capacity partitions, which have
/// no ledger/slot coordinates and so cannot be addressed by
/// [`INTERVALS_ROUTE`].
#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct PartitionIntervalsResponse {
    partition_hash: H256,
    chunk_type: ChunkType,
    intervals: Vec<ChunkInterval>,
}

fn parse_partition_hash(raw: &str) -> Result<H256, ApiError> {
    H256::from_base58_result(raw).map_err(|e| {
        ApiError::CustomWithStatus(
            format!("Invalid partition hash '{raw}': {e}"),
            StatusCode::BAD_REQUEST,
        )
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
        return Err(ApiError::CustomWithStatus(
            format!(
                "{} local storage modules claim partition hash {partition_hash}; \
                 the storage-module registry violates its one-module-per-partition invariant",
                extra + 1
            ),
            StatusCode::INTERNAL_SERVER_ERROR,
        ));
    }
    Ok(first)
}

pub async fn get_partition_intervals(
    params: Path<PartitionIntervalsParams>,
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
        return Err(ApiError::CustomWithStatus(
            format!("Partition {partition_hash} is not hosted by this node"),
            StatusCode::NOT_FOUND,
        ));
    };

    Ok(Json(PartitionIntervalsResponse {
        partition_hash,
        chunk_type: params.chunk_type,
        intervals: module_intervals(&module, params.chunk_type),
    }))
}

pub async fn get_chunk_counts(
    params: Path<ChunkCountsParams>,
    app_state: Data<ApiState>,
) -> Result<Json<ChunkCountsResponse>, ApiError> {
    let storage_modules = app_state.chunk_provider.storage_modules_guard.read();

    let storage_module = storage_modules.iter().find(|sm| {
        sm.partition_assignment()
            .map(|pa| {
                pa.ledger_id == Some(params.ledger.into())
                    && pa.slot_index == Some(params.slot_index)
            })
            .unwrap_or(false)
    });

    let (data_chunks, packed_chunks) = if let Some(sm) = storage_module {
        let data_intervals = sm.get_intervals(ChunkType::Data);
        let packed_intervals = sm.get_intervals(ChunkType::Entropy);

        let data_count: usize = data_intervals
            .iter()
            .map(|interval| {
                let start: u32 = interval.start().into();
                let end: u32 = interval.end().into();
                (end - start + 1) as usize
            })
            .sum();

        let packed_count: usize = packed_intervals
            .iter()
            .map(|interval| {
                let start: u32 = interval.start().into();
                let end: u32 = interval.end().into();
                (end - start + 1) as usize
            })
            .sum();

        (data_count, packed_count)
    } else {
        (0, 0)
    };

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
            "/v1/storage/intervals/OneYear/0/Data",
            serde_json::json!({"ledger": "OneYear", "slot_index": 0, "chunk_type": "Data"}),
        )
        .await;
    }

    #[actix_web::test]
    async fn entropy_intervals_path_reaches_handler() {
        assert_extracted(
            "/v1/storage/intervals/Submit/3/Entropy",
            serde_json::json!({"ledger": "Submit", "slot_index": 3, "chunk_type": "Entropy"}),
        )
        .await;
    }

    #[actix_web::test]
    async fn counts_path_reaches_handler() {
        assert_extracted(
            "/v1/storage/counts/OneYear/7",
            serde_json::json!({"ledger": "OneYear", "slot_index": 7}),
        )
        .await;
    }

    /// Wire JSON for storage responses must stay camelCase even though path params
    /// are snake_case (no `rename_all` on the Path structs).
    #[actix_web::test]
    async fn intervals_response_serialises_camel_case_keys() {
        let params: StorageIntervalsParams = serde_json::from_value(serde_json::json!({
            "ledger": "OneYear",
            "slot_index": 2,
            "chunk_type": "Data",
        }))
        .expect("params");
        let intervals: Vec<ChunkInterval> = serde_json::from_value(serde_json::json!([
            {"start": 0, "end": 3}
        ]))
        .expect("intervals");
        let body = StorageIntervalsResponse::new(&params, intervals);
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
        assert_eq!(object["chunkType"], "Data");
        assert_eq!(object["intervals"][0]["start"], 0);
        assert_eq!(object["intervals"][0]["end"], 3);
    }

    /// A plain request must stay byte-for-byte what older callers parse.
    #[actix_web::test]
    async fn unwindowed_response_omits_the_window_fields() {
        let params: StorageIntervalsParams = serde_json::from_value(serde_json::json!({
            "ledger": "ThirtyDay",
            "slot_index": 0,
            "chunk_type": "Data",
        }))
        .expect("params");
        let value = serde_json::to_value(StorageIntervalsResponse::new(&params, vec![]))
            .expect("serialise");
        let object = value.as_object().expect("object");
        assert!(!object.contains_key("range"));
        assert!(!object.contains_key("assigned"));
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
            .uri("/v1/storage/intervals/ThirtyDay/0/Data?start=10&end=20")
            .to_request();
        let body = test::read_body(app.call(req).await.expect("call")).await;
        let parsed: serde_json::Value = serde_json::from_slice(&body).expect("JSON");
        assert_eq!(parsed, serde_json::json!({"start": 10, "end": 20}));
    }

    /// The data-sync client parses this route's answers with its own copy of
    /// the wire shape. Renaming `range` or `assigned` here must fail a test,
    /// not quietly turn every answer into a full list or an unassigned peer.
    #[actix_web::test]
    async fn data_sync_parses_what_this_route_serves() {
        use irys_actors::chunk_fetcher::{IntervalsCoverage, parse_data_intervals};

        let params: StorageIntervalsParams = serde_json::from_value(serde_json::json!({
            "ledger": "ThirtyDay",
            "slot_index": 0,
            "chunk_type": "Data",
        }))
        .expect("params");
        let intervals = || {
            vec![
                ChunkInterval { start: 12, end: 14 },
                ChunkInterval { start: 17, end: 17 },
            ]
        };

        let mut windowed = StorageIntervalsResponse::new(&params, intervals());
        windowed.range = Some(ChunkInterval { start: 10, end: 18 });
        windowed.assigned = Some(true);
        let body = serde_json::to_vec(&windowed).expect("serialise");
        let page = parse_data_intervals(&body, DataLedger::ThirtyDay, 0, 10, 20)
            .expect("the client parses a windowed answer");
        assert_eq!(page.intervals, vec![(12, 14), (17, 17)]);
        assert_eq!(
            page.coverage,
            IntervalsCoverage::Window {
                end: 18,
                assigned: true
            }
        );

        let plain = StorageIntervalsResponse::new(&params, intervals());
        let body = serde_json::to_vec(&plain).expect("serialise");
        let page = parse_data_intervals(&body, DataLedger::ThirtyDay, 0, 10, 20)
            .expect("the client parses a plain answer");
        assert_eq!(page.coverage, IntervalsCoverage::FullList);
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

        let (all, covered) = module_intervals_in_window(&module, ChunkType::Data, 3, 16, 8);
        assert_eq!(pairs(&all), vec![(3, 4), (8, 9), (15, 16)]);
        assert_eq!(covered, 16);

        let (capped, covered) = module_intervals_in_window(&module, ChunkType::Data, 0, 19, 2);
        assert_eq!(pairs(&capped), vec![(2, 4), (8, 9)]);
        assert_eq!(covered, 14, "complete through the gap before the next run");

        let (rest, covered) =
            module_intervals_in_window(&module, ChunkType::Data, covered + 1, 19, 2);
        assert_eq!(pairs(&rest), vec![(15, 17)]);
        assert_eq!(covered, 19);
    }

    // === Partition-hash-keyed intervals ===

    use actix_web::ResponseError as _;
    use irys_domain::StorageModuleInfo;
    use irys_testing_utils::utils::TempDirBuilder;
    use irys_types::{
        Config, ConsensusConfig, ConsensusOptions, DataCommitment, NodeConfig,
        PartitionChunkOffset, TxChunkOffset, ii, partition::PartitionAssignment,
        partition_chunk_offset_ii,
    };

    const PARTITION_CHUNKS: u64 = 20;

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
            "/v1/storage/partition/2fu2ar8SLem6ykDT8k7pjWM74qxiFEr4X2vBBjJHnLR/intervals/Entropy",
            serde_json::json!({
                "partition_hash": "2fu2ar8SLem6ykDT8k7pjWM74qxiFEr4X2vBBjJHnLR",
                "chunk_type": "Entropy",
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

        // A logical Fission shrink before finality clips both unwindowed and
        // windowed interval queries to the active partition bound.
        found.set_partition_chunks(4).expect("shrink logical bound");
        assert_eq!(
            module_intervals(&found, ChunkType::Entropy),
            vec![ChunkInterval { start: 0, end: 3 }]
        );
        assert_eq!(
            module_intervals_in_window(&found, ChunkType::Entropy, 0, u32::MAX, 16),
            (vec![ChunkInterval { start: 0, end: 3 }], u32::MAX)
        );
        assert_eq!(
            module_intervals_in_window(&found, ChunkType::Entropy, 4, u32::MAX, 16),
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
            chunk_type: ChunkType::Entropy,
            intervals: vec![],
        };
        let value = serde_json::to_value(&empty).expect("serialise");
        let object = value.as_object().expect("object");
        assert!(
            object.contains_key("partitionHash") && !object.contains_key("partition_hash"),
            "expected camelCase partitionHash, got keys {:?}",
            object.keys().collect::<Vec<_>>()
        );
        assert_eq!(object["partitionHash"], H256::from([7; 32]).to_string());
        assert_eq!(object["chunkType"], "Entropy");
        // Known-but-unpacked serialises an explicit empty array
        assert_eq!(object["intervals"], serde_json::json!([]));

        // Same ChunkInterval wire shape as the ledger/slot endpoint,
        // inclusive end included
        let full = PartitionIntervalsResponse {
            partition_hash: H256::from([7; 32]),
            chunk_type: ChunkType::Entropy,
            intervals: vec![ChunkInterval {
                start: 0,
                end: 2138,
            }],
        };
        let value = serde_json::to_value(&full).expect("serialise");
        assert_eq!(value["intervals"][0]["start"], 0);
        assert_eq!(value["intervals"][0]["end"], 2138);
    }

    #[actix_web::test]
    async fn counts_response_serialises_camel_case_keys() {
        let params: ChunkCountsParams = serde_json::from_value(serde_json::json!({
            "ledger": "Submit",
            "slot_index": 5,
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
        assert_eq!(object["dataChunks"], 10);
        assert_eq!(object["packedChunks"], 20);
        assert_eq!(object["ledger"], "Submit");
    }
    // === Persisted-placement attestation ===

    fn asked(offset: u32, data_commitment: DataCommitment, tx_offset: u32) -> PersistedQueryEntry {
        PersistedQueryEntry {
            offset,
            data_commitment,
            tx_offset: TxChunkOffset::from(tx_offset),
        }
    }

    /// Offset 0 is persisted and indexed as asked. Offset 1 is not persisted.
    /// Offset 2 is persisted but the index names another chunk. Offset 3 has no
    /// index row. Offset 4's index read fails. Only offset 0 is attested.
    /// Any `AssignmentChanged` aborts the whole batch and attests nothing.
    #[core::prelude::v1::test]
    fn persisted_entries_lists_only_persisted_placements_of_the_asked_chunk() {
        let root = DataCommitment(H256::repeat_byte(1));
        let other = DataCommitment(H256::repeat_byte(2));
        let lookup = |offset: PartitionChunkOffset| -> eyre::Result<PersistedChunkAt> {
            match *offset {
                0 => Ok(PersistedChunkAt::Persisted {
                    placement: Some((root, TxChunkOffset::from(0))),
                }),
                1 => Ok(PersistedChunkAt::NotPersisted),
                2 => Ok(PersistedChunkAt::Persisted {
                    placement: Some((other, TxChunkOffset::from(2))),
                }),
                3 => Ok(PersistedChunkAt::Persisted { placement: None }),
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
        let attested = persisted_entries(&query, lookup);
        assert_eq!(attested, vec![asked(0, root, 0)]);
        assert_eq!(offsets_from_entries(&attested), vec![0]);
        assert!(
            persisted_entries(&[asked(0, root, 5)], lookup).is_empty(),
            "the right root at the wrong tx offset is another chunk"
        );

        let reset_mid_batch = |offset: PartitionChunkOffset| -> eyre::Result<PersistedChunkAt> {
            match *offset {
                0 => Ok(PersistedChunkAt::Persisted {
                    placement: Some((root, TxChunkOffset::from(0))),
                }),
                _ => Ok(PersistedChunkAt::AssignmentChanged),
            }
        };
        assert!(
            persisted_entries(&[asked(0, root, 0), asked(1, root, 1)], reset_mid_batch).is_empty(),
            "an assignment change mid-batch must abort and attest nothing"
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
    /// attested with its identity; the same offset asked as another chunk is
    /// not; an indexed offset whose body was never written is not; a reset
    /// after snapshot capture replacing chunk A with durable chunk B attests
    /// nothing for the stale snapshot.
    #[actix_web::test]
    async fn persisted_offsets_reads_a_real_storage_module() -> eyre::Result<()> {
        use irys_actors::chunk_fetcher::parse_persisted_offsets;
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
        // The path leaf must name Submit, not the header default.
        let mut header = tx.header.clone();
        header.ledger_id = u32::from(DataLedger::Submit);
        let (_, paths) = DataTransactionLedger::merklize_tx_root(
            header.ledger_id,
            std::slice::from_ref(&header),
            config.consensus.chunk_size,
        )?;
        module.index_transaction_data(
            &header,
            &paths[0].proof,
            LedgerChunkRange(ledger_chunk_offset_ii!(0, 1)),
            1,
            DataLedger::Submit,
        )?;
        module.write_data_chunk(&chunks[0])?;
        module.force_sync_pending_chunks()?;
        assert!(module.is_data_chunk_persisted_at(PartitionChunkOffset::from(0)));
        assert!(!module.is_data_chunk_persisted_at(PartitionChunkOffset::from(1)));

        let root = tx.header.data_commitment(&config.data_tree_geometry());
        let snapshot = module.assignment_snapshot();
        let read = |query: &[PersistedQueryEntry], snap: &AssignmentSnapshot| {
            persisted_entries(query, |offset| {
                module.persisted_chunk_at_for_assignment(offset, snap)
            })
        };
        let asked_both = [asked(0, root, 0), asked(1, root, 1)];
        let attested = read(&asked_both, &snapshot);
        assert_eq!(attested, vec![asked(0, root, 0)]);
        assert!(
            read(
                &[asked(0, DataCommitment(H256::repeat_byte(7)), 0)],
                &snapshot
            )
            .is_empty()
        );
        assert!(
            read(
                &[asked(0, DataCommitment(tx.header.data_root.0), 0)],
                &snapshot
            )
            .is_empty(),
            "the bare data tree root is not the commitment"
        );

        // Wire response carries both `persisted` offsets and identity-bound
        // `attested` entries, and round-trips through `parse_persisted_offsets`.
        let response = PersistedOffsetsResponse {
            ledger: DataLedger::Submit,
            slot_index: 0,
            assigned: true,
            persisted: offsets_from_entries(&attested),
            attested: Some(attested.clone()),
        };
        let body = serde_json::to_vec(&response)?;
        assert_eq!(
            parse_persisted_offsets(&body, DataLedger::Submit, 0, &asked_both)?,
            attested
        );

        // A reset replacing chunk A with durable chunk B invalidates `snapshot`.
        let tx_b = signer
            .sign_transaction(signer.create_transaction(vec![4_u8; 32], H256::repeat_byte(2))?)?;
        let chunks_b = tx_b.data_chunks()?;
        let mut header_b = tx_b.header.clone();
        header_b.ledger_id = u32::from(DataLedger::Submit);
        let (_, paths_b) = DataTransactionLedger::merklize_tx_root(
            header_b.ledger_id,
            std::slice::from_ref(&header_b),
            config.consensus.chunk_size,
        )?;
        module.reset()?;
        module.pack_with_zeros();
        module.index_transaction_data(
            &header_b,
            &paths_b[0].proof,
            LedgerChunkRange(ledger_chunk_offset_ii!(0, 0)),
            2,
            DataLedger::Submit,
        )?;
        module.write_data_chunk(&chunks_b[0])?;
        module.force_sync_pending_chunks()?;
        assert!(
            read(&[asked(0, root, 0)], &snapshot).is_empty(),
            "stale snapshot must attest nothing after reset"
        );
        let root_b = tx_b.header.data_commitment(&config.data_tree_geometry());
        let fresh = module.assignment_snapshot();
        assert_eq!(
            read(&[asked(0, root_b, 0)], &fresh),
            vec![asked(0, root_b, 0)]
        );
        assert!(read(&[asked(0, root, 0)], &fresh).is_empty());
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
            .uri("/v1/storage/persisted/ThirtyDay/4")
            .set_json(serde_json::json!([]))
            .to_request();
        let resp = app.call(req).await.expect("call");
        assert_eq!(resp.status(), StatusCode::OK);
        let parsed: serde_json::Value =
            serde_json::from_slice(&test::read_body(resp).await).expect("JSON");
        assert_eq!(
            parsed,
            serde_json::json!({"ledger": "ThirtyDay", "slot_index": 4})
        );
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

        let (found, snapshot) =
            slot_module_with_snapshot(&modules, DataLedger::ThirtyDay, 1).expect("assigned slot");
        assert!(Arc::ptr_eq(&found, &modules[1]));
        assert!(found.assignment_unchanged(&snapshot));
        assert!(slot_module_with_snapshot(&modules, DataLedger::ThirtyDay, 0).is_none());
        assert!(slot_module_with_snapshot(&modules, DataLedger::Publish, 1).is_none());
    }
}
