use irys_types::{
    CommitmentTransactionMetadata, DataTransactionMetadata, TransactionStatusResponse,
};

use crate::TxMetadata;

/// Transaction status from one read of each source.
///
/// `latest_indexed_height` is the height of the last migrated block. `None` as
/// the result means the node does not know the transaction.
pub fn compute_transaction_status(
    db_metadata: Option<TxMetadata>,
    mempool_metadata: Option<TxMetadata>,
    in_mempool: bool,
    latest_indexed_height: Option<u64>,
    current_head_height: u64,
) -> Option<TransactionStatusResponse> {
    // Prefer DB metadata over mempool: the DB carries `included_height` only for
    // migrated (finalized) blocks, which is the authoritative view. Confirmed-
    // but-unmigrated txs have no DB row yet, so the mempool is the fallback that
    // reports the pre-migration `included_height`.
    let metadata = db_metadata.or(mempool_metadata);

    match metadata.and_then(|metadata| metadata.included_height()) {
        Some(included_height) if latest_indexed_height >= Some(included_height) => Some(
            TransactionStatusResponse::finalized(included_height, current_head_height),
        ),
        Some(included_height) => Some(TransactionStatusResponse::confirmed(
            included_height,
            current_head_height,
        )),
        None => in_mempool.then(TransactionStatusResponse::pending),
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
