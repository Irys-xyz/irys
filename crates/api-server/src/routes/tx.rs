use crate::ApiState;
use crate::error::{
    ApiError, ApiStatusResponse, MEMPOOL_FULL_RETRY_AFTER, NO_CANONICAL_CHAIN_RETRY_AFTER,
};
use crate::extract::{Json, Path};
use crate::routes::saturating_u32;
use crate::routes::tx_ingress::{MEMPOOL_REPLY_TIMEOUT, ingest_via_mempool};
use actix_web::{HttpResponse, Result, web};
use awc::http::StatusCode;
use irys_actors::ingress_status::{
    self, IngressProofAssessment, IngressProofSigner, IngressStatusQuery,
};
use irys_actors::mempool_service::{MempoolServiceMessage, TxIngressError};
use irys_database::{database, db::IrysDatabaseExt as _};
use irys_domain::EpochSnapshot;
use irys_types::{
    BoundedFee, CommitmentTransaction, DataLedger, DataRoot, DataTransactionHeader,
    DataTransactionHeaderV1, DataTransactionHeaderV1WithMetadata, DataTransactionMetadata, H256,
    IrysAddress, IrysSignature, IrysTransactionResponse, UnixTimestamp, VersionDiscriminant as _,
    option_u64_stringify, string_u64, u64_stringify,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tracing::{debug, info};

/// A signed data transaction header.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[derive(utoipa::ToSchema)]
pub struct DataTransactionRequest {
    version: u8,
    id: H256,
    anchor: H256,
    signer: IrysAddress,
    data_root: DataRoot,
    #[schema(value_type = irys_types::openapi::DecimalString)]
    #[serde(with = "string_u64")]
    data_size: u64,
    #[schema(value_type = irys_types::openapi::DecimalString)]
    #[serde(with = "string_u64")]
    prefix_size: u64,
    prefix_hash: H256,
    term_fee: BoundedFee,
    #[schema(value_type = irys_types::openapi::LedgerId)]
    ledger_id: u32,
    #[schema(value_type = irys_types::openapi::DecimalString)]
    #[serde(with = "string_u64")]
    chain_id: u64,
    signature: IrysSignature,
    #[schema(value_type = irys_types::openapi::MetadataFormat)]
    #[serde(default)]
    metadata_format: u8,
    #[serde(default)]
    perm_fee: Option<BoundedFee>,
}

impl From<DataTransactionHeader> for DataTransactionRequest {
    fn from(value: DataTransactionHeader) -> Self {
        let version = value.version();
        let DataTransactionHeader::V1(wrapper) = value;
        let tx = wrapper.tx;
        Self {
            version,
            id: tx.id,
            anchor: tx.anchor,
            signer: tx.signer,
            data_root: tx.data_root,
            data_size: tx.data_size,
            prefix_size: tx.prefix_size,
            prefix_hash: tx.prefix_hash,
            term_fee: tx.term_fee,
            ledger_id: tx.ledger_id,
            chain_id: tx.chain_id,
            signature: tx.signature,
            metadata_format: tx.metadata_format,
            perm_fee: tx.perm_fee,
        }
    }
}

impl TryFrom<DataTransactionRequest> for DataTransactionHeader {
    type Error = ApiError;

    fn try_from(value: DataTransactionRequest) -> Result<Self, Self::Error> {
        if value.version != 1 {
            return Err(ApiError::InvalidTransactionVersion {
                version: value.version,
                minimum: 1,
            });
        }
        Ok(Self::V1(DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1 {
                id: value.id,
                anchor: value.anchor,
                signer: value.signer,
                data_root: value.data_root,
                data_size: value.data_size,
                prefix_size: value.prefix_size,
                prefix_hash: value.prefix_hash,
                term_fee: value.term_fee,
                ledger_id: value.ledger_id,
                chain_id: value.chain_id,
                signature: value.signature,
                metadata_format: value.metadata_format,
                perm_fee: value.perm_fee,
            },
            metadata: DataTransactionMetadata::new(),
        }))
    }
}

#[derive(Clone, Copy)]
pub(crate) enum PostTxResponse {
    NoContent,
    Legacy,
}

fn post_tx_response(response: PostTxResponse, already_processed: bool) -> HttpResponse {
    match (response, already_processed) {
        (PostTxResponse::NoContent, _) => HttpResponse::NoContent().finish(),
        (PostTxResponse::Legacy, true) => ApiStatusResponse(
            "Already processed: the transaction was previously handled".to_owned(),
            StatusCode::OK,
        )
        .into(),
        (PostTxResponse::Legacy, false) => HttpResponse::Ok().finish(),
    }
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::IntoParams)]
pub struct TxPath {
    tx_id: H256,
}

