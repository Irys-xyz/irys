use crate::{
    ApiState,
    error::{ApiError, ApiStatusResponse},
};
use actix_web::HttpResponse;
use actix_web::http::StatusCode;
use irys_actors::HttpChunkEnqueueError;
use irys_actors::mempool_service::{MempoolServiceMessage, TxIngressError};
use irys_types::{IrysTransaction, SendTraced as _, Traced};
use std::{sync::Arc, time::Duration};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc::UnboundedSender, oneshot};

/// Bounds the ingress messages that the mempool has not yet handled. A permit is held until the
/// mempool replies or drops the message, so a reply timeout or a client disconnect does not free
/// it. Far above honest concurrent submitters.
pub const MAX_IN_FLIGHT_TX_INGRESS: usize = 256;

/// Several times the normal ingress latency (validation plus balance lookup), yet short enough
/// to free the client and permit before typical HTTP client timeouts.
pub const MEMPOOL_REPLY_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) fn check_data_tx_cache_watermark(
    data_size: u64,
    cache_watermark_reached: bool,
) -> Result<(), ApiError> {
    if data_size > 0 && cache_watermark_reached {
        return Err((
            HttpChunkEnqueueError::CacheFull.to_string(),
            StatusCode::SERVICE_UNAVAILABLE,
        )
            .into());
    }
    Ok(())
}

fn acquire_tx_ingress_permit(admission: &Arc<Semaphore>) -> Result<OwnedSemaphorePermit, ApiError> {
    Arc::clone(admission).try_acquire_owned().map_err(|_| {
        tracing::warn!("API: tx ingress admission limit reached");
        ApiError::from((
            "Too many transactions in flight. Please try again later.",
            StatusCode::SERVICE_UNAVAILABLE,
        ))
    })
}

/// Runs `check` on the blocking pool while owning `permit` inside the blocking
/// task so cancelling the caller future cannot release the permit before the
/// blocking read finishes.
async fn run_watermark_check_with_permit(
    permit: OwnedSemaphorePermit,
    check: impl FnOnce() -> bool + Send + 'static,
) -> Result<(OwnedSemaphorePermit, bool), ApiError> {
    tokio::task::spawn_blocking(move || {
        let reached = check();
        (permit, reached)
    })
    .await
    .map_err(|err| {
        tracing::error!("API: cache watermark check task failed: {}", err);
        ApiError::from((
            "Failed to check chunk cache watermark",
            StatusCode::INTERNAL_SERVER_ERROR,
        ))
    })
}

pub(super) async fn ingest_transaction(
    state: &ApiState,
    tx: IrysTransaction,
) -> Result<HttpResponse, ApiError> {
    let mut permit = acquire_tx_ingress_permit(&state.tx_ingress_admission)?;
    if let IrysTransaction::Data(ref data_tx) = tx
        && data_tx.data_size > 0
    {
        // `cache_watermark_reached` opens a cache MDBX read transaction: keep it
        // off the Actix worker while holding the admission permit inside the
        // blocking task so cancellation cannot release the permit early.
        let ingress_state = state.chunk_ingress_state.clone();
        let (returned_permit, cache_watermark_reached) =
            run_watermark_check_with_permit(permit, move || {
                ingress_state.cache_watermark_reached()
            })
            .await?;
        check_data_tx_cache_watermark(data_tx.data_size, cache_watermark_reached)?;
        permit = returned_permit;
    }

    let is_commitment = matches!(tx, IrysTransaction::Commitment(_));
    let result = ingest_via_mempool_with_permit(
        permit,
        &state.mempool_service,
        MEMPOOL_REPLY_TIMEOUT,
        |reply| match tx {
            IrysTransaction::Data(tx) => MempoolServiceMessage::IngestDataTxFromApi(tx, reply),
            IrysTransaction::Commitment(tx) => {
                MempoolServiceMessage::IngestCommitmentTxFromApi(tx, reply)
            }
        },
    )
    .await?;

    match result {
        Ok(()) => Ok(HttpResponse::Ok().finish()),
        Err(err) => ingress_error_response(&err, is_commitment),
    }
}

