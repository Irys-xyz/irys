use crate::ApiState;
use crate::error::{ApiError, ApiStatusResponse};
use crate::routes::tx_ingress::{MEMPOOL_REPLY_TIMEOUT, ingest_via_mempool};
use crate::routes::{MAX_UNPACK_CHUNKS, UNPACK_GATE};
use actix_web::{
    HttpResponse, Result,
    web::{self, Json},
};
use awc::http::StatusCode;
use irys_actors::ingress_status::{
    self, IngressProofAssessment, IngressProofSigner, IngressStatusQuery,
};
use irys_actors::{
    block_discovery::{get_commitment_tx_in_parallel, get_data_tx_in_parallel},
    block_tree_service,
    mempool_service::{MempoolServiceMessage, TxIngressError},
};
use irys_database::{
    canonical_header_at_height, canonical_submit_height, database, db::IrysDatabaseExt as _,
};
use irys_domain::EpochSnapshot;
use irys_types::{
    Base64, CommitmentTransaction, DataLedger, DataTransactionHeader, DataTransactionLedger,
    DataTreeRoot, H256, IrysBlockHeader, IrysTransactionResponse, TX_RECEIPT_GEOMETRY, TxReceipt,
    TxRootAnchor, UnixTimestamp,
    data_tree::{DataPath, segment_range_proof_from_chunk_proofs},
    option_u64_stringify, u64_stringify, verify_tx_receipt_against_anchor,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tracing::{debug, info};

/// The receipt endpoint uses the existing internal response limit of 64 chunks.
pub const MAX_TX_RECEIPT_LENGTH: u64 = MAX_UNPACK_CHUNKS * TX_RECEIPT_GEOMETRY.chunk_size();

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReceiptLedger {
    Submit,
    Publish,
}

impl From<ReceiptLedger> for DataLedger {
    fn from(value: ReceiptLedger) -> Self {
        match value {
            ReceiptLedger::Submit => Self::Submit,
            ReceiptLedger::Publish => Self::Publish,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize)]
pub struct TxReceiptQuery {
    pub ledger: ReceiptLedger,
    pub length: Option<u64>,
}

/// GET /v1/tx/{tx_id}/receipt?ledger={submit|publish}[&length=n]
pub async fn get_tx_receipt(
    state: web::Data<ApiState>,
    path: web::Path<H256>,
    query: web::Query<TxReceiptQuery>,
) -> Result<Json<TxReceipt>, ApiError> {
    let tx_id = path.into_inner();
    let query = query.into_inner();
    let ledger = DataLedger::from(query.ledger);
    let tx = lookup_data_tx_header(&state, tx_id).await?;
    let receipt = build_tx_receipt(&state, ledger, &tx, query.length).await?;
    Ok(Json(receipt))
}

fn validated_receipt_length(
    tx: &DataTransactionHeader,
    requested_length: Option<u64>,
) -> Result<u64, ApiError> {
    let minimum_length = requested_length.unwrap_or(tx.prefix_size);
    if minimum_length < tx.prefix_size {
        return Err(ApiError::Custom(format!(
            "length {minimum_length} is less than prefix_size {}",
            tx.prefix_size
        )));
    }
    if minimum_length > tx.data_size {
        return Err(ApiError::Custom(format!(
            "length {minimum_length} exceeds data_size {}",
            tx.data_size
        )));
    }
    if minimum_length > MAX_TX_RECEIPT_LENGTH {
        return Err(ApiError::Custom(format!(
            "length {minimum_length} exceeds the receipt limit {MAX_TX_RECEIPT_LENGTH}"
        )));
    }
    Ok(minimum_length)
}

async fn build_tx_receipt(
    state: &web::Data<ApiState>,
    ledger: DataLedger,
    tx: &DataTransactionHeader,
    requested_length: Option<u64>,
) -> Result<TxReceipt, ApiError> {
    if state.config.data_tree_geometry() != TX_RECEIPT_GEOMETRY {
        return Err(ApiError::Internal {
            err: String::from("the node does not use the receipt protocol geometry"),
        });
    }

    // Reject invalid lengths before canonical header, ledger header, or chunk storage reads.
    let minimum_length = validated_receipt_length(tx, requested_length)?;

    let height =
        canonical_receipt_height(state, ledger, tx.id)?.ok_or_else(|| ApiError::ErrNoId {
            id: tx.id.to_string(),
            err: format!("transaction is not included in the {ledger:?} ledger"),
        })?;
    let block = canonical_block_at_height(state, height)?.ok_or_else(|| ApiError::ErrNoId {
        id: tx.id.to_string(),
        err: format!("canonical inclusion block at height {height} is not available"),
    })?;
    let ledger_entry = block
        .data_ledgers
        .iter()
        .find(|entry| entry.ledger_id == u32::from(ledger))
        .ok_or_else(|| ApiError::Internal {
            err: format!("inclusion block has no {ledger:?} ledger"),
        })?;
    let leaf_index = ledger_entry
        .tx_ids
        .iter()
        .position(|tx_id| *tx_id == tx.id)
        .ok_or_else(|| ApiError::ErrNoId {
            id: tx.id.to_string(),
            err: format!("transaction is not in the {ledger:?} inclusion block"),
        })?;
    let receipt_leaf_index = u32::try_from(leaf_index).map_err(|_| ApiError::Internal {
        err: String::from("transaction position does not fit in a receipt"),
    })?;
    let receipt_leaf_count =
        u32::try_from(ledger_entry.tx_ids.len()).map_err(|_| ApiError::Internal {
            err: String::from("transaction count does not fit in a receipt"),
        })?;
    let headers = get_data_tx_in_parallel(
        ledger_entry.tx_ids.iter().copied().collect(),
        &state.mempool_guard,
        &state.db,
    )
    .await
    .map_err(|error| ApiError::Internal {
        err: format!("cannot load inclusion block transaction headers: {error:#}"),
    })?;
    let (tx_root, tx_paths) = DataTransactionLedger::merklize_tx_root(
        ledger_entry.ledger_id,
        &headers,
        TX_RECEIPT_GEOMETRY.chunk_size(),
    )
    .map_err(|error| ApiError::Internal {
        err: format!("cannot build transaction path: {error}"),
    })?;
    if tx_root != ledger_entry.tx_root {
        return Err(ApiError::Internal {
            err: String::from("rebuilt transaction root does not match the block header"),
        });
    }
    let tx_proof = tx_paths.get(leaf_index).ok_or_else(|| ApiError::Internal {
        err: String::from("rebuilt transaction path is missing"),
    })?;
    let block_chunk_offset = if leaf_index == 0 {
        0
    } else {
        tx_paths[leaf_index - 1]
            .last_chunk_index
            .checked_add(1)
            .ok_or_else(|| ApiError::Internal {
                err: String::from("transaction chunk offset overflows u64"),
            })?
    };
    let previous_total_chunks = if height == 0 {
        0
    } else {
        let previous = block_tree_service::get_block_header(
            &state.block_tree,
            &state.db,
            block.previous_block_hash,
            false,
        )
        .map_err(|error| ApiError::Internal {
            err: format!("cannot load receipt parent by hash: {error:#}"),
        })?
        .ok_or_else(|| ApiError::Internal {
            err: format!(
                "parent block {} is not available",
                block.previous_block_hash
            ),
        })?;
        previous
            .data_ledgers
            .iter()
            .find(|entry| entry.ledger_id == u32::from(ledger))
            .map_or(0, |entry| entry.total_chunks)
    };

    let (bytes, range_proof) = if minimum_length == 0 {
        (None, None)
    } else {
        let geometry = TX_RECEIPT_GEOMETRY;
        let segment_count = minimum_length.div_ceil(geometry.segment_size());
        let covered_length = tx
            .data_size
            .min(segment_count.saturating_mul(geometry.segment_size()));
        let last_chunk_index = u32::try_from(
            (segment_count - 1) / u64::from(geometry.segments_per_chunk()),
        )
        .map_err(|_| ApiError::Internal {
            err: String::from("receipt chunk index does not fit in u32"),
        })?;
        let commitment = tx.data_commitment(&geometry);
        let chunk_count = usize::try_from(last_chunk_index)
            .ok()
            .and_then(|last| last.checked_add(1))
            .ok_or_else(|| ApiError::Internal {
                err: String::from("receipt chunk count does not fit this server"),
            })?;
        let covered_length = usize::try_from(covered_length).map_err(|_| ApiError::Internal {
            err: String::from("receipt length does not fit this server"),
        })?;
        let provider = Arc::clone(&state.chunk_provider);
        let tx_id = tx.id;
        let data_size = tx.data_size;

        // Unpacking is CPU-bound. Share one gate with `/internal/chunks` and keep all chunk reads,
        // unpacking, and range-proof work off the Actix worker.
        let _permit = UNPACK_GATE
            .acquire()
            .await
            .map_err(|error| ApiError::Internal {
                err: error.to_string(),
            })?;
        web::block(move || {
            let mut chunks = Vec::with_capacity(chunk_count);
            for chunk_index in 0..=last_chunk_index {
                let chunk = provider
                    .get_unpacked_chunk_by_commitment(ledger, commitment, chunk_index.into())
                    .map_err(|error| ApiError::Internal {
                        err: format!("cannot read receipt chunk {chunk_index}: {error:#}"),
                    })?
                    .ok_or_else(|| ApiError::ErrNoId {
                        id: tx_id.to_string(),
                        err: format!(
                            "transaction data chunk {chunk_index} is not stored by this node"
                        ),
                    })?;
                chunks.push(chunk);
            }
            let first = chunks.first().expect("a non-empty receipt has one chunk");
            let last = chunks.last().expect("a non-empty receipt has one chunk");
            let tree_commitment: irys_types::data_tree::RawDataCommitment = commitment.into();
            let proof = segment_range_proof_from_chunk_proofs(
                &geometry,
                &tree_commitment,
                data_size,
                0,
                segment_count,
                first.bytes.as_ref(),
                &DataPath::from_database(first.data_path.as_ref().to_vec()),
                last.bytes.as_ref(),
                &DataPath::from_database(last.data_path.as_ref().to_vec()),
            )
            .map_err(|error| ApiError::Internal {
                err: format!("stored chunks cannot build a receipt proof: {error}"),
            })?;
            let mut covered = Vec::with_capacity(covered_length);
            for chunk in chunks {
                covered.extend_from_slice(chunk.bytes.as_ref());
            }
            covered.truncate(covered_length);
            Ok::<_, ApiError>((Some(Base64(covered)), Some(Base64(proof.into_bytes()))))
        })
        .await
        .map_err(|error| ApiError::Internal {
            err: format!("receipt chunk job failed: {error}"),
        })??
    };

    let receipt = TxReceipt {
        block_hash: block.block_hash(),
        ledger_id: u32::from(ledger),
        tx_id: tx.id,
        leaf_index: receipt_leaf_index,
        leaf_count: receipt_leaf_count,
        data_tree_root: tx.data_tree_root,
        data_size: tx.data_size,
        prefix_size: tx.prefix_size,
        metadata_format: tx.metadata_format,
        block_chunk_offset,
        previous_total_chunks,
        tx_path: Base64(tx_proof.proof.clone()),
        bytes,
        range_proof,
    };
    verify_tx_receipt_against_anchor(
        &receipt,
        &TxRootAnchor {
            block_hash: block.block_hash(),
            ledger_id: ledger_entry.ledger_id,
            tx_root: ledger_entry.tx_root,
            total_chunks: ledger_entry.total_chunks,
            previous_total_chunks,
        },
    )
    .map_err(|error| ApiError::Internal {
        err: format!("built receipt failed verification: {error}"),
    })?;
    Ok(receipt)
}

fn canonical_receipt_height(
    state: &ApiState,
    ledger: DataLedger,
    tx_id: H256,
) -> Result<Option<u64>, ApiError> {
    let (tip_hash, tip_height, live_submit_height) = {
        let tree = state.block_tree.read();
        let (chain, _) = tree.get_canonical_chain();
        let tip = chain.last().ok_or(ApiError::EmptyCanonicalChain)?;
        let submit_height = (ledger == DataLedger::Submit).then(|| {
            chain.iter().rev().find_map(|entry| {
                entry
                    .header()
                    .get_data_ledger_tx_ids_ordered(DataLedger::Submit)
                    .is_some_and(|tx_ids| tx_ids.contains(&tx_id))
                    .then_some(entry.height())
            })
        });
        (tip.block_hash(), tip.height(), submit_height.flatten())
    };

    match ledger {
        DataLedger::Publish => ingress_status::canonical_promotion_height(
            tx_id,
            tip_hash,
            tip_height,
            &state.config,
            &state.block_tree,
            &state.db,
        )
        .map_err(|error| ApiError::Internal {
            err: format!("canonical Publish lookup failed: {error:#}"),
        }),
        DataLedger::Submit => {
            if live_submit_height.is_some() {
                return Ok(live_submit_height);
            }
            state
                .db
                .view_eyre(|db_tx| canonical_submit_height(db_tx, &tx_id, tip_height))
                .map_err(|error| ApiError::Internal {
                    err: format!("canonical Submit lookup failed: {error:#}"),
                })
        }
        _ => Ok(None),
    }
}

fn canonical_block_at_height(
    state: &ApiState,
    height: u64,
) -> Result<Option<IrysBlockHeader>, ApiError> {
    if let Some(header) = state
        .block_tree
        .read()
        .get_canonical_chain()
        .0
        .iter()
        .find(|entry| entry.height() == height)
        .map(|entry| entry.header().as_ref().clone())
    {
        return Ok(Some(header));
    }
    state
        .db
        .view_eyre(|db_tx| canonical_header_at_height(db_tx, height))
        .map_err(|error| ApiError::Internal {
            err: format!("cannot read canonical block at height {height}: {error:#}"),
        })
}

/// Handles the HTTP POST request for adding a transaction to the mempool.
/// This function takes in a JSON payload of a `DataTransactionHeader` type,
/// encapsulates it into a `TxIngressMessage` for further processing by the
/// mempool actor, and manages error handling based on the results of message
/// delivery and transaction validation.
pub async fn post_tx(
    state: web::Data<ApiState>,
    body: Json<DataTransactionHeader>,
) -> Result<HttpResponse, ApiError> {
    let tx = body.into_inner();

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
            TxIngressError::InvalidSignature(address) => Err((
                format!("Invalid Signature: {err} (address: {address})"),
                StatusCode::BAD_REQUEST,
            )
                .into()),
            TxIngressError::Unfunded(tx_id) => Err((
                format!("Unfunded: {err} (tx_id: {tx_id})"),
                StatusCode::PAYMENT_REQUIRED,
            )
                .into()),
            TxIngressError::Skipped => Ok(ApiStatusResponse(
                "Already processed: the transaction was previously handled".to_owned(),
                StatusCode::OK,
            )
            .into()),
            TxIngressError::Other(err) => {
                tracing::error!("API: {}", err);
                // we explicitly don't forward these to the user
                Err((
                    format!("Failed to deliver transaction: {err}"),
                    StatusCode::INTERNAL_SERVER_ERROR,
                )
                    .into())
            }
            TxIngressError::InvalidAnchor(anchor) => Err((
                format!("Invalid Anchor: {err} (anchor: {anchor})"),
                StatusCode::BAD_REQUEST,
            )
                .into()),
            TxIngressError::DatabaseError(ref db_err) => {
                tracing::error!("API: {}", err);
                Err((
                    format!("Internal database error: {db_err}"),
                    StatusCode::INTERNAL_SERVER_ERROR,
                )
                    .into())
            }
            TxIngressError::ServiceUninitialized => {
                tracing::error!("API: {}", err);
                Err((
                    format!("Internal service error: {err}"),
                    StatusCode::INTERNAL_SERVER_ERROR,
                )
                    .into())
            }
            TxIngressError::CommitmentValidationError(commitment_validation_error) => Err((
                format!("Commitment validation error: {commitment_validation_error}"),
                StatusCode::BAD_REQUEST,
            )
                .into()),
            TxIngressError::InvalidLedger(_) => {
                Err((format!("Invalid ledger ID: {err}"), StatusCode::BAD_REQUEST).into())
            }
            TxIngressError::BalanceFetchError { address, reason } => {
                tracing::error!("API: Balance fetch error for {}: {}", address, reason);
                Err((
                    format!("Unable to verify balance for {address}: {reason}"),
                    StatusCode::SERVICE_UNAVAILABLE,
                )
                    .into())
            }
            TxIngressError::MempoolFull(reason) => {
                tracing::warn!("API: Mempool at capacity: {}", reason);
                Err((
                    format!("Mempool is at capacity. Please try again later. {reason}"),
                    StatusCode::SERVICE_UNAVAILABLE,
                )
                    .into())
            }
            TxIngressError::FundMisalignment(reason) => {
                tracing::debug!("Tx has invalid funding params: {}", reason);
                Err((
                    format!("Funding for tx is invalid. {reason}"),
                    StatusCode::BAD_REQUEST,
                )
                    .into())
            }
            TxIngressError::InvalidVersion { version, minimum } => {
                Err(ApiError::InvalidTransactionVersion { version, minimum })
            }
            TxIngressError::UpdateRewardAddressNotAllowed => {
                Err((err.to_string(), StatusCode::BAD_REQUEST).into())
            }
            TxIngressError::ZeroDataSize(_) => {
                Err((err.to_string(), StatusCode::BAD_REQUEST).into())
            }
            TxIngressError::PrefixSizeExceedsDataSize(_) => {
                Err((err.to_string(), StatusCode::BAD_REQUEST).into())
            }
            TxIngressError::ChainIdMismatch { .. } => {
                Err((err.to_string(), StatusCode::BAD_REQUEST).into())
            }
            TxIngressError::DataSizeExceedsMax { .. } => {
                Err((err.to_string(), StatusCode::BAD_REQUEST).into())
            }
        };
    }

    // If everything succeeded, return an HTTP 200 OK response
    Ok(HttpResponse::Ok().finish())
}