/// Handles the HTTP POST request for adding a transaction to the mempool.
/// This function takes in a JSON payload of a [`DataTransactionRequest`] type,
/// encapsulates it into a `TxIngressMessage` for further processing by the
/// mempool actor, and manages error handling based on the results of message
/// delivery and transaction validation.
#[utoipa::path(
    post,
    path = "/v1/txs",
    operation_id = "submitTx",
    summary = "Submit a data transaction",
    description = "Accept a data transaction header.",
    responses(
        (status = 204, description = "The transaction was accepted."),
        (status = 400, description = "Problem (`MALFORMED_BODY`, `UNKNOWN_FIELD`, `INVALID_TRANSACTION_VERSION`, `INVALID_SIGNATURE`, `INVALID_ANCHOR`, `INVALID_COMMITMENT`, `INVALID_LEDGER`, `CHAIN_ID_MISMATCH`, `INVALID_FEE`, `REWARD_ADDRESS_UPDATE_NOT_ALLOWED`, `ZERO_DATA_SIZE`, `PREFIX_SIZE_EXCEEDS_DATA_SIZE`, `DATA_SIZE_TOO_LARGE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 413, description = "Problem (`CONTENT_TOO_LARGE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 415, description = "Problem (`UNSUPPORTED_MEDIA_TYPE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 500, description = "Problem (`INTERNAL`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 503, description = "Problem (`UNAVAILABLE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json", headers(("Retry-After" = String, description = "Seconds to wait before the next try."))),
        (status = 402, description = "Problem (`INSUFFICIENT_BALANCE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json")
    )
)]
pub async fn post_tx(
    state: web::Data<ApiState>,
    body: Json<DataTransactionRequest>,
) -> Result<HttpResponse, ApiError> {
    post_tx_inner(
        state,
        body.into_inner().try_into()?,
        PostTxResponse::NoContent,
    )
    .await
}

pub(crate) async fn post_tx_inner(
    state: web::Data<ApiState>,
    tx: DataTransactionHeader,
    response: PostTxResponse,
) -> Result<HttpResponse, ApiError> {
    // Validate transaction is valid. Check balances etc etc.
    let inner_result = ingest_via_mempool(
        &state.tx_ingress_admission,
        &state.mempool_service,
        MEMPOOL_REPLY_TIMEOUT,
        |reply| MempoolServiceMessage::IngestDataTxFromApi(tx, reply),
    )
    .await?;

    // If message delivery succeeded, check for validation errors within the response
    if let Err(err) = inner_result {
        tracing::warn!("API: {}", err);
        return match err {
            TxIngressError::InvalidSignature(address) => Err(ApiError::InvalidSignature {
                err: format!("{err} (address: {address})"),
            }),
            TxIngressError::Unfunded {
                tx_id,
                required,
                balance,
            } => Err(ApiError::InsufficientBalance {
                tx_id,
                required,
                balance,
            }),
            TxIngressError::Skipped => Ok(post_tx_response(response, true)),
            TxIngressError::Other(err) => {
                tracing::error!("API: {}", err);
                // we explicitly don't forward these to the user
                Err(ApiError::Internal { err })
            }
            TxIngressError::InvalidAnchor(anchor) => Err(ApiError::InvalidAnchor {
                err: format!("{err} (anchor: {anchor})"),
            }),
            TxIngressError::DatabaseError(ref db_err) => {
                tracing::error!("API: {}", err);
                Err(ApiError::Internal {
                    err: db_err.clone(),
                })
            }
            TxIngressError::ServiceUninitialized => {
                tracing::error!("API: {}", err);
                Err(ApiError::Internal {
                    err: err.to_string(),
                })
            }
            TxIngressError::CommitmentValidationError(commitment_validation_error) => {
                Err(ApiError::InvalidCommitment {
                    err: commitment_validation_error.to_string(),
                })
            }
            TxIngressError::InvalidLedger(_) => Err(ApiError::InvalidLedger {
                err: err.to_string(),
            }),
            TxIngressError::BalanceFetchError { address, reason } => {
                tracing::error!("API: Balance fetch error for {}: {}", address, reason);
                Err(ApiError::Unavailable {
                    err: format!("unable to verify balance for {address}"),
                    retry_after: NO_CANONICAL_CHAIN_RETRY_AFTER,
                })
            }
            TxIngressError::MempoolFull(reason) => {
                tracing::warn!("API: Mempool at capacity: {}", reason);
                Err(ApiError::Unavailable {
                    err: reason,
                    retry_after: MEMPOOL_FULL_RETRY_AFTER,
                })
            }
            TxIngressError::FundMisalignment(reason) => {
                tracing::debug!("Tx has invalid funding params: {}", reason);
                Err(ApiError::InvalidFee { err: reason })
            }
            TxIngressError::InvalidVersion { version, minimum } => {
                Err(ApiError::InvalidTransactionVersion { version, minimum })
            }
            TxIngressError::UpdateRewardAddressNotAllowed => {
                Err(ApiError::RewardAddressUpdateNotAllowed {
                    err: err.to_string(),
                })
            }
            TxIngressError::ZeroDataSize(_) => Err(ApiError::ZeroDataSize {
                err: err.to_string(),
            }),
            TxIngressError::PrefixSizeExceedsDataSize(_) => {
                Err(ApiError::PrefixSizeExceedsDataSize {
                    err: err.to_string(),
                })
            }
            TxIngressError::ChainIdMismatch { .. } => Err(ApiError::ChainIdMismatch {
                err: err.to_string(),
            }),
            TxIngressError::DataSizeExceedsMax { max_chunks, .. } => {
                Err(ApiError::DataSizeTooLarge {
                    err: err.to_string(),
                    max_bytes: max_chunks.saturating_mul(state.config.consensus.chunk_size),
                })
            }
        };
    }

    Ok(post_tx_response(response, false))
}

#[utoipa::path(
    get,
    path = "/v1/txs/{txId}",
    params(TxPath),
    operation_id = "getTx",
    summary = "Transaction",
    description = "One stored or pending transaction header.",
    responses(
        (status = 200, description = "The transaction.", body = irys_types::IrysTransactionResponse),
        (status = 400, description = "Problem (`INVALID_PATH_PARAMETER`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 404, description = "Problem (`NOT_FOUND`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 415, description = "Problem (`UNSUPPORTED_MEDIA_TYPE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 500, description = "Problem (`INTERNAL`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 503, description = "Problem (`UNAVAILABLE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json", headers(("Retry-After" = String, description = "Seconds to wait before the next try.")))
    )
)]
pub async fn get_transaction_api(
    state: web::Data<ApiState>,
    path: Path<TxPath>,
) -> Result<Json<IrysTransactionResponse>, ApiError> {
    let tx_id = path.tx_id;
    info!("Get tx by tx_id: {}", tx_id);
    get_transaction(&state, tx_id).await.map(Json)
}
/// Helper function to retrieve DataTransactionHeader from mdbx
pub async fn get_storage_transaction(
    state: &web::Data<ApiState>,
    tx_id: H256,
) -> Result<DataTransactionHeader, ApiError> {
    let database = state.db.clone();
    let opt = state
        .blocking_pools
        .database
        .run(move || database.view_eyre(|tx| database::tx_header_by_txid(tx, &tx_id)))
        .await?
        .map_err(|_| ApiError::Internal {
            err: String::from("db error while looking up Irys transaction"),
        })?;
    opt.ok_or(ApiError::ErrNoId {
        id: tx_id.to_string(),
        err: String::from("storage tx not found"),
    })
}

// Helper function to retrieve CommitmentTransaction from mdbx
pub async fn get_commitment_transaction(
    state: &web::Data<ApiState>,
    tx_id: H256,
) -> Result<CommitmentTransaction, ApiError> {
    let database = state.db.clone();
    let opt = state
        .blocking_pools
        .database
        .run(move || database.view_eyre(|tx| database::commitment_tx_by_txid(tx, &tx_id)))
        .await?
        .map_err(|_| ApiError::Internal {
            err: String::from("db error while looking up commitment transaction"),
        })?;
    opt.ok_or(ApiError::ErrNoId {
        id: tx_id.to_string(),
        err: String::from("commitment tx not found"),
    })
}

// Combined function to get either type of transaction
// it can retrieve both data or commitment txs
// from either mempool or mdbx
pub async fn get_transaction(
    state: &web::Data<ApiState>,
    tx_id: H256,
) -> Result<IrysTransactionResponse, ApiError> {
    // A failed read is not "not found": the caller would take it as final.
    let pooled = state
        .mempool_guard
        .get_commitment_txs(&[tx_id])
        .await
        .map_err(|e| ApiError::Internal {
            err: format!("mempool commitment tx lookup failed: {e:#}"),
        })?
        .remove(&tx_id);
    if let Some(tx) = pooled {
        return Ok(IrysTransactionResponse::Commitment(tx));
    }
    match get_commitment_transaction(state, tx_id).await {
        Ok(tx) => return Ok(IrysTransactionResponse::Commitment(tx)),
        Err(ApiError::ErrNoId { .. }) => {}
        Err(error) => return Err(error),
    }

    lookup_data_tx_header(state, tx_id)
        .await
        .map(IrysTransactionResponse::Storage)
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
#[derive(utoipa::ToSchema)]
pub struct TxOffset {
    #[schema(value_type = irys_types::openapi::DecimalString, required)]
    #[serde(default, with = "u64_stringify")]
    pub data_start_offset: u64,
}

// Modified to work only with storage transactions
#[utoipa::path(
    get,
    path = "/v1/txs/{txId}/local/data-start-offset",
    params(TxPath),
    operation_id = "getTxLocalDataStartOffset",
    summary = "Local data start offset",
    description = "Ledger offset where this node stored the transaction data.",
    responses(
        (status = 200, description = "Local data start offset.", body = TxOffset),
        (status = 400, description = "Problem (`INVALID_PATH_PARAMETER`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 404, description = "Problem (`NOT_FOUND`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 415, description = "Problem (`UNSUPPORTED_MEDIA_TYPE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 500, description = "Problem (`INTERNAL`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 503, description = "Problem (`UNAVAILABLE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json", headers(("Retry-After" = String, description = "Seconds to wait before the next try.")))
    )
)]
pub async fn get_tx_local_start_offset(
    state: web::Data<ApiState>,
    path: Path<TxPath>,
) -> Result<Json<TxOffset>, ApiError> {
    let tx_id = path.tx_id;
    info!("Get tx data metadata by tx_id: {}", tx_id);

    // Only works for storage transaction header
    // read storage tx from mempool or database
    let tx_header = get_storage_transaction(&state, tx_id).await?;
    let ledger = DataLedger::try_from(tx_header.ledger_id).map_err(|_| ApiError::Internal {
        err: String::from("invalid ledger id"),
    })?;

    let provider = state.chunk_provider.clone();
    let commitment = tx_header.data_commitment(&state.config.data_tree_geometry());
    let lookup = state
        .blocking_pools
        .chunk
        .run(move || provider.get_ledger_offsets_for_commitment(ledger, commitment))
        .await?;
    match lookup {
        Err(_error) => Err(ApiError::Internal {
            err: String::from("db error"),
        }),
        Ok(None) => Err(ApiError::ErrNoId {
            id: tx_id.to_string(),
            err: String::from("Transaction data isn't stored by this node"),
        }),
        Ok(Some(offsets)) => {
            let offset = offsets.first().copied().ok_or(ApiError::Internal {
                err: String::from("ChunkProvider error"), // the ChunkProvider should only return a Some if the vec has at least one element
            })?;
            Ok(Json(TxOffset {
                data_start_offset: offset,
            }))
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
#[derive(utoipa::ToSchema)]
pub struct PromotionStatus {
    #[schema(value_type = Option<irys_types::openapi::DecimalString>)]
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "option_u64_stringify"
    )]
    pub promotion_height: Option<u64>,
}

// TODO: REMOVE ME ONCE WE HAVE A GATEWAY
/// Returns whether or not a transaction has been promoted
/// by checking if the ingress_proofs field of the tx's header is `Some`,
///  which only occurs when it's been promoted.
#[utoipa::path(
    get,
    path = "/v1/txs/{txId}/promotion-status",
    params(TxPath),
    operation_id = "getTxPromotionStatus",
    summary = "Promotion status",
    description = "Height at which a data transaction was promoted, when it has been.",
    responses(
        (status = 200, description = "Promotion status.", body = PromotionStatus),
        (status = 400, description = "Problem (`INVALID_PATH_PARAMETER`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 404, description = "Problem (`NOT_FOUND`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 415, description = "Problem (`UNSUPPORTED_MEDIA_TYPE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 500, description = "Problem (`INTERNAL`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 503, description = "Problem (`UNAVAILABLE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json", headers(("Retry-After" = String, description = "Seconds to wait before the next try.")))
    )
)]
pub async fn get_tx_promotion_status(
    state: web::Data<ApiState>,
    path: Path<TxPath>,
) -> Result<Json<PromotionStatus>, ApiError> {
    get_tx_promotion_status_inner(state, path)
        .await
        .map(|promotion_height| Json(PromotionStatus { promotion_height }))
}

pub(crate) async fn get_tx_promotion_status_inner(
    state: web::Data<ApiState>,
    path: Path<TxPath>,
) -> Result<Option<u64>, ApiError> {
    let tx_id = path.tx_id;
    debug!("Get tx_is_promoted by tx_id: {}", tx_id);

    // DB metadata is authoritative; fetch it first
    let database = state.db.clone();
    let db_metadata = state
        .blocking_pools
        .database
        .run(move || {
            database.view_eyre(|db_tx| {
                irys_database::get_data_tx_metadata(db_tx, &tx_id)
                    .map_err(|e| eyre::eyre!("{:?}", e))
            })
        })
        .await?
        .map_err(|e| ApiError::Internal {
            err: format!("Database error: {}", e),
        })?;

    // `promoted_height` is written to the DB only at migration, so a
    // confirmed-but-unmigrated promotion lives only in the live mempool. Prefer
    // the DB value when present; otherwise fall back to the mempool (a DB row
    // may exist from the Submit migration with `promoted_height = None` while
    // the Publish block is still unmigrated).
    let promotion_height = match db_metadata.as_ref().and_then(|m| m.promoted_height) {
        Some(height) => Some(height),
        None => match state.mempool_guard.get_tx_metadata(&tx_id).await {
            Some(mempool_meta) => mempool_meta.promoted_height(),
            // No mempool entry: known (DB row exists) but not promoted, or
            // entirely unknown → 404.
            None if db_metadata.is_none() => {
                return Err(ApiError::ErrNoId {
                    id: tx_id.to_string(),
                    err: String::from("Unable to find tx"),
                });
            }
            None => None,
        },
    };

    Ok(promotion_height)
}

/// Read-only Submit-ledger ingress status for one data transaction.
///
/// `promotion_height` is the only evidence of promotion. Enough eligible
/// proofs leave it absent. `proof_requirements_met` is true when the producer's
/// proof selector can build a valid promotion set. It does not promise
/// inclusion in the next block.
/// The deficits overlap: do not add `remaining.total` and `remaining.assigned`.
///
/// Once promoted, `proofs`, `requirements`, `remaining`, `coverage`, and
/// `proof_requirements_met` are absent. Cached rows are not the historical
/// promotion set, and current configured requirements say nothing about the
/// gate the promotion actually passed.
///
/// While unpromoted, an empty cache is a confirmed empty set: `proofs` is
/// present, every count is zero, and `miners` is empty. A lookup failure is
/// HTTP 500. `requirements.assigned` is then the clamped assignee gate. That
/// gate can be lower than the configured value, and it is a different number
/// from `proofs.assigned`. With a known placement it is the largest per-slot
/// requirement. Without one it remains configured and assignee readiness is
/// unmet when the configured value is above zero.
///
/// Counts are this node's stored proofs for the data commitment, deduplicated by
/// the stored signer. Heights are decimal strings. Counts are JSON numbers.
/// Absent fields are omitted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::ToSchema)]
#[schema(
    description = "Ingress status of one data transaction, as this node sees it. The proof fields are absent once the transaction is promoted."
)]
pub struct IngressStatus {
    pub tx_id: H256,
    pub data_root: DataRoot,
    #[schema(value_type = irys_types::openapi::DecimalString)]
    #[serde(with = "u64_stringify")]
    pub as_of_block_height: u64,
    pub as_of_block_hash: H256,
    /// Block that promoted the transaction, or absent when it has not.
    #[schema(value_type = Option<irys_types::openapi::DecimalString>)]
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "option_u64_stringify"
    )]
    pub promotion_height: Option<u64>,
    /// Absent once promoted. Present, with zero counts, for a confirmed empty cache.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proofs: Option<IngressProofCounts>,
    /// Absent once promoted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requirements: Option<IngressProofPair>,
    /// Absent once promoted. `total` is the deficit at the least-covered chunk.
    /// `assigned` is the largest assignee deficit across touched slots. If placement
    /// is unknown, `assigned` is the configured assignee requirement.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remaining: Option<IngressProofPair>,
    /// Absent once promoted. Otherwise true when a valid promotion proof set exists.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proof_requirements_met: Option<bool>,
    /// Absent once promoted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coverage: Option<IngressCoverage>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::ToSchema)]