// The two routes have distinct public messages. Commitment errors omit internal
// details, and a duplicate commitment returns plain text instead of JSON.
fn ingress_error_response(
    err: &TxIngressError,
    is_commitment: bool,
) -> Result<HttpResponse, ApiError> {
    tracing::warn!("API: {}", err);
    let (message, status) = match err {
        TxIngressError::Skipped if is_commitment => {
            return Ok(HttpResponse::Ok().body(err.to_string()));
        }
        TxIngressError::Skipped => {
            return Ok(ApiStatusResponse(
                "Already processed: the transaction was previously handled".to_owned(),
                StatusCode::OK,
            )
            .into());
        }
        TxIngressError::InvalidVersion { version, minimum } => {
            // Hardfork activation can occur between the API and mempool checks.
            if is_commitment {
                tracing::debug!(
                    "Version validation at mempool level (race during hardfork activation): version={}, minimum={}",
                    version,
                    minimum
                );
            }
            return Err(ApiError::InvalidTransactionVersion {
                version: *version,
                minimum: *minimum,
            });
        }
        TxIngressError::InvalidSignature(address) => {
            let prefix = if is_commitment {
                ""
            } else {
                "Invalid Signature: "
            };
            (
                format!("{prefix}{err} (address: {address})"),
                StatusCode::BAD_REQUEST,
            )
        }
        TxIngressError::Unfunded(tx_id) => {
            let message = if is_commitment {
                err.to_string()
            } else {
                format!("Unfunded: {err} (tx_id: {tx_id})")
            };
            (message, StatusCode::PAYMENT_REQUIRED)
        }
        TxIngressError::Other(reason) => {
            tracing::error!("API: {}", reason);
            let message = if is_commitment {
                "Failed to ingest transaction (other)".to_owned()
            } else {
                format!("Failed to deliver transaction: {reason}")
            };
            (message, StatusCode::INTERNAL_SERVER_ERROR)
        }
        TxIngressError::DatabaseError(reason) => {
            let message = if is_commitment {
                tracing::error!("API: Database error: {}", reason);
                "Internal database error".to_owned()
            } else {
                tracing::error!("API: {}", err);
                format!("Internal database error: {reason}")
            };
            (message, StatusCode::INTERNAL_SERVER_ERROR)
        }
        TxIngressError::ServiceUninitialized => {
            tracing::error!("API: {}", err);
            let message = if is_commitment {
                "Internal service error".to_owned()
            } else {
                format!("Internal service error: {err}")
            };
            (message, StatusCode::INTERNAL_SERVER_ERROR)
        }
        TxIngressError::BalanceFetchError { address, reason } => {
            tracing::error!("API: Balance fetch error for {}: {}", address, reason);
            let message = if is_commitment {
                "Unable to verify balance".to_owned()
            } else {
                format!("Unable to verify balance for {address}: {reason}")
            };
            (message, StatusCode::SERVICE_UNAVAILABLE)
        }
        TxIngressError::MempoolFull(reason) => {
            tracing::warn!("API: Mempool at capacity: {}", reason);
            let message = "Mempool is at capacity. Please try again later.";
            let message = if is_commitment {
                message.to_owned()
            } else {
                format!("{message} {reason}")
            };
            (message, StatusCode::SERVICE_UNAVAILABLE)
        }
        TxIngressError::FundMisalignment(reason) => {
            tracing::debug!("Tx has invalid funding params: {}", reason);
            let message = if is_commitment {
                "Funding for tx is invalid".to_owned()
            } else {
                format!("Funding for tx is invalid. {reason}")
            };
            (message, StatusCode::BAD_REQUEST)
        }
        TxIngressError::InvalidAnchor(anchor) if !is_commitment => (
            format!("Invalid Anchor: {err} (anchor: {anchor})"),
            StatusCode::BAD_REQUEST,
        ),
        TxIngressError::CommitmentValidationError(reason) if !is_commitment => (
            format!("Commitment validation error: {reason}"),
            StatusCode::BAD_REQUEST,
        ),
        TxIngressError::InvalidLedger(_) if !is_commitment => {
            (format!("Invalid ledger ID: {err}"), StatusCode::BAD_REQUEST)
        }
        // Both routes reject transactions signed for another chain. Only data
        // transactions can produce the three size errors.
        TxIngressError::InvalidAnchor(_)
        | TxIngressError::CommitmentValidationError(_)
        | TxIngressError::InvalidLedger(_)
        | TxIngressError::UpdateRewardAddressNotAllowed
        | TxIngressError::ChainIdMismatch { .. }
        | TxIngressError::ZeroDataSize(_)
        | TxIngressError::PrefixSizeExceedsDataSize(_)
        | TxIngressError::DataSizeExceedsMax { .. } => (err.to_string(), StatusCode::BAD_REQUEST),
    };
    Err((message, status).into())
}

