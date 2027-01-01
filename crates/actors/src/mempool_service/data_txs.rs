use crate::chunk_ingress_service::ChunkIngressMessage;
use crate::data_tx_validation::{
    DataTxFeeDefect, DataTxStructuralDefect, FeeCheckMode, FeeKind, data_tx_structural_defect,
    validate_data_tx_ema_fees, validate_data_tx_fee_structure,
};
use crate::mempool_service::TxIngressError;
use crate::mempool_service::validate_tx_signature;
use crate::mempool_service::{Inner, TxReadError};
use crate::metrics;
use eyre::eyre;
use irys_database::{
    db::{DatabaseProviderCacheExt as _, IrysDatabaseExt as _},
    is_data_tx_canonically_migrated,
    tables::CachedDataRoots,
};
use irys_domain::HardforkConfigExt as _;

use irys_types::TxKnownStatus;
use irys_types::v2::GossipBroadcastMessageV2;
use irys_types::{
    DataLedger, DataTransactionHeader, H256, IrysTransactionCommon as _, SendTraced as _, U256,
};
use tracing::{debug, error, info, warn};

impl Inner {
    // Shared pre-checks for both API and Gossip data tx ingress paths.
    // Performs duplicate detection, signature validation, anchor validation, expiry computation,
    // and ledger parsing. Returns the resolved ledger and the computed expiry height.
    #[inline]
    #[tracing::instrument(level = "trace", skip_all, fields(tx.id = ?tx.id, tx.data_root = ?tx.data_root))]
    async fn precheck_data_ingress_common(
        &self,
        tx: &DataTransactionHeader,
    ) -> Result<(DataLedger, u64), TxIngressError> {
        // Reject structurally-invalid data txs (zero data_size, prefix_size > data_size,
        // foreign chain_id) using the same shared predicate as consensus prevalidation
        // (`data_tx_structural_defect`), so ingress and consensus enforce identical rules.
        // Cheap and fork-independent, so it runs before signature/anchor work.
        if let Some(defect) = data_tx_structural_defect(
            tx,
            self.config.consensus.chain_id,
            self.config.consensus.chunk_size,
            self.config.consensus.mempool.max_data_tx_chunks,
        ) {
            return Err(match defect {
                DataTxStructuralDefect::ZeroDataSize => TxIngressError::ZeroDataSize(tx.id),
                DataTxStructuralDefect::PrefixSizeExceedsDataSize { .. } => {
                    TxIngressError::PrefixSizeExceedsDataSize(tx.id)
                }
                DataTxStructuralDefect::ChainIdMismatch { expected, actual } => {
                    TxIngressError::ChainIdMismatch {
                        tx_id: tx.id,
                        expected,
                        actual,
                    }
                }
                DataTxStructuralDefect::DataSizeExceedsMax { chunks, max_chunks } => {
                    TxIngressError::DataSizeExceedsMax {
                        tx_id: tx.id,
                        chunks,
                        max_chunks,
                    }
                }
            });
        }

        // Fast-fail if this tx targets an unsupported ledger
        let ledger = DataLedger::try_from(tx.ledger_id)
            .map_err(|_| TxIngressError::InvalidLedger(tx.ledger_id))?;
        if !ledger.is_user_targetable() {
            return Err(TxIngressError::InvalidLedger(tx.ledger_id));
        }
        if matches!(ledger, DataLedger::OneYear | DataLedger::ThirtyDay) {
            // Valid only when Cascade hardfork is active (epoch-aligned activation)
            let cascade_active = {
                let tree = self.block_tree_read_guard.read();
                let epoch_snapshot = tree.canonical_epoch_snapshot();
                self.config
                    .node_config
                    .consensus_config()
                    .hardforks
                    .cascade_for_epoch(&epoch_snapshot)
                    .is_active()
            };
            if !cascade_active {
                return Err(TxIngressError::InvalidLedger(tx.ledger_id));
            }
        }
        // Fast-fail if we've recently seen this exact invalid payload (by signature fingerprint)
        {
            // Compute composite fingerprint: keccak(signature + prehash + id)
            // TODO: share the signature hash computed here with validate_signature
            let fingerprint = tx.fingerprint();
            if self
                .mempool_state
                .is_a_recent_invalid_fingerprint(&fingerprint)
                .await
            {
                return Err(TxIngressError::InvalidSignature(tx.signer));
            }
        }
        // Early exit if already known in mempool or DB
        {
            let tx_status = self
                .handle_data_tx_exists_message(tx.id)
                .await
                .map_err(|e| {
                    TxIngressError::Other(format!("DB error checking known tx: {:?}", e))
                })?;
            if tx_status.is_known_and_valid() {
                return Err(TxIngressError::Skipped);
            }
        }

        // Validate signature
        if let Err(e) = validate_tx_signature(tx) {
            self.mempool_state
                .mark_fingerprint_as_invalid(tx.fingerprint())
                .await;
            return Err(e);
        }

        // Validate anchor and compute expiry
        let anchor_height = self.validate_tx_anchor(tx).await?;
        let expiry_height = self.compute_expiry_height_from_anchor(anchor_height);

        // Validate and parse ledger type
        let ledger = self.parse_ledger(tx)?;

        Ok((ledger, expiry_height))
    }