pub struct IngressCoverage {
    pub lowest_chunk_coverage: u32,
    pub required: u32,
    pub assignees_required: u32,
    pub assigned_slots: Vec<AssignedSlotIngressProofs>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::ToSchema)]
pub struct AssignedSlotIngressProofs {
    pub slot_index: u32,
    pub chunk_start: u32,
    pub chunk_end: u32,
    pub assignees: Vec<IrysAddress>,
    pub proofs: Vec<IrysAddress>,
}

impl From<ingress_status::IngressCoverage> for IngressCoverage {
    fn from(coverage: ingress_status::IngressCoverage) -> Self {
        Self {
            lowest_chunk_coverage: saturating_u32(coverage.lowest_chunk_coverage),
            required: saturating_u32(coverage.required),
            assignees_required: saturating_u32(coverage.assignees_required),
            assigned_slots: coverage
                .assigned_slots
                .into_iter()
                .map(|slot| AssignedSlotIngressProofs {
                    slot_index: saturating_u32(slot.slot_index),
                    chunk_start: slot.chunk_start,
                    chunk_end: slot.chunk_end,
                    assignees: slot.assignees,
                    proofs: slot.proofs,
                })
                .collect(),
        }
    }
}

/// Counts derived from [`IngressProofCounts::miners`].
///
/// `eligible` is the pool promotion would draw from before truncating it to
/// `requirements.total`. `miners` is one row per observed signer, in
/// first-seen cache order. `eligible: true` is an active proof. `eligible:
/// false` is stored but does not qualify. Miners who have not stored a proof
/// on this node are absent, so a deficit stays a count.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::ToSchema)]
#[schema(
    description = "Counts of the ingress proofs this node has stored, one per signer. A signer is eligible when its proof is active."
)]
pub struct IngressProofCounts {
    pub observed: u32,
    pub assigned: u32,
    pub unassigned: u32,
    pub eligible: u32,
    pub eligible_assigned: u32,
    pub eligible_unassigned: u32,
    #[schema(value_type = Vec<crate::openapi::IngressProofSigner>)]
    pub miners: Vec<IngressProofSigner>,
}

