use crate::ApiState;
use crate::error::ApiError;
use crate::extract::{Json, Path, Query};
use crate::pagination::{
    OffsetRoute, PAGE_CURSOR_VERSION, PageCursor, decode_cursor, encode_cursor,
};
use crate::routes::{parse_ledger_id, saturating_u32};
use actix_web::web::Data;
use irys_database::{block_header_by_hash, database, db::IrysDatabaseExt as _};
use irys_domain::{BlockBounds, BlockBoundsError, BlockIndex};
use irys_types::partition_resize::PartitionGeometry;
use irys_types::{
    DataLedger, DataTransactionHeader, DataTransactionLedger, H256, IrysAddress, IrysBlockHeader,
    LedgerChunkOffset,
    partition::PartitionAssignment,
    partition_packing::PartitionPacking,
    serialization::{option_u64_stringify, string_u64},
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::ToSchema)]
pub struct LedgerSummary {
    #[schema(value_type = irys_types::IrysAddress)]
    miner_address: String,
    #[schema(value_type = irys_types::openapi::LedgerId)]
    ledger_id: u32,
    assignment_count: u32,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(
    tag = "format",
    rename_all = "SCREAMING_SNAKE_CASE",
    rename_all_fields = "camelCase"
)]
#[derive(utoipa::ToSchema)]
pub enum HttpPartitionPacking {
    Sha256Matrix { iterations: u32 },
}

impl From<PartitionPacking> for HttpPartitionPacking {
    fn from(packing: PartitionPacking) -> Self {
        match packing {
            PartitionPacking::Sha256Matrix { iterations } => Self::Sha256Matrix { iterations },
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::ToSchema)]
pub struct HttpPartitionAssignment {
    pub partition_hash: H256,
    pub miner_address: IrysAddress,
    #[schema(value_type = Option<irys_types::openapi::LedgerId>)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ledger_id: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slot_index: Option<u32>,
    pub packing: HttpPartitionPacking,
}

impl From<PartitionAssignment> for HttpPartitionAssignment {
    fn from(assignment: PartitionAssignment) -> Self {
        Self {
            partition_hash: assignment.partition_hash,
            miner_address: assignment.miner_address,
            ledger_id: assignment.ledger_id,
            slot_index: assignment.slot_index.map(saturating_u32),
            packing: assignment.packing.into(),
        }
    }
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::ToSchema)]
pub struct PartitionAssignmentsResponse {
    #[schema(value_type = irys_types::IrysAddress)]
    miner_address: String,
    assignments: Vec<HttpPartitionAssignment>,
    #[schema(value_type = irys_types::openapi::DecimalString)]
    #[serde(with = "string_u64")]
    epoch_height: u64,
    assignment_status: AssignmentStatus,
    hash_analysis: HashAnalysis,
}

#[derive(Clone, Copy, Serialize, Deserialize, Debug, Eq, PartialEq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[derive(utoipa::ToSchema)]
pub enum AssignmentStatus {
    FullyAssigned,
    PartiallyAssigned,
    Unassigned,
}

#[derive(Serialize, Deserialize, Debug, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::ToSchema)]
pub struct HashAnalysis {
    total_hashes: u32,
    unique_hashes: u32,
    zero_hashes: u32,
    /// Partition hashes listed more than once, ascending.
    duplicate_hashes: Vec<H256>,
}

fn get_canonical_epoch_snapshot(
    app_state: &Data<ApiState>,
) -> std::sync::Arc<irys_domain::EpochSnapshot> {
    app_state.block_tree.read().canonical_epoch_snapshot()
}

fn analyze_partition_hashes(assignments: &[PartitionAssignment]) -> HashAnalysis {
    let mut hash_counts: BTreeMap<H256, usize> = BTreeMap::new();
    for assignment in assignments {
        *hash_counts.entry(assignment.partition_hash).or_insert(0) += 1;
    }

    HashAnalysis {
        total_hashes: saturating_u32(assignments.len()),
        unique_hashes: saturating_u32(hash_counts.len()),
        zero_hashes: saturating_u32(hash_counts.get(&H256::zero()).copied().unwrap_or(0)),
        duplicate_hashes: hash_counts
            .into_iter()
            .filter(|(_, seen)| *seen > 1)
            .map(|(hash, _)| hash)
            .collect(),
    }
}

/// An assignment with a zero partition hash is not assigned yet. The counts
/// are in [`HashAnalysis`].
fn determine_assignment_status(assignments: &[PartitionAssignment]) -> AssignmentStatus {
    let assigned = assignments
        .iter()
        .filter(|a| a.partition_hash != H256::zero())
        .count();
    if assigned == 0 {
        AssignmentStatus::Unassigned
    } else if assigned == assignments.len() {
        AssignmentStatus::FullyAssigned
    } else {
        AssignmentStatus::PartiallyAssigned
    }
}

fn partition_assignments_response(
    miner_address: IrysAddress,
    epoch_height: u64,
    assignments: Vec<PartitionAssignment>,
) -> PartitionAssignmentsResponse {
    PartitionAssignmentsResponse {
        miner_address: miner_address.to_string(),
        epoch_height,
        assignment_status: determine_assignment_status(&assignments),
        hash_analysis: analyze_partition_hashes(&assignments),
        assignments: assignments
            .into_iter()
            .map(HttpPartitionAssignment::from)
            .collect(),
    }
}

fn count_assignments_by_ledger_type(
    miner_address: IrysAddress,
    partition_assignments: &[PartitionAssignment],
    ledger_type: DataLedger,
) -> Result<u32, ApiError> {
    let assignment_count = partition_assignments
        .iter()
        .filter(|pa| pa.ledger_id == Some(ledger_type.into()))
        .count();

    if assignment_count == 0 {
        return Err(ApiError::LedgerNotFound {
            miner_address,
            ledger_type,
        });
    }

    Ok(saturating_u32(assignment_count))
}

fn filter_assignments_by_ledger_type(
    miner_address: IrysAddress,
    partition_assignments: Vec<PartitionAssignment>,
    ledger_type: DataLedger,
) -> Result<Vec<PartitionAssignment>, ApiError> {
    let filtered: Vec<PartitionAssignment> = partition_assignments
        .into_iter()
        .filter(|pa| pa.ledger_id == Some(ledger_type.into()))
        .collect();

    if filtered.is_empty() {
        return Err(ApiError::LedgerNotFound {
            miner_address,
            ledger_type,
        });
    }

    Ok(filtered)
}

async fn get_ledger_summary(
    miner_address: IrysAddress,
    app_state: Data<ApiState>,
    ledger_type: DataLedger,
) -> Result<Json<LedgerSummary>, ApiError> {
    let epoch_snapshot = get_canonical_epoch_snapshot(&app_state);
    let assignment_count = app_state
        .blocking_pools
        .database
        .run(move || {
            let partition_assignments = epoch_snapshot.get_partition_assignments(miner_address);
            count_assignments_by_ledger_type(miner_address, &partition_assignments, ledger_type)
        })
        .await??;

    Ok(Json(LedgerSummary {
        miner_address: miner_address.to_string(),
        ledger_id: ledger_type.get_id(),
        assignment_count,
    }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::IntoParams)]
pub struct LedgerMinerPath {
    #[param(value_type = irys_types::openapi::LedgerId)]
    ledger_id: u32,
    miner_address: IrysAddress,
}

#[utoipa::path(
    get,
    path = "/v1/ledgers/{ledgerId}/miners/{minerAddress}/summary",
    params(LedgerMinerPath),
    operation_id = "getLedgerMinerSummary",
    summary = "Miner ledger summary",
    description = "How many partitions a miner has on one ledger.",
    responses(
        (status = 200, description = "Miner summary.", body = LedgerSummary),
        (status = 400, description = "Problem (`INVALID_PATH_PARAMETER`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 404, description = "Problem (`NOT_FOUND`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 415, description = "Problem (`UNSUPPORTED_MEDIA_TYPE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 500, description = "Problem (`INTERNAL`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 503, description = "Problem (`UNAVAILABLE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json", headers(("Retry-After" = String, description = "Seconds to wait before the next try.")))
    )
)]
pub async fn get_miner_summary(
    path: Path<LedgerMinerPath>,
    app_state: Data<ApiState>,
) -> Result<Json<LedgerSummary>, ApiError> {
    let ledger = parse_ledger_id(path.ledger_id)?;
    get_ledger_summary(path.miner_address, app_state, ledger).await
}

#[utoipa::path(
    get,
    path = "/v1/ledgers/{ledgerId}/miners/{minerAddress}/assignments",
    params(LedgerMinerPath),
    operation_id = "getLedgerMinerAssignments",
    summary = "Miner ledger assignments",
    description = "Partition assignments for a miner on one ledger.",
    responses(
        (status = 200, description = "Assignments.", body = PartitionAssignmentsResponse),
        (status = 400, description = "Problem (`INVALID_PATH_PARAMETER`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 404, description = "Problem (`NOT_FOUND`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 415, description = "Problem (`UNSUPPORTED_MEDIA_TYPE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 500, description = "Problem (`INTERNAL`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 503, description = "Problem (`UNAVAILABLE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json", headers(("Retry-After" = String, description = "Seconds to wait before the next try.")))
    )
)]
pub async fn get_ledger_assignments(
    path: Path<LedgerMinerPath>,
    app_state: Data<ApiState>,
) -> Result<Json<PartitionAssignmentsResponse>, ApiError> {
    let ledger = parse_ledger_id(path.ledger_id)?;
    let epoch_snapshot = get_canonical_epoch_snapshot(&app_state);
    let miner_address = path.miner_address;
    let response = app_state
        .blocking_pools
        .database
        .run(move || -> Result<_, ApiError> {
            let assignments = filter_assignments_by_ledger_type(
                miner_address,
                epoch_snapshot.get_partition_assignments(miner_address),
                ledger,
            )?;
            Ok(partition_assignments_response(
                miner_address,
                epoch_snapshot.epoch_height,
                assignments,
            ))
        })
        .await??;
    Ok(Json(response))
}

#[utoipa::path(
    get,
    path = "/v1/miners/{minerAddress}/assignments",
    params(MinerPath),
    operation_id = "getMinerAssignments",
    summary = "Miner assignments",
    description = "Partition assignments for a miner on every ledger.",
    responses(
        (status = 200, description = "Assignments.", body = PartitionAssignmentsResponse),
        (status = 400, description = "Problem (`INVALID_PATH_PARAMETER`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 415, description = "Problem (`UNSUPPORTED_MEDIA_TYPE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 500, description = "Problem (`INTERNAL`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 503, description = "Problem (`UNAVAILABLE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json", headers(("Retry-After" = String, description = "Seconds to wait before the next try.")))
    )
)]
pub async fn get_all_assignments(
    app_state: Data<ApiState>,
    path: Path<MinerPath>,
) -> Result<Json<PartitionAssignmentsResponse>, ApiError> {
    let epoch_snapshot = get_canonical_epoch_snapshot(&app_state);
    let miner_address = path.miner_address;
    let response = app_state
        .blocking_pools
        .database
        .run(move || {
            partition_assignments_response(
                miner_address,
                epoch_snapshot.epoch_height,
                epoch_snapshot.get_partition_assignments(miner_address),
            )
        })
        .await?;
    Ok(Json(response))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::IntoParams)]
pub struct MinerPath {
    miner_address: IrysAddress,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::ToSchema)]
pub struct EpochInfoResponse {
    #[schema(value_type = irys_types::openapi::DecimalString)]
    #[serde(with = "string_u64")]
    current_epoch: u64,
    #[schema(value_type = irys_types::openapi::DecimalString)]
    #[serde(with = "string_u64")]
    epoch_block_height: u64,
    total_active_partitions: u32,
    unassigned_partitions: u32,
}

#[utoipa::path(
    get,
    path = "/v1/epochs/current",
    operation_id = "getCurrentEpoch",
    summary = "Current epoch",
    description = "The epoch the canonical tip belongs to.",
    responses(
        (status = 200, description = "Current epoch.", body = EpochInfoResponse),
        (status = 415, description = "Problem (`UNSUPPORTED_MEDIA_TYPE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 500, description = "Problem (`INTERNAL`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json")
    )
)]
pub async fn get_current_epoch(
    app_state: Data<ApiState>,
) -> Result<Json<EpochInfoResponse>, ApiError> {
    let epoch_snapshot = get_canonical_epoch_snapshot(&app_state);

    Ok(Json(EpochInfoResponse {
        current_epoch: epoch_snapshot.epoch_height,
        epoch_block_height: epoch_snapshot.epoch_block.height,
        total_active_partitions: saturating_u32(epoch_snapshot.all_active_partitions.len()),
        unassigned_partitions: saturating_u32(epoch_snapshot.unassigned_partitions.len()),
    }))
}