    // Shared post-processing: insert into mempool, cache data_commitment with expiry,
    // process any pending chunks, and gossip the transaction.
    #[inline]
    #[tracing::instrument(level = "trace", skip_all, fields(tx.id = ?tx.id, tx.data_root = ?tx.data_root, expiry_height = expiry_height))]
    async fn postprocess_data_ingress(
        &self,
        tx: &DataTransactionHeader,
        expiry_height: u64,
        funding_verified: bool,
    ) -> Result<(), TxIngressError> {
        self.mempool_state
            .insert_tx_and_mark_valid_with_funding(tx, funding_verified)
            .await?;
        self.cache_data_root_with_expiry(tx, expiry_height);
        // Notify the ChunkIngressService to process any pending chunks for this data commitment
        // Drain only the chunks parked under this header's own commitment.
        let data_commitment = tx.data_commitment(&self.config.data_tree_geometry());
        if let Err(e) = self
            .service_senders
            .chunk_ingress
            .send_traced(ChunkIngressMessage::ProcessPendingChunks(data_commitment))
        {
            tracing::warn!(
                "Failed to send ProcessPendingChunks for data_commitment {:?}: {:?}",
                data_commitment,
                e
            );
        }
        self.broadcast_tx_gossip(tx);
        metrics::record_data_tx_ingested();
        Ok(())
    }
    #[tracing::instrument(level = "trace", skip_all, fields(tx.id = ?tx.id, tx.data_root = ?tx.data_root))]
    pub async fn handle_data_tx_ingress_message_gossip(
        &self,
        tx: DataTransactionHeader,
    ) -> Result<(), TxIngressError> {
        debug!(
            tx.id = ?tx.id,
            tx.data_root = ?tx.data_root,
            "Received data tx from Gossip"
        );

        // preserving promoted_height value on ingress is the safest policy
        // mutating on ingress would allow for various incorrect behaviours such as skipping already-promoted txs by consulting this flag
        // this allows proper chain-handling flows to adjust it if needed (e.g., on a reorg event)
        if tx.promoted_height().is_some() {
            warn!(
                "Ingressed tx {:?} has promoted_height set to {:?}; preserving existing promotion state",
                tx.id,
                tx.promoted_height()
            );
        }

        // Shared pre-checks: duplicate detection, signature, anchor/expiry, ledger parsing
        let (ledger, expiry_height) = self.precheck_data_ingress_common(&tx).await?;

        // Protocol fee structure checks:
        // - Gossip path skips Publish API-only checks (fork-relative EMA/pricing context).
        // - Term ledgers still validate perm_fee rejection and fee structure.
        self.validate_ledger_fee_structure(&tx, ledger, false)?;

        // Check canonical funding to gate eviction priority without rejecting
        // fork-relative gossip when the mempool has spare capacity. An unfunded
        // gossip tx can never evict resident txs by claiming an arbitrary `term_fee`.
        let funding_verified = self.is_data_tx_funded(&tx);

        // Shared post-processing
        self.postprocess_data_ingress(&tx, expiry_height, funding_verified)
            .await
    }