/// `requirements` and `remaining` share this shape.
///
/// On `requirements`, `assigned` is the assignee gate. On `remaining`, both
/// fields are deficits against the eligible counts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::ToSchema)]
pub struct IngressProofPair {
    pub total: u32,
    pub assigned: u32,
}

struct CanonicalTip {
    height: u64,
    hash: H256,
    timestamp: UnixTimestamp,
    epoch: Arc<EpochSnapshot>,
}

/// GET /v1/txs/{tx_id}/ingress-status
///
/// Header lookup, then one canonical-tip read (height, hash, timestamp, epoch
/// snapshot), then promotion on that tip's branch. The proof cache is read only
/// when the transaction has not been promoted. `as_of_block_*` is that tip.
/// Counts treat it as the parent of the block that would be produced now.
#[utoipa::path(
    get,
    path = "/v1/txs/{txId}/ingress-status",
    params(TxPath),
    operation_id = "getTxIngressStatus",
    summary = "Ingress status",
    description = "Ingress proofs this node has stored for a data transaction.",
    responses(
        (status = 200, description = "Ingress status.", body = IngressStatus),
        (status = 400, description = "Problem (`INVALID_PATH_PARAMETER`, `TX_NOT_PROMOTABLE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 404, description = "Problem (`NOT_FOUND`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 415, description = "Problem (`UNSUPPORTED_MEDIA_TYPE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 500, description = "Problem (`INTERNAL`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 503, description = "Problem (`UNAVAILABLE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json", headers(("Retry-After" = String, description = "Seconds to wait before the next try.")))
    )
)]
pub async fn get_tx_ingress_status(
    state: web::Data<ApiState>,
    path: Path<TxPath>,
) -> Result<Json<IngressStatus>, ApiError> {
    let tx_id = path.tx_id;
    debug!("Get ingress status by tx_id: {}", tx_id);

    let header = lookup_data_tx_header(&state, tx_id).await?;
    // Only Publish-targeting txs are promoted. A term-ledger tx would report
    // proofs and deficits for a promotion that cannot happen.
    if header.ledger_id != u32::from(DataLedger::Publish) {
        return Err(ApiError::TxNotPromotable {
            err: format!(
                "tx {tx_id} targets ledger {}, not Publish; it is never promoted",
                header.ledger_id
            ),
        });
    }
    let tip = read_canonical_tip(&state)?;
    // Publish membership on the tip's branch, the check the selector uses. The
    // header's `promoted_height` is a branch-variant local hint.
    let config = state.config.clone();
    let block_tree = state.block_tree.clone();
    let database = state.db.clone();
    let epoch = tip.epoch.clone();
    let parent_height = tip.height;
    let parent_hash = tip.hash;
    let requirement_timestamp = child_requirement_timestamp(tip.timestamp)?;
    let read_header = header.clone();
    let assessment = state
        .blocking_pools
        .database
        .run(move || -> Result<_, ApiError> {
            let promotion_height = ingress_status::canonical_promotion_height(
                tx_id,
                parent_hash,
                parent_height,
                &config,
                &block_tree,
                &database,
            )
            .map_err(|e| ApiError::Internal {
                err: format!("promotion lookup failed: {e:#}"),
            })?;
            if let Some(height) = promotion_height {
                return Ok(Ok(height));
            }
            let query = IngressStatusQuery {
                parent_height,
                requirement_timestamp,
                block_tree: &block_tree,
                db: &database,
                config: &config,
                epoch_snapshot: &epoch,
            };
            ingress_status::load_submit_ingress_assessment(&read_header, &query)
                .map_err(|e| ApiError::Internal {
                    err: format!("ingress status assessment failed: {e:#}"),
                })
                .map(Err)
        })
        .await??;

    // A sufficient eligible count is not promotion. Only a recorded height is.
    let status = match assessment {
        Ok(height) => promoted_ingress_status(&header, &tip, height),
        Err(assessment) => unpromoted_ingress_status(&header, &tip, &assessment),
    };

    Ok(Json(status))
}

