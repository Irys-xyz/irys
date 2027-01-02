use crate::tables::{
    IrysCommitmentTxMetadata, IrysCommitments, IrysDataTxHeaders, IrysDataTxMetadata,
};
use irys_types::{
    CommitmentTransactionMetadata, DataLedger, DataTransactionMetadata, H256, IrysBlockHeader,
};
use reth_db::transaction::{DbTx, DbTxMut};

// ==================== Commitment Metadata Operations ====================

/// Get commitment transaction metadata by transaction ID
pub fn get_commitment_tx_metadata(
    tx: &impl DbTx,
    tx_id: &H256,
) -> Result<Option<CommitmentTransactionMetadata>, reth_db::DatabaseError> {
    tx.get::<IrysCommitmentTxMetadata>(*tx_id)
        .map(|opt| opt.map(|wrapper| wrapper.0))
}

/// Store or update commitment transaction metadata
pub fn put_commitment_tx_metadata(
    tx: &impl DbTxMut,
    tx_id: &H256,
    metadata: CommitmentTransactionMetadata,
) -> Result<(), reth_db::DatabaseError> {
    if !metadata.is_included() {
        return Err(reth_db::DatabaseError::Other(
            "Cannot store commitment transaction metadata without inclusion height".to_string(),
        ));
    }
    tx.put::<IrysCommitmentTxMetadata>(*tx_id, metadata.into())
}

/// Set the included_height for a commitment transaction
pub fn set_commitment_tx_included_height(
    tx: &(impl DbTxMut + DbTx),
    tx_id: &H256,
    height: u64,
) -> Result<(), reth_db::DatabaseError> {
    let mut metadata = get_commitment_tx_metadata(tx, tx_id)?.unwrap_or_default();
    metadata.included_height = Some(height);
    put_commitment_tx_metadata(tx, tx_id, metadata)
}

/// Clear commitment transaction metadata (used during re-orgs)
pub fn clear_commitment_tx_metadata(
    tx: &(impl DbTxMut + DbTx),
    tx_id: &H256,
) -> Result<(), reth_db::DatabaseError> {
    // Delete the metadata entry entirely since we can't store without included_height
    tx.delete::<IrysCommitmentTxMetadata>(*tx_id, None)?;
    Ok(())
}

/// Batch operation: Set included_height for multiple commitment transactions
pub fn batch_set_commitment_tx_included_height<'a>(
    tx: &(impl DbTxMut + DbTx),
    tx_ids: impl IntoIterator<Item = &'a H256>,
    height: u64,
) -> Result<(), reth_db::DatabaseError> {
    for tx_id in tx_ids {
        set_commitment_tx_included_height(tx, tx_id, height)?;
    }
    Ok(())
}

/// Batch operation: Clear commitment transaction metadata (re-org handling)
pub fn batch_clear_commitment_tx_metadata<'a>(
    tx: &(impl DbTxMut + DbTx),
    tx_ids: impl IntoIterator<Item = &'a H256>,
) -> Result<(), reth_db::DatabaseError> {
    for tx_id in tx_ids {
        clear_commitment_tx_metadata(tx, tx_id)?;
    }
    Ok(())
}

// ==================== Data Metadata Operations ====================

/// Get data transaction metadata by transaction ID
pub fn get_data_tx_metadata(
    tx: &impl DbTx,
    tx_id: &H256,
) -> Result<Option<DataTransactionMetadata>, reth_db::DatabaseError> {
    tx.get::<IrysDataTxMetadata>(*tx_id)
        .map(|opt| opt.map(|wrapper| wrapper.0))
}

/// Store or update data transaction metadata
pub fn put_data_tx_metadata(
    tx: &impl DbTxMut,
    tx_id: &H256,
    metadata: DataTransactionMetadata,
) -> Result<(), reth_db::DatabaseError> {
    if !metadata.is_included() {
        return Err(reth_db::DatabaseError::Other(
            "Cannot store data transaction metadata without inclusion height".to_string(),
        ));
    }
    tx.put::<IrysDataTxMetadata>(*tx_id, metadata.into())
}

/// Set the included_height for a data transaction
pub fn set_data_tx_included_height(
    tx: &(impl DbTxMut + DbTx),
    tx_id: &H256,
    height: u64,
) -> Result<(), reth_db::DatabaseError> {
    let mut metadata = get_data_tx_metadata(tx, tx_id)?.unwrap_or_default();
    metadata.included_height = Some(height);
    put_data_tx_metadata(tx, tx_id, metadata)
}