    #[tracing::instrument(level = "trace", skip_all, fields(tx.id = ?tx.id, tx.data_root = ?tx.data_root))]
    pub async fn handle_data_tx_ingress_message_api(
        &self,
        mut tx: DataTransactionHeader,
    ) -> Result<(), TxIngressError> {
        debug!(
            tx.id = ?tx.id,
            tx.data_root = ?tx.data_root,
            "Received data tx from API"
        );

        tx.set_promoted_height(None);

        // Shared pre-checks: duplicate detection, signature, anchor/expiry, ledger parsing
        let (ledger, expiry_height) = self.precheck_data_ingress_common(&tx).await?;

        // Validate fees against authoritative EMA pricing (API only)
        // This provides immediate feedback to API users if their transaction fees are insufficient
        self.validate_data_tx_ema_pricing(&tx)?;

        // Validate funding against canonical chain (API only)
        self.validate_data_tx_funding(&tx).await?;

        // Protocol fee structure checks (API validates Publish fee structure too; gossip skips it)
        self.validate_ledger_fee_structure(&tx, ledger, true)?;

        // Shared post-processing (API path already verified funding above)
        self.postprocess_data_ingress(&tx, expiry_height, true)
            .await
    }

    fn validate_ledger_fee_structure(
        &self,
        tx: &DataTransactionHeader,
        ledger: DataLedger,
        validate_publish: bool,
    ) -> Result<(), TxIngressError> {
        match ledger {
            DataLedger::Publish if validate_publish => self.validate_fee_structure_api_only(tx),
            DataLedger::Publish => Ok(()),
            DataLedger::OneYear | DataLedger::ThirtyDay => validate_data_tx_fee_structure(
                tx,
                ledger,
                irys_types::UnixTimestamp::from_secs(0),
                &self.config,
                false,
            )
            .map_err(map_fee_defect_to_ingress),
            DataLedger::Submit => Err(TxIngressError::InvalidLedger(tx.ledger_id)),
        }
    }

    /// Returns whether the signer has sufficient balance on the canonical chain (including
    /// pending EVM transactions) to cover `tx.total_cost()`. Used by gossip ingress to decide
    /// eviction eligibility without rejecting fork-relative transactions while capacity remains.
    fn is_data_tx_funded(&self, tx: &DataTransactionHeader) -> bool {
        match self
            .reth_node_adapter
            .get_balance_irys_canonical_and_pending(tx.signer, None)
        {
            Ok(balance) => balance >= tx.total_cost(),
            Err(e) => {
                tracing::debug!(
                    tx.id = %tx.id,
                    tx.signer = %tx.signer,
                    tx.error = %e,
                    "Failed to fetch balance for gossiped data tx; treating as unfunded for eviction"
                );
                false
            }
        }
    }

    /// Validates that a data transaction has sufficient balance to cover its fees.
    /// Checks the balance against the canonical chain tip.
    #[tracing::instrument(level = "trace", skip_all, fields(tx.id = ?tx.id, tx.signer = ?tx.signer))]
    async fn validate_data_tx_funding(
        &self,
        tx: &DataTransactionHeader,
    ) -> Result<(), TxIngressError> {
        // Fetch balance from canonical chain (None = canonical tip)
        let balance: U256 = self
            .reth_node_adapter
            .get_balance_irys_canonical_and_pending(tx.signer, None)
            .map_err(|e| {
                tracing::error!(
                    tx.id = %tx.id,
                    tx.signer = %tx.signer,
                    tx.error = %e,
                    "Failed to fetch balance for data tx"
                );
                TxIngressError::BalanceFetchError {
                    address: tx.signer.to_string(),
                    reason: e.to_string(),
                }
            })?;

        let required = tx.total_cost();

        if balance < required {
            tracing::warn!(
                tx.id = %tx.id,
                account.balance = %balance,
                tx.required_balance = %required,
                tx.signer = %tx.signer,
                "Insufficient balance for data tx"
            );
            metrics::record_data_tx_unfunded();
            return Err(TxIngressError::Unfunded(tx.id));
        }

        tracing::debug!(
            tx.id = %tx.id,
            account.balance = %balance,
            tx.required_balance = %required,
            "Funding validated for data tx"
        );

        Ok(())
    }