/// Mempool first, then the database. A read error is an internal failure.
/// Both stores missing the header is 404. A commitment id is not a data tx.
async fn lookup_data_tx_header(
    state: &web::Data<ApiState>,
    tx_id: H256,
) -> Result<DataTransactionHeader, ApiError> {
    match state.mempool_guard.get_data_txs(&[tx_id]).await {
        Ok(mut found) => {
            if let Some(header) = found.remove(&tx_id) {
                return Ok(header);
            }
        }
        Err(e) => {
            return Err(ApiError::Internal {
                err: format!("mempool data tx lookup failed: {e:#}"),
            });
        }
    }

    let database = state.db.clone();
    state
        .blocking_pools
        .database
        .run(move || database.view_eyre(|tx| database::tx_header_by_txid(tx, &tx_id)))
        .await?
        .map_err(|e| ApiError::Internal {
            err: format!("data tx header lookup failed: {e:#}"),
        })?
        .ok_or(ApiError::ErrNoId {
            id: tx_id.to_string(),
            err: String::from("storage tx not found"),
        })
}

fn read_canonical_tip(state: &ApiState) -> Result<CanonicalTip, ApiError> {
    let block_tree = state.block_tree.read();
    let tip = block_tree
        .canonical_tip()
        .ok_or(ApiError::EmptyCanonicalChain)?;
    let hash = tip.block_hash();
    let epoch = block_tree
        .get_epoch_snapshot(&hash)
        .ok_or_else(|| ApiError::Internal {
            err: format!("missing epoch snapshot for canonical tip {hash}"),
        })?;
    Ok(CanonicalTip {
        height: tip.height(),
        hash,
        timestamp: tip.header().timestamp_secs(),
        epoch,
    })
}