const DEFAULT_EPOCH_ASSIGNMENTS_LIMIT: u64 = 100;
const MAX_EPOCH_ASSIGNMENTS_LIMIT: u64 = 1_000;

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "SCREAMING_SNAKE_CASE",
    rename_all_fields = "camelCase"
)]
#[derive(utoipa::ToSchema)]
pub enum EpochPartitionAssignmentItem {
    Data {
        #[serde(flatten)]
        assignment: HttpPartitionAssignment,
    },
    Capacity {
        #[serde(flatten)]
        assignment: HttpPartitionAssignment,
    },
    // utoipa does not read `rename_all_fields`.
    #[serde(rename_all = "camelCase")]
    Unassigned { partition_hash: H256 },
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[derive(utoipa::IntoParams)]
pub struct EpochAssignmentsQuery {
    // A page size stays under 2^31, so the document uses int32.
    #[param(value_type = Option<u32>)]
    limit: Option<u64>,
    cursor: Option<String>,
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::ToSchema)]
pub struct EpochPartitionAssignmentsPage {
    #[schema(value_type = irys_types::openapi::DecimalString)]
    #[serde(with = "string_u64")]
    pub epoch_height: u64,
    #[schema(value_type = irys_types::openapi::DecimalString)]
    #[serde(with = "string_u64")]
    pub epoch_block_height: u64,
    pub items: Vec<EpochPartitionAssignmentItem>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

fn epoch_partition_assignment_items(
    epoch_snapshot: &irys_domain::EpochSnapshot,
) -> Vec<EpochPartitionAssignmentItem> {
    let mut items = Vec::with_capacity(
        epoch_snapshot.partition_assignments.data_partitions.len()
            + epoch_snapshot
                .partition_assignments
                .capacity_partitions
                .len()
            + epoch_snapshot.unassigned_partitions.len(),
    );
    for assignment in epoch_snapshot
        .partition_assignments
        .data_partitions
        .values()
    {
        items.push(EpochPartitionAssignmentItem::Data {
            assignment: (*assignment).into(),
        });
    }
    for assignment in epoch_snapshot
        .partition_assignments
        .capacity_partitions
        .values()
    {
        items.push(EpochPartitionAssignmentItem::Capacity {
            assignment: (*assignment).into(),
        });
    }
    let mut unassigned_partitions = epoch_snapshot.unassigned_partitions.clone();
    unassigned_partitions.sort_unstable();
    items.extend(
        unassigned_partitions
            .into_iter()
            .map(|partition_hash| EpochPartitionAssignmentItem::Unassigned { partition_hash }),
    );
    items
}

fn build_epoch_partition_assignments_page(
    epoch_snapshot: &irys_domain::EpochSnapshot,
    query: &EpochAssignmentsQuery,
) -> Result<EpochPartitionAssignmentsPage, ApiError> {
    let limit = query
        .limit
        .unwrap_or(DEFAULT_EPOCH_ASSIGNMENTS_LIMIT)
        .clamp(1, MAX_EPOCH_ASSIGNMENTS_LIMIT);
    let start = match query.cursor.as_deref() {
        Some(cursor) => match decode_cursor::<PageCursor>(cursor)?.require_current_version()? {
            PageCursor::EpochAssignments {
                epoch_height,
                epoch_block_hash,
                next_index,
                ..
            } => {
                // A reorg can replace the epoch block and keep its height.
                if epoch_height != epoch_snapshot.epoch_height
                    || epoch_block_hash != epoch_snapshot.epoch_block.block_hash
                {
                    return Err(ApiError::CursorExpired {
                        err: "cursor names another epoch block".to_owned(),
                    });
                }
                usize::try_from(next_index).map_err(|error| ApiError::CursorInvalid {
                    err: format!("cursor index does not fit this server: {error}"),
                })?
            }
            PageCursor::Offset { .. } => {
                return Err(ApiError::CursorInvalid {
                    err: "cursor belongs to another route".to_owned(),
                });
            }
        },
        None => 0,
    };
    let all_items = epoch_partition_assignment_items(epoch_snapshot);
    if start > all_items.len() {
        return Err(ApiError::CursorInvalid {
            err: "cursor is past the epoch roster".to_owned(),
        });
    }
    let limit = usize::try_from(limit).map_err(|error| ApiError::Internal {
        err: format!("epoch assignment limit does not fit usize: {error}"),
    })?;
    let total_items = all_items.len();
    let end = start.saturating_add(limit).min(total_items);
    let items = all_items
        .into_iter()
        .skip(start)
        .take(end - start)
        .collect();
    let next_cursor = if end < total_items {
        Some(encode_cursor(&PageCursor::EpochAssignments {
            version: PAGE_CURSOR_VERSION,
            epoch_height: epoch_snapshot.epoch_height,
            epoch_block_hash: epoch_snapshot.epoch_block.block_hash,
            next_index: u64::try_from(end).map_err(|error| ApiError::Internal {
                err: format!("epoch assignment cursor index does not fit u64: {error}"),
            })?,
        })?)
    } else {
        None
    };
    Ok(EpochPartitionAssignmentsPage {
        epoch_height: epoch_snapshot.epoch_height,
        epoch_block_height: epoch_snapshot.epoch_block.height,
        items,
        next_cursor,
    })
}

#[utoipa::path(
    get,
    path = "/v1/epochs/current/partition-assignments",
    params(EpochAssignmentsQuery),
    operation_id = "getCurrentEpochPartitionAssignments",
    summary = "Current partition assignments",
    description = "One page of partition assignments in the current epoch.",
    responses(
        (status = 200, description = "One page of assignments.", body = EpochPartitionAssignmentsPage),
        (status = 400, description = "Problem (`INVALID_QUERY_PARAMETER`, `UNKNOWN_FIELD`, `CURSOR_INVALID`, `CURSOR_EXPIRED`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 415, description = "Problem (`UNSUPPORTED_MEDIA_TYPE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 500, description = "Problem (`INTERNAL`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 503, description = "Problem (`UNAVAILABLE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json", headers(("Retry-After" = String, description = "Seconds to wait before the next try.")))
    )
)]
pub async fn get_current_partition_assignments(
    app_state: Data<ApiState>,
    query: Query<EpochAssignmentsQuery>,
) -> Result<Json<EpochPartitionAssignmentsPage>, ApiError> {
    let epoch_snapshot = get_canonical_epoch_snapshot(&app_state);
    let query = query.into_inner();
    let page = app_state
        .blocking_pools
        .database
        .run(move || build_epoch_partition_assignments_page(&epoch_snapshot, &query))
        .await??;
    Ok(Json(page))
}

#[derive(Serialize, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::ToSchema)]
pub struct EpochLedgerEntry {
    #[schema(value_type = irys_types::openapi::LedgerId)]
    ledger_id: u32,
    #[schema(value_type = Option<irys_types::openapi::DecimalString>)]
    #[serde(with = "option_u64_stringify", skip_serializing_if = "Option::is_none")]
    epoch_length: Option<u64>,
    num_slots: u32,
    num_partitions_per_slot: u32,
}

#[derive(Serialize, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::ToSchema)]
pub struct EpochLatestResponse {
    #[schema(value_type = irys_types::openapi::DecimalString)]
    #[serde(with = "string_u64")]
    current_epoch: u64,
    #[schema(value_type = irys_types::openapi::DecimalString)]
    #[serde(with = "string_u64")]
    epoch_block_height: u64,
    #[schema(value_type = irys_types::openapi::DecimalString)]
    #[serde(with = "string_u64")]
    num_blocks_in_epoch: u64,
    total_active_partitions: u32,
    unassigned_partitions: u32,
    ledgers: Vec<EpochLedgerEntry>,
}

fn build_epoch_latest_response(
    ledgers: &irys_database::Ledgers,
    current_epoch: u64,
    epoch_block_height: u64,
    total_active_partitions: usize,
    unassigned_partitions: usize,
) -> EpochLatestResponse {
    EpochLatestResponse {
        current_epoch,
        epoch_block_height,
        num_blocks_in_epoch: ledgers.num_blocks_in_epoch(),
        total_active_partitions: saturating_u32(total_active_partitions),
        unassigned_partitions: saturating_u32(unassigned_partitions),
        ledgers: ledgers
            .ledger_meta()
            .into_iter()
            .map(|meta| EpochLedgerEntry {
                ledger_id: meta.ledger_id,
                epoch_length: meta.epoch_length,
                num_slots: saturating_u32(meta.num_slots),
                num_partitions_per_slot: saturating_u32(meta.num_partitions_per_slot),
            })
            .collect(),
    }
}

#[utoipa::path(
    get,
    path = "/v1/epochs/latest",
    operation_id = "getEpochLatest",
    summary = "Latest epoch",
    description = "Summary of the latest epoch.",
    responses(
        (status = 200, description = "Latest epoch.", body = EpochLatestResponse),
        (status = 415, description = "Problem (`UNSUPPORTED_MEDIA_TYPE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 500, description = "Problem (`INTERNAL`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json")
    )
)]
pub async fn get_epoch_latest(
    app_state: Data<ApiState>,
) -> Result<Json<EpochLatestResponse>, ApiError> {
    let epoch_snapshot = get_canonical_epoch_snapshot(&app_state);
    Ok(Json(build_epoch_latest_response(
        &epoch_snapshot.ledgers,
        epoch_snapshot.epoch_height,
        epoch_snapshot.epoch_block.height,
        epoch_snapshot.all_active_partitions.len(),
        epoch_snapshot.unassigned_partitions.len(),
    )))
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::ToSchema)]
pub struct PartitionReplica {
    partition_hash: H256,
    miner_address: IrysAddress,
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::ToSchema)]
pub struct LedgerSlotDetailResponse {
    slot_index: u32,
    is_expired: bool,
    #[schema(value_type = irys_types::openapi::DecimalString)]
    #[serde(with = "string_u64")]
    last_height: u64,
    partitions: Vec<PartitionReplica>,
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::ToSchema)]
pub struct EpochLedgerSummaryResponse {
    #[schema(value_type = irys_types::openapi::LedgerId)]
    ledger_id: u32,
    #[schema(value_type = Option<irys_types::openapi::DecimalString>)]
    #[serde(with = "option_u64_stringify", skip_serializing_if = "Option::is_none")]
    epoch_length: Option<u64>,
    #[schema(value_type = irys_types::openapi::DecimalString)]
    #[serde(with = "string_u64")]
    num_blocks_in_epoch: u64,
    num_partitions_per_slot: u32,
    num_slots: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    capacity_head: Option<u32>,
    #[schema(value_type = irys_types::openapi::DecimalString)]
    #[serde(with = "string_u64")]
    chain_height: u64,
    #[schema(value_type = irys_types::openapi::DecimalString)]
    #[serde(with = "string_u64")]
    total_chunks: u64,
    write_head: u32,
    expiry_frontier: u32,
}

/// `capacity_head`/`num_slots`/`expiry_frontier` are epoch-granular (slots
/// only allocate/expire at epoch boundaries) and come from the epoch
/// snapshot's `Ledgers`. `chain_height`/`total_chunks`/`write_head` must
/// advance every block, so the caller derives them from the canonical chain
/// **tip**'s block header (`chain_height` = tip height, `total_chunks` =
/// `tip.ledger_total_chunks(ledger)`), not the epoch snapshot — sourcing
/// them from the snapshot would make them stale for up to
/// `num_blocks_in_epoch` blocks. `write_head` is floor(`total_chunks` /
/// `num_chunks_in_partition`); not clamped to `capacity_head`: under capacity
/// pressure it can reach or exceed it, and that condition is itself the
/// reallocation signal — clamping would hide it.
fn build_epoch_ledger_summary_response(
    ledgers: &irys_database::Ledgers,
    ledger: DataLedger,
    chain_height: u64,
    tip_total_chunks: u64,
    num_chunks_in_partition: u64,
) -> Result<EpochLedgerSummaryResponse, ApiError> {
    let meta = ledgers.ledger_meta_for(ledger).ok_or(ApiError::ErrNoId {
        id: ledger.to_string(),
        err: "ledger is not currently active".to_owned(),
    })?;

    Ok(EpochLedgerSummaryResponse {
        ledger_id: meta.ledger_id,
        epoch_length: meta.epoch_length,
        num_blocks_in_epoch: ledgers.num_blocks_in_epoch(),
        num_partitions_per_slot: saturating_u32(meta.num_partitions_per_slot),
        num_slots: saturating_u32(meta.num_slots),
        capacity_head: meta.num_slots.checked_sub(1).map(saturating_u32),
        chain_height,
        total_chunks: tip_total_chunks,
        write_head: saturating_u32(tip_total_chunks / num_chunks_in_partition),
        expiry_frontier: saturating_u32(ledgers.expiry_frontier_for(ledger)),
    })
}