pub async fn get_transaction_api(
    state: web::Data<ApiState>,
    path: web::Path<H256>,
) -> Result<Json<IrysTransactionResponse>, ApiError> {
    let tx_id: H256 = path.into_inner();
    info!("Get tx by tx_id: {}", tx_id);
    get_transaction(&state, tx_id).await.map(web::Json)
}
/// Helper function to retrieve DataTransactionHeader from mdbx
pub fn get_storage_transaction(
    state: &web::Data<ApiState>,
    tx_id: H256,
) -> Result<DataTransactionHeader, ApiError> {
    let opt = state
        .db
        .view_eyre(|tx| database::tx_header_by_txid(tx, &tx_id))
        .map_err(|_| ApiError::Internal {
            err: String::from("db error while looking up Irys transaction"),
        })?;
    opt.ok_or(ApiError::ErrNoId {
        id: tx_id.to_string(),
        err: String::from("storage tx not found"),
    })
}

// Helper function to retrieve CommitmentTransaction from mdbx
pub fn get_commitment_transaction(
    state: &web::Data<ApiState>,
    tx_id: H256,
) -> Result<CommitmentTransaction, ApiError> {
    let opt = state
        .db
        .view_eyre(|tx| database::commitment_tx_by_txid(tx, &tx_id))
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
    let vec = vec![tx_id];
    if let Ok(mut result) =
        get_commitment_tx_in_parallel(&vec, &state.mempool_guard, &state.db).await
        && let Some(tx) = result.pop()
    {
        return Ok(IrysTransactionResponse::Commitment(tx));
    };

    if let Ok(mut result) =
        get_data_tx_in_parallel(vec.clone(), &state.mempool_guard, &state.db).await
        && let Some(tx) = result.pop()
    {
        return Ok(IrysTransactionResponse::Storage(tx));
    };

    Err(ApiError::ErrNoId {
        id: tx_id.to_string(),
        err: "id not found".to_string(),
    })
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TxOffset {
    #[serde(default, with = "u64_stringify")]
    pub data_start_offset: u64,
}

// Modified to work only with storage transactions
pub async fn get_tx_local_start_offset(
    state: web::Data<ApiState>,
    path: web::Path<H256>,
) -> Result<Json<TxOffset>, ApiError> {
    let tx_id: H256 = path.into_inner();
    info!("Get tx data metadata by tx_id: {}", tx_id);

    // Only works for storage transaction header
    // read storage tx from mempool or database
    let tx_header = get_storage_transaction(&state, tx_id)?;
    let ledger = DataLedger::try_from(tx_header.ledger_id).map_err(|_| ApiError::Internal {
        err: String::from("invalid ledger id"),
    })?;

    match state.chunk_provider.get_ledger_offsets_for_commitment(
        ledger,
        tx_header.data_commitment(&state.config.data_tree_geometry()),
    ) {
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
            Ok(web::Json(TxOffset {
                data_start_offset: offset,
            }))
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PromotionStatus {
    #[serde(default, with = "option_u64_stringify")]
    pub promotion_height: Option<u64>,
}

// TODO: REMOVE ME ONCE WE HAVE A GATEWAY
/// Returns whether or not a transaction has been promoted
/// by checking if the ingress_proofs field of the tx's header is `Some`,
///  which only occurs when it's been promoted.
pub async fn get_tx_promotion_status(
    state: web::Data<ApiState>,
    path: web::Path<H256>,
) -> Result<Json<PromotionStatus>, ApiError> {
    let tx_id: H256 = path.into_inner();
    debug!("Get tx_is_promoted by tx_id: {}", tx_id);

    // DB metadata is authoritative; fetch it first
    let db_metadata = state
        .db
        .view_eyre(|db_tx| {
            irys_database::get_data_tx_metadata(db_tx, &tx_id).map_err(|e| eyre::eyre!("{:?}", e))
        })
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

    Ok(web::Json(PromotionStatus { promotion_height }))
}

/// Read-only Submit-ledger ingress status for one data transaction.
///
/// `promotion_height` is the only evidence of promotion. Enough eligible
/// proofs leave it null. `proof_requirements_met` is true when the producer's
/// proof selector can build a valid promotion set. It does not promise
/// inclusion in the next block.
/// The deficits overlap: do not add `remaining.total` and `remaining.assigned`.
///
/// Once promoted, `proofs`, `requirements`, `remaining`, `coverage`, and
/// `proof_requirements_met` are null. Cached rows are not the historical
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
/// Null fields are present.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IngressStatus {
    pub tx_id: H256,
    #[serde(rename = "dataRoot")]
    pub data_tree_root: DataTreeRoot,
    #[serde(with = "u64_stringify")]
    pub as_of_block_height: u64,
    pub as_of_block_hash: H256,
    /// Block that promoted the transaction, or null when it has not.
    #[serde(with = "option_u64_stringify")]
    pub promotion_height: Option<u64>,
    /// Null once promoted. Present, with zero counts, for a confirmed empty cache.
    pub proofs: Option<IngressProofCounts>,
    /// Null once promoted.
    pub requirements: Option<IngressProofPair>,
    /// Null once promoted. `total` is the deficit at the least-covered chunk.
    /// `assigned` is the largest assignee deficit across touched slots. If placement
    /// is unknown, `assigned` is the configured assignee requirement.
    pub remaining: Option<IngressProofPair>,
    /// Null once promoted. Otherwise true when a valid promotion proof set exists.
    pub proof_requirements_met: Option<bool>,
    /// Null once promoted.
    pub coverage: Option<ingress_status::IngressCoverage>,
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
pub struct IngressProofCounts {
    pub observed: u64,
    pub assigned: u64,
    pub unassigned: u64,
    pub eligible: u64,
    pub eligible_assigned: u64,
    pub eligible_unassigned: u64,
    pub miners: Vec<IngressProofSigner>,
}

/// `requirements` and `remaining` share this shape.
///
/// On `requirements`, `assigned` is the assignee gate. On `remaining`, both
/// fields are deficits against the eligible counts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IngressProofPair {
    pub total: u64,
    pub assigned: u64,
}

struct CanonicalTip {
    height: u64,
    hash: H256,
    timestamp: UnixTimestamp,
    epoch: Arc<EpochSnapshot>,
}

/// GET /v1/tx/{tx_id}/ingress-status
///
/// Header lookup, then one canonical-tip read (height, hash, timestamp, epoch
/// snapshot), then promotion on that tip's branch. The proof cache is read only
/// when the transaction has not been promoted. `as_of_block_*` is that tip.
/// Counts treat it as the parent of the block that would be produced now.
pub async fn get_tx_ingress_status(
    state: web::Data<ApiState>,
    path: web::Path<H256>,
) -> Result<Json<IngressStatus>, ApiError> {
    let tx_id: H256 = path.into_inner();
    debug!("Get ingress status by tx_id: {}", tx_id);

    let header = lookup_data_tx_header(&state, tx_id).await?;
    // Only Publish-targeting txs are promoted. A term-ledger tx would report
    // proofs and deficits for a promotion that cannot happen.
    if header.ledger_id != u32::from(DataLedger::Publish) {
        return Err(ApiError::Custom(format!(
            "tx {tx_id} targets ledger {}, not Publish; it is never promoted",
            header.ledger_id
        )));
    }
    let tip = read_canonical_tip(&state)?;
    // Publish membership on the tip's branch, the check the selector uses. The
    // header's `promoted_height` is a branch-variant local hint.
    let promotion_height = ingress_status::canonical_promotion_height(
        tx_id,
        tip.hash,
        tip.height,
        &state.config,
        &state.block_tree,
        &state.db,
    )
    .map_err(|e| ApiError::Internal {
        err: format!("promotion lookup failed: {e:#}"),
    })?;

    // A sufficient eligible count is not promotion. Only a recorded height is.
    let status =
        if let Some(height) = promotion_height {
            promoted_ingress_status(&header, &tip, height)
        } else {
            let query = IngressStatusQuery {
                parent_height: tip.height,
                requirement_timestamp: child_requirement_timestamp(tip.timestamp)?,
                block_tree: &state.block_tree,
                db: &state.db,
                config: &state.config,
                epoch_snapshot: &tip.epoch,
            };
            let assessment = ingress_status::load_submit_ingress_assessment(&header, &query)
                .map_err(|e| ApiError::Internal {
                    err: format!("ingress status assessment failed: {e:#}"),
                })?;
            unpromoted_ingress_status(&header, &tip, &assessment)
        };

    Ok(web::Json(status))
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

    state
        .db
        .view_eyre(|tx| database::tx_header_by_txid(tx, &tx_id))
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
    let (chain, _) = block_tree.get_canonical_chain();
    let tip = chain.last().ok_or(ApiError::EmptyCanonicalChain)?;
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
        data_tree_root: header.data_tree_root,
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
        data_tree_root: header.data_tree_root,
        as_of_block_height: tip.height,
        as_of_block_hash: tip.hash,
        promotion_height: None,
        proofs: Some(IngressProofCounts {
            observed: assessment.observed(),
            assigned: assessment.assigned(),
            unassigned: assessment.unassigned(),
            eligible: assessment.eligible(),
            eligible_assigned: assessment.eligible_assigned(),
            eligible_unassigned: assessment.eligible_unassigned(),
            miners: assessment.signers.clone(),
        }),
        requirements: Some(IngressProofPair {
            total: assessment.required_total,
            assigned: assessment.required_assigned,
        }),
        remaining: Some(IngressProofPair {
            total: assessment.remaining_total(),
            assigned: assessment.remaining_assigned(),
        }),
        proof_requirements_met: Some(assessment.proof_requirements_met()),
        coverage: assessment.coverage.clone(),
    }
}

/// GET /v1/tx/{tx_id}/status
/// Returns the current status of a transaction
pub async fn get_tx_status(
    state: web::Data<ApiState>,
    path: web::Path<H256>,
) -> Result<Json<irys_types::TransactionStatusResponse>, ApiError> {
    let tx_id: H256 = path.into_inner();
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
    let db_metadata = state
        .db
        .view_eyre(|db_tx| {
            let data_metadata = irys_database::get_data_tx_metadata(db_tx, &tx_id)
                .map_err(|e| eyre::eyre!("{:?}", e))?;
            let commitment_metadata = irys_database::get_commitment_tx_metadata(db_tx, &tx_id)
                .map_err(|e| eyre::eyre!("{:?}", e))?;
            Ok(irys_actors::db_metadata_to_tx_metadata(
                commitment_metadata,
                data_metadata,
            ))
        })
        .map_err(|e| ApiError::Internal {
            err: format!("Database error: {}", e),
        })?;

    // Compute status (async mempool reads)
    let status = irys_actors::compute_transaction_status(
        db_metadata,
        &tx_id,
        &state.block_index,
        current_head_height,
        &state.mempool_guard,
    )
    .await
    .map_err(|e| ApiError::Internal {
        err: format!("Status computation error: {}", e),
    })?;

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
    use actix_web::ResponseError as _;
    use irys_types::{
        DataTransactionHeaderV1, DataTransactionHeaderV1WithMetadata, DataTransactionMetadata,
        IrysAddress,
    };

    fn header(tx_id: H256, data_root: H256) -> DataTransactionHeader {
        DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1 {
                id: tx_id,
                data_tree_root: DataTreeRoot(data_root),
                ledger_id: u32::from(DataLedger::Submit),
                ..Default::default()
            },
            metadata: DataTransactionMetadata::new(),
        })
    }

    #[test]
    fn receipt_lengths_are_rejected_before_storage_work() {
        let mut tx = header(H256::repeat_byte(1), H256::repeat_byte(2));
        tx.prefix_size = 10;
        tx.data_size = 20;

        for requested in [9, 21] {
            let error = validated_receipt_length(&tx, Some(requested)).unwrap_err();
            assert_eq!(error.status_code(), StatusCode::BAD_REQUEST);
        }

        tx.prefix_size = 0;
        tx.data_size = MAX_TX_RECEIPT_LENGTH + 1;
        let error = validated_receipt_length(&tx, Some(MAX_TX_RECEIPT_LENGTH + 1)).unwrap_err();
        assert_eq!(error.status_code(), StatusCode::BAD_REQUEST);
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
    fn ingress_status_json_contract_and_promotion_nulls() {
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
        assert!(value.get("promotionHeight").is_some());
        assert!(value["promotionHeight"].is_null());
        assert!(value.get("tx_id").is_none());
        assert_eq!(value["proofs"]["observed"], 5);
        assert_eq!(value["proofs"]["assigned"], 2);
        assert_eq!(value["proofs"]["unassigned"], 3);
        assert_eq!(value["proofs"]["eligible"], 4);
        assert_eq!(value["proofs"]["eligibleAssigned"], 2);
        assert_eq!(value["proofs"]["eligibleUnassigned"], 2);
        assert!(value["proofs"]["observed"].is_u64());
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
        // height null; the handler sets it only from a promotion record.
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
        assert!(promoted_json.get("proofs").is_some());
        assert!(promoted_json["proofs"].is_null());
        assert!(
            promoted_json.get("miners").is_none(),
            "miner attribution is inside proofs and is null once promoted"
        );
        assert!(promoted_json.get("remaining").is_some());
        assert!(promoted_json["remaining"].is_null());
        assert!(promoted_json.get("proofRequirementsMet").is_some());
        assert!(promoted_json["proofRequirementsMet"].is_null());
        assert!(promoted_json.get("requirements").is_some());
        assert!(promoted_json["requirements"].is_null());
        assert!(promoted_json.get("coverage").is_some());
        assert!(promoted_json["coverage"].is_null());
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