/// Timestamp the next block would carry if it were produced now.
///
/// Hardfork rules switch on wall-clock time. This does not sleep: when
/// the clock is already past the parent second, that reading is used.
/// Otherwise the parent second plus one, including when the two seconds match.
fn child_requirement_timestamp(parent: UnixTimestamp) -> Result<UnixTimestamp, ApiError> {
    let now = UnixTimestamp::now().map_err(|e| ApiError::Internal {
        err: format!("system clock error: {e}"),
    })?;
    if now.as_secs() > parent.as_secs() {
        Ok(now)
    } else {
        Ok(UnixTimestamp::from_secs(parent.as_secs().saturating_add(1)))
    }
}

fn promoted_ingress_status(
    header: &DataTransactionHeader,
    tip: &CanonicalTip,
    promotion_height: u64,
) -> IngressStatus {
    IngressStatus {
        tx_id: header.id,
        data_root: header.data_root,
        as_of_block_height: tip.height,
        as_of_block_hash: tip.hash,
        promotion_height: Some(promotion_height),
        proofs: None,
        requirements: None,
        remaining: None,
        proof_requirements_met: None,
        coverage: None,
    }
}

fn unpromoted_ingress_status(
    header: &DataTransactionHeader,
    tip: &CanonicalTip,
    assessment: &IngressProofAssessment,
) -> IngressStatus {
    IngressStatus {
        tx_id: header.id,
        data_root: header.data_root,
        as_of_block_height: tip.height,
        as_of_block_hash: tip.hash,
        promotion_height: None,
        proofs: Some(IngressProofCounts {
            observed: saturating_u32(assessment.observed()),
            assigned: saturating_u32(assessment.assigned()),
            unassigned: saturating_u32(assessment.unassigned()),
            eligible: saturating_u32(assessment.eligible()),
            eligible_assigned: saturating_u32(assessment.eligible_assigned()),
            eligible_unassigned: saturating_u32(assessment.eligible_unassigned()),
            miners: assessment.signers.clone(),
        }),
        requirements: Some(IngressProofPair {
            total: saturating_u32(assessment.required_total),
            assigned: saturating_u32(assessment.required_assigned),
        }),
        remaining: Some(IngressProofPair {
            total: saturating_u32(assessment.remaining_total()),
            assigned: saturating_u32(assessment.remaining_assigned()),
        }),
        proof_requirements_met: Some(assessment.proof_requirements_met()),
        coverage: assessment.coverage.clone().map(Into::into),
    }
}