#[utoipa::path(
    get,
    path = "/v1/epochs/latest/ledgers/{ledgerId}",
    params(LedgerIdPath),
    operation_id = "getEpochLedgerSummary",
    summary = "Epoch ledger summary",
    description = "One ledger inside the latest epoch.",
    responses(
        (status = 200, description = "Ledger summary.", body = EpochLedgerSummaryResponse),
        (status = 400, description = "Problem (`INVALID_PATH_PARAMETER`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 404, description = "Problem (`NOT_FOUND`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 415, description = "Problem (`UNSUPPORTED_MEDIA_TYPE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 500, description = "Problem (`INTERNAL`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json")
    )
)]
pub async fn get_epoch_ledger_summary(
    app_state: Data<ApiState>,
    path: Path<LedgerIdPath>,
) -> Result<Json<EpochLedgerSummaryResponse>, ApiError> {
    let ledger = parse_ledger_id(path.ledger_id)?;

    // One lock: the epoch snapshot and the canonical tip header must come
    // from the same consistent block_tree view. chain_height and
    // total_chunks are read from the same tip header as write_head.
    let (epoch_snapshot, chain_height, tip_total_chunks) = {
        let block_tree = app_state.block_tree.read();
        let epoch_snapshot = block_tree.canonical_epoch_snapshot();
        let tip = block_tree.get_latest_canonical_entry();
        let header = tip.header();
        let chain_height = header.height;
        let tip_total_chunks = header.ledger_total_chunks(ledger);
        (epoch_snapshot, chain_height, tip_total_chunks)
    };

    let response = build_epoch_ledger_summary_response(
        &epoch_snapshot.ledgers,
        ledger,
        chain_height,
        tip_total_chunks,
        epoch_snapshot.partition_chunks(),
    )?;
    Ok(Json(response))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::IntoParams)]
pub struct LedgerSlotPath {
    #[param(value_type = irys_types::openapi::LedgerId)]
    ledger_id: u32,
    slot_index: u32,
}

/// The only route that resolves `partitions[].minerAddress` — the
/// partition-assignment join — and it does so for exactly one slot.
fn build_ledger_slot_response(
    ledgers: &irys_database::Ledgers,
    partition_assignments: &irys_domain::PartitionAssignments,
    ledger: DataLedger,
    slot_index: u32,
) -> Result<LedgerSlotDetailResponse, ApiError> {
    if ledgers.ledger_meta_for(ledger).is_none() {
        return Err(ApiError::ErrNoId {
            id: ledger.to_string(),
            err: "ledger is not currently active".to_owned(),
        });
    }

    let slots = ledgers.get_slots(ledger);
    let slot = usize::try_from(slot_index)
        .ok()
        .and_then(|index| slots.get(index))
        .ok_or_else(|| ApiError::ErrNoId {
            id: slot_index.to_string(),
            err: format!("the ledger has {} slots", slots.len()),
        })?;
    let partitions = slot
        .partitions
        .iter()
        .filter_map(|hash| {
            partition_assignments
                .get_assignment(*hash)
                .map(|a| PartitionReplica {
                    partition_hash: *hash,
                    miner_address: a.miner_address,
                })
        })
        .collect();

    Ok(LedgerSlotDetailResponse {
        slot_index,
        is_expired: slot.is_expired,
        last_height: slot.last_height,
        partitions,
    })
}

#[utoipa::path(
    get,
    path = "/v1/epochs/latest/ledgers/{ledgerId}/slots/{slotIndex}",
    params(LedgerSlotPath),
    operation_id = "getLedgerSlot",
    summary = "Ledger slot",
    description = "One slot of a ledger in the latest epoch.",
    responses(
        (status = 200, description = "Slot detail.", body = LedgerSlotDetailResponse),
        (status = 400, description = "Problem (`INVALID_PATH_PARAMETER`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 404, description = "Problem (`NOT_FOUND`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 415, description = "Problem (`UNSUPPORTED_MEDIA_TYPE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 500, description = "Problem (`INTERNAL`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 503, description = "Problem (`UNAVAILABLE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json", headers(("Retry-After" = String, description = "Seconds to wait before the next try.")))
    )
)]
pub async fn get_ledger_slot(
    app_state: Data<ApiState>,
    path: Path<LedgerSlotPath>,
) -> Result<Json<LedgerSlotDetailResponse>, ApiError> {
    let ledger = parse_ledger_id(path.ledger_id)?;
    let epoch_snapshot = get_canonical_epoch_snapshot(&app_state);
    let slot_index = path.slot_index;
    let response = app_state
        .blocking_pools
        .database
        .run(move || {
            build_ledger_slot_response(
                &epoch_snapshot.ledgers,
                &epoch_snapshot.partition_assignments,
                ledger,
                slot_index,
            )
        })
        .await??;
    Ok(Json(response))
}

// === Ledger offset → transaction attribution ===

/// Internal attribution result shared by the current and legacy endpoints.
///
/// Attributes a canonical ledger chunk offset to the data transaction that
/// owns it, using the block index and canonical block headers — chain
/// attribution, not local storage availability.
///
/// `blockEndOffset` and `txEndOffset` are exclusive upper bounds. All u64
/// fields serialize as JSON strings (matching the rest of the API); the u32
/// `txIndex` stays a JSON number.
#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct LedgerOffsetTxResponse {
    pub ledger_id: u32,
    pub ledger: DataLedger,
    #[serde(with = "string_u64")]
    pub ledger_offset: u64,
    #[serde(with = "string_u64")]
    pub slot_index: u64,
    #[serde(with = "string_u64")]
    pub slot_offset: u64,
    #[serde(with = "string_u64")]
    pub block_height: u64,
    pub block_hash: H256,
    /// First chunk offset the block appended to the ledger (inclusive)
    #[serde(with = "string_u64")]
    pub block_start_offset: u64,
    /// One past the last chunk offset the block appended (exclusive)
    #[serde(with = "string_u64")]
    pub block_end_offset: u64,
    pub tx_id: H256,
    pub data_root: H256,
    /// Position of the tx within the block's tx list for this ledger
    /// (a list index, not a chunk offset)
    pub tx_index: u32,
    #[serde(with = "string_u64")]
    pub tx_start_offset: u64,
    /// One past the tx's last chunk offset (exclusive)
    #[serde(with = "string_u64")]
    pub tx_end_offset: u64,
    #[serde(with = "string_u64")]
    pub chunks_in_tx: u64,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::ToSchema)]
pub struct HttpLedgerOffsetTxResponse {
    #[schema(value_type = irys_types::openapi::LedgerId)]
    pub ledger_id: u32,
    #[schema(value_type = irys_types::openapi::DecimalString)]
    #[serde(with = "string_u64")]
    pub ledger_offset: u64,
    pub slot_index: u32,
    #[schema(value_type = irys_types::openapi::DecimalString)]
    #[serde(with = "string_u64")]
    pub slot_offset: u64,
    #[schema(value_type = irys_types::openapi::DecimalString)]
    #[serde(with = "string_u64")]
    pub block_height: u64,
    pub block_hash: H256,
    #[schema(value_type = irys_types::openapi::DecimalString)]
    #[serde(with = "string_u64")]
    pub block_start_offset: u64,
    #[schema(value_type = irys_types::openapi::DecimalString)]
    #[serde(with = "string_u64")]
    pub block_end_offset: u64,
    pub tx_id: H256,
    pub data_root: H256,
    pub tx_index: u32,
    #[schema(value_type = irys_types::openapi::DecimalString)]
    #[serde(with = "string_u64")]
    pub tx_start_offset: u64,
    #[schema(value_type = irys_types::openapi::DecimalString)]
    #[serde(with = "string_u64")]
    pub tx_end_offset: u64,
    #[schema(value_type = irys_types::openapi::DecimalString)]
    #[serde(with = "string_u64")]
    pub chunks_in_tx: u64,
}

impl From<LedgerOffsetTxResponse> for HttpLedgerOffsetTxResponse {
    fn from(response: LedgerOffsetTxResponse) -> Self {
        Self {
            ledger_id: response.ledger_id,
            ledger_offset: response.ledger_offset,
            slot_index: saturating_u32(response.slot_index),
            slot_offset: response.slot_offset,
            block_height: response.block_height,
            block_hash: response.block_hash,
            block_start_offset: response.block_start_offset,
            block_end_offset: response.block_end_offset,
            tx_id: response.tx_id,
            data_root: response.data_root,
            tx_index: response.tx_index,
            tx_start_offset: response.tx_start_offset,
            tx_end_offset: response.tx_end_offset,
            chunks_in_tx: response.chunks_in_tx,
        }
    }
}

/// One unique tx whose `[txStartOffset, txEndOffset)` overlaps a `/txs`
/// window. Same fields as [`LedgerOffsetTxResponse`] minus the dummy query
/// offset (`ledgerOffset` / `slotOffset`).
#[derive(Serialize, Deserialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::ToSchema)]
#[schema(
    description = "One transaction whose chunks overlap the range. `txEndOffset` is exclusive."
)]
pub struct LedgerTxRangeItem {
    #[schema(value_type = irys_types::openapi::LedgerId)]
    pub ledger_id: u32,
    pub slot_index: u32,
    #[schema(value_type = irys_types::openapi::DecimalString)]
    #[serde(with = "string_u64")]
    pub block_height: u64,
    pub block_hash: H256,
    #[schema(value_type = irys_types::openapi::DecimalString)]
    #[serde(with = "string_u64")]
    pub block_start_offset: u64,
    #[schema(value_type = irys_types::openapi::DecimalString)]
    #[serde(with = "string_u64")]
    pub block_end_offset: u64,
    pub tx_id: H256,
    pub data_root: H256,
    pub tx_index: u32,
    #[schema(value_type = irys_types::openapi::DecimalString)]
    #[serde(with = "string_u64")]
    pub tx_start_offset: u64,
    #[schema(value_type = irys_types::openapi::DecimalString)]
    #[serde(with = "string_u64")]
    pub tx_end_offset: u64,
    #[schema(value_type = irys_types::openapi::DecimalString)]
    #[serde(with = "string_u64")]
    pub chunks_in_tx: u64,
}

#[derive(Serialize, Deserialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::ToSchema)]
pub struct LedgerOffsetTxsResponse {
    pub items: Vec<LedgerTxRangeItem>,
    #[schema(value_type = irys_types::openapi::DecimalString)]
    /// The range as absolute ledger offsets, also on the slot route.
    #[serde(with = "string_u64")]
    pub from: u64,
    #[schema(value_type = irys_types::openapi::DecimalString)]
    #[serde(with = "string_u64")]
    pub to: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

const DEFAULT_LEDGER_TX_PAGE_LIMIT: u64 = 100;
const MAX_LEDGER_TX_PAGE_LIMIT: u64 = 1_000;
const MAX_LEDGER_TX_SCAN_OFFSETS: u64 = 10_000;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::IntoParams)]
pub struct LedgerOffsetPath {
    #[param(value_type = irys_types::openapi::LedgerId)]
    ledger_id: u32,
    #[param(value_type = irys_types::openapi::DecimalString)]
    offset: u64,
}

#[utoipa::path(
    get,
    path = "/v1/ledgers/{ledgerId}/offsets/{offset}/tx",
    params(LedgerOffsetPath),
    operation_id = "getTxByLedgerOffset",
    summary = "Transaction at a ledger offset",
    description = "The transaction that owns one ledger chunk offset.",
    responses(
        (status = 200, description = "The transaction at that offset.", body = HttpLedgerOffsetTxResponse),
        (status = 400, description = "Problem (`INVALID_PATH_PARAMETER`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 404, description = "Problem (`NOT_FOUND`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 415, description = "Problem (`UNSUPPORTED_MEDIA_TYPE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 500, description = "Problem (`INTERNAL`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 503, description = "Problem (`UNAVAILABLE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json", headers(("Retry-After" = String, description = "Seconds to wait before the next try.")))
    )
)]
pub async fn get_tx_by_ledger_offset(
    state: Data<ApiState>,
    path: Path<LedgerOffsetPath>,
) -> Result<Json<HttpLedgerOffsetTxResponse>, ApiError> {
    let ledger = parse_ledger_id(path.ledger_id)?;
    let geometry = get_canonical_epoch_snapshot(&state).geometry();
    let offset = path.offset;
    let read_state = state.clone();
    let response = state
        .blocking_pools
        .database
        .run(move || resolve_tx_by_ledger_offset(&read_state, geometry, ledger, offset))
        .await??;
    Ok(Json(response.into()))
}

pub async fn get_legacy_tx_by_ledger_offset(
    state: Data<ApiState>,
    path: Path<LedgerOffsetPath>,
) -> Result<Json<LedgerOffsetTxResponse>, ApiError> {
    let ledger = parse_ledger_id(path.ledger_id)?;
    let geometry = get_canonical_epoch_snapshot(&state).geometry();
    let offset = path.offset;
    let read_state = state.clone();
    state
        .blocking_pools
        .database
        .run(move || resolve_tx_by_ledger_offset(&read_state, geometry, ledger, offset))
        .await?
        .map(Json)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::IntoParams)]
pub struct SlotOffsetPath {
    #[param(value_type = irys_types::openapi::LedgerId)]
    ledger_id: u32,
    slot_index: u32,
    #[param(value_type = irys_types::openapi::DecimalString)]
    offset: u64,
}