/// Set the promoted_height for a data transaction
pub fn set_data_tx_promoted_height(
    tx: &(impl DbTxMut + DbTx),
    tx_id: &H256,
    height: u64,
) -> Result<(), reth_db::DatabaseError> {
    let mut metadata = get_data_tx_metadata(tx, tx_id)?.unwrap_or_default();
    if !metadata.is_included() {
        return Err(reth_db::DatabaseError::Other(
            "Cannot set promoted_height without included_height".to_string(),
        ));
    }
    metadata.promoted_height = Some(height);
    put_data_tx_metadata(tx, tx_id, metadata)
}

/// Clear data transaction metadata (used during re-orgs)
pub fn clear_data_tx_metadata(
    tx: &(impl DbTxMut + DbTx),
    tx_id: &H256,
) -> Result<(), reth_db::DatabaseError> {
    // Delete the metadata entry entirely since we can't store without included_height
    tx.delete::<IrysDataTxMetadata>(*tx_id, None)?;
    Ok(())
}

/// Clear the promoted_height for a data transaction (used during re-orgs)
///
/// If `included_height` is still set, the row is kept with only `promoted_height` cleared.
/// If neither field would remain set after the clear, the row is deleted entirely.
pub fn clear_data_tx_promoted_height(
    tx: &(impl DbTxMut + DbTx),
    tx_id: &H256,
) -> Result<(), reth_db::DatabaseError> {
    let Some(mut metadata) = get_data_tx_metadata(tx, tx_id)? else {
        // Row absent — no-op; delete is safe but unnecessary.
        return Ok(());
    };
    metadata.promoted_height = None;
    // Only keep the row if included_height is still meaningful.
    if metadata.is_included() {
        put_data_tx_metadata(tx, tx_id, metadata)
    } else {
        tx.delete::<IrysDataTxMetadata>(*tx_id, None)?;
        Ok(())
    }
}

/// Batch operation: Set included_height for multiple data transactions
pub fn batch_set_data_tx_included_height<'a>(
    tx: &(impl DbTxMut + DbTx),
    tx_ids: impl IntoIterator<Item = &'a H256>,
    height: u64,
) -> Result<(), reth_db::DatabaseError> {
    for tx_id in tx_ids {
        set_data_tx_included_height(tx, tx_id, height)?;
    }
    Ok(())
}

/// Batch set the promoted_height for a list of data transactions
pub fn batch_set_data_tx_promoted_height<'a>(
    tx: &(impl DbTxMut + DbTx),
    tx_ids: impl IntoIterator<Item = &'a H256>,
    height: u64,
) -> Result<(), reth_db::DatabaseError> {
    for tx_id in tx_ids {
        set_data_tx_promoted_height(tx, tx_id, height)?;
    }
    Ok(())
}

/// Batch operation: Clear data transaction metadata (re-org handling)
pub fn batch_clear_data_tx_metadata<'a>(
    tx: &(impl DbTxMut + DbTx),
    tx_ids: impl IntoIterator<Item = &'a H256>,
) -> Result<(), reth_db::DatabaseError> {
    for tx_id in tx_ids {
        clear_data_tx_metadata(tx, tx_id)?;
    }
    Ok(())
}

/// Batch clear the promoted_height for a list of data transactions
pub fn batch_clear_data_tx_promoted_height<'a>(
    tx: &(impl DbTxMut + DbTx),
    tx_ids: impl IntoIterator<Item = &'a H256>,
) -> Result<(), reth_db::DatabaseError> {
    for tx_id in tx_ids {
        clear_data_tx_promoted_height(tx, tx_id)?;
    }
    Ok(())
}

/// Clear the included_height for a data transaction (used during re-orgs of term-ledger blocks).
///
/// Always deletes the row. A row with `{included: None, promoted: Some}` is
/// semantically illegal — `promoted_height` requires the tx to have been
/// included at some prior height, and the reorg invariant in
/// `BlockMigrationService::persist_metadata` guarantees the matching Publish
/// block is also in `blocks_to_clear`. Its `clear_data_tx_promoted_height`
/// call becomes a no-op on the already-deleted row. If the tx is re-canonical
/// on the new fork, its row is rewritten when that fork's block migrates
/// (`write_data_ledger_metadata` in `persist_block`), which also restores
/// `promoted_height` for any re-included Publish block.
pub fn clear_data_tx_included_height(
    tx: &impl DbTxMut,
    tx_id: &H256,
) -> Result<(), reth_db::DatabaseError> {
    tx.delete::<IrysDataTxMetadata>(*tx_id, None)?;
    Ok(())
}