/// GET /v1/txs/{tx_id}/status
/// Returns the current status of a transaction
#[utoipa::path(
    get,
    path = "/v1/txs/{txId}/status",
    params(TxPath),
    operation_id = "getTxStatus",
    summary = "Transaction status",
    description = "Pending, confirmed, or finalized.",
    responses(
        (status = 200, description = "Transaction status.", body = irys_types::TransactionStatusResponse),
        (status = 400, description = "Problem (`INVALID_PATH_PARAMETER`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 404, description = "Problem (`NOT_FOUND`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 415, description = "Problem (`UNSUPPORTED_MEDIA_TYPE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 500, description = "Problem (`INTERNAL`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 503, description = "Problem (`UNAVAILABLE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json", headers(("Retry-After" = String, description = "Seconds to wait before the next try.")))
    )
)]
pub async fn get_tx_status(
    state: web::Data<ApiState>,
    path: Path<TxPath>,
) -> Result<Json<irys_types::TransactionStatusResponse>, ApiError> {
    let tx_id = path.tx_id;
    info!("Get tx status by tx_id: {}", tx_id);

    let current_head_height = {
        // Get current head height from the block tree
        let block_tree = state.block_tree.read();
        let tip_block =
            block_tree
                .get_block(&block_tree.tip)
                .ok_or_else(|| ApiError::Internal {
                    err: "Unable to get block tree tip".to_owned(),
                })?;
        tip_block.height
    };

    // Load metadata from DB (if present) - check both data and commitment transactions metadata
    let database = state.db.clone();
    let (db_metadata, latest_indexed_height) = state
        .blocking_pools
        .database
        .run(move || {
            database.view_eyre(|db_tx| {
                let data_metadata = irys_database::get_data_tx_metadata(db_tx, &tx_id)
                    .map_err(|e| eyre::eyre!("{:?}", e))?;
                let commitment_metadata = irys_database::get_commitment_tx_metadata(db_tx, &tx_id)
                    .map_err(|e| eyre::eyre!("{:?}", e))?;
                Ok((
                    irys_actors::db_metadata_to_tx_metadata(commitment_metadata, data_metadata),
                    irys_database::block_index_latest_height(db_tx)?,
                ))
            })
        })
        .await?
        .map_err(|e| ApiError::Internal {
            err: format!("Database error: {}", e),
        })?;

    let mempool_metadata = state.mempool_guard.get_tx_metadata(&tx_id).await;
    let in_mempool =
        mempool_metadata.is_some() || state.mempool_guard.is_recent_valid_tx(&tx_id).await;
    let status = irys_actors::compute_transaction_status(
        db_metadata,
        mempool_metadata,
        in_mempool,
        latest_indexed_height,
        current_head_height,
    );

    match status {
        Some(status) => Ok(Json(status)),
        None => Err(ApiError::ErrNoId {
            id: tx_id.to_string(),
            err: "Transaction not found".to_owned(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use irys_types::{
        DataTransactionHeaderV1, DataTransactionHeaderV1WithMetadata, DataTransactionMetadata,
        IrysAddress, Signable as _,
    };
    use proptest::prelude::*;

    #[actix_web::test]
    async fn transaction_post_success_forms_preserve_legacy_behavior() {
        use actix_web::{body::to_bytes, http::StatusCode};

        for already_processed in [false, true] {
            assert_eq!(
                post_tx_response(PostTxResponse::NoContent, already_processed).status(),
                StatusCode::NO_CONTENT
            );
        }
        assert_eq!(
            post_tx_response(PostTxResponse::Legacy, false).status(),
            StatusCode::OK
        );
        let already_processed = post_tx_response(PostTxResponse::Legacy, true);
        assert_eq!(already_processed.status(), StatusCode::OK);
        let body = to_bytes(already_processed.into_body())
            .await
            .expect("response body");
        assert!(!body.is_empty());
    }

    proptest! {
        #[test]
        fn closed_data_transaction_round_trip_preserves_value_and_signing_hash(
            id: [u8; 32],
            anchor: [u8; 32],
            root: [u8; 32],
            data_size: u64,
            prefix_size: u64,
            chain_id: u64,
            ledger_id: u32,
            fee: u64,
            metadata_format: u8,
            has_perm_fee: bool,
        ) {
            let mut domain = DataTransactionHeader::default();
            domain.id = H256(id);
            domain.anchor = H256(anchor);
            domain.data_root = DataRoot(H256(root));
            domain.data_size = data_size;
            domain.prefix_size = prefix_size;
            domain.chain_id = chain_id;
            domain.ledger_id = ledger_id;
            domain.term_fee = BoundedFee::from_u64(fee);
            domain.metadata_format = metadata_format;
            domain.perm_fee = has_perm_fee.then(|| BoundedFee::from_u64(fee.wrapping_add(1)));

            let json = serde_json::to_value(&domain).expect("serialize domain transaction");
            let request: DataTransactionRequest =
                serde_json::from_value(json).expect("parse closed transaction");
            let round_trip = DataTransactionHeader::try_from(request).expect("convert transaction");

            prop_assert!(domain.eq_tx(&round_trip));
            prop_assert_eq!(domain.signature_hash(), round_trip.signature_hash());
        }
    }

    fn header(tx_id: H256, data_root: H256) -> DataTransactionHeader {
        DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1 {
                id: tx_id,
                data_root: DataRoot(data_root),
                ledger_id: u32::from(DataLedger::Submit),
                ..Default::default()
            },
            metadata: DataTransactionMetadata::new(),
        })
    }

    fn tip(height: u64) -> CanonicalTip {
        CanonicalTip {
            height,
            hash: H256::repeat_byte(7),
            timestamp: UnixTimestamp::from_secs(1_700_000_000),
            epoch: Arc::new(EpochSnapshot::default()),
        }
    }

    fn signer(byte: u8, assigned: bool, eligible: bool) -> IngressProofSigner {
        IngressProofSigner {
            address: IrysAddress::repeat_byte(byte),
            assigned,
            eligible,
        }
    }

    fn partial_assessment() -> IngressProofAssessment {
        IngressProofAssessment {
            required_total: 6,
            required_assigned: 2,
            coverage: Some(
                serde_json::from_value(serde_json::json!({
                    "lowestChunkCoverage": 4,
                    "required": 6,
                    "assigneesRequired": 2,
                    "assignedSlots": [{
                        "slotIndex": 7,
                        "chunkStart": 0,
                        "chunkEnd": 10,
                        "assignees": [
                            IrysAddress::repeat_byte(1),
                            IrysAddress::repeat_byte(2)
                        ],
                        "proofs": [IrysAddress::repeat_byte(1)]
                    }]
                }))
                .expect("coverage"),
            ),
            signers: vec![
                signer(1, true, true),
                signer(2, true, true),
                signer(3, false, true),
                signer(4, false, true),
                signer(5, false, false),
            ],
            selector_ready: false,
        }
    }

    #[test]
    fn ingress_status_json_contract_omits_absent_members() {
        let tx_id = H256::repeat_byte(1);
        let data_root = H256::repeat_byte(2);
        let header = header(tx_id, data_root);
        let as_of = tip(33_957);

        let awaiting = unpromoted_ingress_status(&header, &as_of, &partial_assessment());
        assert!(awaiting.promotion_height.is_none());
        assert_eq!(awaiting.proof_requirements_met, Some(false));

        let value = serde_json::to_value(&awaiting).expect("serialize");
        assert_eq!(value["txId"], serde_json::to_value(tx_id).unwrap());
        assert_eq!(value["dataRoot"], serde_json::to_value(data_root).unwrap());
        assert_eq!(value["asOfBlockHeight"], "33957");
        assert!(value["asOfBlockHash"].is_string());
        assert!(value.get("promotionHeight").is_none());
        assert!(value.get("tx_id").is_none());
        assert_eq!(value["proofs"]["observed"], 5);
        assert_eq!(value["proofs"]["assigned"], 2);
        assert_eq!(value["proofs"]["unassigned"], 3);
        assert_eq!(value["proofs"]["eligible"], 4);
        assert_eq!(value["proofs"]["eligibleAssigned"], 2);
        assert_eq!(value["proofs"]["eligibleUnassigned"], 2);
        let miners = value["proofs"]["miners"].as_array().expect("miners");
        assert_eq!(miners.len(), 5);
        assert_eq!(
            miners
                .iter()
                .filter(|miner| miner["eligible"].as_bool() == Some(true))
                .count(),
            4
        );
        assert!(miners.iter().all(|miner| {
            miner["address"].is_string()
                && miner["assigned"].is_boolean()
                && miner["eligible"].is_boolean()
        }));
        assert_eq!(miners[0]["assigned"], true);
        assert_eq!(miners[4]["eligible"], false);
        assert_eq!(value["requirements"]["total"], 6);
        assert_eq!(value["requirements"]["assigned"], 2);
        assert_eq!(value["remaining"]["total"], 2);
        assert_eq!(value["remaining"]["assigned"], 1);
        assert_eq!(value["proofRequirementsMet"], false);
        assert!(value.get("copies").is_none());
        assert_eq!(value["coverage"]["lowestChunkCoverage"], 4);
        assert_eq!(value["coverage"]["required"], 6);
        assert_eq!(value["coverage"]["assigneesRequired"], 2);
        assert_eq!(value["coverage"]["assignedSlots"][0]["slotIndex"], 7);
        assert_eq!(value["coverage"]["assignedSlots"][0]["chunkStart"], 0);
        assert_eq!(value["coverage"]["assignedSlots"][0]["chunkEnd"], 10);
        assert_eq!(
            value["coverage"]["assignedSlots"][0]["assignees"][0],
            serde_json::to_value(IrysAddress::repeat_byte(1)).unwrap()
        );
        assert_eq!(
            value["coverage"]["assignedSlots"][0]["proofs"][0],
            serde_json::to_value(IrysAddress::repeat_byte(1)).unwrap()
        );

        let parsed: IngressStatus = serde_json::from_value(value).expect("round trip");
        assert_eq!(parsed, awaiting);

        // Eligible counts do not imply promotion. The assembler leaves the
        // height absent; the handler sets it only from a promotion record.
        let met = IngressProofAssessment {
            required_total: 1,
            required_assigned: 0,
            coverage: Some(
                serde_json::from_value(serde_json::json!({
                    "lowestChunkCoverage": 1,
                    "required": 1,
                    "assigneesRequired": 0,
                    "assignedSlots": []
                }))
                .expect("coverage"),
            ),
            signers: vec![signer(9, false, true)],
            selector_ready: true,
        };
        let ready = unpromoted_ingress_status(&header, &as_of, &met);
        assert!(ready.promotion_height.is_none());
        assert_eq!(ready.proof_requirements_met, Some(true));
        assert_eq!(ready.remaining.as_ref().unwrap().total, 0);
        assert_eq!(
            serde_json::to_value(ready).expect("serialize")["coverage"]["lowestChunkCoverage"],
            1
        );

        let promoted = promoted_ingress_status(&header, &tip(33_958), 33_958);
        assert_eq!(promoted.promotion_height, Some(33_958));
        assert!(promoted.proofs.is_none());
        assert!(promoted.requirements.is_none());
        assert!(promoted.remaining.is_none());
        assert!(promoted.proof_requirements_met.is_none());
        assert!(promoted.coverage.is_none());

        let promoted_json = serde_json::to_value(&promoted).expect("serialize promoted");
        assert_eq!(promoted_json["promotionHeight"], "33958");
        assert_eq!(promoted_json["asOfBlockHeight"], "33958");
        assert!(promoted_json.get("proofs").is_none());
        assert!(
            promoted_json.get("miners").is_none(),
            "miner attribution is inside proofs and is absent once promoted"
        );
        assert!(promoted_json.get("remaining").is_none());
        assert!(promoted_json.get("proofRequirementsMet").is_none());
        assert!(promoted_json.get("requirements").is_none());
        assert!(promoted_json.get("coverage").is_none());
        assert!(promoted_json.get("copies").is_none());
        let promoted_parsed: IngressStatus =
            serde_json::from_value(promoted_json).expect("promoted round trip");
        assert_eq!(promoted_parsed, promoted);
    }

    #[test]
    fn ingress_status_child_timestamp_is_strictly_after_the_parent() {
        let now = UnixTimestamp::now().expect("system clock");
        let future = UnixTimestamp::from_secs(now.as_secs().saturating_add(10_000));
        let after_future = child_requirement_timestamp(future).expect("system clock");
        assert_eq!(after_future.as_secs(), future.as_secs().saturating_add(1));

        let past = UnixTimestamp::from_secs(now.as_secs().saturating_sub(10_000));
        let after_past = child_requirement_timestamp(past).expect("system clock");
        assert!(after_past.as_secs() > past.as_secs());
    }
}