#[utoipa::path(
    get,
    path = "/v1/ledgers/{ledgerId}/slots/{slotIndex}/offsets/{offset}/tx",
    params(SlotOffsetPath),
    operation_id = "getTxBySlotOffset",
    summary = "Transaction at a slot offset",
    description = "The transaction that owns one slot chunk offset.",
    responses(
        (status = 200, description = "The transaction at that offset.", body = HttpLedgerOffsetTxResponse),
        (status = 400, description = "Problem (`INVALID_PATH_PARAMETER`, `RANGE_INVALID`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 404, description = "Problem (`NOT_FOUND`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 415, description = "Problem (`UNSUPPORTED_MEDIA_TYPE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 500, description = "Problem (`INTERNAL`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 503, description = "Problem (`UNAVAILABLE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json", headers(("Retry-After" = String, description = "Seconds to wait before the next try.")))
    )
)]
pub async fn get_tx_by_slot_offset(
    state: Data<ApiState>,
    path: Path<SlotOffsetPath>,
) -> Result<Json<HttpLedgerOffsetTxResponse>, ApiError> {
    let ledger = parse_ledger_id(path.ledger_id)?;
    let geometry = get_canonical_epoch_snapshot(&state).geometry();
    let ledger_offset = slot_to_ledger_offset(
        path.slot_index.into(),
        path.offset,
        geometry.partition_chunks,
    )
    .map_err(|err| ApiError::RangeInvalid { err })?;
    let read_state = state.clone();
    state
        .blocking_pools
        .database
        .run(move || resolve_tx_by_ledger_offset(&read_state, geometry, ledger, ledger_offset))
        .await?
        .map_err(|err| match err {
            // Restate not-found errors in the client's slot coordinates — the
            // absolute offset in the inner message never appeared in the
            // request, so on its own it can't be correlated with it.
            ApiError::ErrNoId { id, err } => ApiError::ErrNoId {
                id,
                err: format!(
                    "{err} (requested slot {}, slot offset {})",
                    path.slot_index, path.offset
                ),
            },
            other => other,
        })
        .map(|response| Json(HttpLedgerOffsetTxResponse::from(response)))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::IntoParams)]
pub struct LedgerIdPath {
    #[param(value_type = irys_types::openapi::LedgerId)]
    ledger_id: u32,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::IntoParams)]
pub struct LedgerSlotIndexPath {
    #[param(value_type = irys_types::openapi::LedgerId)]
    ledger_id: u32,
    slot_index: u32,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[derive(utoipa::IntoParams)]
pub struct LedgerTxRangeQuery {
    #[param(value_type = irys_types::openapi::DecimalString)]
    from: u64,
    #[param(value_type = irys_types::openapi::DecimalString)]
    to: u64,
    // A page size stays under 2^31, so the document uses int32.
    #[param(value_type = Option<u32>)]
    limit: Option<u64>,
    cursor: Option<String>,
}

#[utoipa::path(
    get,
    path = "/v1/ledgers/{ledgerId}/txs",
    params(LedgerIdPath, LedgerTxRangeQuery),
    operation_id = "getTxsByLedgerOffsetRange",
    summary = "Transactions in a ledger range",
    description = "One page of transactions whose chunks overlap a ledger offset range.",
    responses(
        (status = 200, description = "One page of transactions.", body = LedgerOffsetTxsResponse),
        (status = 400, description = "Problem (`INVALID_PATH_PARAMETER`, `INVALID_QUERY_PARAMETER`, `UNKNOWN_FIELD`, `CURSOR_INVALID`, `RANGE_INVALID`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 404, description = "Problem (`NOT_FOUND`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 415, description = "Problem (`UNSUPPORTED_MEDIA_TYPE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 500, description = "Problem (`INTERNAL`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 503, description = "Problem (`UNAVAILABLE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json", headers(("Retry-After" = String, description = "Seconds to wait before the next try.")))
    )
)]
pub async fn get_txs_by_ledger_offset_range(
    state: Data<ApiState>,
    path: Path<LedgerIdPath>,
    query: Query<LedgerTxRangeQuery>,
) -> Result<Json<LedgerOffsetTxsResponse>, ApiError> {
    let ledger = parse_ledger_id(path.ledger_id)?;
    let geometry = get_canonical_epoch_snapshot(&state).geometry();
    let query = query.into_inner();
    let read_state = state.clone();
    state
        .blocking_pools
        .database
        .run(move || {
            build_ledger_txs_page(
                &read_state,
                geometry,
                ledger,
                None,
                OffsetRoute::LedgerTransactions,
                &query,
            )
        })
        .await?
        .map(Json)
}

#[utoipa::path(
    get,
    path = "/v1/ledgers/{ledgerId}/slots/{slotIndex}/txs",
    params(LedgerSlotIndexPath, LedgerTxRangeQuery),
    operation_id = "getTxsBySlotOffsetRange",
    summary = "Transactions in a slot range",
    description = "One page of transactions whose chunks overlap a slot offset range.",
    responses(
        (status = 200, description = "One page of transactions.", body = LedgerOffsetTxsResponse),
        (status = 400, description = "Problem (`INVALID_PATH_PARAMETER`, `INVALID_QUERY_PARAMETER`, `UNKNOWN_FIELD`, `CURSOR_INVALID`, `RANGE_INVALID`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 404, description = "Problem (`NOT_FOUND`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 415, description = "Problem (`UNSUPPORTED_MEDIA_TYPE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 500, description = "Problem (`INTERNAL`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 503, description = "Problem (`UNAVAILABLE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json", headers(("Retry-After" = String, description = "Seconds to wait before the next try.")))
    )
)]
pub async fn get_txs_by_slot_offset_range(
    state: Data<ApiState>,
    path: Path<LedgerSlotIndexPath>,
    query: Query<LedgerTxRangeQuery>,
) -> Result<Json<LedgerOffsetTxsResponse>, ApiError> {
    let ledger = parse_ledger_id(path.ledger_id)?;
    let geometry = get_canonical_epoch_snapshot(&state).geometry();
    let (from, to) = slot_range_to_ledger_range(
        path.slot_index.into(),
        query.from,
        query.to,
        geometry.partition_chunks,
    )
    .map_err(|err| ApiError::RangeInvalid { err })?;
    let resolved_query = LedgerTxRangeQuery {
        from,
        to,
        limit: query.limit,
        cursor: query.cursor.clone(),
    };
    let slot_index = path.slot_index;
    let read_state = state.clone();
    state
        .blocking_pools
        .database
        .run(move || {
            build_ledger_txs_page(
                &read_state,
                geometry,
                ledger,
                Some(slot_index),
                OffsetRoute::LedgerSlotTransactions,
                &resolved_query,
            )
        })
        .await?
        .map_err(|err| match err {
            ApiError::ErrNoId { id, err } => ApiError::ErrNoId {
                id,
                err: format!(
                    "{err} (requested slot {}, slot offsets [{}, {}))",
                    path.slot_index, query.from, query.to
                ),
            },
            other => other,
        })
        .map(Json)
}

fn build_ledger_txs_page(
    state: &ApiState,
    geometry: PartitionGeometry,
    ledger: DataLedger,
    slot_index: Option<u32>,
    route: OffsetRoute,
    query: &LedgerTxRangeQuery,
) -> Result<LedgerOffsetTxsResponse, ApiError> {
    if query.to < query.from {
        return Err(ApiError::RangeInvalid {
            err: format!(
                "query parameter `to` ({}) must be at least `from` ({})",
                query.to, query.from
            ),
        });
    }
    let page_start = match query.cursor.as_deref() {
        Some(cursor) => match decode_cursor::<PageCursor>(cursor)?.require_current_version()? {
            PageCursor::Offset {
                route: cursor_route,
                ledger_id,
                slot_index: cursor_slot,
                range_start,
                range_end,
                next_offset,
                partition_hash: None,
                chunk_type: None,
                ..
            } if cursor_route == route
                && ledger_id == Some(ledger.get_id())
                && cursor_slot == slot_index
                && range_start == query.from
                && range_end == query.to =>
            {
                next_offset
            }
            _ => {
                return Err(ApiError::CursorInvalid {
                    err: "cursor does not match this route and range".to_owned(),
                });
            }
        },
        None => query.from,
    };
    if page_start < query.from || page_start > query.to {
        return Err(ApiError::CursorInvalid {
            err: "cursor offset is outside the requested range".to_owned(),
        });
    }
    let limit = query
        .limit
        .unwrap_or(DEFAULT_LEDGER_TX_PAGE_LIMIT)
        .clamp(1, MAX_LEDGER_TX_PAGE_LIMIT);
    let scan_span = geometry
        .partition_chunks
        .clamp(1, MAX_LEDGER_TX_SCAN_OFFSETS);
    let scan_end = page_start.saturating_add(scan_span).min(query.to);
    let resumed = query.cursor.is_some();
    let scan = resolve_txs_by_ledger_range(state, geometry, ledger, page_start, scan_end, resumed)?;
    let limit = usize::try_from(limit).map_err(|error| ApiError::Internal {
        err: format!("ledger transaction page limit does not fit usize: {error}"),
    })?;
    let (items, next_offset) =
        cut_ledger_txs_page(scan, resumed.then_some(page_start), scan_end, limit);
    let next_cursor = next_offset
        .filter(|next| *next < query.to)
        .map(|next_offset| {
            encode_cursor(&PageCursor::Offset {
                version: PAGE_CURSOR_VERSION,
                route,
                ledger_id: Some(ledger.get_id()),
                partition_hash: None,
                slot_index,
                range_start: query.from,
                range_end: query.to,
                next_offset,
                chunk_type: None,
            })
        })
        .transpose()?;
    Ok(LedgerOffsetTxsResponse {
        items,
        from: query.from,
        to: query.to,
        next_cursor,
    })
}

/// Items of one page and the offset the next page starts at, if the scan did
/// not reach the end of the ledger.
///
/// A scan span can end inside a transaction. That transaction is on the page
/// where the span first meets it, so a page resumed at `resumed_at` drops
/// transactions that start before it.
fn cut_ledger_txs_page(
    scan: LedgerRangeScan,
    resumed_at: Option<u64>,
    scan_end: u64,
    limit: usize,
) -> (Vec<LedgerTxRangeItem>, Option<u64>) {
    let mut items = scan.txs;
    if let Some(page_start) = resumed_at {
        items.retain(|item| item.tx_start_offset >= page_start);
    }
    let next_offset = if items.len() > limit {
        items.truncate(limit);
        items.last().map(|item| item.tx_end_offset)
    } else {
        (scan.scanned_end == scan_end).then_some(scan_end)
    };
    (items, next_offset)
}

fn internal(msg: impl Into<String>) -> ApiError {
    ApiError::Internal { err: msg.into() }
}

fn not_found(msg: String) -> ApiError {
    ApiError::ErrNoId {
        id: "ledger offset".to_owned(),
        err: msg,
    }
}

/// Converts a slot-relative offset into an absolute ledger offset. Every data
/// ledger's slots span `num_chunks_in_partition` chunks — the partitions
/// within a slot are replicas, so the replication factor does not change the
/// slot's data range.
fn slot_to_ledger_offset(
    slot_index: u64,
    slot_offset: u64,
    num_chunks_in_partition: u64,
) -> Result<u64, String> {
    if slot_offset >= num_chunks_in_partition {
        return Err(format!(
            "Slot offset {slot_offset} must be less than the number of chunks in a partition ({num_chunks_in_partition})"
        ));
    }
    slot_index
        .checked_mul(num_chunks_in_partition)
        .and_then(|base| base.checked_add(slot_offset))
        .ok_or_else(|| format!("Slot index {slot_index} exceeds the ledger offset space"))
}

/// Slot-relative `[from, to)` with exclusive `to` allowed at the partition
/// size (end of the slot). Absolute `[from, to)` is then bounded by that
/// single slot.
fn slot_range_to_ledger_range(
    slot_index: u64,
    from: u64,
    to: u64,
    num_chunks_in_partition: u64,
) -> Result<(u64, u64), String> {
    if to < from {
        return Err(format!(
            "Query parameter `to` ({to}) must be >= `from` ({from})"
        ));
    }
    if from > num_chunks_in_partition || to > num_chunks_in_partition {
        return Err(format!(
            "Slot offsets must be in [0, {num_chunks_in_partition}] with `to` exclusive"
        ));
    }
    let base = slot_index
        .checked_mul(num_chunks_in_partition)
        .ok_or_else(|| format!("Slot index {slot_index} exceeds the ledger offset space"))?;
    let from_abs = base
        .checked_add(from)
        .ok_or_else(|| format!("Slot index {slot_index} exceeds the ledger offset space"))?;
    let to_abs = base
        .checked_add(to)
        .ok_or_else(|| format!("Slot index {slot_index} exceeds the ledger offset space"))?;
    Ok((from_abs, to_abs))
}

fn validate_ledger_tx_range(from: u64, to: u64, max_window: u64) -> Result<(), String> {
    if to < from {
        return Err(format!(
            "Query parameter `to` ({to}) must be >= `from` ({from})"
        ));
    }
    let span = to - from;
    if span > max_window {
        return Err(format!(
            "Range [{from}, {to}) spans {span} chunks; the maximum window is {max_window} chunks (one partition)"
        ));
    }
    Ok(())
}

/// Resolves a canonical ledger chunk offset to the data transaction that owns
/// it. Works for any [`DataLedger`], including the Cascade term ledgers
/// (OneYear/ThirtyDay): before activation (or before any data lands) the
/// lookup reports the offset as unallocated, which maps to 404.
///
/// Every read — the bounds binary search, the block header, and the tx-header
/// walk — happens inside one MDBX view transaction, i.e. one consistent
/// snapshot: a concurrent deep-reorg truncation of the block index can't mix
/// states mid-request, and the walk costs one transaction instead of one per
/// tx. (Indexed blocks are migrated, and migration persists the block header
/// and its tx headers atomically with the index entry, so the header/tx
/// lookups below can't miss for in-snapshot index entries.)
fn resolve_tx_by_ledger_offset(
    state: &ApiState,
    geometry: PartitionGeometry,
    ledger: DataLedger,
    ledger_offset: u64,
) -> Result<LedgerOffsetTxResponse, ApiError> {
    let consensus = &state.config.consensus;
    let chunk_size = consensus.chunk_size;
    let num_chunks_in_partition = geometry.partition_chunks;

    state
        .db
        .view_eyre(|tx| {
            let bounds = match BlockIndex::block_bounds_in_tx(
                tx,
                ledger,
                LedgerChunkOffset::from(ledger_offset),
            ) {
                Ok(bounds) => bounds,
                Err(e) => return Ok(Err(bounds_error_to_api(ledger, ledger_offset, e))),
            };

            let Some(block) = block_header_by_hash(tx, &bounds.block_hash, false)? else {
                return Ok(Err(internal(format!(
                    "Block {} at height {} is in the block index but its header was not found",
                    bounds.block_hash, bounds.height
                ))));
            };

            let ledger_entry = match validate_block_against_index(&bounds, &block) {
                Ok(entry) => entry,
                Err(msg) => return Ok(Err(internal(msg))),
            };

            let attribution = match attribute_tx_at_offset(
                bounds.height,
                (bounds.start_chunk_offset, bounds.end_chunk_offset),
                &ledger_entry.tx_ids.0,
                chunk_size,
                ledger_offset,
                |tx_id| database::tx_header_by_txid(tx, tx_id),
            ) {
                Ok(attribution) => attribution,
                Err(e) => return Ok(Err(internal(e.to_string()))),
            };

            let tx_index = match u32::try_from(attribution.tx_index) {
                Ok(tx_index) => tx_index,
                Err(_) => {
                    return Ok(Err(internal(format!(
                        "tx index {} exceeds u32",
                        attribution.tx_index
                    ))));
                }
            };

            Ok(Ok(LedgerOffsetTxResponse {
                ledger_id: ledger.get_id(),
                ledger,
                ledger_offset,
                slot_index: ledger_offset / num_chunks_in_partition,
                slot_offset: ledger_offset % num_chunks_in_partition,
                block_height: bounds.height,
                block_hash: bounds.block_hash,
                block_start_offset: bounds.start_chunk_offset,
                block_end_offset: bounds.end_chunk_offset,
                tx_id: attribution.header.id,
                data_root: attribution.header.data_root.0,
                tx_index,
                tx_start_offset: attribution.tx_start_offset,
                tx_end_offset: attribution.tx_end_offset,
                chunks_in_tx: attribution.chunks_in_tx,
            }))
        })
        .map_err(|e| internal(format!("Database read failed: {e}")))?
}

/// Lists unique txs whose `[txStart, txEnd)` overlaps `[from, to)`. Starts at
/// `block_bounds_in_tx(from)` and walks subsequent index blocks until `to`.
///
/// `from` beyond the frontier is 404 (same as the point lookup), or no rows
/// when `resumed`: a page before this one answered for the range. `to` past
/// the frontier is clamped. Empty `[from, from)` is 200 with no rows.
fn resolve_txs_by_ledger_range(
    state: &ApiState,
    geometry: PartitionGeometry,
    ledger: DataLedger,
    from: u64,
    to: u64,
    resumed: bool,
) -> Result<LedgerRangeScan, ApiError> {
    let consensus = &state.config.consensus;
    let chunk_size = consensus.chunk_size;
    let num_chunks_in_partition = geometry.partition_chunks;

    validate_ledger_tx_range(from, to, num_chunks_in_partition)
        .map_err(|err| ApiError::RangeInvalid { err })?;

    if from == to {
        return Ok(LedgerRangeScan {
            txs: vec![],
            scanned_end: from,
        });
    }

    state
        .db
        .view_eyre(|tx| {
            let mut txs = Vec::new();
            let mut cursor = from;
            while cursor < to {
                let bounds = match BlockIndex::block_bounds_in_tx(
                    tx,
                    ledger,
                    LedgerChunkOffset::from(cursor),
                ) {
                    Ok(bounds) => bounds,
                    Err(e) => {
                        let first_lookup = cursor == from && !resumed;
                        match &e {
                            BlockBoundsError::OffsetBeyondFrontier { .. } if !first_lookup => {
                                break;
                            }
                            _ => return Ok(Err(bounds_error_to_api(ledger, from, e))),
                        }
                    }
                };

                let Some(block) = block_header_by_hash(tx, &bounds.block_hash, false)? else {
                    return Ok(Err(internal(format!(
                        "Block {} at height {} is in the block index but its header was not found",
                        bounds.block_hash, bounds.height
                    ))));
                };

                let ledger_entry = match validate_block_against_index(&bounds, &block) {
                    Ok(entry) => entry,
                    Err(msg) => return Ok(Err(internal(msg))),
                };

                let overlapping = match overlapping_txs_in_block(
                    bounds.height,
                    (bounds.start_chunk_offset, bounds.end_chunk_offset),
                    &ledger_entry.tx_ids.0,
                    chunk_size,
                    (from, to),
                    |tx_id| database::tx_header_by_txid(tx, tx_id),
                ) {
                    Ok(overlapping) => overlapping,
                    Err(e) => return Ok(Err(internal(e.to_string()))),
                };

                for attr in overlapping {
                    match ledger_tx_range_item(ledger, num_chunks_in_partition, &bounds, attr) {
                        Ok(item) => txs.push(item),
                        Err(e) => return Ok(Err(e)),
                    }
                }

                if bounds.end_chunk_offset <= cursor {
                    return Ok(Err(internal(format!(
                        "Block {} at height {} did not advance the {:?} ledger past offset {cursor}",
                        bounds.block_hash, bounds.height, ledger
                    ))));
                }
                cursor = bounds.end_chunk_offset;
            }
            Ok(Ok(LedgerRangeScan {
                txs,
                scanned_end: cursor.min(to),
            }))
        })
        .map_err(|e| internal(format!("Database read failed: {e}")))?
}

struct LedgerRangeScan {
    txs: Vec<LedgerTxRangeItem>,
    scanned_end: u64,
}

fn ledger_tx_range_item(
    ledger: DataLedger,
    num_chunks_in_partition: u64,
    bounds: &BlockBounds,
    attr: TxAttribution,
) -> Result<LedgerTxRangeItem, ApiError> {
    let tx_index = match u32::try_from(attr.tx_index) {
        Ok(tx_index) => tx_index,
        Err(_) => {
            return Err(internal(format!("tx index {} exceeds u32", attr.tx_index)));
        }
    };
    Ok(LedgerTxRangeItem {
        ledger_id: ledger.get_id(),
        slot_index: saturating_u32(attr.tx_start_offset / num_chunks_in_partition),
        block_height: bounds.height,
        block_hash: bounds.block_hash,
        block_start_offset: bounds.start_chunk_offset,
        block_end_offset: bounds.end_chunk_offset,
        tx_id: attr.header.id,
        data_root: attr.header.data_root.0,
        tx_index,
        tx_start_offset: attr.tx_start_offset,
        tx_end_offset: attr.tx_end_offset,
        chunks_in_tx: attr.chunks_in_tx,
    })
}

/// Maps the typed bounds-lookup outcomes onto HTTP semantics: "this offset is
/// not (yet) allocated" variants become 404s, real failures become 500s.
fn bounds_error_to_api(ledger: DataLedger, ledger_offset: u64, err: BlockBoundsError) -> ApiError {
    match err {
        BlockBoundsError::IndexEmpty => not_found("Block index is empty".into()),
        BlockBoundsError::LedgerInactive { .. } => not_found(format!(
            "The {ledger:?} ledger has no indexed data (not active yet?)"
        )),
        BlockBoundsError::OffsetBeyondFrontier { frontier, .. } => not_found(format!(
            "Offset {ledger_offset} is beyond the {ledger:?} ledger frontier ({frontier} chunks)"
        )),
        BlockBoundsError::Internal(e) => internal(format!("Block index lookup failed: {e}")),
    }
}

/// Cross-checks the block header loaded for `bounds.block_hash` against the
/// index-derived bounds. Any divergence is a server-side consistency
/// violation (mapped to 500 by the caller). The header's hash needs no check
/// here — it was looked up by `bounds.block_hash`. The cumulative
/// `total_chunks` comparison is the one with real signal: it distinguishes
/// two forks that share the same tx set at this height but diverge in earlier
/// data content.
fn validate_block_against_index<'a>(
    bounds: &BlockBounds,
    block: &'a IrysBlockHeader,
) -> Result<&'a DataTransactionLedger, String> {
    if block.height != bounds.height {
        return Err(format!(
            "Block {} is indexed at height {} but its header says height {}",
            bounds.block_hash, bounds.height, block.height
        ));
    }
    let ledger_entry = block
        .data_ledgers
        .iter()
        .find(|dl| dl.ledger_id == bounds.ledger)
        .ok_or_else(|| {
            format!(
                "Block index attributes {:?} ledger chunks to block {} at height {} but the block has no such ledger entry",
                bounds.ledger, bounds.block_hash, bounds.height
            )
        })?;
    if ledger_entry.tx_root != bounds.tx_root {
        return Err(format!(
            "tx_root mismatch for {:?} ledger at height {}: block index has {} but block header has {}",
            bounds.ledger, bounds.height, bounds.tx_root, ledger_entry.tx_root
        ));
    }
    if ledger_entry.total_chunks != bounds.end_chunk_offset {
        return Err(format!(
            "total_chunks mismatch for {:?} ledger at height {}: block index says the ledger ends at {} but the block header says {}",
            bounds.ledger, bounds.height, bounds.end_chunk_offset, ledger_entry.total_chunks
        ));
    }
    Ok(ledger_entry)
}