    /// Validates data transaction fees against the authoritative EMA pricing.
    /// Uses `ema_for_public_pricing()` which returns the stable price from 2 intervals ago.
    /// This is the price that users should use when calculating their transaction fees.
    ///
    /// Ensures that user-provided fees are >= minimum required based on current EMA pricing.
    #[tracing::instrument(level = "trace", skip_all, fields(tx.id = ?tx.id, tx.data_size = tx.data_size))]
    fn validate_data_tx_ema_pricing(
        &self,
        tx: &DataTransactionHeader,
    ) -> Result<(), TxIngressError> {
        // Get the authoritative EMA pricing, latest block timestamp, and height from canonical tip
        // All captured from the same read guard to avoid mixing data from different chain states.
        let (ema_snapshot, latest_block_timestamp_secs, latest_height) = {
            let tree = self.block_tree_read_guard.read();
            let (canonical, _) = tree.get_canonical_chain();
            let last_block_entry = canonical
                .last()
                .ok_or_else(|| TxIngressError::Other("Empty canonical chain".to_string()))?;
            let ema = tree
                .get_ema_snapshot(&last_block_entry.block_hash())
                .ok_or_else(|| TxIngressError::Other("EMA snapshot not found".to_string()))?;
            let timestamp_secs = last_block_entry.header().timestamp_secs();
            let height = last_block_entry.height();
            (ema, timestamp_secs, height)
        };

        let pricing_ema = ema_snapshot.ema_for_public_pricing();
        let next_block_height = latest_height + 1;

        let ledger = DataLedger::try_from(tx.ledger_id)
            .map_err(|_| TxIngressError::InvalidLedger(tx.ledger_id))?;

        if let Err(defect) = validate_data_tx_ema_fees(
            tx,
            ledger,
            next_block_height,
            latest_block_timestamp_secs,
            pricing_ema,
            &self.config,
            FeeCheckMode::Ingress,
        ) {
            match &defect {
                DataTxFeeDefect::InsufficientTermFee { expected, .. } => tracing::warn!(
                    tx.id = %tx.id,
                    tx.term_fee = %tx.term_fee,
                    expected_term_fee = %expected,
                    pricing_ema = %pricing_ema.amount,
                    "Data tx insufficient term_fee"
                ),
                DataTxFeeDefect::InsufficientPermFee { expected, actual } => tracing::warn!(
                    tx.id = %tx.id,
                    tx.perm_fee = %actual,
                    expected_perm_fee = %expected,
                    pricing_ema = %pricing_ema.amount,
                    "Data tx insufficient perm_fee"
                ),
                _ => {}
            }
            return Err(map_fee_defect_to_ingress(defect));
        }

        tracing::debug!(
            tx.id = %tx.id,
            pricing_ema = %pricing_ema.amount,
            term_fee = %tx.term_fee,
            "Data tx EMA pricing validated"
        );

        Ok(())
    }

    /// Computes the pre-confirmation expiry height given a resolved anchor height.
    fn compute_expiry_height_from_anchor(&self, anchor_height: u64) -> u64 {
        let anchor_expiry_depth = self.config.consensus.mempool.tx_anchor_expiry_depth as u64;
        anchor_height + anchor_expiry_depth
    }

    /// Parses the ledger id from the tx and maps errors to TxIngressError.
    fn parse_ledger(&self, tx: &DataTransactionHeader) -> Result<DataLedger, TxIngressError> {
        DataLedger::try_from(tx.ledger_id)
            .map_err(|_err| TxIngressError::InvalidLedger(tx.ledger_id))
    }

    /// Caches data_commitment with expiry, logging success/failure.
    #[tracing::instrument(level = "trace", skip_all, fields(tx.id = ?tx.id, tx.data_root = ?tx.data_root, expiry_height = expiry_height))]
    fn cache_data_root_with_expiry(&self, tx: &DataTransactionHeader, expiry_height: u64) {
        let geometry = self.config.data_tree_geometry();
        match self
            .irys_db
            .update_cache_eyre(|db_tx| record_data_root_expiry(db_tx, tx, expiry_height, &geometry))
        {
            Ok(()) => {
                info!(
                    data_root = %tx.data_root,
                    tx.id = %tx.id,
                    source = "tx_ingress",
                    expiry_height,
                    "cached_data_root.write"
                );
                if let Err(error) = self
                    .service_senders
                    .chunk_ingress
                    .send_traced(ChunkIngressMessage::ProcessPendingIngressProofsForTx(tx.id))
                {
                    warn!(tx.id = %tx.id, ?error, "Failed to wake pending ingress proofs");
                }
            }
            Err(db_error) => {
                error!(
                    data_root = %tx.data_root,
                    tx.id = %tx.id,
                    source = "tx_ingress",
                    expiry_height,
                    error = ?db_error,
                    "cached_data_root.write_failed"
                );
            }
        };
    }

