pub mod anchor;
pub mod balance;
pub mod block;
pub mod block_index;
pub mod block_tree;
pub mod commitment;
pub mod config;
pub mod get_chunk;
pub mod index;
pub mod internal;
pub mod ledger;
pub mod mempool;
pub mod mining;
pub mod peer_list;
pub mod post_chunk;
pub mod price;
pub mod proxy;
pub mod storage;
pub mod supply;
pub mod tip;
pub mod tx;
pub mod tx_ingress;

/// Shared parse for `{ledger_id}` path params (numeric [`DataLedger`] ids:
/// 0 = Publish, 1 = Submit, 10 = OneYear, 20 = ThirtyDay).
pub(crate) fn parse_ledger_id(
    ledger_id: u32,
) -> Result<irys_types::DataLedger, crate::error::ApiError> {
    irys_types::DataLedger::try_from(ledger_id).map_err(|_| {
        (
            format!("Invalid ledger id: {ledger_id}"),
            actix_web::http::StatusCode::BAD_REQUEST,
        )
            .into()
    })
}

/// Acquires an owned permit from the shared heavy-read semaphore, or returns
/// 503 when saturated. Callers must move the returned permit into the blocking
/// task so a client disconnect does not release it while the blocking scan is
/// still running.
pub(crate) fn admit_heavy_read(
    admission: &std::sync::Arc<tokio::sync::Semaphore>,
) -> Result<tokio::sync::OwnedSemaphorePermit, crate::error::ApiError> {
    std::sync::Arc::clone(admission)
        .try_acquire_owned()
        .map_err(|_| {
            (
                "Too many expensive read queries in flight. Please try again later.",
                actix_web::http::StatusCode::SERVICE_UNAVAILABLE,
            )
                .into()
        })
}
