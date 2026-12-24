use irys_domain::BlockIndexReadGuard;
use irys_types::{
    CommitmentTransactionMetadata, DataTransactionMetadata, H256, TransactionStatusResponse,
};

use crate::{MempoolReadGuard, TxMetadata};

/// Compute transaction status based on mempool state, metadata, and block index
/// The db_metadata parameter can contain either commitment or data metadata from the database
pub async fn compute_transaction_status(
    db_metadata: Option<TxMetadata>,
    tx_id: &H256,
    block_index_guard: &BlockIndexReadGuard,
    current_head_height: u64,
    mempool_guard: &MempoolReadGuard,
) -> eyre::Result<Option<TransactionStatusResponse>> {
    let mempool_metadata = mempool_guard.get_tx_metadata(tx_id).await;
    let in_mempool = mempool_metadata.is_some() || mempool_guard.is_recent_valid_tx(tx_id).await;

    // Prefer DB metadata over mempool: the DB carries `included_height` only for
    // migrated (finalized) blocks, which is the authoritative view. Confirmed-
    // but-unmigrated txs have no DB row yet, so the mempool is the fallback that
    // reports the pre-migration `included_height`.
    let metadata = db_metadata.or(mempool_metadata);

    match (metadata, in_mempool) {
        (Some(metadata), _) if metadata.included_height().is_some() => {
            let included_height = metadata.included_height().unwrap();

            // `BlockIndex::get_item` reads MDBX synchronously: keep it off async/Actix workers.
            let block_index_guard = block_index_guard.clone();
            let is_finalized = tokio::task::spawn_blocking(move || {
                block_index_guard.read().get_item(included_height).is_some()
            })
            .await?;

            if is_finalized {
                Ok(Some(TransactionStatusResponse::finalized(
                    included_height,
                    current_head_height,
                )))
            } else {
                Ok(Some(TransactionStatusResponse::confirmed(
                    included_height,
                    current_head_height,
                )))
            }
        }
        (_, true) => Ok(Some(TransactionStatusResponse::pending())),
        _ => Ok(None),
    }
}

/// Helper to convert database metadata to TxMetadata enum
pub fn db_metadata_to_tx_metadata(
    commitment: Option<CommitmentTransactionMetadata>,
    data: Option<DataTransactionMetadata>,
) -> Option<TxMetadata> {
    data.map(TxMetadata::Data)
        .or_else(|| commitment.map(TxMetadata::Commitment))
}
