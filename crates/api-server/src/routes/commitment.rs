use crate::{
    ApiState,
    error::{ApiError, MEMPOOL_FULL_RETRY_AFTER, NO_CANONICAL_CHAIN_RETRY_AFTER},
    extract::Json,
    routes::tx_ingress::{MEMPOOL_REPLY_TIMEOUT, ingest_via_mempool},
};
use actix_web::{HttpResponse, web};
use irys_actors::mempool_service::{MempoolServiceMessage, TxIngressError};
use irys_types::{CommitmentTransaction, UnixTimestamp, VersionDiscriminant as _};

pub async fn post_commitment_tx(
    state: web::Data<ApiState>,
    body: Json<CommitmentTransaction>,
) -> Result<HttpResponse, ApiError> {
    let tx = body.into_inner();

    let now = UnixTimestamp::now().map_err(|error| ApiError::Internal {
        err: format!("system time error: {error}"),
    })?;

    let hardforks = &state.config.consensus.hardforks;
    if !hardforks.is_commitment_version_valid(tx.version(), now) {
        let minimum = hardforks
            .minimum_commitment_version_at(now)
            .ok_or_else(|| ApiError::Internal {
                err: "no minimum commitment version is configured".to_owned(),
            })?;
        return Err(ApiError::InvalidTransactionVersion {
            version: tx.version(),
            minimum,
        });
    }

    process_commitment_transaction(tx, state).await
}

async fn process_commitment_transaction(
    tx: CommitmentTransaction,
    state: web::Data<ApiState>,
) -> Result<HttpResponse, ApiError> {
    let inner_result = ingest_via_mempool(
        &state.tx_ingress_admission,
        &state.mempool_service,
        MEMPOOL_REPLY_TIMEOUT,
        |reply| MempoolServiceMessage::IngestCommitmentTxFromApi(tx, reply),
    )
    .await?;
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
            TxIngressError::Skipped => Ok(HttpResponse::Ok().body(err.to_string())),
            TxIngressError::Other(err) => {
                tracing::error!("API: {}", err);
                // we explicitly don't forward these to the user
                Err(ApiError::Internal {
                    err: "failed to ingest transaction".to_owned(),
                })
            }
            TxIngressError::InvalidAnchor(_) => Err(ApiError::InvalidAnchor {
                err: err.to_string(),
            }),
            TxIngressError::DatabaseError(ref db_err) => {
                tracing::error!("API: Database error: {}", db_err);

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
            TxIngressError::CommitmentValidationError(_) => Err(ApiError::InvalidCommitment {
                err: err.to_string(),
            }),
            TxIngressError::InvalidLedger(_) => Err(ApiError::InvalidLedger {
                err: err.to_string(),
            }),
            // A commitment tx signed for another chain is rejected at ingress.
            TxIngressError::ChainIdMismatch { .. } => Err(ApiError::ChainIdMismatch {
                err: err.to_string(),
            }),
            // These variants are only produced by the data-tx ingress path, so they are
            // unreachable here, but the match must stay exhaustive over the shared
            // `TxIngressError`.
            TxIngressError::ZeroDataSize(_)
            | TxIngressError::PrefixSizeExceedsDataSize(_)
            | TxIngressError::DataSizeExceedsMax { .. } => Err(ApiError::Internal {
                err: err.to_string(),
            }),
            TxIngressError::BalanceFetchError { address, reason } => {
                tracing::error!("API: Balance fetch error for {}: {}", address, reason);

                Err(ApiError::Unavailable {
                    err: "unable to verify balance".to_owned(),
                    retry_after: NO_CANONICAL_CHAIN_RETRY_AFTER,
                })
            }
            TxIngressError::MempoolFull(reason) => {
                tracing::warn!("API: Mempool at capacity: {}", reason);

                Err(ApiError::Unavailable {
                    err: "mempool is at capacity".to_owned(),
                    retry_after: MEMPOOL_FULL_RETRY_AFTER,
                })
            }
            TxIngressError::FundMisalignment(reason) => {
                tracing::debug!("Tx has invalid funding params: {}", reason);
                Err(ApiError::InvalidFee { err: reason })
            }
            TxIngressError::InvalidVersion { version, minimum } => {
                // This path is reached when API check passes but mempool check fails,
                // which can happen if hardfork activation occurs between the two checks
                tracing::debug!(
                    "Version validation at mempool level (race during hardfork activation): version={}, minimum={}",
                    version,
                    minimum
                );
                Err(ApiError::InvalidTransactionVersion { version, minimum })
            }
            TxIngressError::UpdateRewardAddressNotAllowed => {
                Err(ApiError::RewardAddressUpdateNotAllowed {
                    err: err.to_string(),
                })
            }
        };
    }

    // If everything succeeded, return an HTTP 200 OK response
    Ok(HttpResponse::Ok().finish())
}