/// A transaction located within a block's appended chunk range.
#[derive(Debug, Clone)]
struct TxAttribution {
    tx_index: usize,
    header: DataTransactionHeader,
    tx_start_offset: u64,
    tx_end_offset: u64,
    chunks_in_tx: u64,
}

#[derive(Debug, thiserror::Error)]
enum AttributionError {
    #[error("Failed to load tx header {tx_id}: {err}")]
    TxLookup { tx_id: H256, err: String },
    #[error("Tx {tx_id} is listed in the block at height {height} but its header is missing")]
    MissingTxHeader { tx_id: H256, height: u64 },
    #[error(
        "Block at height {height} introduced chunk range [{block_start}, {block_end}) but its txs only cover [{block_start}, {cursor}), leaving offset {ledger_offset} unattributed"
    )]
    RangeNotCovered {
        height: u64,
        block_start: u64,
        block_end: u64,
        cursor: u64,
        ledger_offset: u64,
    },
    #[error(
        "Tx {tx_id} in the block at height {height} extends the tx chunk ranges to {tx_end_offset}, past the block's appended range [{block_start}, {block_end})"
    )]
    RangeOvershoot {
        tx_id: H256,
        height: u64,
        block_start: u64,
        block_end: u64,
        tx_end_offset: u64,
    },
}

/// Walks a block's ledger txs in order, assigning each the chunk range
/// `[cursor, cursor + ceil(data_size / chunk_size))` starting from the block's
/// first appended offset — mirroring how `BlockIndex::push_block` accumulates
/// `total_chunks`.
///
/// `visit` is called for each tx; return `false` to stop the walk early.
/// Returns the cursor after the last visited tx (or `block_start` if none).
fn walk_block_txs(
    height: u64,
    (block_start, block_end): (u64, u64),
    tx_ids: &[H256],
    chunk_size: u64,
    mut load_tx_header: impl FnMut(&H256) -> eyre::Result<Option<DataTransactionHeader>>,
    mut visit: impl FnMut(&TxAttribution) -> bool,
) -> Result<u64, AttributionError> {
    let mut cursor = block_start;
    for (tx_index, tx_id) in tx_ids.iter().enumerate() {
        let header = load_tx_header(tx_id)
            .map_err(|e| AttributionError::TxLookup {
                tx_id: *tx_id,
                err: e.to_string(),
            })?
            .ok_or(AttributionError::MissingTxHeader {
                tx_id: *tx_id,
                height,
            })?;
        let chunks_in_tx = header.data_size.div_ceil(chunk_size);
        let tx_end_offset = cursor.saturating_add(chunks_in_tx);
        // Over-coverage is as much a consistency violation as the
        // under-coverage RangeNotCovered below: the block's txs must
        // reproduce exactly the chunk range the index recorded.
        if tx_end_offset > block_end {
            return Err(AttributionError::RangeOvershoot {
                tx_id: *tx_id,
                height,
                block_start,
                block_end,
                tx_end_offset,
            });
        }
        let attr = TxAttribution {
            tx_index,
            header,
            tx_start_offset: cursor,
            tx_end_offset,
            chunks_in_tx,
        };
        let keep_going = visit(&attr);
        cursor = tx_end_offset;
        if !keep_going {
            break;
        }
    }
    Ok(cursor)
}