/// Sends an API ingress message to the mempool and awaits its reply.
/// Returns 503 without queueing when no admission permit is free, or when the mempool
/// does not reply within `reply_timeout`. The permit is held until the mempool replies or
/// drops the message, also after a timeout.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "ingest_transaction acquires the permit before the cache watermark check; tests exercise the combined helper directly"
    )
)]
pub(crate) async fn ingest_via_mempool(
    admission: &Arc<Semaphore>,
    mempool: &UnboundedSender<Traced<MempoolServiceMessage>>,
    reply_timeout: Duration,
    build_message: impl FnOnce(oneshot::Sender<Result<(), TxIngressError>>) -> MempoolServiceMessage,
) -> Result<Result<(), TxIngressError>, ApiError> {
    let permit = acquire_tx_ingress_permit(admission)?;
    ingest_via_mempool_with_permit(permit, mempool, reply_timeout, build_message).await
}

async fn ingest_via_mempool_with_permit(
    permit: OwnedSemaphorePermit,
    mempool: &UnboundedSender<Traced<MempoolServiceMessage>>,
    reply_timeout: Duration,
    build_message: impl FnOnce(oneshot::Sender<Result<(), TxIngressError>>) -> MempoolServiceMessage,
) -> Result<Result<(), TxIngressError>, ApiError> {
    let (reply_tx, reply_rx) = oneshot::channel();
    if let Err(err) = mempool.send_traced(build_message(reply_tx)) {
        tracing::error!("API: {}", err);
        return Err(ApiError::from((
            "Failed to deliver transaction",
            StatusCode::INTERNAL_SERVER_ERROR,
        )));
    }

    // The task owns the permit, and dropping its handle does not stop it.
    let reply = tokio::spawn(async move {
        let reply = reply_rx.await;
        drop(permit);
        reply
    });

    match tokio::time::timeout(reply_timeout, reply).await {
        Ok(Ok(Ok(result))) => Ok(result),
        Ok(Ok(Err(err))) => {
            tracing::error!("API: {}", err);
            Err(ApiError::from((
                "Failed to deliver transaction",
                StatusCode::INTERNAL_SERVER_ERROR,
            )))
        }
        Ok(Err(err)) => {
            tracing::error!("API: tx ingress reply task failed: {}", err);
            Err(ApiError::from((
                "Failed to deliver transaction",
                StatusCode::INTERNAL_SERVER_ERROR,
            )))
        }
        Err(_) => {
            tracing::warn!("API: mempool did not reply to tx ingress in time");
            Err(ApiError::from((
                "Mempool did not respond in time. Please try again later.",
                StatusCode::SERVICE_UNAVAILABLE,
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::ResponseError as _;
    use irys_types::DataTransactionHeader;
    use tokio::sync::mpsc::unbounded_channel;

    #[tokio::test]
    async fn duplicate_responses_keep_their_route_specific_bodies() {
        for (is_commitment, expected) in [
            (
                false,
                r#"{"status":"Already processed: the transaction was previously handled"}"#,
            ),
            (true, "Transaction already exists in cache"),
        ] {
            let response = ingress_error_response(&TxIngressError::Skipped, is_commitment).unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = actix_web::body::to_bytes(response.into_body())
                .await
                .unwrap();
            assert_eq!(body.as_ref(), expected.as_bytes());
        }
    }

    #[rstest::rstest]
    #[case(
        TxIngressError::DatabaseError("detail".into()),
        StatusCode::INTERNAL_SERVER_ERROR,
        "Internal database error: detail",
        "Internal database error"
    )]
    #[case(
        TxIngressError::Other("detail".into()),
        StatusCode::INTERNAL_SERVER_ERROR,
        "Failed to deliver transaction: detail",
        "Failed to ingest transaction (other)"
    )]
    #[case(
        TxIngressError::BalanceFetchError { address: "addr".into(), reason: "detail".into() },
        StatusCode::SERVICE_UNAVAILABLE,
        "Unable to verify balance for addr: detail",
        "Unable to verify balance"
    )]
    #[case(
        TxIngressError::FundMisalignment("detail".into()),
        StatusCode::BAD_REQUEST,
        "Funding for tx is invalid. detail",
        "Funding for tx is invalid"
    )]
    #[case(
        TxIngressError::MempoolFull("detail".into()),
        StatusCode::SERVICE_UNAVAILABLE,
        "Mempool is at capacity. Please try again later. detail",
        "Mempool is at capacity. Please try again later."
    )]
    #[case(
        TxIngressError::InvalidLedger(99),
        StatusCode::BAD_REQUEST,
        "Invalid ledger ID: Invalid or unsupported ledger ID: 99",
        "Invalid or unsupported ledger ID: 99"
    )]
    #[case(
        TxIngressError::InvalidVersion { version: 1, minimum: 2 },
        StatusCode::BAD_REQUEST,
        "Invalid transaction version: 1, minimum required version: 2",
        "Invalid transaction version: 1, minimum required version: 2"
    )]
    fn ingress_errors_preserve_status_and_detail(
        #[case] err: TxIngressError,
        #[case] status: StatusCode,
        #[case] data: &str,
        #[case] commitment: &str,
    ) {
        for (is_commitment, expected) in [(false, data), (true, commitment)] {
            let error = ingress_error_response(&err, is_commitment).unwrap_err();
            assert_eq!(error.status_code(), status);
            assert_eq!(error.to_string(), expected);
        }
    }

    fn ingest_message(reply: oneshot::Sender<Result<(), TxIngressError>>) -> MempoolServiceMessage {
        MempoolServiceMessage::IngestDataTxFromApi(DataTransactionHeader::default(), reply)
    }

    #[tokio::test]
    async fn returns_503_when_mempool_never_replies_and_holds_permit_while_queued() {
        let admission = Arc::new(Semaphore::new(1));
        let (mempool, mut inbox) = unbounded_channel();

        let err = ingest_via_mempool(
            &admission,
            &mempool,
            Duration::from_millis(50),
            ingest_message,
        )
        .await
        .expect_err("no reply must time out");

        assert_eq!(err.status_code(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            admission.available_permits(),
            0,
            "permit held while the message is queued"
        );

        drop(inbox.try_recv().expect("message must have been sent"));
        let _permit = tokio::time::timeout(Duration::from_secs(5), admission.acquire())
            .await
            .expect("permit freed once the mempool drops the message")
            .expect("semaphore open");
    }

    #[tokio::test]
    async fn rejects_immediately_when_no_permit_then_accepts_after_release() {
        let admission = Arc::new(Semaphore::new(1));
        let (mempool, mut inbox) = unbounded_channel();
        let held = admission.try_acquire().expect("permit");

        let err = ingest_via_mempool(
            &admission,
            &mempool,
            Duration::from_secs(60),
            ingest_message,
        )
        .await
        .expect_err("saturated admission must reject");
        assert_eq!(err.status_code(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            inbox.try_recv().is_err(),
            "rejected request must not be queued"
        );

        drop(held);
        let replier = tokio::spawn(async move {
            let Traced { inner, .. } = inbox.recv().await.expect("message");
            let MempoolServiceMessage::IngestDataTxFromApi(_, reply) = inner else {
                panic!("unexpected message");
            };
            reply.send(Ok(())).expect("reply");
        });
        let result = ingest_via_mempool(
            &admission,
            &mempool,
            Duration::from_secs(60),
            ingest_message,
        )
        .await
        .expect("accepted after release");
        assert!(result.is_ok());
        replier.await.expect("replier");
        assert_eq!(admission.available_permits(), 1);
    }

    #[tokio::test]
    async fn watermark_check_holds_permit_across_cancellation() {
        let admission = Arc::new(Semaphore::new(1));
        let permit = acquire_tx_ingress_permit(&admission).expect("permit");
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();

        let fut = run_watermark_check_with_permit(permit, move || {
            let _ = started_tx.send(());
            let _ = release_rx.recv();
            true
        });
        let handle = tokio::spawn(fut);
        tokio::task::spawn_blocking(move || started_rx.recv())
            .await
            .expect("join")
            .expect("blocking check started");

        // Cancel the awaiting task while the blocking watermark read is paused.
        handle.abort();
        let _ = handle.await;

        assert_eq!(
            admission.available_permits(),
            0,
            "permit must remain held until the blocking watermark read completes"
        );

        release_tx.send(()).expect("release blocking check");
        let _permit = tokio::time::timeout(Duration::from_secs(5), admission.acquire())
            .await
            .expect("permit freed once blocking watermark check exits")
            .expect("semaphore open");
    }
}