/// Batch operation: Clear included_height for multiple data transactions (re-org handling).
pub fn batch_clear_data_tx_included_height<'a>(
    tx: &impl DbTxMut,
    tx_ids: impl IntoIterator<Item = &'a H256>,
) -> Result<(), reth_db::DatabaseError> {
    for tx_id in tx_ids {
        clear_data_tx_included_height(tx, tx_id)?;
    }
    Ok(())
}

/// Delete a data transaction header row from [`IrysDataTxHeaders`].
pub fn delete_tx_header(tx: &impl DbTxMut, tx_id: &H256) -> Result<(), reth_db::DatabaseError> {
    tx.delete::<IrysDataTxHeaders>(*tx_id, None)?;
    Ok(())
}

/// Batch delete data transaction header rows from [`IrysDataTxHeaders`].
pub fn batch_delete_tx_headers<'a>(
    tx: &impl DbTxMut,
    tx_ids: impl IntoIterator<Item = &'a H256>,
) -> Result<(), reth_db::DatabaseError> {
    for tx_id in tx_ids {
        delete_tx_header(tx, tx_id)?;
    }
    Ok(())
}

/// Delete a commitment transaction row from [`IrysCommitments`].
pub fn delete_commitment_tx(tx: &impl DbTxMut, tx_id: &H256) -> Result<(), reth_db::DatabaseError> {
    tx.delete::<IrysCommitments>(*tx_id, None)?;
    Ok(())
}

/// Batch delete commitment transaction rows from [`IrysCommitments`].
pub fn batch_delete_commitment_txs<'a>(
    tx: &impl DbTxMut,
    tx_ids: impl IntoIterator<Item = &'a H256>,
) -> Result<(), reth_db::DatabaseError> {
    for tx_id in tx_ids {
        delete_commitment_tx(tx, tx_id)?;
    }
    Ok(())
}

/// Returns `true` when `height` is a non-genesis epoch rollup block.
///
/// Non-genesis epoch blocks re-list every commitment of the epoch rather than
/// first-including them, so rollback/orphan cleanup must not delete commitment
/// metadata or commitment rows whose true inclusion block may still be canonical.
pub fn is_non_genesis_epoch_block(height: u64, num_blocks_in_epoch: u64) -> bool {
    height != 0 && num_blocks_in_epoch != 0 && height.is_multiple_of(num_blocks_in_epoch)
}