/// Returns the tx whose range contains `ledger_offset`.
fn attribute_tx_at_offset(
    height: u64,
    block_range: (u64, u64),
    tx_ids: &[H256],
    chunk_size: u64,
    ledger_offset: u64,
    load_tx_header: impl FnMut(&H256) -> eyre::Result<Option<DataTransactionHeader>>,
) -> Result<TxAttribution, AttributionError> {
    let (block_start, block_end) = block_range;
    let mut found = None;
    let cursor = walk_block_txs(
        height,
        block_range,
        tx_ids,
        chunk_size,
        load_tx_header,
        |attr| {
            if (attr.tx_start_offset..attr.tx_end_offset).contains(&ledger_offset) {
                found = Some(attr.clone());
                false
            } else {
                true
            }
        },
    )?;
    found.ok_or(AttributionError::RangeNotCovered {
        height,
        block_start,
        block_end,
        cursor,
        ledger_offset,
    })
}

/// Unique txs in this block whose `[txStart, txEnd)` overlaps `[from, to)`.
fn overlapping_txs_in_block(
    height: u64,
    block_range: (u64, u64),
    tx_ids: &[H256],
    chunk_size: u64,
    (from, to): (u64, u64),
    load_tx_header: impl FnMut(&H256) -> eyre::Result<Option<DataTransactionHeader>>,
) -> Result<Vec<TxAttribution>, AttributionError> {
    let (block_start, block_end) = block_range;
    let mut overlapping = Vec::new();
    let cursor = walk_block_txs(
        height,
        block_range,
        tx_ids,
        chunk_size,
        load_tx_header,
        |attr| {
            if attr.tx_start_offset >= to {
                return false;
            }
            if attr.tx_end_offset > from {
                overlapping.push(attr.clone());
            }
            true
        },
    )?;
    // Hole at the end of the block that still overlaps the query window.
    if cursor < block_end && cursor < to && block_end > from {
        return Err(AttributionError::RangeNotCovered {
            height,
            block_start,
            block_end,
            cursor,
            ledger_offset: cursor.max(from),
        });
    }
    Ok(overlapping)
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::ResponseError;
    use awc::http::StatusCode;
    use irys_database::Ledgers;
    use irys_domain::PartitionAssignments;
    use irys_types::ConsensusConfig;
    use irys_types::DataRoot;
    use irys_types::hardfork_config::ForBlock;
    use rstest::rstest;

    fn make_test_ledgers(publish_epoch_length: Option<u64>) -> Ledgers {
        let mut config = ConsensusConfig::testing();
        config.epoch.num_blocks_in_epoch = 10;
        config.epoch.submit_ledger_epoch_length = 5;
        config.epoch.publish_ledger_epoch_length = publish_epoch_length;
        Ledgers::new(&config, ForBlock::inactive())
    }

    #[test]
    fn a_transaction_across_a_scan_seam_is_listed_once() {
        let item = |start: u64, end: u64| LedgerTxRangeItem {
            ledger_id: 1,
            slot_index: 0,
            block_height: 1,
            block_hash: H256::zero(),
            block_start_offset: 0,
            block_end_offset: 30,
            tx_id: H256::from_low_u64_be(start),
            data_root: H256::zero(),
            tx_index: 0,
            tx_start_offset: start,
            tx_end_offset: end,
            chunks_in_tx: end - start,
        };
        let scan = |txs, scanned_end| LedgerRangeScan { txs, scanned_end };
        let starts = |items: &[LedgerTxRangeItem]| {
            items.iter().map(|i| i.tx_start_offset).collect::<Vec<_>>()
        };

        let (first, next) =
            cut_ledger_txs_page(scan(vec![item(0, 4), item(4, 12)], 10), None, 10, 5);
        assert_eq!((starts(&first), next), (vec![0, 4], Some(10)));
        let (second, next) = cut_ledger_txs_page(
            scan(vec![item(4, 12), item(12, 14), item(14, 15)], 20),
            Some(10),
            20,
            1,
        );
        assert_eq!(
            (starts(&second), next),
            (vec![12], Some(14)),
            "the transaction that crosses offset 10 is not repeated"
        );
        let (last, next) = cut_ledger_txs_page(scan(vec![item(14, 15)], 15), Some(14), 24, 1);
        assert_eq!((starts(&last), next), (vec![14], None), "the ledger ends");
    }

    #[test]
    fn build_epoch_latest_response_maps_ledgers_and_perm_epoch_length() {
        let mut ledgers = make_test_ledgers(Some(3));
        ledgers[DataLedger::Publish].allocate_slots(2, 1);
        ledgers[DataLedger::Submit].allocate_slots(1, 1);

        let response = build_epoch_latest_response(&ledgers, 42, 420, 100, 7);

        assert_eq!(response.current_epoch, 42);
        assert_eq!(response.epoch_block_height, 420);
        assert_eq!(response.num_blocks_in_epoch, 10);
        assert_eq!(response.total_active_partitions, 100);
        assert_eq!(response.unassigned_partitions, 7);
        assert_eq!(response.ledgers.len(), 2);
        assert_eq!(response.ledgers[0].ledger_id, DataLedger::Publish as u32);
        assert_eq!(response.ledgers[0].epoch_length, Some(3));
        assert_eq!(response.ledgers[0].num_slots, 2);
        assert_eq!(response.ledgers[1].ledger_id, DataLedger::Submit as u32);
        assert_eq!(response.ledgers[1].epoch_length, Some(5));
        assert_eq!(response.ledgers[1].num_slots, 1);
    }

    #[test]
    fn build_epoch_latest_response_perm_epoch_length_none_when_unconfigured() {
        let ledgers = make_test_ledgers(None);
        let response = build_epoch_latest_response(&ledgers, 1, 1, 0, 0);
        assert_eq!(response.ledgers[0].epoch_length, None);
    }

    fn make_assignment(ledger: DataLedger, partition_hash: H256) -> PartitionAssignment {
        PartitionAssignment {
            partition_hash,
            miner_address: IrysAddress::ZERO,
            ledger_id: Some(ledger.into()),
            slot_index: Some(0),
            packing: irys_types::partition_packing::PartitionPacking::legacy(
                &irys_types::ConsensusConfig::testing(),
            ),
        }
    }

    fn nonzero_hash(seed: u8) -> H256 {
        H256::from([seed; 32])
    }

    #[rstest]
    #[case(DataLedger::Publish, DataLedger::Publish, 3, Ok(3))]
    #[case(DataLedger::Submit, DataLedger::Submit, 2, Ok(2))]
    #[case(DataLedger::Publish, DataLedger::Submit, 2, Err(()))]
    #[case(DataLedger::Submit, DataLedger::Publish, 2, Err(()))]
    fn count_assignments_by_ledger_type_cases(
        #[case] assignment_ledger: DataLedger,
        #[case] query_ledger: DataLedger,
        #[case] num_assignments: usize,
        #[case] expected: Result<u32, ()>,
    ) {
        let miner = IrysAddress::ZERO;
        let assignments: Vec<PartitionAssignment> = (0..num_assignments)
            .map(|i| {
                make_assignment(
                    assignment_ledger,
                    nonzero_hash(u8::try_from(i + 1).unwrap_or(1)),
                )
            })
            .collect();

        let result = count_assignments_by_ledger_type(miner, &assignments, query_ledger);

        match expected {
            Ok(count) => assert_eq!(result.unwrap(), count),
            Err(()) => assert!(matches!(result, Err(ApiError::LedgerNotFound { .. }))),
        }
    }

    #[test]
    fn count_assignments_empty_slice_returns_err() {
        let result = count_assignments_by_ledger_type(IrysAddress::ZERO, &[], DataLedger::Publish);
        assert!(matches!(
            result,
            Err(ApiError::LedgerNotFound {
                ledger_type: DataLedger::Publish,
                ..
            })
        ));
    }

    #[test]
    fn count_assignments_none_ledger_id_returns_err() {
        let miner = IrysAddress::ZERO;
        let assignments = vec![PartitionAssignment {
            partition_hash: nonzero_hash(1),
            miner_address: miner,
            ledger_id: None,
            slot_index: Some(0),
            packing: irys_types::partition_packing::PartitionPacking::legacy(
                &irys_types::ConsensusConfig::testing(),
            ),
        }];
        assert!(matches!(
            count_assignments_by_ledger_type(miner, &assignments, DataLedger::Publish),
            Err(ApiError::LedgerNotFound {
                ledger_type: DataLedger::Publish,
                ..
            })
        ));
    }

    #[test]
    fn count_assignments_mixed_ledgers_counts_only_matching() {
        let miner = IrysAddress::ZERO;
        let assignments = vec![
            make_assignment(DataLedger::Publish, nonzero_hash(1)),
            make_assignment(DataLedger::Publish, nonzero_hash(2)),
            make_assignment(DataLedger::Submit, nonzero_hash(3)),
        ];
        assert_eq!(
            count_assignments_by_ledger_type(miner, &assignments, DataLedger::Publish).unwrap(),
            2
        );
        assert_eq!(
            count_assignments_by_ledger_type(miner, &assignments, DataLedger::Submit).unwrap(),
            1
        );
    }

    // === Epoch-wide partition assignment roster ===

    fn ledger_assignment(seed: u8, ledger_id: u32, slot_index: usize) -> PartitionAssignment {
        PartitionAssignment {
            partition_hash: nonzero_hash(seed),
            miner_address: IrysAddress::ZERO,
            ledger_id: Some(ledger_id),
            slot_index: Some(slot_index),
            packing: irys_types::partition_packing::PartitionPacking::legacy(
                &irys_types::ConsensusConfig::testing(),
            ),
        }
    }

    fn capacity_assignment(seed: u8) -> PartitionAssignment {
        PartitionAssignment {
            partition_hash: nonzero_hash(seed),
            miner_address: IrysAddress::ZERO,
            ledger_id: None,
            slot_index: None,
            packing: irys_types::partition_packing::PartitionPacking::legacy(
                &irys_types::ConsensusConfig::testing(),
            ),
        }
    }

    fn snapshot_with_assignments(
        data: &[PartitionAssignment],
        capacity: &[PartitionAssignment],
    ) -> irys_domain::EpochSnapshot {
        let mut snapshot = irys_domain::EpochSnapshot {
            epoch_height: 9,
            ..Default::default()
        };
        snapshot.epoch_block.height = 1080;
        for assignment in data {
            snapshot
                .partition_assignments
                .data_partitions
                .insert(assignment.partition_hash, *assignment);
        }
        for assignment in capacity {
            snapshot
                .partition_assignments
                .capacity_partitions
                .insert(assignment.partition_hash, *assignment);
        }
        snapshot
    }

    #[test]
    fn epoch_assignments_page_has_one_ordered_typed_items_list() {
        let data = vec![
            ledger_assignment(2, DataLedger::Submit.get_id(), 0),
            ledger_assignment(1, DataLedger::Publish.get_id(), 0),
        ];
        let capacity = vec![capacity_assignment(3)];
        let mut snapshot = snapshot_with_assignments(&data, &capacity);
        snapshot.unassigned_partitions = vec![nonzero_hash(5), nonzero_hash(4)];
        let page = build_epoch_partition_assignments_page(
            &snapshot,
            &EpochAssignmentsQuery {
                limit: Some(u64::MAX),
                cursor: None,
            },
        )
        .unwrap();
        let json = serde_json::to_value(page).unwrap();
        assert_eq!(json["epochHeight"], "9");
        assert_eq!(json["epochBlockHeight"], "1080");
        let kinds: Vec<_> = json["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["kind"].as_str().unwrap())
            .collect();
        assert_eq!(
            kinds,
            ["DATA", "DATA", "CAPACITY", "UNASSIGNED", "UNASSIGNED"]
        );
        let data_item = &json["items"][0];
        assert!(data_item.get("partitionHash").is_some());
        assert_eq!(data_item["slotIndex"], 0);
        let capacity_item = &json["items"][2];
        assert!(capacity_item.get("ledgerId").is_none());
        assert!(capacity_item.get("slotIndex").is_none());
        assert!(json.get("nextCursor").is_none());
    }

    #[test]
    fn epoch_assignment_cursor_expires_when_the_epoch_block_changes() {
        let snapshot = snapshot_with_assignments(&[ledger_assignment(1, 0, 0)], &[]);
        let height = snapshot.epoch_height;
        let hash = snapshot.epoch_block.block_hash;
        let page = |epoch_height, epoch_block_hash| {
            let cursor = encode_cursor(&PageCursor::EpochAssignments {
                version: PAGE_CURSOR_VERSION,
                epoch_height,
                epoch_block_hash,
                next_index: 0,
            })
            .unwrap();
            build_epoch_partition_assignments_page(
                &snapshot,
                &EpochAssignmentsQuery {
                    limit: None,
                    cursor: Some(cursor),
                },
            )
        };
        assert!(page(height, hash).is_ok());
        assert!(matches!(
            page(height - 1, hash),
            Err(ApiError::CursorExpired { .. })
        ));
        assert!(matches!(
            page(height, H256::repeat_byte(9)),
            Err(ApiError::CursorExpired { .. })
        ));
    }

    // === Ledger slot detail ===

    #[test]
    fn build_ledger_slot_response_resolves_replica_addresses() {
        let mut ledgers = make_test_ledgers(None);
        ledgers[DataLedger::Submit].allocate_slots(1, 1);
        let miner_a = IrysAddress::from([1_u8; 20]);
        let hash_a = H256::from([10_u8; 32]);
        ledgers.push_partition_to_slot(DataLedger::Submit, 0, hash_a);

        let mut partition_assignments = PartitionAssignments::new();
        partition_assignments.data_partitions.insert(
            hash_a,
            PartitionAssignment {
                partition_hash: hash_a,
                miner_address: miner_a,
                ledger_id: Some(DataLedger::Submit as u32),
                slot_index: Some(0),
                packing: irys_types::partition_packing::PartitionPacking::legacy(
                    &irys_types::ConsensusConfig::testing(),
                ),
            },
        );

        let response =
            build_ledger_slot_response(&ledgers, &partition_assignments, DataLedger::Submit, 0)
                .unwrap();

        assert_eq!(response.slot_index, 0);
        assert!(!response.is_expired);
        assert_eq!(response.last_height, 1);
        assert_eq!(response.partitions.len(), 1);
        assert_eq!(response.partitions[0].miner_address, miner_a);
    }

    #[test]
    fn build_ledger_slot_response_drops_unresolved_partition_hash() {
        let mut ledgers = make_test_ledgers(None);
        ledgers[DataLedger::Submit].allocate_slots(1, 1);
        let orphan_hash = H256::from([99_u8; 32]);
        ledgers.push_partition_to_slot(DataLedger::Submit, 0, orphan_hash);

        let partition_assignments = PartitionAssignments::new(); // no assignment for orphan_hash

        let response =
            build_ledger_slot_response(&ledgers, &partition_assignments, DataLedger::Submit, 0)
                .unwrap();

        assert!(response.partitions.is_empty());
    }

    #[test]
    fn build_ledger_slot_response_out_of_range_returns_not_found() {
        let mut ledgers = make_test_ledgers(None);
        ledgers[DataLedger::Submit].allocate_slots(1, 1);
        let partition_assignments = PartitionAssignments::new();

        let err =
            build_ledger_slot_response(&ledgers, &partition_assignments, DataLedger::Submit, 1)
                .unwrap_err();

        assert_eq!(ResponseError::status_code(&err), StatusCode::NOT_FOUND);
    }

    #[test]
    fn build_ledger_slot_response_inactive_ledger_returns_not_found() {
        let ledgers = make_test_ledgers(None); // cascade not activated
        let partition_assignments = PartitionAssignments::new();

        let err =
            build_ledger_slot_response(&ledgers, &partition_assignments, DataLedger::OneYear, 0)
                .unwrap_err();

        assert_eq!(ResponseError::status_code(&err), StatusCode::NOT_FOUND);
    }

    #[test]
    fn ledger_slot_detail_response_serialization_contract() {
        let response = LedgerSlotDetailResponse {
            slot_index: 0,
            is_expired: false,
            last_height: 60,
            partitions: vec![PartitionReplica {
                partition_hash: H256::from([10_u8; 32]),
                miner_address: IrysAddress::from([1_u8; 20]),
            }],
        };
        let json = serde_json::to_value(&response).unwrap();
        assert_eq!(json["slotIndex"], 0);
        assert_eq!(json["isExpired"], false);
        assert_eq!(json["lastHeight"], "60");
        assert!(json["partitions"][0]["partitionHash"].is_string());
        assert!(json["partitions"][0]["minerAddress"].is_string());
        let mut keys: Vec<&String> = json.as_object().unwrap().keys().collect();
        keys.sort();
        assert_eq!(keys, ["isExpired", "lastHeight", "partitions", "slotIndex"]);
    }

    // === Ledger offset → transaction attribution ===

    const CHUNK_SIZE: u64 = 32;

    fn data_tx(seed: u8, data_size: u64) -> DataTransactionHeader {
        let mut header = DataTransactionHeader::default();
        header.id = H256::from([seed; 32]);
        header.data_root = DataRoot(H256::from([seed.wrapping_add(100); 32]));
        header.data_size = data_size;
        header
    }

    fn tx_ids(headers: &[DataTransactionHeader]) -> Vec<H256> {
        headers.iter().map(|h| h.id).collect()
    }

    fn lookup(
        headers: &[DataTransactionHeader],
    ) -> impl FnMut(&H256) -> eyre::Result<Option<DataTransactionHeader>> + '_ {
        move |tx_id| Ok(headers.iter().find(|h| h.id == *tx_id).cloned())
    }

    #[test]
    fn attribute_single_tx_single_chunk() {
        let txs = vec![data_tx(1, CHUNK_SIZE)];
        let found =
            attribute_tx_at_offset(7, (5, 6), &tx_ids(&txs), CHUNK_SIZE, 5, lookup(&txs)).unwrap();
        assert_eq!(found.tx_index, 0);
        assert_eq!(found.header.id, txs[0].id);
        assert_eq!(found.tx_start_offset, 5);
        assert_eq!(found.tx_end_offset, 6);
        assert_eq!(found.chunks_in_tx, 1);
    }

    #[rstest]
    #[case::first_chunk(10)]
    #[case::middle_chunk(11)]
    #[case::last_chunk(12)]
    fn attribute_single_tx_multiple_chunks(#[case] offset: u64) {
        // 65 bytes → 3 chunks (partial last chunk rounds up)
        let txs = vec![data_tx(1, 2 * CHUNK_SIZE + 1)];
        let found =
            attribute_tx_at_offset(3, (10, 13), &tx_ids(&txs), CHUNK_SIZE, offset, lookup(&txs))
                .unwrap();
        assert_eq!(found.tx_index, 0);
        assert_eq!(found.tx_start_offset, 10);
        assert_eq!(found.tx_end_offset, 13);
        assert_eq!(found.chunks_in_tx, 3);
    }

    #[rstest]
    #[case::first_tx_first_chunk(100, 0, 100, 102)]
    #[case::first_tx_last_chunk(101, 0, 100, 102)]
    #[case::boundary_second_tx_first_chunk(102, 1, 102, 105)]
    #[case::second_tx_last_chunk(104, 1, 102, 105)]
    #[case::third_tx(105, 2, 105, 106)]
    fn attribute_multiple_txs_in_block(
        #[case] offset: u64,
        #[case] expected_index: usize,
        #[case] expected_start: u64,
        #[case] expected_end: u64,
    ) {
        // tx0: 2 chunks [100, 102), tx1: 3 chunks [102, 105), tx2: 1 chunk [105, 106)
        let txs = vec![
            data_tx(1, 2 * CHUNK_SIZE),
            data_tx(2, 3 * CHUNK_SIZE),
            data_tx(3, 1),
        ];
        let found = attribute_tx_at_offset(
            9,
            (100, 106),
            &tx_ids(&txs),
            CHUNK_SIZE,
            offset,
            lookup(&txs),
        )
        .unwrap();
        assert_eq!(found.tx_index, expected_index);
        assert_eq!(found.header.id, txs[expected_index].id);
        assert_eq!(found.tx_start_offset, expected_start);
        assert_eq!(found.tx_end_offset, expected_end);
    }

    #[test]
    fn attribute_zero_size_tx_owns_no_chunks() {
        let txs = vec![data_tx(1, 0), data_tx(2, CHUNK_SIZE)];
        let found =
            attribute_tx_at_offset(4, (50, 51), &tx_ids(&txs), CHUNK_SIZE, 50, lookup(&txs))
                .unwrap();
        assert_eq!(found.tx_index, 1);
        assert_eq!(found.header.id, txs[1].id);
    }

    #[test]
    fn attribute_missing_tx_header() {
        let txs = vec![data_tx(1, CHUNK_SIZE)];
        let missing_id = H256::from([9; 32]);
        let result = attribute_tx_at_offset(4, (0, 1), &[missing_id], CHUNK_SIZE, 0, lookup(&txs));
        assert!(matches!(
            result,
            Err(AttributionError::MissingTxHeader { tx_id, height: 4 }) if tx_id == missing_id
        ));
    }

    #[test]
    fn attribute_tx_lookup_error() {
        let result = attribute_tx_at_offset(4, (0, 1), &[H256::zero()], CHUNK_SIZE, 0, |_| {
            Err(eyre::eyre!("db exploded"))
        });
        assert!(matches!(result, Err(AttributionError::TxLookup { .. })));
    }

    #[test]
    fn attribute_offset_not_covered_by_txs() {
        // Block claims [0, 3) but its single tx only covers [0, 2)
        let txs = vec![data_tx(1, 2 * CHUNK_SIZE)];
        let result = attribute_tx_at_offset(4, (0, 3), &tx_ids(&txs), CHUNK_SIZE, 2, lookup(&txs));
        assert!(matches!(
            result,
            Err(AttributionError::RangeNotCovered {
                cursor: 2,
                ledger_offset: 2,
                ..
            })
        ));
    }

    #[test]
    fn attribute_txs_overshoot_block_range() {
        // Block claims [0, 2) but its single tx spans 3 chunks — a
        // consistency violation even for offsets the tx would cover
        let txs = vec![data_tx(1, 3 * CHUNK_SIZE)];
        let result = attribute_tx_at_offset(4, (0, 2), &tx_ids(&txs), CHUNK_SIZE, 1, lookup(&txs));
        assert!(matches!(
            result,
            Err(AttributionError::RangeOvershoot {
                tx_end_offset: 3,
                block_end: 2,
                ..
            })
        ));
    }

    #[test]
    fn overlapping_window_includes_partial_edge_txs() {
        // tx0: [100, 102), tx1: [102, 105), tx2: [105, 106)
        let txs = vec![
            data_tx(1, 2 * CHUNK_SIZE),
            data_tx(2, 3 * CHUNK_SIZE),
            data_tx(3, 1),
        ];
        let found = overlapping_txs_in_block(
            9,
            (100, 106),
            &tx_ids(&txs),
            CHUNK_SIZE,
            (101, 105),
            lookup(&txs),
        )
        .unwrap();
        // Window [101, 105) overlaps tx0 and tx1, not tx2 (starts at 105)
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].header.id, txs[0].id);
        assert_eq!(found[1].header.id, txs[1].id);
    }

    #[test]
    fn overlapping_window_one_tx_per_row() {
        let txs = vec![data_tx(1, 3 * CHUNK_SIZE)];
        let found =
            overlapping_txs_in_block(1, (0, 3), &tx_ids(&txs), CHUNK_SIZE, (0, 3), lookup(&txs))
                .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].tx_start_offset, 0);
        assert_eq!(found[0].tx_end_offset, 3);
    }

    #[test]
    fn overlapping_empty_window_returns_no_txs() {
        let txs = vec![data_tx(1, CHUNK_SIZE)];
        let found =
            overlapping_txs_in_block(1, (0, 1), &tx_ids(&txs), CHUNK_SIZE, (0, 0), lookup(&txs))
                .unwrap();
        assert!(found.is_empty());
    }

    #[test]
    fn overlapping_skips_zero_size_tx() {
        let txs = vec![data_tx(1, 0), data_tx(2, CHUNK_SIZE)];
        let found = overlapping_txs_in_block(
            4,
            (50, 51),
            &tx_ids(&txs),
            CHUNK_SIZE,
            (50, 51),
            lookup(&txs),
        )
        .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].header.id, txs[1].id);
    }

    #[test]
    fn overlapping_hole_in_window_is_an_error() {
        let txs = vec![data_tx(1, 2 * CHUNK_SIZE)];
        let result =
            overlapping_txs_in_block(4, (0, 3), &tx_ids(&txs), CHUNK_SIZE, (0, 3), lookup(&txs));
        assert!(matches!(
            result,
            Err(AttributionError::RangeNotCovered {
                cursor: 2,
                ledger_offset: 2,
                ..
            })
        ));
    }

    fn bounds_and_block(ledger: DataLedger) -> (BlockBounds, irys_types::IrysBlockHeader) {
        let tx_root = H256::from([7; 32]);
        let block_hash = H256::from([8; 32]);
        let mut block = irys_types::IrysBlockHeader::new_mock_header();
        block.height = 42;
        block.block_hash = block_hash;
        block.data_ledgers = vec![DataTransactionLedger {
            ledger_id: ledger.get_id(),
            tx_root,
            total_chunks: 20,
            ..Default::default()
        }];
        let bounds = BlockBounds {
            height: 42,
            block_hash,
            ledger,
            start_chunk_offset: 10,
            end_chunk_offset: 20,
            tx_root,
        };
        (bounds, block)
    }

    #[test]
    fn validate_block_against_index_ok() {
        let (bounds, block) = bounds_and_block(DataLedger::Submit);
        let entry = validate_block_against_index(&bounds, &block).unwrap();
        assert_eq!(entry.tx_root, bounds.tx_root);
    }

    #[test]
    fn validate_block_against_index_height_mismatch() {
        let (bounds, mut block) = bounds_and_block(DataLedger::Submit);
        block.height = 43;
        let err = validate_block_against_index(&bounds, &block).unwrap_err();
        assert!(err.contains("height 43"), "unexpected error: {err}");
    }

    #[test]
    fn validate_block_against_index_missing_ledger_entry() {
        // A pre-Cascade block has no OneYear entry; the index claiming it
        // introduced OneYear chunks is a consistency violation.
        let (mut bounds, block) = bounds_and_block(DataLedger::Submit);
        bounds.ledger = DataLedger::OneYear;
        let err = validate_block_against_index(&bounds, &block).unwrap_err();
        assert!(
            err.contains("no such ledger entry"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn validate_block_against_index_tx_root_mismatch() {
        let (mut bounds, block) = bounds_and_block(DataLedger::Submit);
        bounds.tx_root = H256::from([13; 32]);
        let err = validate_block_against_index(&bounds, &block).unwrap_err();
        assert!(err.contains("tx_root mismatch"), "unexpected error: {err}");
    }

    #[test]
    fn validate_block_against_index_total_chunks_mismatch() {
        // Two forks can share the same tx set (same tx_root) at this height
        // while diverging in earlier data content — the cumulative
        // total_chunks comparison is the check that catches it.
        let (mut bounds, block) = bounds_and_block(DataLedger::Submit);
        bounds.end_chunk_offset = 21;
        let err = validate_block_against_index(&bounds, &block).unwrap_err();
        assert!(
            err.contains("total_chunks mismatch"),
            "unexpected error: {err}"
        );
    }

    #[rstest]
    #[case::slot_zero_start(0, 0, 100, Ok(0))]
    #[case::slot_zero_end(0, 99, 100, Ok(99))]
    #[case::slot_one_start(1, 0, 100, Ok(100))]
    #[case::mid_slot(3, 29, 100, Ok(329))]
    #[case::offset_at_partition_size(0, 100, 100, Err(()))]
    #[case::offset_past_partition_size(2, 101, 100, Err(()))]
    #[case::overflow(u64::MAX, 0, 100, Err(()))]
    fn slot_to_ledger_offset_cases(
        #[case] slot_index: u64,
        #[case] slot_offset: u64,
        #[case] num_chunks: u64,
        #[case] expected: Result<u64, ()>,
    ) {
        let result = slot_to_ledger_offset(slot_index, slot_offset, num_chunks);
        match expected {
            Ok(offset) => assert_eq!(result.unwrap(), offset),
            Err(()) => assert!(result.is_err()),
        }
    }

    #[rstest]
    #[case::full_slot(0, 0, 100, 100, Ok((0, 100)))]
    #[case::partial(1, 10, 20, 100, Ok((110, 120)))]
    #[case::empty(0, 5, 5, 100, Ok((5, 5)))]
    #[case::from_after_to(0, 6, 5, 100, Err(()))]
    #[case::to_past_slot(0, 0, 101, 100, Err(()))]
    #[case::overflow(u64::MAX, 0, 1, 100, Err(()))]
    fn slot_range_to_ledger_range_cases(
        #[case] slot_index: u64,
        #[case] from: u64,
        #[case] to: u64,
        #[case] num_chunks: u64,
        #[case] expected: Result<(u64, u64), ()>,
    ) {
        let result = slot_range_to_ledger_range(slot_index, from, to, num_chunks);
        match expected {
            Ok(range) => assert_eq!(result.unwrap(), range),
            Err(()) => assert!(result.is_err()),
        }
    }

    #[test]
    fn validate_ledger_tx_range_rejects_inverted_and_oversized() {
        assert!(validate_ledger_tx_range(0, 10, 10).is_ok());
        assert!(validate_ledger_tx_range(3, 3, 10).is_ok());
        assert!(validate_ledger_tx_range(5, 4, 10).is_err());
        assert!(validate_ledger_tx_range(0, 11, 10).is_err());
    }

    #[test]
    fn ledger_offset_response_serialization_contract() {
        let response = LedgerOffsetTxResponse {
            ledger_id: 1,
            ledger: DataLedger::Submit,
            ledger_offset: 129,
            slot_index: 0,
            slot_offset: 129,
            block_height: 157_860,
            block_hash: H256::from([1; 32]),
            block_start_offset: 127,
            block_end_offset: 130,
            tx_id: H256::from([2; 32]),
            data_root: H256::from([3; 32]),
            tx_index: 2,
            tx_start_offset: 127,
            tx_end_offset: 130,
            chunks_in_tx: 3,
        };
        let json = serde_json::to_value(&response).unwrap();
        // Every u64 serializes as a string (matching the rest of the API);
        // the u32 ledgerId/txIndex stay JSON numbers
        assert_eq!(json["ledgerId"], 1);
        assert_eq!(json["ledger"], "Submit");
        assert_eq!(json["ledgerOffset"], "129");
        assert_eq!(json["slotIndex"], "0");
        assert_eq!(json["slotOffset"], "129");
        assert_eq!(json["blockHeight"], "157860");
        assert_eq!(json["blockStartOffset"], "127");
        assert_eq!(json["blockEndOffset"], "130");
        assert_eq!(json["txIndex"], 2);
        assert_eq!(json["txStartOffset"], "127");
        assert_eq!(json["txEndOffset"], "130");
        assert_eq!(json["chunksInTx"], "3");
    }

    #[test]
    fn ledger_tx_range_item_omits_query_offset_fields() {
        let item = LedgerTxRangeItem {
            ledger_id: 1,
            slot_index: 0,
            block_height: 157_860,
            block_hash: H256::from([1; 32]),
            block_start_offset: 127,
            block_end_offset: 130,
            tx_id: H256::from([2; 32]),
            data_root: H256::from([3; 32]),
            tx_index: 2,
            tx_start_offset: 127,
            tx_end_offset: 130,
            chunks_in_tx: 3,
        };
        let json = serde_json::to_value(&item).unwrap();
        assert!(json.get("ledgerOffset").is_none());
        assert!(json.get("slotOffset").is_none());
        assert_eq!(json["txStartOffset"], "127");
        assert_eq!(json["txEndOffset"], "130");
        assert_eq!(json["chunksInTx"], "3");
        assert_eq!(json["txIndex"], 2);
        assert_eq!(json["slotIndex"], 0);
    }

    #[test]
    fn epoch_latest_response_encodes_u64_fields_as_wire_strings() {
        let epoch_response = EpochLatestResponse {
            current_epoch: 42,
            epoch_block_height: 420,
            num_blocks_in_epoch: 10,
            total_active_partitions: 5,
            unassigned_partitions: 1,
            ledgers: vec![],
        };
        let epoch_json = serde_json::to_string(&epoch_response).unwrap();
        assert!(
            epoch_json.contains("\"numBlocksInEpoch\":\"10\""),
            "expected quoted u64 in {epoch_json}"
        );

        let epoch_response_with_ledgers = EpochLatestResponse {
            current_epoch: 42,
            epoch_block_height: 420,
            num_blocks_in_epoch: 10,
            total_active_partitions: 5,
            unassigned_partitions: 1,
            ledgers: vec![
                EpochLedgerEntry {
                    ledger_id: 1,
                    epoch_length: Some(3),
                    num_slots: 5,
                    num_partitions_per_slot: 2,
                },
                EpochLedgerEntry {
                    ledger_id: 2,
                    epoch_length: None,
                    num_slots: 3,
                    num_partitions_per_slot: 1,
                },
            ],
        };
        let epoch_json_with_ledgers = serde_json::to_string(&epoch_response_with_ledgers).unwrap();
        assert!(
            epoch_json_with_ledgers.contains("\"epochLength\":\"3\""),
            "expected quoted epochLength for Some(3) in {epoch_json_with_ledgers}"
        );
        assert!(
            epoch_json_with_ledgers.contains("\"numPartitionsPerSlot\":2"),
            "expected a plain numPartitionsPerSlot in {epoch_json_with_ledgers}"
        );
        assert!(
            !epoch_json_with_ledgers.contains("\"epochLength\":null"),
            "expected absent epochLength for None in {epoch_json_with_ledgers}"
        );
    }

    // === Ledger summary (epoch frontiers) ===

    #[test]
    fn build_epoch_ledger_summary_response_computes_frontiers() {
        let mut ledgers = make_test_ledgers(None);
        // num_blocks_in_epoch = 10, submit_ledger_epoch_length = 5 => min_blocks = 50
        ledgers[DataLedger::Submit].allocate_slots(1, 1); // slot 0: last_height=1
        ledgers[DataLedger::Submit].allocate_slots(1, 60); // slot 1: last_height=60
        ledgers[DataLedger::Submit].allocate_slots(1, 60); // slot 2 (last slot): last_height=60

        // Real protocol expiry math: at epoch_height=60, expiry_height=60-50=10;
        // slot 0 (last_height=1<=10, not last slot) expires.
        ledgers.expire_partitions(60, ForBlock::inactive(), |_| 0, 1);

        let response =
            build_epoch_ledger_summary_response(&ledgers, DataLedger::Submit, 123, 25, 10).unwrap();

        assert_eq!(response.ledger_id, DataLedger::Submit as u32);
        assert_eq!(response.epoch_length, Some(5));
        assert_eq!(response.num_blocks_in_epoch, 10);
        assert_eq!(response.num_partitions_per_slot, 1);
        assert_eq!(response.num_slots, 3);
        assert_eq!(response.capacity_head, Some(2));
        assert_eq!(response.expiry_frontier, 1);
        assert_eq!(response.chain_height, 123);
        assert_eq!(response.total_chunks, 25);
        assert_eq!(response.write_head, 2); // floor(25 / 10 chunks-per-partition)
    }

    #[test]
    fn build_epoch_ledger_summary_response_capacity_head_none_when_no_slots() {
        let ledgers = make_test_ledgers(None); // no slots allocated for Submit
        let response =
            build_epoch_ledger_summary_response(&ledgers, DataLedger::Submit, 0, 0, 10).unwrap();
        assert_eq!(response.num_slots, 0);
        assert_eq!(response.capacity_head, None);
        assert_eq!(response.expiry_frontier, 0);
        assert_eq!(response.chain_height, 0);
        assert_eq!(response.total_chunks, 0);
        assert_eq!(response.write_head, 0);
    }

    #[test]
    fn build_epoch_ledger_summary_response_write_head_uncapped_beyond_capacity() {
        let mut ledgers = make_test_ledgers(None);
        ledgers[DataLedger::Submit].allocate_slots(2, 1); // capacity_head = 1
        let response =
            build_epoch_ledger_summary_response(&ledgers, DataLedger::Submit, 456, 35, 10).unwrap();
        assert_eq!(response.capacity_head, Some(1));
        assert_eq!(response.total_chunks, 35);
        assert_eq!(
            response.write_head, 3,
            "write_head must not clamp to capacity_head"
        );
    }

    #[test]
    fn build_epoch_ledger_summary_response_inactive_ledger_returns_not_found() {
        let ledgers = make_test_ledgers(None); // cascade not activated
        let err = build_epoch_ledger_summary_response(&ledgers, DataLedger::OneYear, 0, 0, 10)
            .unwrap_err();
        assert_eq!(ResponseError::status_code(&err), StatusCode::NOT_FOUND);
    }

    #[test]
    fn epoch_ledger_summary_response_serialization_contract() {
        let response = EpochLedgerSummaryResponse {
            ledger_id: DataLedger::Submit as u32,
            epoch_length: Some(5),
            num_blocks_in_epoch: 10,
            num_partitions_per_slot: 1,
            num_slots: 3,
            capacity_head: Some(2),
            chain_height: 123,
            total_chunks: 25,
            write_head: 2,
            expiry_frontier: 1,
        };
        let json = serde_json::to_value(&response).unwrap();
        assert_eq!(json["ledgerId"], DataLedger::Submit as u32);
        assert_eq!(json["epochLength"], "5");
        assert_eq!(json["numBlocksInEpoch"], "10");
        assert_eq!(json["numPartitionsPerSlot"], 1);
        assert_eq!(json["numSlots"], 3);
        assert_eq!(json["capacityHead"], 2);
        // chainHeight and totalChunks are u64 -> quoted JSON strings
        assert_eq!(json["chainHeight"], "123");
        assert_eq!(json["totalChunks"], "25");
        assert_eq!(json["writeHead"], 2);
        assert_eq!(json["expiryFrontier"], 1);
        let mut keys: Vec<&String> = json.as_object().unwrap().keys().collect();
        keys.sort();
        assert_eq!(
            keys,
            [
                "capacityHead",
                "chainHeight",
                "epochLength",
                "expiryFrontier",
                "ledgerId",
                "numBlocksInEpoch",
                "numPartitionsPerSlot",
                "numSlots",
                "totalChunks",
                "writeHead",
            ]
        );

        let no_slots = EpochLedgerSummaryResponse {
            ledger_id: DataLedger::Submit as u32,
            epoch_length: None,
            num_blocks_in_epoch: 10,
            num_partitions_per_slot: 1,
            num_slots: 0,
            capacity_head: None,
            chain_height: 0,
            total_chunks: 0,
            write_head: 0,
            expiry_frontier: 0,
        };
        let json = serde_json::to_value(&no_slots).unwrap();
        assert!(json.get("capacityHead").is_none());
        assert!(json.get("epochLength").is_none());
    }
}