    /// Broadcasts the transaction over gossip, with error logging.
    fn broadcast_tx_gossip(&self, tx: &DataTransactionHeader) {
        let gossip_broadcast_message = GossipBroadcastMessageV2::from(tx.clone());
        if let Err(error) = self
            .service_senders
            .gossip_broadcast
            .send_traced(gossip_broadcast_message)
        {
            tracing::error!("Failed to send gossip data for tx {}: {:?}", tx.id, error);
        }
    }

    /// API-only validation of fee distribution structures for Publish ledger.
    fn validate_fee_structure_api_only(
        &self,
        tx: &DataTransactionHeader,
    ) -> Result<(), TxIngressError> {
        if tx.perm_fee.is_none() {
            return Err(TxIngressError::Other(
                "Perm fee must be present".to_string(),
            ));
        }

        // Get latest block's timestamp for hardfork params
        let latest_block_timestamp_secs = {
            let tree = self.block_tree_read_guard.read();
            let (canonical, _) = tree.get_canonical_chain();
            let last_block_entry = canonical
                .last()
                .ok_or_else(|| TxIngressError::Other("Empty canonical chain".to_string()))?;
            last_block_entry.header().timestamp_secs()
        };
        validate_data_tx_fee_structure(
            tx,
            DataLedger::Publish,
            latest_block_timestamp_secs,
            &self.config,
            true,
        )
        .map_err(map_fee_defect_to_ingress)
    }

    /// checks mempool and mdbx
    pub async fn handle_data_tx_exists_message(
        &self,
        txid: H256,
    ) -> Result<TxKnownStatus, TxReadError> {
        let status = self.mempool_state.mempool_data_tx_status(&txid).await;
        if let Some(status) = status {
            return Ok(status);
        }

        db_data_tx_status(&self.irys_db, &txid)
    }
}

fn db_data_tx_status(
    db: &irys_database::DatabaseProvider,
    txid: &H256,
) -> Result<TxKnownStatus, TxReadError> {
    match db.view_eyre(|tx| is_data_tx_canonically_migrated(tx, txid)) {
        Ok(true) => Ok(TxKnownStatus::Migrated),
        Ok(false) => Ok(TxKnownStatus::Unknown),
        Err(_) => Err(TxReadError::DatabaseError),
    }
}

fn map_fee_defect_to_ingress(defect: DataTxFeeDefect) -> TxIngressError {
    match defect {
        DataTxFeeDefect::InvalidLedger(id) => TxIngressError::InvalidLedger(id),
        DataTxFeeDefect::TermLedgerHasPermFee => TxIngressError::FundMisalignment(
            "Term-only ledger transactions must not have a perm_fee".to_string(),
        ),
        DataTxFeeDefect::CascadeNotConfigured => {
            TxIngressError::FundMisalignment("Cascade hardfork not configured".to_string())
        }
        DataTxFeeDefect::FeeCalculationFailed { kind, reason } => {
            let label = match kind {
                FeeKind::Term => "term",
                FeeKind::Perm => "perm",
            };
            TxIngressError::FundMisalignment(format!("Failed to calculate {label} fee: {reason}"))
        }
        DataTxFeeDefect::MissingPermFee => {
            TxIngressError::FundMisalignment("Publish tx missing perm_fee".to_string())
        }
        DataTxFeeDefect::InsufficientTermFee { expected, actual } => {
            TxIngressError::FundMisalignment(format!(
                "Insufficient term fee: provided {actual}, required {expected}"
            ))
        }
        DataTxFeeDefect::InsufficientPermFee { expected, actual } => {
            TxIngressError::FundMisalignment(format!(
                "Insufficient perm fee: provided {actual}, required {expected}"
            ))
        }
        DataTxFeeDefect::InvalidTermFeeStructure(reason) => {
            TxIngressError::FundMisalignment(format!("Invalid term fee structure: {reason}"))
        }
        DataTxFeeDefect::InvalidPermFeeStructure(reason) => {
            TxIngressError::FundMisalignment(format!("Invalid perm fee structure: {reason}"))
        }
    }
}