/// Clears canonical transaction metadata and orphaned transaction header/commitment
/// rows for a single orphaned or rolled-back block inside an existing consensus RW
/// transaction.
///
/// - Term ledgers (`Submit`, `OneYear`, `ThirtyDay`): deletes both
///   `IrysDataTxMetadata` and `IrysDataTxHeaders` rows.
/// - `Publish` ledger: clears `promoted_height` only, preserving `included_height`
///   and `IrysDataTxHeaders` when the underlying Submit block remains canonical.
/// - Commitments: skipped for non-genesis epoch rollup blocks (see
///   [`is_non_genesis_epoch_block`]); otherwise deletes both
///   `IrysCommitmentTxMetadata` and `IrysCommitments` rows.
pub fn clear_orphaned_block_tx_state(
    tx: &(impl DbTxMut + DbTx),
    header: &IrysBlockHeader,
    num_blocks_in_epoch: u64,
) -> Result<(), reth_db::DatabaseError> {
    let publish_id = u32::from(DataLedger::Publish);
    for dl in &header.data_ledgers {
        let tx_ids = &dl.tx_ids.0;
        if tx_ids.is_empty() {
            continue;
        }
        if dl.ledger_id == publish_id {
            batch_clear_data_tx_promoted_height(tx, tx_ids)?;
        } else {
            batch_clear_data_tx_included_height(tx, tx_ids)?;
            batch_delete_tx_headers(tx, tx_ids)?;
        }
    }

    let commitment_ids = header.commitment_tx_ids();
    if !commitment_ids.is_empty() && !is_non_genesis_epoch_block(header.height, num_blocks_in_epoch)
    {
        batch_clear_commitment_tx_metadata(tx, commitment_ids)?;
        batch_delete_commitment_txs(tx, commitment_ids)?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tables::ConsensusTables;
    use crate::{IrysDatabaseArgs as _, open_or_create_db};
    use reth_db::Database as _;
    use reth_db::mdbx::DatabaseArguments;

    #[test]
    fn test_commitment_metadata_operations() {
        let temp_dir = irys_testing_utils::utils::TempDirBuilder::new().build();
        let db = open_or_create_db(
            temp_dir.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().unwrap(),
        )
        .unwrap();

        let tx_id = H256::random();

        // Initially no metadata
        let metadata = db
            .view(|tx| get_commitment_tx_metadata(tx, &tx_id))
            .unwrap()
            .unwrap();
        assert!(metadata.is_none());

        // Set included height
        db.update(|tx| set_commitment_tx_included_height(tx, &tx_id, 100))
            .unwrap()
            .unwrap();

        // Verify it was set
        let metadata = db
            .view(|tx| get_commitment_tx_metadata(tx, &tx_id))
            .unwrap()
            .unwrap();
        assert_eq!(metadata.unwrap().included_height, Some(100));

        // Clear it
        db.update(|tx| clear_commitment_tx_metadata(tx, &tx_id))
            .unwrap()
            .unwrap();

        // Verify the metadata entry was deleted entirely
        let metadata = db
            .view(|tx| get_commitment_tx_metadata(tx, &tx_id))
            .unwrap()
            .unwrap();
        assert!(metadata.is_none());
    }

    #[test]
    fn test_data_metadata_operations() {
        let temp_dir = irys_testing_utils::utils::TempDirBuilder::new().build();
        let db = open_or_create_db(
            temp_dir.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().unwrap(),
        )
        .unwrap();

        let tx_id = H256::random();

        // Initially no metadata
        let metadata = db
            .view(|tx| get_data_tx_metadata(tx, &tx_id))
            .unwrap()
            .unwrap();
        assert!(metadata.is_none());

        // Set included height
        db.update(|tx| set_data_tx_included_height(tx, &tx_id, 100))
            .unwrap()
            .unwrap();

        // Verify it was set
        let metadata = db
            .view(|tx| get_data_tx_metadata(tx, &tx_id))
            .unwrap()
            .unwrap();
        assert_eq!(metadata.unwrap().included_height, Some(100));

        // Set promoted height
        db.update(|tx| set_data_tx_promoted_height(tx, &tx_id, 200))
            .unwrap()
            .unwrap();

        // Verify both are set
        let metadata = db
            .view(|tx| get_data_tx_metadata(tx, &tx_id))
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(metadata.included_height, Some(100));
        assert_eq!(metadata.promoted_height, Some(200));

        // Clear metadata
        db.update(|tx| clear_data_tx_metadata(tx, &tx_id))
            .unwrap()
            .unwrap();

        // Verify the metadata entry was deleted entirely (since we can't store without included_height)
        let metadata = db
            .view(|tx| get_data_tx_metadata(tx, &tx_id))
            .unwrap()
            .unwrap();
        assert!(metadata.is_none());
    }

    #[test]
    fn test_batch_commitment_operations() {
        let temp_dir = irys_testing_utils::utils::TempDirBuilder::new().build();
        let db = open_or_create_db(
            temp_dir.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().unwrap(),
        )
        .unwrap();

        let tx_ids = vec![H256::random(), H256::random(), H256::random()];

        // Batch set
        db.update(|tx| batch_set_commitment_tx_included_height(tx, &tx_ids, 200))
            .unwrap()
            .unwrap();

        // Verify all were set
        for tx_id in &tx_ids {
            let metadata = db
                .view(|tx| get_commitment_tx_metadata(tx, tx_id))
                .unwrap()
                .unwrap();
            assert_eq!(metadata.unwrap().included_height, Some(200));
        }

        // Batch clear
        db.update(|tx| batch_clear_commitment_tx_metadata(tx, &tx_ids))
            .unwrap()
            .unwrap();

        // Verify all metadata entries were deleted entirely
        for tx_id in &tx_ids {
            let metadata = db
                .view(|tx| get_commitment_tx_metadata(tx, tx_id))
                .unwrap()
                .unwrap();
            assert!(metadata.is_none());
        }
    }

    // ---- clear_data_tx_included_height tests ----

    /// When only `included_height` is set, clearing it should delete the row entirely
    /// (since a row with neither field set cannot be stored).
    #[test]
    fn clear_included_height_only_set_deletes_row() {
        let temp_dir = irys_testing_utils::utils::TempDirBuilder::new().build();
        let db = open_or_create_db(
            temp_dir.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().unwrap(),
        )
        .unwrap();

        let tx_id = H256::random();
        db.update(|tx| set_data_tx_included_height(tx, &tx_id, 42))
            .unwrap()
            .unwrap();

        // Verify it's there
        let meta = db
            .view(|tx| get_data_tx_metadata(tx, &tx_id))
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(meta.included_height, Some(42));
        assert_eq!(meta.promoted_height, None);

        // Clear it
        db.update(|tx| clear_data_tx_included_height(tx, &tx_id))
            .unwrap()
            .unwrap();

        // Row should be gone
        let meta = db
            .view(|tx| get_data_tx_metadata(tx, &tx_id))
            .unwrap()
            .unwrap();
        assert!(
            meta.is_none(),
            "row should be deleted when no fields remain"
        );
    }

    /// Clearing `included_height` always deletes the row, even when
    /// `promoted_height` was set. A `{included: None, promoted: Some}` row is
    /// semantically illegal — `promoted_height` requires the tx to have been
    /// included at a prior height, and the reorg invariant guarantees the
    /// matching Publish block is also being cleared in the same Phase 1.
    #[test]
    fn clear_included_height_deletes_row_even_when_promoted_is_set() {
        let temp_dir = irys_testing_utils::utils::TempDirBuilder::new().build();
        let db = open_or_create_db(
            temp_dir.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().unwrap(),
        )
        .unwrap();

        let tx_id = H256::random();
        db.update(|tx| set_data_tx_included_height(tx, &tx_id, 10))
            .unwrap()
            .unwrap();
        db.update(|tx| set_data_tx_promoted_height(tx, &tx_id, 20))
            .unwrap()
            .unwrap();

        db.update(|tx| clear_data_tx_included_height(tx, &tx_id))
            .unwrap()
            .unwrap();

        let meta = db
            .view(|tx| get_data_tx_metadata(tx, &tx_id))
            .unwrap()
            .unwrap();
        assert!(
            meta.is_none(),
            "row must be deleted; {{None, Some}} is an illegal persistent state"
        );
    }

    /// Calling `clear_data_tx_included_height` on a missing row is a no-op and
    /// must not return an error.
    #[test]
    fn clear_included_height_missing_row_is_noop() {
        let temp_dir = irys_testing_utils::utils::TempDirBuilder::new().build();
        let db = open_or_create_db(
            temp_dir.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().unwrap(),
        )
        .unwrap();

        let tx_id = H256::random();
        // No setup — row doesn't exist.
        db.update(|tx| clear_data_tx_included_height(tx, &tx_id))
            .unwrap()
            .unwrap();

        // Still absent, no panic/error.
        let meta = db
            .view(|tx| get_data_tx_metadata(tx, &tx_id))
            .unwrap()
            .unwrap();
        assert!(meta.is_none());
    }

    /// Calling `clear_data_tx_promoted_height` on a missing row is a no-op and
    /// must not return an error.
    #[test]
    fn clear_promoted_height_missing_row_is_noop() {
        let temp_dir = irys_testing_utils::utils::TempDirBuilder::new().build();
        let db = open_or_create_db(
            temp_dir.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().unwrap(),
        )
        .unwrap();

        let tx_id = H256::random();
        // No setup — row doesn't exist.
        db.update(|tx| clear_data_tx_promoted_height(tx, &tx_id))
            .unwrap()
            .unwrap();

        // Still absent, no panic/error.
        let meta = db
            .view(|tx| get_data_tx_metadata(tx, &tx_id))
            .unwrap()
            .unwrap();
        assert!(meta.is_none());
    }

    /// `batch_clear_data_tx_included_height` clears all supplied tx_ids.
    #[test]
    fn batch_clear_included_height_happy_path() {
        let temp_dir = irys_testing_utils::utils::TempDirBuilder::new().build();
        let db = open_or_create_db(
            temp_dir.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().unwrap(),
        )
        .unwrap();

        let tx_ids: Vec<H256> = (0..3).map(|_| H256::random()).collect();

        // Set included height for all
        db.update(|tx| batch_set_data_tx_included_height(tx, &tx_ids, 55))
            .unwrap()
            .unwrap();

        // Batch-clear
        db.update(|tx| batch_clear_data_tx_included_height(tx, &tx_ids))
            .unwrap()
            .unwrap();

        // All rows should be gone (only included_height was set)
        for tx_id in &tx_ids {
            let meta = db
                .view(|tx| get_data_tx_metadata(tx, tx_id))
                .unwrap()
                .unwrap();
            assert!(meta.is_none(), "row for {tx_id:?} should be deleted");
        }
    }

    #[test]
    fn test_batch_data_operations() {
        let temp_dir = irys_testing_utils::utils::TempDirBuilder::new().build();
        let db = open_or_create_db(
            temp_dir.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().unwrap(),
        )
        .unwrap();

        let tx_ids = vec![H256::random(), H256::random(), H256::random()];

        // First set included height (required before setting promoted height)
        db.update(|tx| batch_set_data_tx_included_height(tx, &tx_ids, 100))
            .unwrap()
            .unwrap();

        // Batch set promoted height
        db.update(|tx| batch_set_data_tx_promoted_height(tx, &tx_ids, 200))
            .unwrap()
            .unwrap();

        // Verify all were set
        for tx_id in &tx_ids {
            let metadata = db
                .view(|tx| get_data_tx_metadata(tx, tx_id))
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(metadata.included_height, Some(100));
            assert_eq!(metadata.promoted_height, Some(200));
        }

        // Batch clear promoted height
        db.update(|tx| batch_clear_data_tx_promoted_height(tx, &tx_ids))
            .unwrap()
            .unwrap();

        // Verify the promoted height was cleared but included height remains
        for tx_id in &tx_ids {
            let metadata = db
                .view(|tx| get_data_tx_metadata(tx, tx_id))
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(metadata.included_height, Some(100));
            assert_eq!(metadata.promoted_height, None);
        }
    }

    #[test]
    fn clear_orphaned_block_tx_state_handles_term_publish_and_epoch_commitments() {
        use crate::{
            commitment_tx_by_txid, insert_commitment_tx, insert_tx_header, tx_header_by_txid,
        };
        use irys_types::{
            CommitmentTransaction, CommitmentTransactionV2, CommitmentV2WithMetadata,
            DataTransactionHeader, DataTransactionHeaderV1, DataTransactionHeaderV1WithMetadata,
            DataTransactionLedger, DataTransactionMetadata, H256List, SystemLedger,
            SystemTransactionLedger,
        };

        let temp_dir = irys_testing_utils::utils::TempDirBuilder::new().build();
        let db = open_or_create_db(
            temp_dir.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().unwrap(),
        )
        .unwrap();

        let make_data_tx = |id: H256, ledger: DataLedger| {
            DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
                tx: DataTransactionHeaderV1 {
                    id,
                    ledger_id: u32::from(ledger),
                    ..Default::default()
                },
                metadata: DataTransactionMetadata::new(),
            })
        };
        let make_commitment = |id: H256| {
            CommitmentTransaction::V2(CommitmentV2WithMetadata::new(CommitmentTransactionV2 {
                id,
                ..Default::default()
            }))
        };

        let submit_tx = make_data_tx(H256::random(), DataLedger::Submit);
        let oneyear_tx = make_data_tx(H256::random(), DataLedger::OneYear);
        let thirtyday_tx = make_data_tx(H256::random(), DataLedger::ThirtyDay);
        let publish_only_tx = make_data_tx(H256::random(), DataLedger::Publish);
        let same_block_tx = make_data_tx(H256::random(), DataLedger::Publish);
        let orphan_commit = make_commitment(H256::random());
        let canonical_commit = make_commitment(H256::random());

        db.update(|tx| -> Result<(), reth_db::DatabaseError> {
            for data_tx in [
                &submit_tx,
                &oneyear_tx,
                &thirtyday_tx,
                &publish_only_tx,
                &same_block_tx,
            ] {
                insert_tx_header(tx, data_tx)
                    .map_err(|e| reth_db::DatabaseError::Other(e.to_string()))?;
            }
            for commit in [&orphan_commit, &canonical_commit] {
                insert_commitment_tx(tx, commit)
                    .map_err(|e| reth_db::DatabaseError::Other(e.to_string()))?;
            }

            set_data_tx_included_height(tx, &submit_tx.id, 4)?;
            set_data_tx_included_height(tx, &oneyear_tx.id, 4)?;
            set_data_tx_included_height(tx, &thirtyday_tx.id, 4)?;
            set_data_tx_included_height(tx, &publish_only_tx.id, 2)?;
            set_data_tx_promoted_height(tx, &publish_only_tx.id, 4)?;
            set_data_tx_included_height(tx, &same_block_tx.id, 4)?;
            set_data_tx_promoted_height(tx, &same_block_tx.id, 4)?;
            set_commitment_tx_included_height(tx, &orphan_commit.id(), 4)?;
            set_commitment_tx_included_height(tx, &canonical_commit.id(), 2)?;
            Ok(())
        })
        .unwrap()
        .unwrap();

        let ledger_entry = |ledger: DataLedger, ids: Vec<H256>| DataTransactionLedger {
            ledger_id: u32::from(ledger),
            tx_root: H256::zero(),
            tx_ids: H256List(ids),
            total_chunks: 0,
            expires: None,
            proofs: None,
            required_proof_count: None,
        };

        let mut orphan_block = IrysBlockHeader::new_mock_header();
        orphan_block.height = 4;
        orphan_block.data_ledgers = vec![
            ledger_entry(
                DataLedger::Publish,
                vec![publish_only_tx.id, same_block_tx.id],
            ),
            ledger_entry(DataLedger::Submit, vec![submit_tx.id, same_block_tx.id]),
            ledger_entry(DataLedger::OneYear, vec![oneyear_tx.id]),
            ledger_entry(DataLedger::ThirtyDay, vec![thirtyday_tx.id]),
        ];
        orphan_block.system_ledgers = vec![SystemTransactionLedger {
            ledger_id: u32::from(SystemLedger::Commitment),
            tx_ids: H256List(vec![orphan_commit.id()]),
        }];

        let mut epoch_rollup_block = IrysBlockHeader::new_mock_header();
        epoch_rollup_block.height = 10;
        epoch_rollup_block.data_ledgers = vec![];
        epoch_rollup_block.system_ledgers = vec![SystemTransactionLedger {
            ledger_id: u32::from(SystemLedger::Commitment),
            tx_ids: H256List(vec![canonical_commit.id()]),
        }];

        db.update(|tx| -> Result<(), reth_db::DatabaseError> {
            clear_orphaned_block_tx_state(tx, &orphan_block, 10)?;
            clear_orphaned_block_tx_state(tx, &epoch_rollup_block, 10)?;
            Ok(())
        })
        .unwrap()
        .unwrap();

        db.view(|tx| -> Result<(), reth_db::DatabaseError> {
            for deleted_id in [
                submit_tx.id,
                oneyear_tx.id,
                thirtyday_tx.id,
                same_block_tx.id,
            ] {
                assert!(get_data_tx_metadata(tx, &deleted_id)?.is_none());
                assert!(
                    tx_header_by_txid(tx, &deleted_id)
                        .map_err(|e| reth_db::DatabaseError::Other(e.to_string()))?
                        .is_none(),
                    "orphaned term-ledger header must be deleted"
                );
            }

            let publish_meta = get_data_tx_metadata(tx, &publish_only_tx.id)?
                .expect("Publish-only orphan must keep Submit included_height");
            assert_eq!(publish_meta.included_height, Some(2));
            assert_eq!(publish_meta.promoted_height, None);
            assert!(
                tx_header_by_txid(tx, &publish_only_tx.id)
                    .map_err(|e| reth_db::DatabaseError::Other(e.to_string()))?
                    .is_some(),
                "Publish-only orphan must keep canonical Submit tx header"
            );

            assert!(get_commitment_tx_metadata(tx, &orphan_commit.id())?.is_none());
            assert!(
                commitment_tx_by_txid(tx, &orphan_commit.id())
                    .map_err(|e| reth_db::DatabaseError::Other(e.to_string()))?
                    .is_none(),
                "orphaned non-epoch commitment must be deleted"
            );

            let kept_commit_meta = get_commitment_tx_metadata(tx, &canonical_commit.id())?
                .expect("epoch-rollup orphan must keep canonical commitment metadata");
            assert_eq!(kept_commit_meta.included_height, Some(2));
            assert!(
                commitment_tx_by_txid(tx, &canonical_commit.id())
                    .map_err(|e| reth_db::DatabaseError::Other(e.to_string()))?
                    .is_some(),
                "epoch-rollup orphan must keep canonical commitment row"
            );
            Ok(())
        })
        .unwrap()
        .unwrap();
    }
}