/// Caches the data commitment of `tx` and raises its pre-confirmation expiry to
/// `expiry_height`. A commitment outlives every tx that references it, so the cache
/// prune cannot evict a commitment while one of its txs is included but not migrated.
fn record_data_root_expiry(
    db_tx: &irys_database::ScopedTxMut<irys_database::Cache>,
    tx: &DataTransactionHeader,
    expiry_height: u64,
    geometry: &irys_types::data_tree::Geometry,
) -> eyre::Result<()> {
    let mut cdr = irys_database::cache_data_root(db_tx, tx, None, geometry)?
        .ok_or_else(|| eyre!("failed to cache data_root"))?;
    cdr.expiry_height = Some(
        cdr.expiry_height
            .map_or(expiry_height, |existing| existing.max(expiry_height)),
    );
    db_tx.put::<CachedDataRoots>(tx.data_commitment(geometry), cdr)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use irys_database::DatabaseProviderTestExt as _;
    use irys_types::{ConsensusConfig, DataRoot, H256};

    /// A later tx on a shared data commitment with an older anchor must not lower its expiry.
    #[test]
    fn shared_data_root_keeps_latest_expiry() -> eyre::Result<()> {
        let dir = irys_testing_utils::utils::TempDirBuilder::new().build();
        let db =
            irys_database::DatabaseProvider::for_testing(dir.path(), &dir.path().join("cache"))?;
        let consensus = ConsensusConfig::testing();
        let geometry = consensus.data_tree_geometry()?;
        let data_root = DataRoot(H256::random());
        let make_tx = || {
            let mut tx = DataTransactionHeader::new(&consensus);
            tx.id = H256::random();
            tx.data_root = data_root;
            tx
        };
        let data_commitment = make_tx().data_commitment(&geometry);

        db.update_cache_eyre(|db_tx| record_data_root_expiry(db_tx, &make_tx(), 119, &geometry))?;
        db.update_cache_eyre(|db_tx| record_data_root_expiry(db_tx, &make_tx(), 101, &geometry))?;

        let cdr =
            db.update_cache_eyre(|db_tx| Ok(db_tx.get::<CachedDataRoots>(data_commitment)?))?;
        assert_eq!(cdr.expect("root cached").expiry_height, Some(119));
        Ok(())
    }

    /// Orphaned header rows in `IrysDataTxHeaders` without canonical metadata/MBH
    /// must report `TxKnownStatus::Unknown` so re-ingested txs are not skipped.
    #[test]
    fn db_data_tx_status_treats_orphaned_header_as_unknown() -> eyre::Result<()> {
        use irys_database::{
            insert_block_header, insert_tx_header, set_data_tx_included_height,
            tables::MigratedBlockHashes,
        };
        use irys_types::{H256List, IrysBlockHeader};
        use reth_db::transaction::DbTxMut as _;

        let dir = irys_testing_utils::utils::TempDirBuilder::new().build();
        let db =
            irys_database::DatabaseProvider::for_testing(dir.path(), &dir.path().join("cache"))?;
        let consensus = ConsensusConfig::testing();
        let mut tx = DataTransactionHeader::new(&consensus);
        tx.id = H256::random();

        // Bare header row (simulating orphaned/legacy header without canonical inclusion).
        db.update_eyre(|db_tx| insert_tx_header(db_tx, &tx))?;
        assert!(matches!(
            db_data_tx_status(&db, &tx.id),
            Ok(TxKnownStatus::Unknown)
        ));

        // Canonical block + metadata makes it Migrated.
        db.update_eyre(|db_tx| {
            let mut header = IrysBlockHeader::new_mock_header();
            header.height = 2;
            header.block_hash = H256::random();
            header.data_ledgers[DataLedger::Submit].tx_ids = H256List(vec![tx.id]);
            insert_block_header(db_tx, &header)?;
            db_tx.put::<MigratedBlockHashes>(2, header.block_hash)?;
            set_data_tx_included_height(db_tx, &tx.id, 2)?;
            Ok(())
        })?;
        assert!(matches!(
            db_data_tx_status(&db, &tx.id),
            Ok(TxKnownStatus::Migrated)
        ));

        Ok(())
    }
}
