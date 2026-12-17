pub mod commitment_txs;
pub mod data_txs;
pub mod facade;
pub mod lifecycle;
pub mod pledge_provider;
pub mod types;

pub use facade::*;
pub use types::*;

use crate::block_tree_service::ReorgEvent;
use crate::chunk_ingress_service::ChunkIngressState;
use crate::pledge_provider::MempoolPledgeProvider;
use crate::services::ServiceSenders;
use crate::shadow_tx_generator::PublishLedgerWithTxs;
use crate::{MempoolReadGuard, TxMetadata};
use irys_database::DatabaseProvider;
use irys_database::db::IrysDatabaseExt as _;
use irys_domain::{BlockTreeReadGuard, CommitmentSnapshotStatus, get_atomic_file};
use irys_reth_node_bridge::IrysRethNodeAdapter;
use irys_storage::RecoveredMempoolState;
use irys_types::CommitmentTypeV2;
use irys_types::{
    BoundedFee, Config, H256, IrysTransactionCommon, IrysTransactionId, NodeConfig, SealedBlock,
    U256,
};
use irys_types::{
    CommitmentTransaction, CommitmentValidationError, DataCommitment, DataTransactionHeader,
    IrysAddress, MempoolConfig,
};
use irys_types::{TokioServiceHandle, Traced, TxKnownStatus};
use lru::LruCache;
use reth::rpc::types::BlockId;
use reth::tasks::shutdown::Shutdown;
use std::fmt::Display;
use std::fs;
use std::io::Write as _;
use std::num::NonZeroUsize;
use std::pin::pin;
use std::time::Duration;
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};
use tokio::sync::{RwLock, Semaphore, broadcast, mpsc::UnboundedReceiver, oneshot};
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;
use tracing::{Instrument as _, Span, debug, error, info, instrument, warn};

/// Public helper to validate that a commitment transaction is sufficiently funded.
/// Checks the current balance of the signer via the provided reth adapter and ensures it
/// covers the total cost (value + fee) of the transaction.
#[inline]
#[tracing::instrument(level = "trace", skip_all, fields(tx.id = ?commitment_tx.id(), tx.signer = ?commitment_tx.signer()))]
pub async fn validate_funding(
    reth_adapter: &IrysRethNodeAdapter,
    commitment_tx: &irys_types::CommitmentTransaction,
    parent_evm_block_id: Option<BlockId>,
) -> Result<(), TxIngressError> {
    // Fetch the current balance of the signer
    let balance: irys_types::U256 = reth_adapter
        .get_balance_irys_canonical_and_pending(commitment_tx.signer(), parent_evm_block_id)
        .map_err(|e| {
            tracing::error!(
                tx.id = %commitment_tx.id(),
                tx.signer = %commitment_tx.signer(),
                tx.error = %e,
                "Failed to fetch balance for commitment tx"
            );
            TxIngressError::BalanceFetchError {
                address: commitment_tx.signer().to_string(),
                reason: e.to_string(),
            }
        })?;

    let required = commitment_tx.total_cost();

    if balance < required {
        tracing::warn!(
            tx.id = %commitment_tx.id(),
            account.balance = %balance,
            tx.required_balance = %required,
            tx.signer = %commitment_tx.signer(),
            "Insufficient balance for commitment tx"
        );
        return Err(TxIngressError::Unfunded {
            tx_id: commitment_tx.id(),
            required,
            balance,
        });
    }

    tracing::debug!(
        tx.id = %commitment_tx.id(),
        account.balance = %balance,
        tx.required_balance = %required,
        "Funding validated for commitment tx"
    );

    Ok(())
}

/// Public helper to validate a commitment transaction's basic invariants used during
/// block discovery and mempool selection:
/// - fee must meet minimum requirements
/// - account must have enough funds at the specified EVM block state (Pass None for new incoming
///   transactions - this will validate against the current canonical tip)
/// - value must match the commitment type rules
#[inline]
#[tracing::instrument(level = "trace", skip_all, fields(tx.id = ?commitment_tx.id(), tx.signer = ?commitment_tx.signer()))]
pub async fn validate_commitment_transaction(
    reth_adapter: &IrysRethNodeAdapter,
    consensus: &irys_types::ConsensusConfig,
    commitment_tx: &irys_types::CommitmentTransaction,
    parent_evm_block_id: Option<BlockId>,
) -> Result<(), TxIngressError> {
    debug!(
        tx.id = ?commitment_tx.id(),
        tx.signer = ?commitment_tx.signer(),
        "Validating commitment transaction"
    );
    // Fee
    commitment_tx.validate_fee(consensus).map_err(|e| {
        warn!(
            tx.id = ?commitment_tx.id(),
            tx.signer = ?commitment_tx.signer(),
            tx.error = ?e,
            "Commitment tx fee validation failed"
        );
        TxIngressError::from(e)
    })?;

    // Funding
    validate_funding(reth_adapter, commitment_tx, parent_evm_block_id)
        .await
        .map_err(|e| {
            warn!(
                tx.id = ?commitment_tx.id(),
                tx.signer = ?commitment_tx.signer(),
                tx.error = ?e,
                "Commitment tx funding validation failed"
            );
            e
        })?;

    // Value
    commitment_tx.validate_value(consensus).map_err(|e| {
        warn!(
            tx.id = ?commitment_tx.id(),
            tx.signer = ?commitment_tx.signer(),
            tx.error = ?e,
            "Commitment tx value validation failed"
        );
        TxIngressError::from(e)
    })?;
    Ok(())
}

#[derive(Debug)]
pub struct Inner {
    pub block_tree_read_guard: BlockTreeReadGuard,
    pub config: Config,
    pub irys_db: DatabaseProvider,
    pub reth_node_adapter: IrysRethNodeAdapter,
    pub mempool_state: AtomicMempoolState,
    /// Reference to all the services we can send messages to
    pub service_senders: ServiceSenders,
    /// Pledge provider for commitment transaction validation
    pub pledge_provider: MempoolPledgeProvider,
    message_handler_semaphore: Arc<Semaphore>,
    max_concurrent_tasks: u32,
    /// Shared state handle for reading chunk ingress pending count
    pub chunk_ingress_state: ChunkIngressState,
}

/// Messages that the Mempool Service handler supports
#[derive(Debug)]
pub enum MempoolServiceMessage {
    /// Block Confirmed, read publish txs from block. Overwrite copies in mempool with proof
    BlockConfirmed(Arc<SealedBlock>),
    /// Confirm commitment tx exists in mempool
    CommitmentTxExists(H256, oneshot::Sender<Result<TxKnownStatus, TxReadError>>),
    /// Ingress CommitmentTransaction into the mempool (from API)
    ///
    /// This function performs a series of checks and validations:
    /// - Skips the transaction if it is already known to be invalid or previously processed
    /// - Validates the transaction's anchor and signature
    /// - Inserts the valid transaction into the mempool and database
    /// - Processes any pending pledge transactions that depended on this commitment
    /// - Gossips the transaction to peers if accepted
    /// - Caches the transaction for unstaked signers to be reprocessed later
    IngestCommitmentTxFromApi(
        CommitmentTransaction,
        oneshot::Sender<Result<(), TxIngressError>>,
    ),
    /// Ingress CommitmentTransaction into the mempool (from Gossip)
    IngestCommitmentTxFromGossip(
        CommitmentTransaction,
        oneshot::Sender<Result<(), TxIngressError>>,
    ),
    /// Confirm data tx exists in mempool or database
    DataTxExists(H256, oneshot::Sender<Result<TxKnownStatus, TxReadError>>),
    /// validate and process an incoming DataTransactionHeader (from API)
    IngestDataTxFromApi(
        DataTransactionHeader,
        oneshot::Sender<Result<(), TxIngressError>>,
    ),
    /// validate and process an incoming DataTransactionHeader (from Gossip)
    IngestDataTxFromGossip(
        DataTransactionHeader,
        oneshot::Sender<Result<(), TxIngressError>>,
    ),
    GetState(oneshot::Sender<AtomicMempoolState>),
    /// Remove the set of txids from any blocklists (recent_invalid_txs)
    RemoveFromBlacklist(Vec<H256>, oneshot::Sender<()>),
    UpdateStakeAndPledgeWhitelist(HashSet<IrysAddress>, oneshot::Sender<()>),
    CloneStakeAndPledgeWhitelist(oneshot::Sender<HashSet<IrysAddress>>),
    /// Obtain a read guard with broad access to mempool state.
    /// Avoid holding the guard across long‑running operations to prevent
    /// reducing mempool write throughput.
    GetReadGuard(oneshot::Sender<MempoolReadGuard>),
}

impl MempoolServiceMessage {
    /// Returns the variant name as a static string for tracing/logging purposes
    pub fn variant_name(&self) -> &'static str {
        match self {
            Self::BlockConfirmed(_) => "BlockConfirmed",
            Self::CommitmentTxExists(_, _) => "CommitmentTxExists",
            Self::IngestCommitmentTxFromApi(_, _) => "IngestCommitmentTxFromApi",
            Self::IngestCommitmentTxFromGossip(_, _) => "IngestCommitmentTxFromGossip",
            Self::DataTxExists(_, _) => "DataTxExists",
            Self::IngestDataTxFromApi(_, _) => "IngestDataTxFromApi",
            Self::IngestDataTxFromGossip(_, _) => "IngestDataTxFromGossip",
            Self::GetState(_) => "GetState",
            Self::RemoveFromBlacklist(_, _) => "RemoveFromBlacklist",
            Self::UpdateStakeAndPledgeWhitelist(_, _) => "UpdateStakeAndPledgeWhitelist",
            Self::CloneStakeAndPledgeWhitelist(_) => "CloneStakeAndPledgeWhitelist",
            Self::GetReadGuard(_) => "GetReadGuard",
        }
    }
}

impl Inner {
    #[tracing::instrument(level = "trace", skip_all, err)]
    /// handle inbound MempoolServiceMessage and send oneshot responses where required to do so
    pub async fn handle_message(&self, msg: MempoolServiceMessage) -> eyre::Result<()> {
        match msg {
            MempoolServiceMessage::BlockConfirmed(sealed_block) => {
                let block_hash = sealed_block.header().block_hash;
                let block_height = sealed_block.header().height;
                if let Err(e) = self.handle_block_confirmed_message(sealed_block).await {
                    tracing::error!(
                        "Failed to handle block confirmed message for block {} (height {}): {:#}",
                        block_hash,
                        block_height,
                        e
                    );
                }
            }
            MempoolServiceMessage::IngestCommitmentTxFromApi(commitment_tx, response) => {
                let response_message = self
                    .handle_ingress_commitment_tx_message_api(commitment_tx)
                    .instrument(tracing::info_span!(
                        "mempool.ingest_commitment_tx",
                        source = "api"
                    ))
                    .await;
                if let Err(e) = response.send(response_message) {
                    tracing::error!("response.send() error: {:?}", e);
                };
            }
            MempoolServiceMessage::IngestCommitmentTxFromGossip(commitment_tx, response) => {
                let response_message = self
                    .handle_ingress_commitment_tx_message_gossip(commitment_tx)
                    .instrument(tracing::info_span!(
                        "mempool.ingest_commitment_tx",
                        source = "gossip"
                    ))
                    .await;
                if let Err(e) = response.send(response_message) {
                    tracing::error!("response.send() error: {:?}", e);
                };
            }
            MempoolServiceMessage::DataTxExists(txid, response) => {
                let response_value = self.handle_data_tx_exists_message(txid).await;
                if let Err(e) = response.send(response_value) {
                    tracing::error!("response.send() error: {:?}", e);
                };
            }
            MempoolServiceMessage::CommitmentTxExists(txid, response) => {
                let response_value = self.handle_commitment_tx_exists_message(txid).await;
                if let Err(e) = response.send(response_value) {
                    tracing::error!("response.send() error: {:?}", e);
                };
            }
            MempoolServiceMessage::IngestDataTxFromApi(tx, response) => {
                let response_value = self
                    .handle_data_tx_ingress_message_api(tx)
                    .instrument(tracing::info_span!(
                        "mempool.ingest_data_tx",
                        source = "api"
                    ))
                    .await;
                if let Err(e) = response.send(response_value) {
                    tracing::error!("response.send() error: {:?}", e);
                };
            }
            MempoolServiceMessage::IngestDataTxFromGossip(tx, response) => {
                let response_value = self
                    .handle_data_tx_ingress_message_gossip(tx)
                    .instrument(tracing::info_span!(
                        "mempool.ingest_data_tx",
                        source = "gossip"
                    ))
                    .await;
                if let Err(e) = response.send(response_value) {
                    tracing::error!("response.send() error: {:?}", e);
                };
            }

            MempoolServiceMessage::GetState(response) => {
                if let Err(e) = response.send(self.mempool_state.clone()) {
                    tracing::error!("response.send() error: {:?}", e);
                }
            }
            MempoolServiceMessage::RemoveFromBlacklist(tx_ids, response) => {
                let response_value = self.remove_from_blacklists(tx_ids).await;
                if let Err(e) = response.send(response_value) {
                    tracing::error!("response.send() error: {:?}", e);
                };
            }
            MempoolServiceMessage::UpdateStakeAndPledgeWhitelist(new_entries, response) => {
                self.extend_stake_and_pledge_whitelist(new_entries).await;
                if let Err(e) = response.send(()) {
                    tracing::error!("response.send() error: {:?}", e);
                };
            }
            MempoolServiceMessage::CloneStakeAndPledgeWhitelist(tx) => {
                let whitelist = self.get_stake_and_pledge_whitelist_cloned().await;
                if let Err(e) = tx.send(whitelist) {
                    tracing::error!("response.send() error: {:?}", e);
                };
            }
            MempoolServiceMessage::GetReadGuard(tx) => {
                let guard = MempoolReadGuard::new(self.mempool_state.clone());
                if let Err(e) = tx.send(guard) {
                    tracing::error!("response.send() error: {:?}", e);
                };
            }
        }
        Ok(())
    }

    #[tracing::instrument(level = "trace", skip_all, fields(tx.count = tx_ids.len()))]
    async fn remove_from_blacklists(&self, tx_ids: Vec<H256>) {
        self.mempool_state.remove_blacklisted_txids(&tx_ids).await;
    }

    // Helper to validate anchor
    // this takes in an IrysTransaction and validates the anchor
    // if the anchor is valid, returns anchor block height
    #[instrument(level = "trace", skip_all, fields(tx.id = ?tx.id(), anchor = %tx.anchor()))]
    pub async fn validate_tx_anchor(
        &self,
        tx: &impl IrysTransactionCommon,
    ) -> Result<u64, TxIngressError> {
        let tx_id = tx.id();
        let anchor = tx.anchor();

        let latest_height = self
            .block_tree_read_guard
            .latest_canonical_block_height()
            .ok_or_else(|| {
                TxIngressError::Other("empty canonical chain in block tree".to_owned())
            })?;

        // let anchor_height = self.get_anchor_height(tx_id, anchor).await?;

        let anchor_height = match crate::anchor_validation::get_anchor_height(
            &self.block_tree_read_guard,
            &self.irys_db,
            anchor,
            false, /* does not need to be canonical */
        )
        .map_err(|e| {
            TxIngressError::DatabaseError(format!(
                "Error getting anchor height for {}: {}",
                anchor, e
            ))
        })? {
            Some(height) => height,
            None => {
                return Err(TxIngressError::InvalidAnchor(anchor));
            }
        };

        // is this anchor too old? The applicable window depends on the tx kind
        // (data vs commitment) — the tx itself reports it, so no call site can
        // pass the wrong depth.
        let anchor_expiry_depth = tx.anchor_expiry_depth(&self.config.consensus);
        let min_anchor_height = latest_height.saturating_sub(anchor_expiry_depth);

        let too_old = anchor_height < min_anchor_height;

        if !too_old {
            debug!("valid block hash anchor for tx ");
            return Ok(anchor_height);
        } else {
            self.mempool_state.mark_tx_as_invalid(
                tx_id,
                format!(
                    "Invalid anchor value for tx {tx_id} - anchor {anchor}@{anchor_height} is too old ({anchor_height}<{min_anchor_height})"
                )
            ).await;

            return Err(TxIngressError::InvalidAnchor(anchor));
        }
    }

    #[tracing::instrument(level = "trace", skip_all)]
    pub async fn persist_mempool_to_disk(&self) -> eyre::Result<()> {
        let base_path = self.config.node_config.mempool_dir();

        let commitment_tx_path = base_path.join("commitment_tx");
        fs::create_dir_all(commitment_tx_path.clone())?;
        let commitment_hash_map = self.mempool_state.get_all_commitment_tx().await;
        for tx in commitment_hash_map.values() {
            // Create a filepath for this transaction
            let tx_path = commitment_tx_path.join(format!("{}.json", tx.id()));

            // Check to see if the file exists
            if tx_path.exists() {
                continue;
            }

            // If not, write it to  {mempool_dir}/commitment_tx/{txid}.json
            let json = serde_json::to_string(tx)?;
            debug!("{}", json);
            debug!("{}", tx_path.display());

            let mut file = get_atomic_file(tx_path)?;
            file.write_all(json.as_bytes())?;
            file.commit()?;
        }

        let storage_tx_path = base_path.join("storage_tx");
        fs::create_dir_all(storage_tx_path.clone())?;
        let storage_hash_map = self.get_all_storage_tx().await;
        for tx in storage_hash_map.values() {
            // Create a filepath for this transaction
            let tx_path = storage_tx_path.join(format!("{}.json", tx.id));

            // Check to see if the file exists
            if tx_path.exists() {
                continue;
            }

            // If not, write it to  {mempool_dir}/storage_tx/{txid}.json
            let json = serde_json::to_string(tx)?;

            let mut file = get_atomic_file(tx_path)?;
            file.write_all(json.as_bytes())?;
            file.commit()?;
        }

        Ok(())
    }

    #[tracing::instrument(level = "trace", skip_all)]
    pub async fn restore_mempool_from_disk(&self) {
        let recovered =
            RecoveredMempoolState::load_from_disk(&self.config.node_config.mempool_dir(), true)
                .await;

        for (_txid, commitment_tx) in recovered.commitment_txs {
            if let Err(e) = self
                .handle_ingress_commitment_tx_message_gossip(commitment_tx)
                .await
                .inspect_err(|_| {
                    tracing::warn!("Commitment tx ingress error during mempool restore from disk")
                })
            {
                tracing::warn!(
                    "Commitment tx ingress error during mempool restore from disk: {:?}",
                    e
                );
            }
        }

        for (_txid, storage_tx) in recovered.storage_txs {
            if let Err(e) = self
                .handle_data_tx_ingress_message_gossip(storage_tx)
                .await
                .inspect_err(|_| {
                    tracing::warn!("Storage tx ingress error during mempool restore from disk")
                })
            {
                tracing::warn!(
                    "Storage tx ingress error during mempool restore from disk: {:?}",
                    e
                );
            }
        }

        self.mempool_state.wipe_blacklists().await;
    }

    /// After restoring the mempool from disk, reconstruct metadata fields
    /// (included_height, promoted_height) from the database. The
    /// `#[serde(skip)]` on `DataTransactionMetadata` means these fields are lost
    /// during serialization. The DB carries them only for **migrated**
    /// (finalized) inclusions — `BlockMigrationService` writes them at migration,
    /// not at confirmation — so this restores the finalized view. A
    /// confirmed-but-unmigrated tx correctly comes back as pending: its block was
    /// never durably persisted, so claiming it "confirmed" would name a block the
    /// node no longer has.
    pub async fn reconstruct_metadata_from_db(&self) {
        // Startup-only path: no other writers exist yet, so the timeout-guarded
        // `mempool_state.write()` helper is unnecessary here. Direct write is safe.
        let mut state = self.mempool_state.state.write().await;
        let mut reconstructed = 0_u64;
        for (txid, tx_header) in state.valid_submit_ledger_tx.iter_mut() {
            let db_meta = match self.irys_db.view_eyre(|tx| {
                irys_database::get_data_tx_metadata(tx, txid).map_err(|e| eyre::eyre!("{:?}", e))
            }) {
                Ok(meta) => meta,
                Err(e) => {
                    tracing::error!(tx.id = %txid, "Failed to read tx metadata from DB: {e}");
                    None
                }
            };
            if let Some(meta) = db_meta {
                let mut changed = false;
                if meta.included_height.is_some() {
                    tx_header.metadata_mut().included_height = meta.included_height;
                    changed = true;
                }
                if meta.promoted_height.is_some() {
                    tx_header.metadata_mut().promoted_height = meta.promoted_height;
                    changed = true;
                }
                if changed {
                    reconstructed += 1;
                }
            }
        }
        if reconstructed > 0 {
            tracing::info!(
                reconstructed,
                "Reconstructed metadata (included_height, promoted_height) from DB for mempool txs"
            );
        }
    }

    async fn extend_stake_and_pledge_whitelist(&self, new_entries: HashSet<IrysAddress>) {
        self.mempool_state
            .extend_stake_and_pledge_whitelist(new_entries)
            .await;
    }

    async fn get_stake_and_pledge_whitelist_cloned(&self) -> HashSet<IrysAddress> {
        self.mempool_state
            .get_stake_and_pledge_whitelist_cloned()
            .await
    }
}

/// Validate a transaction's cryptographic signature.
/// Returns Ok(()) if valid, Err(InvalidSignature) if invalid.
/// Does NOT mark the fingerprint as invalid — callers must do that themselves.
#[instrument(level = "trace", skip_all, fields(tx.id = ?tx.id()))]
pub(crate) fn validate_tx_signature<
    T: irys_types::versioning::Signable + IrysTransactionCommon + std::fmt::Debug + serde::Serialize,
>(
    tx: &T,
) -> Result<(), TxIngressError> {
    if tx.is_signature_valid() {
        debug!(
            "Tx {} signature is valid for signer {}",
            &tx.id(),
            &tx.signer()
        );
        Ok(())
    } else {
        let fingerprint = tx.fingerprint();
        warn!(
            "Tx {} signature is invalid (fingerprint {:?})",
            &tx.id(),
            fingerprint
        );
        debug!(
            target = "invalid_tx_header_json",
            "Invalid tx: {:#}",
            &serde_json::to_string(&tx)
                .unwrap_or_else(|e| format!("error serializing invalid tx: {}\n{:?}", e, tx))
        );
        Err(TxIngressError::InvalidSignature(tx.signer()))
    }
}

/// Promotion readiness evaluation outcomes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromotionStatus {
    AlreadyPromoted,
    MissingSubmitInclusion,
    InsufficientProofs,
    Ready,
}

/// Mempool state. All methods on this structure are quick utility methods. No function acquires
/// more than one lock, and no function makes a call to any other function of the
/// AtomicMempoolState structure, eliminating the possibility of deadlocks.
///
/// **Exception**: `write_for_reorg()` returns a raw write guard for callers that need to hold
/// the lock across multiple operations (e.g., reorg revalidation in `lifecycle.rs`). Callers
/// holding this guard must NOT call any other `AtomicMempoolState` method.
///
/// Although this structure has private read and write methods, these should not be used outside
/// the AtomicMempoolState under any condition.
#[derive(Debug, Clone)]
pub struct AtomicMempoolState {
    state: Arc<RwLock<MempoolState>>,
    /// Shutdown token used to request a graceful node shutdown when the mempool
    /// detects an unrecoverable lock contention. Wired up by `spawn_service`;
    /// `None` in tests where lock contention surfaces only as `Err` (no node
    /// to bring down). `Arc<OnceLock<…>>` lets all clones observe the token
    /// once it is installed without breaking existing constructors.
    shutdown_token: Arc<std::sync::OnceLock<CancellationToken>>,
}

impl AtomicMempoolState {
    pub fn new(inner: MempoolState) -> Self {
        Self {
            state: Arc::new(RwLock::new(inner)),
            shutdown_token: Arc::new(std::sync::OnceLock::new()),
        }
    }

    /// Wires up the node-wide cancellation token so that fatal lock contention
    /// can request a graceful node shutdown via the lifecycle's `select!`.
    /// Idempotent: only the first call takes effect; subsequent calls are
    /// silently ignored (the OnceLock semantics).
    pub fn install_shutdown_token(&self, token: CancellationToken) {
        let _ = self.shutdown_token.set(token);
    }

    /// Cancels the installed shutdown token and emits a FATAL log line with
    /// the operation that detected the contention. The lifecycle's `select!`
    /// picks up the cancellation and runs the ordered-shutdown path. No-op
    /// when no token has been installed (test fixtures).
    fn signal_fatal_shutdown(&self, op: &str) {
        error!(
            op,
            "FATAL: mempool lock contention detected; initiating graceful node shutdown"
        );
        if let Some(token) = self.shutdown_token.get() {
            token.cancel();
        }
    }

    pub async fn remove_blacklisted_txids(&self, tx_ids: &[H256]) {
        let mut state = match self.write().await {
            Ok(g) => g,
            Err(e) => {
                warn!(
                    ?e,
                    "Mempool write lock contention; skipping remove_blacklisted_txids"
                );
                return;
            }
        };
        for tx_id in tx_ids {
            state.recent_invalid_tx.pop(tx_id);
        }
    }

    /// Marks a given tx as invalid, adding it's ID to `recent_invalid_tx` and removing it from `recent_valid_tx`
    pub async fn mark_tx_as_invalid(&self, tx_id: IrysTransactionId, err_reason: impl ToString) {
        match self.write().await {
            Ok(mut g) => g.mark_tx_as_invalid(tx_id, err_reason),
            Err(e) => warn!(
                ?e,
                "Mempool write lock contention; skipping mark_tx_as_invalid"
            ),
        }
    }

    /// Batch-removes expired data txs under a single write lock.
    /// Each entry is (tx_id, anchor) — the anchor is used for the InvalidAnchor error reason.
    ///
    /// Returns `Err(LockContention)` so callers can keep the mempool in sync
    /// with downstream caches: the `prune_pending_txs` flow must skip the
    /// `CachedDataRoots` invalidation when this returns Err, otherwise the
    /// cache would drop txid references that the mempool still retains.
    pub async fn batch_prune_data_txs(&self, expired: &[(H256, H256)]) -> Result<(), MempoolError> {
        // Skip the lock entirely on an empty input so a benign no-op cannot
        // race steady-state contention into a fatal-shutdown signal via
        // `write()`'s timeout path.
        if expired.is_empty() {
            return Ok(());
        }
        let mut g = self.write().await?;
        g.batch_prune_data_txs(expired);
        Ok(())
    }

    /// Batch-removes expired commitment txs under a single write lock.
    /// Each entry is (tx_id, anchor) — the anchor is used for the InvalidAnchor error reason.
    ///
    /// Returns `Err(LockContention)` so callers can react to a winding-down
    /// mempool. Commitment-tx pruning is independent of `CachedDataRoots`, so
    /// failure here does not affect the data-tx cache invariants enforced by
    /// `batch_prune_data_txs`.
    pub async fn batch_prune_commitment_txs(
        &self,
        expired: &[(H256, H256)],
    ) -> Result<(), MempoolError> {
        // Skip the lock entirely on an empty input so a benign no-op cannot
        // race steady-state contention into a fatal-shutdown signal via
        // `write()`'s timeout path.
        if expired.is_empty() {
            return Ok(());
        }
        let mut g = self.write().await?;
        g.batch_prune_commitment_txs(expired);
        Ok(())
    }

    /// Returns all valid commitment txs sorted by the priority rules.
    ///
    /// Best-effort under contention: `read()` already triggered
    /// `signal_fatal_shutdown` when the timeout fired, so the lifecycle is
    /// winding down by the time the empty `Vec` reaches the caller. Block
    /// production (`tx_selector`) consumes empty as authoritative — the
    /// resulting under-filled block is acceptable because the FCU/migration
    /// pipeline downstream is also being torn down. The empty path is NOT
    /// safe outside the shutdown window; if ever called from a steady-state
    /// path, switch to a `Result`-returning variant.
    pub async fn sorted_commitments(&self) -> Vec<CommitmentTransaction> {
        let mempool_state_guard = match self.read().await {
            Ok(g) => g,
            Err(e) => {
                warn!(
                    ?e,
                    "Mempool read lock contention; sorted_commitments returning empty (signal_fatal_shutdown already triggered)"
                );
                return Vec::new();
            }
        };

        mempool_state_guard
            .valid_commitment_tx
            .values()
            .flat_map(|txs| txs.iter().cloned())
            .collect::<Vec<_>>()
    }

    /// Get specific commitment transactions by their IDs from the mempool
    ///
    /// This searches both:
    /// - `valid_commitment_tx`: Validated commitment transactions organized by address
    /// - `pending_pledges`: Out-of-order pledge transactions waiting for dependencies
    ///
    /// Returns a HashMap containing only the requested transactions that were found.
    ///
    /// Complexity: O(n + m) where n is the number of requested IDs and m is the total
    /// number of transactions in the mempool.
    /// Returns `Err(MempoolError::LockContention)` when the read lock is
    /// contended past `LOCK_TIMEOUT`. Callers that drive peer-attributed
    /// validation (e.g. block_discovery, gossip handlers) MUST propagate this
    /// error rather than treating an empty result as "tx absent" — a
    /// contended local mempool would otherwise penalise an honest peer for
    /// our own contention.
    pub async fn get_commitment_txs(
        &self,
        commitment_tx_ids: &[IrysTransactionId],
    ) -> Result<HashMap<IrysTransactionId, CommitmentTransaction>, MempoolError> {
        const PRESUMED_PLEDGES_PER_ACCOUNT: usize = 4;
        let mempool_state_guard = self.read().await?;

        // Build lookup map of ALL transactions in mempool - O(m)
        let mut all_txs = HashMap::with_capacity(
            mempool_state_guard.valid_commitment_tx.len()
                + mempool_state_guard.pending_pledges.len() * PRESUMED_PLEDGES_PER_ACCOUNT,
        );

        // Collect from valid_commitment_tx
        for txs in mempool_state_guard.valid_commitment_tx.values() {
            for tx in txs {
                all_txs.insert(tx.id(), tx);
            }
        }

        // Collect from pending_pledges
        for (_, inner_cache) in mempool_state_guard.pending_pledges.iter() {
            for (id, tx) in inner_cache.iter() {
                all_txs.insert(*id, tx);
            }
        }

        // Lookup requested transactions - O(n)
        Ok(commitment_tx_ids
            .iter()
            .filter_map(|tx_id| all_txs.get(tx_id).map(|tx| (*tx_id, (*tx).clone())))
            .collect())
    }

    /// Get specific data transactions by their IDs from the mempool
    ///
    /// This searches `valid_submit_ledger_tx` for the requested transactions.
    ///
    /// Returns a HashMap containing only the requested transactions that were found.
    ///
    /// Complexity: O(n) where n is the number of requested IDs.
    /// Returns `Err(MempoolError::LockContention)` when the read lock is
    /// contended past `LOCK_TIMEOUT`. See `get_commitment_txs` for why this
    /// must remain typed rather than collapsing to an empty result.
    pub async fn get_data_txs(
        &self,
        data_tx_ids: &[IrysTransactionId],
    ) -> Result<HashMap<IrysTransactionId, DataTransactionHeader>, MempoolError> {
        let mempool_state_guard = self.read().await?;
        let mut results = HashMap::with_capacity(data_tx_ids.len());
        for tx_id in data_tx_ids {
            if let Some(tx) = mempool_state_guard.valid_submit_ledger_tx.get(tx_id) {
                results.insert(*tx_id, tx.clone());
            }
        }
        Ok(results)
    }

    // wipes all the "blacklists", primarily used after trying to restore the mempool from disk so that validation errors then (i.e if we have a saved tx that uses an anchor from some blocks that we forgot we when restarted) don't affect block validation
    // right now this only wipes `recent_invalid_tx`
    pub async fn wipe_blacklists(&self) {
        let mut write = match self.write().await {
            Ok(g) => g,
            Err(e) => {
                warn!(
                    ?e,
                    "Mempool write lock contention; skipping wipe_blacklists"
                );
                return;
            }
        };
        write.recent_invalid_tx.clear();
        write.recent_invalid_payload_fingerprints.clear();
    }

    /// Status for metrics: all zero when the read lock timed out.
    pub async fn get_status(
        &self,
        config: &NodeConfig,
        chunk_ingress: &ChunkIngressState,
    ) -> MempoolStatus {
        if let Some(status) = self.try_get_status(config, chunk_ingress).await {
            return status;
        }
        let pending_chunks_count = chunk_ingress.pending_chunks_count().await;
        let mempool_config = config.consensus_config().mempool;
        MempoolStatus {
            data_tx_count: 0,
            commitment_tx_count: 0,
            pending_chunks_count,
            pending_pledges_count: 0,
            recent_valid_tx_count: 0,
            recent_invalid_tx_count: 0,
            data_tx_total_size: 0,
            config: mempool_config,
            data_tx_capacity_pct: 0.0,
            commitment_address_capacity_pct: 0.0,
        }
    }

    /// Exact status for HTTP. `None` means the read lock timed out.
    pub async fn try_get_status(
        &self,
        config: &NodeConfig,
        chunk_ingress: &ChunkIngressState,
    ) -> Option<MempoolStatus> {
        // Read chunk ingress count first to avoid holding the mempool lock across the await.
        let pending_chunks_count = chunk_ingress.pending_chunks_count().await;

        let state = match self.read().await {
            Ok(g) => g,
            Err(e) => {
                warn!(
                    ?e,
                    "Mempool read lock contention; no mempool status was read"
                );
                return None;
            }
        };

        // Calculate total data size
        let data_tx_total_size: u64 = state
            .valid_submit_ledger_tx
            .values()
            .map(|tx| tx.data_size)
            .sum();

        let mempool_config = &config.consensus_config().mempool;

        // Calculate capacity utilization
        let data_tx_capacity_pct = if state.max_submit_txs > 0 {
            (state.valid_submit_ledger_tx.len() as f64 / state.max_submit_txs as f64) * 100.0
        } else {
            0.0
        };

        let commitment_address_capacity_pct = if state.max_commitment_addresses > 0 {
            (state.valid_commitment_tx.len() as f64 / state.max_commitment_addresses as f64) * 100.0
        } else {
            0.0
        };

        // Log capacity warnings
        if data_tx_capacity_pct > 90.0 {
            warn!(
                mempool.data_tx_capacity = data_tx_capacity_pct,
                mempool.data_tx_count = state.valid_submit_ledger_tx.len(),
                mempool.data_tx_max = state.max_submit_txs,
                "Data tx mempool approaching capacity"
            );
        }

        if commitment_address_capacity_pct > 90.0 {
            warn!(
                mempool.commitment_address_capacity = commitment_address_capacity_pct,
                mempool.commitment_address_count = state.valid_commitment_tx.len(),
                mempool.commitment_address_max = state.max_commitment_addresses,
                "Commitment address mempool approaching capacity"
            );
        }

        debug!(
            mempool.data_tx_capacity = data_tx_capacity_pct,
            mempool.commitment_address_capacity = commitment_address_capacity_pct,
            "Mempool capacity utilization"
        );

        Some(MempoolStatus {
            data_tx_count: state.valid_submit_ledger_tx.len(),
            commitment_tx_count: state.valid_commitment_tx.values().map(Vec::len).sum(),
            pending_chunks_count,
            pending_pledges_count: state.pending_pledges.len(),
            recent_valid_tx_count: state.recent_valid_tx.len(),
            recent_invalid_tx_count: state.recent_invalid_tx.len(),
            data_tx_total_size,
            config: mempool_config.clone(),
            data_tx_capacity_pct,
            commitment_address_capacity_pct,
        })
    }

    /// Unconfirmed pending txs for `GET /v1/mempool/txs`.
    ///
    /// Omits confirmed metadata (`included_height` / `promoted_height`). Each
    /// list is sorted ascending by raw `H256` id and paged independently via
    /// [`MempoolTxsCursor`]. `chunk_size` derives `chunks` (clamped to ≥1).
    /// `None` means the read lock timed out: an empty page would look like an
    /// empty mempool.
    pub async fn try_get_pending_txs(
        &self,
        chunk_size: u64,
        chunk_ingress: &ChunkIngressState,
        limit: usize,
        cursor: MempoolTxsCursor,
    ) -> Option<MempoolPendingTxs> {
        /// Sort/dedup by id, apply list-local `after`, truncate to `limit`.
        /// Returns `(page, full_unconfirmed_total, has_more)`.
        fn paginate_by_id<T>(
            mut items: Vec<T>,
            id_of: impl Fn(&T) -> H256,
            after: Option<H256>,
            limit: usize,
        ) -> (Vec<T>, usize, bool) {
            items.sort_by_key(&id_of);
            items.dedup_by(|a, b| id_of(a) == id_of(b));
            let total = items.len();
            if let Some(after) = after {
                items.retain(|t| id_of(t) > after);
            }
            let more = items.len() > limit;
            items.truncate(limit);
            (items, total, more)
        }

        let pending_chunks_count = chunk_ingress.pending_chunks_count().await;
        let chunk_size = chunk_size.max(1);

        let state = match self.read().await {
            Ok(g) => g,
            Err(e) => {
                warn!(
                    ?e,
                    "Mempool read lock contention; no pending transaction page was read"
                );
                return None;
            }
        };

        // Confirmed txs stay in mempool for reorgs — exclude them here.
        let data_txs: Vec<MempoolPendingDataTx> = state
            .valid_submit_ledger_tx
            .values()
            .filter(|tx| tx.metadata().included_height.is_none() && tx.promoted_height().is_none())
            .map(|tx| {
                let byte_size = tx.data_size;
                MempoolPendingDataTx {
                    id: tx.id,
                    byte_size,
                    chunks: byte_size.div_ceil(chunk_size),
                    data_root: tx.data_root.0,
                    ledger_id: tx.ledger_id,
                }
            })
            .collect();

        // Include `pending_pledges` (out-of-order, still unconfirmed).
        let commitment_txs: Vec<MempoolPendingCommitmentTx> = state
            .valid_commitment_tx
            .values()
            .flatten()
            .chain(
                state
                    .pending_pledges
                    .iter()
                    .flat_map(|(_, inner)| inner.iter().map(|(_, tx)| tx)),
            )
            .filter(|tx| tx.metadata().included_height.is_none())
            .map(|tx| MempoolPendingCommitmentTx {
                id: tx.id(),
                address: tx.signer(),
            })
            .collect();

        let (data_txs, total_data_tx_count, data_more) =
            paginate_by_id(data_txs, |t| t.id, cursor.after_data_id, limit);
        let (commitment_txs, total_commitment_tx_count, commitment_more) =
            paginate_by_id(commitment_txs, |t| t.id, cursor.after_commitment_id, limit);
        let truncated = data_more || commitment_more;
        let next_cursor = truncated.then(|| cursor.advance(&data_txs, &commitment_txs).encode());

        Some(MempoolPendingTxs {
            data_tx_count: data_txs.len(),
            commitment_tx_count: commitment_txs.len(),
            data_txs,
            commitment_txs,
            pending_chunks_count,
            truncated,
            next_cursor,
            total_data_tx_count: truncated.then_some(total_data_tx_count),
            total_commitment_tx_count: truncated.then_some(total_commitment_tx_count),
        })
    }

    pub async fn mark_fingerprint_as_invalid(&self, fingerprint: H256) {
        match self.write().await {
            Ok(mut g) => {
                g.recent_invalid_payload_fingerprints.put(fingerprint, ());
            }
            Err(e) => warn!(
                ?e,
                "Mempool write lock contention; skipping mark_fingerprint_as_invalid"
            ),
        }
    }

    pub async fn is_a_recent_invalid_fingerprint(&self, fingerprint: &H256) -> bool {
        match self.read().await {
            Ok(g) => g.recent_invalid_payload_fingerprints.contains(fingerprint),
            Err(e) => {
                warn!(
                    ?e,
                    "Mempool read lock contention; is_a_recent_invalid_fingerprint returning false"
                );
                false
            }
        }
    }

    pub async fn extend_stake_and_pledge_whitelist(&self, new_entries: HashSet<IrysAddress>) {
        match self.write().await {
            Ok(mut g) => g.stake_and_pledge_whitelist.extend(new_entries),
            Err(e) => warn!(
                ?e,
                "Mempool write lock contention; skipping extend_stake_and_pledge_whitelist"
            ),
        }
    }

    pub async fn get_stake_and_pledge_whitelist_cloned(&self) -> HashSet<IrysAddress> {
        match self.read().await {
            Ok(g) => g.stake_and_pledge_whitelist.clone(),
            Err(e) => {
                warn!(
                    ?e,
                    "Mempool read lock contention; whitelist returning empty"
                );
                HashSet::new()
            }
        }
    }

    pub async fn valid_submit_ledger_tx_cloned(
        &self,
        tx_id: &H256,
    ) -> Option<DataTransactionHeader> {
        self.state
            .read()
            .await
            .valid_submit_ledger_tx
            .get(tx_id)
            .cloned()
    }

    /// Snapshot of all valid Submit-ledger txs.
    ///
    /// Best-effort under contention: see `sorted_commitments` for the full
    /// shutdown-window contract. Returning an empty `HashMap` on contention
    /// causes `tx_selector` to produce an under-filled block, but the
    /// lifecycle is already winding down via `signal_fatal_shutdown`.
    pub async fn all_valid_submit_ledgers_cloned(&self) -> HashMap<H256, DataTransactionHeader> {
        match self.read().await {
            Ok(g) => g.valid_submit_ledger_tx.clone(),
            Err(e) => {
                warn!(
                    ?e,
                    "Mempool read lock contention; all_valid_submit_ledgers_cloned returning empty (signal_fatal_shutdown already triggered)"
                );
                HashMap::new()
            }
        }
    }

    /// For confirmed blocks, we log warnings but don't fail if mempool is full
    pub async fn bounded_insert_data_tx(&self, header: DataTransactionHeader) {
        let mut mempool_guard = match self.write().await {
            Ok(g) => g,
            Err(e) => {
                warn!(
                    ?e,
                    "Mempool write lock contention; skipping bounded_insert_data_tx"
                );
                return;
            }
        };
        if let Err(e) = mempool_guard.bounded_insert_data_tx(header.clone()) {
            warn!(
                tx.id = ?header.id,
                error = ?e,
                "Failed to insert confirmed promoted tx into mempool (likely at capacity)"
            );
        }
        mempool_guard.recent_valid_tx.put(header.id, ());
    }

    pub async fn count_mempool_commitments(
        &self,
        user_address: &IrysAddress,
        commitment_type_filter: impl Fn(CommitmentTypeV2) -> bool,
        seen_ids: &mut HashSet<H256>,
    ) -> u64 {
        let mempool = match self.read().await {
            Ok(g) => g,
            Err(e) => {
                warn!(
                    ?e,
                    "Mempool read lock contention; count_mempool_commitments returning 0"
                );
                return 0;
            }
        };

        mempool
            .valid_commitment_tx
            .get(user_address)
            .map(|txs| {
                txs.iter()
                    .filter(|tx| commitment_type_filter(tx.commitment_type()))
                    .filter(|tx| seen_ids.insert(tx.id()))
                    .count() as u64
            })
            .unwrap_or(0)
    }

    /// Inserts tx into the mempool and marks it as recently valid.
    /// Uses bounded insertion which may evict lowest-fee transactions when at capacity.
    pub async fn insert_tx_and_mark_valid(
        &self,
        tx: &DataTransactionHeader,
    ) -> Result<(), TxIngressError> {
        self.insert_tx_and_mark_valid_with_funding(tx, true).await
    }

    /// Inserts tx into the mempool and marks it as recently valid, recording whether its
    /// funding was verified on the canonical chain. Unverified transactions cannot evict
    /// existing entries when the mempool is at capacity, and are evicted ahead of funded
    /// transactions regardless of claimed `term_fee`.
    pub async fn insert_tx_and_mark_valid_with_funding(
        &self,
        tx: &DataTransactionHeader,
        funding_verified: bool,
    ) -> Result<(), TxIngressError> {
        self.write()
            .await?
            .insert_tx_and_mark_valid_with_funding(tx, funding_verified)
    }

    pub async fn all_valid_commitment_txs_cloned(
        &self,
    ) -> HashMap<IrysAddress, Vec<CommitmentTransaction>> {
        match self.read().await {
            Ok(g) => g.valid_commitment_tx.clone(),
            Err(e) => {
                warn!(
                    ?e,
                    "Mempool read lock contention; all_valid_commitment_txs_cloned returning empty"
                );
                HashMap::new()
            }
        }
    }

    pub async fn all_valid_submit_ledger_ids(&self) -> Vec<H256> {
        match self.read().await {
            Ok(g) => g.valid_submit_ledger_tx.keys().copied().collect::<Vec<_>>(),
            Err(e) => {
                warn!(
                    ?e,
                    "Mempool read lock contention; all_valid_submit_ledger_ids returning empty"
                );
                Vec::new()
            }
        }
    }

    pub async fn all_valid_commitment_ledger_addresses(&self) -> Vec<IrysAddress> {
        match self.read().await {
            Ok(g) => g.valid_commitment_tx.keys().copied().collect::<Vec<_>>(),
            Err(e) => {
                warn!(
                    ?e,
                    "Mempool read lock contention; all_valid_commitment_ledger_addresses returning empty"
                );
                Vec::new()
            }
        }
    }

    pub async fn valid_commitment_txs_cloned(
        &self,
        address: &IrysAddress,
    ) -> Option<Vec<CommitmentTransaction>> {
        self.state
            .read()
            .await
            .valid_commitment_tx
            .get(address)
            .cloned()
    }

    pub async fn remove_valid_submit_ledger_tx(&self, tx_id: &H256) {
        match self.write().await {
            Ok(mut g) => {
                g.valid_submit_ledger_tx.remove(tx_id);
                g.unfunded_submit_txs.remove(tx_id);
            }
            Err(e) => warn!(
                ?e,
                "Mempool write lock contention; skipping remove_valid_submit_ledger_tx"
            ),
        }
    }

    /// Drops unconfirmed data transactions that failed canonical funding checks during
    /// block selection, freeing their mempool slots while keeping `recent_valid_tx` intact
    /// so identical unfunded gossip payloads are not immediately re-admitted.
    pub async fn remove_unfunded_submit_txs(&self, tx_ids: &[H256]) {
        if tx_ids.is_empty() {
            return;
        }
        match self.write().await {
            Ok(mut g) => {
                for tx_id in tx_ids {
                    let is_unconfirmed = g
                        .valid_submit_ledger_tx
                        .get(tx_id)
                        .is_some_and(|tx| tx.metadata().included_height.is_none());
                    if is_unconfirmed {
                        g.valid_submit_ledger_tx.remove(tx_id);
                        g.unfunded_submit_txs.remove(tx_id);
                    }
                }
            }
            Err(e) => warn!(
                ?e,
                "Mempool write lock contention; skipping remove_unfunded_submit_txs"
            ),
        }
    }

    /// Clear included_height for a data transaction (re-org handling).
    ///
    /// Returns:
    /// - `Ok(true)` — tx found and height cleared
    /// - `Ok(false)` — tx not present in mempool (benign no-op)
    /// - `Err(LockContention)` — write lock contended; `signal_fatal_shutdown`
    ///   was already triggered. Distinguishing this from `Ok(false)` matters
    ///   for reorg cleanup: pre-fix, contention silently looked like
    ///   "tx absent", and stale `included_height` survived the reorg with the
    ///   mempool state disagreeing with the canonical chain.
    async fn clear_data_tx_included_height_inner(&self, tx_id: H256) -> Result<bool, MempoolError> {
        let mut state = self.write().await?;
        Ok(
            if let Some(wrapped_tx) = state.valid_submit_ledger_tx.get_mut(&tx_id) {
                wrapped_tx.metadata_mut().included_height = None;
                true
            } else {
                false
            },
        )
    }

    /// Set included_height for a commitment transaction
    /// Returns true if the transaction was found and updated
    pub async fn set_commitment_tx_included_height(&self, tx_id: H256, height: u64) -> bool {
        let mut state = match self.write().await {
            Ok(g) => g,
            Err(e) => {
                warn!(
                    ?e,
                    "Mempool write lock contention; set_commitment_tx_included_height returning false"
                );
                return false;
            }
        };

        // Check valid commitment transactions
        for txs in state.valid_commitment_tx.values_mut() {
            if let Some(tx) = txs.iter_mut().find(|t| t.id() == tx_id) {
                tx.metadata_mut().included_height = Some(height);
                return true;
            }
        }

        // Check pending pledges
        for (_, pledges_cache) in state.pending_pledges.iter_mut() {
            if let Some(tx) = pledges_cache.get_mut(&tx_id) {
                tx.metadata_mut().included_height = Some(height);
                return true;
            }
        }

        false
    }

    /// Clears the included_height for a commitment transaction.
    ///
    /// Returns:
    /// - `Ok(true)` — tx found and height cleared
    /// - `Ok(false)` — tx not present in mempool (benign no-op)
    /// - `Err(LockContention)` — write lock contended; reorg cleanup must
    ///   distinguish this from `Ok(false)` to avoid leaving stale
    ///   `included_height` after the canonical chain has diverged.
    pub async fn clear_commitment_tx_included_height(
        &self,
        tx_id: H256,
    ) -> Result<bool, MempoolError> {
        let mut state = self.write().await?;

        // Check valid commitment transactions
        for txs in state.valid_commitment_tx.values_mut() {
            if let Some(tx) = txs.iter_mut().find(|t| t.id() == tx_id) {
                tx.metadata_mut().included_height = None;
                return Ok(true);
            }
        }

        // Check pending pledges
        for (_, pledges_cache) in state.pending_pledges.iter_mut() {
            if let Some(tx) = pledges_cache.get_mut(&tx_id) {
                tx.metadata_mut().included_height = None;
                return Ok(true);
            }
        }

        Ok(false)
    }

    /// Removes a commitment transaction with the specified transaction ID from the valid_commitment_tx map
    /// Returns true if the transaction was found and removed, false otherwise
    pub async fn remove_commitment_tx(&self, txid: &H256) -> bool {
        self.remove_commitment_txs([*txid]).await
    }

    /// Removes commitment transactions with the specified transaction IDs from the valid_commitment_tx map
    /// Returns true if any transactions were found and removed, false otherwise
    pub async fn remove_commitment_txs(&self, txids: impl IntoIterator<Item = H256>) -> bool {
        let mut found = false;
        let txids_set: HashSet<H256> = txids.into_iter().collect();
        let mut mempool_state_guard = match self.write().await {
            Ok(g) => g,
            Err(e) => {
                warn!(
                    ?e,
                    "Mempool write lock contention; remove_commitment_txs returning false"
                );
                return false;
            }
        };

        // Remove all txids from recent_valid_tx cache
        for txid in &txids_set {
            mempool_state_guard.recent_valid_tx.pop(txid);
        }

        // Create a vector of addresses to update to avoid borrowing issues
        let addresses_to_check: Vec<IrysAddress> = mempool_state_guard
            .valid_commitment_tx
            .keys()
            .copied()
            .collect();

        for address in addresses_to_check {
            if let Some(transactions) = mempool_state_guard.valid_commitment_tx.get_mut(&address) {
                // Remove all transactions that match any of the txids
                let original_len = transactions.len();
                transactions.retain(|tx| !txids_set.contains(&tx.id()));

                if transactions.len() < original_len {
                    found = true;
                }

                // If the vector is now empty, remove the entry
                if transactions.is_empty() {
                    mempool_state_guard.valid_commitment_tx.remove(&address);
                }
            }
        }

        found
    }

    /// Check if a transaction ID is in the recent valid transactions cache
    pub async fn is_recent_valid_tx(&self, tx_id: &H256) -> bool {
        match self.read().await {
            Ok(g) => g.recent_valid_tx.contains(tx_id),
            Err(e) => {
                warn!(
                    ?e,
                    "Mempool read lock contention; is_recent_valid_tx returning false"
                );
                false
            }
        }
    }

    /// Get transaction metadata from the mempool.
    ///
    /// Returns `Some(TxMetadata)` when a transaction with metadata is found in
    /// [`valid_submit_ledger_tx`], [`valid_commitment_tx`], or [`pending_pledges`].
    /// Returns `None` only when the transaction ID is not present in the mempool.
    ///
    /// [`get_tx_metadata`]: Self::get_tx_metadata
    /// [`TxMetadata`]: TxMetadata
    /// [`valid_submit_ledger_tx`]: MempoolState::valid_submit_ledger_tx
    /// [`valid_commitment_tx`]: MempoolState::valid_commitment_tx
    /// [`pending_pledges`]: MempoolState::pending_pledges
    pub async fn get_tx_metadata(&self, tx_id: &H256) -> Option<TxMetadata> {
        let state = match self.read().await {
            Ok(g) => g,
            Err(e) => {
                warn!(
                    ?e,
                    "Mempool read lock contention; get_tx_metadata returning None"
                );
                return None;
            }
        };

        // Check data transactions - metadata is embedded
        if let Some(wrapped_tx) = state.valid_submit_ledger_tx.get(tx_id) {
            return Some(TxMetadata::Data(*wrapped_tx.metadata()));
        }

        // Check commitment transactions - metadata is embedded
        for txs in state.valid_commitment_tx.values() {
            if let Some(tx) = txs.iter().find(|t| t.id() == *tx_id) {
                return Some(TxMetadata::Commitment(*tx.metadata()));
            }
        }

        // Check pending pledges - they also have metadata
        for (_, pledges_cache) in state.pending_pledges.iter() {
            if let Some(tx) = pledges_cache.peek(tx_id) {
                return Some(TxMetadata::Commitment(*tx.metadata()));
            }
        }

        None
    }

    pub async fn remove_transactions_from_pending_valid_pool(&self, submit_tx_ids: &[H256]) {
        let mut guard = match self.write().await {
            Ok(g) => g,
            Err(e) => {
                warn!(
                    ?e,
                    "Mempool write lock contention; skipping remove_transactions_from_pending_valid_pool"
                );
                return;
            }
        };
        for txid in submit_tx_ids {
            guard.valid_submit_ledger_tx.remove(txid);
            guard.unfunded_submit_txs.remove(txid);
            guard.recent_valid_tx.pop(txid);
        }
    }

    /// Merge incoming metadata into the existing submit-ledger entry under the
    /// timeout-bounded write wrapper. Lock contention beyond `LOCK_TIMEOUT`
    /// returns `Err(LockContention)` and triggers `signal_fatal_shutdown`;
    /// callers in the reorg dual-publish path must propagate so the lifecycle
    /// runs the controlled-shutdown sequence rather than wedging the
    /// dispatcher on the inner `RwLock`.
    pub async fn update_submit_transaction(
        &self,
        tx: DataTransactionHeader,
    ) -> Result<(), MempoolError> {
        let mut guard = self.write().await?;
        guard
            .valid_submit_ledger_tx
            .entry(tx.id)
            .and_modify(|existing| {
                let merged_metadata = existing.metadata().merge(tx.metadata());
                *existing = tx;
                existing.set_metadata(merged_metadata);
            });
        Ok(())
    }

    /// Clears `promoted_height` for a tx during reorg unpromotion.
    ///
    /// Returns:
    /// - `Ok(true)` — tx found and `promoted_height` cleared
    /// - `Ok(false)` — tx not present in mempool (benign no-op)
    /// - `Err(LockContention)` — write lock contended; reorg cleanup must
    ///   surface this distinctly so a stale `promoted_height` doesn't survive
    ///   the reorg and cause `tx_selector::retain_unconfirmed_submit_candidates`
    ///   to drop a now-orphaned tx from block production candidates.
    pub async fn clear_promoted_height(&self, txid: H256) -> Result<bool, MempoolError> {
        let mut cleared = false;
        let mut state = self.write().await?;
        if let Some(wrapped_header) = state.valid_submit_ledger_tx.get_mut(&txid) {
            // Clear promoted_height in metadata
            wrapped_header.metadata_mut().promoted_height = None;
            state.recent_valid_tx.put(txid, ());
            tracing::debug!(tx.id = %txid, "Cleared promoted_height in mempool");
            cleared = true;
        }
        Ok(cleared)
    }

    /// Atomically sets the promoted_height on a transaction in the mempool.
    /// Returns the updated header if the tx was found, None otherwise.
    /// This method holds the write lock for the entire operation to prevent race conditions.
    pub async fn set_promoted_height(
        &self,
        txid: H256,
        height: u64,
    ) -> Option<DataTransactionHeader> {
        let mut state = match self.write().await {
            Ok(g) => g,
            Err(e) => {
                warn!(
                    ?e,
                    "Mempool write lock contention; set_promoted_height returning None"
                );
                return None;
            }
        };
        let wrapped_header = state.valid_submit_ledger_tx.get_mut(&txid)?;
        if wrapped_header.promoted_height().is_none() {
            // Set promoted_height in metadata
            wrapped_header.metadata_mut().promoted_height = Some(height);
        }
        let result = wrapped_header.clone();
        tracing::debug!(tx.id = %txid, promoted_height = height, "Set promoted_height in mempool");
        state.recent_valid_tx.put(txid, ());
        Some(result)
    }

    /// Applies all metadata updates for a confirmed block under a single write lock.
    ///
    /// Batches included_height, commitment-included_height, and promoted_height
    /// writes to avoid acquiring the write lock once per transaction (~120
    /// times per block).
    ///
    /// All three update phases run atomically under a single write guard: either
    /// every applicable tx in the mempool gets its metadata updated, or none do.
    /// Per-tx absence (txid not present in mempool) is normal and silently
    /// skipped — txs may have been pruned between block production and
    /// confirmation.
    ///
    /// Returns `Err(LockContention)` when the write lock cannot be acquired
    /// within the timeout. The contended `write()` already triggered
    /// `signal_fatal_shutdown`, so callers MUST short-circuit any follow-up
    /// work that would leave the mempool partially synchronised with the
    /// confirmed block (e.g., DB cache writes, prune loops). Continuing past
    /// this error produces a divergent view: the block is confirmed but the
    /// mempool still treats its txs as pending.
    pub async fn apply_block_confirmed_updates(
        &self,
        term_ledger_txids: &[H256],
        commitment_txids: &[H256],
        publish_txids: &[H256],
        height: u64,
    ) -> Result<(), MempoolError> {
        let mut state = self.write().await?;

        // Callers must pass only term-ledger tx_ids in this slice; the function does not check the stored ledger_id.
        // 1. Set included_height for term-ledger txs (Submit / OneYear / ThirtyDay).
        //    Publish-ledger txs are excluded: they only receive promoted_height (phase 3
        //    below). Setting included_height on a Publish tx would overwrite the
        //    Submit-block height that was recorded when the tx was first confirmed.
        for txid in term_ledger_txids {
            if let Some(wrapped_tx) = state.valid_submit_ledger_tx.get_mut(txid) {
                let prior = wrapped_tx.metadata().included_height;
                wrapped_tx.metadata_mut().included_height = Some(height);
                // `overwrite` flags the intentional-clobber case (reorg replay
                // re-confirming a tx that already carried an included_height).
                // Useful when diffing logs across replays.
                tracing::debug!(
                    tx.id = %txid,
                    included_height = height,
                    overwrite = prior.is_some(),
                    "Set included_height in mempool"
                );
                state.recent_valid_tx.put(*txid, ());
            }
        }

        // 2. Set included_height for commitment txs
        'next_commitment: for tx_id in commitment_txids {
            // Check valid commitment transactions
            for txs in state.valid_commitment_tx.values_mut() {
                if let Some(tx) = txs.iter_mut().find(|t| t.id() == *tx_id) {
                    tx.metadata_mut().included_height = Some(height);
                    state.recent_valid_tx.put(*tx_id, ());
                    continue 'next_commitment;
                }
            }

            // Check pending pledges
            for (_, pledges_cache) in state.pending_pledges.iter_mut() {
                if let Some(tx) = pledges_cache.get_mut(tx_id) {
                    tx.metadata_mut().included_height = Some(height);
                    state.recent_valid_tx.put(*tx_id, ());
                    continue 'next_commitment;
                }
            }
        }

        // 3. Set promoted_height for publish txs
        for txid in publish_txids {
            if let Some(wrapped_header) = state.valid_submit_ledger_tx.get_mut(txid) {
                if wrapped_header.metadata().promoted_height.is_none() {
                    wrapped_header.metadata_mut().promoted_height = Some(height);
                    tracing::debug!(tx.id = %txid, promoted_height = height, "Set promoted_height in mempool");
                }
                state.recent_valid_tx.put(*txid, ());
            }
        }

        Ok(())
    }

    /// Atomically clears the included_height on a data transaction in the mempool.
    /// See `clear_data_tx_included_height_inner` for the contention semantics.
    pub async fn clear_data_tx_included_height(&self, txid: H256) -> Result<bool, MempoolError> {
        self.clear_data_tx_included_height_inner(txid).await
    }

    pub async fn put_recent_invalid(&self, tx_id: H256) {
        match self.write().await {
            Ok(mut g) => g.put_recent_invalid(tx_id),
            Err(e) => warn!(
                ?e,
                "Mempool write lock contention; skipping put_recent_invalid"
            ),
        }
    }

    pub async fn mempool_data_tx_status(&self, txid: &H256) -> Option<TxKnownStatus> {
        let mempool_state_guard = match self.read().await {
            Ok(g) => g,
            Err(e) => {
                warn!(
                    ?e,
                    "Mempool read lock contention; mempool_data_tx_status returning None"
                );
                return None;
            }
        };

        // #[expect(clippy::if_same_then_else, reason = "readability")]
        if mempool_state_guard
            .valid_submit_ledger_tx
            .contains_key(txid)
        {
            Some(TxKnownStatus::Valid)
        } else if mempool_state_guard.recent_valid_tx.contains(txid) {
            Some(TxKnownStatus::ValidSeen)
        } else if mempool_state_guard.recent_invalid_tx.contains(txid) {
            // Still has it, just invalid
            Some(TxKnownStatus::InvalidSeen)
        } else {
            None
        }
    }

    pub async fn mempool_commitment_tx_status(
        &self,
        commitment_tx_id: &H256,
    ) -> Option<TxKnownStatus> {
        let mempool_state_guard = match self.read().await {
            Ok(g) => g,
            Err(e) => {
                warn!(
                    ?e,
                    "Mempool read lock contention; mempool_commitment_tx_status returning None"
                );
                return None;
            }
        };

        // Check live mempool storage (`Valid`) before the bounded `recent_*` LRUs
        // (`ValidSeen` / `InvalidSeen`), matching `mempool_data_tx_status`.
        if mempool_state_guard
            .valid_commitment_tx
            .values()
            .flat_map(|txs| txs.iter())
            .any(|tx| &tx.id() == commitment_tx_id)
            || mempool_state_guard
                .pending_pledges
                .iter()
                .flat_map(|(_, inner)| inner.iter())
                .any(|(id, _tx)| id == commitment_tx_id)
        {
            Some(TxKnownStatus::Valid)
        } else if mempool_state_guard
            .recent_valid_tx
            .contains(commitment_tx_id)
        {
            Some(TxKnownStatus::ValidSeen)
        } else if mempool_state_guard
            .recent_invalid_tx
            .contains(commitment_tx_id)
        {
            // Still has it, just invalid
            Some(TxKnownStatus::InvalidSeen)
        } else {
            None
        }
    }

    pub async fn is_address_in_a_whitelist(&self, address: &IrysAddress) -> bool {
        let read_guard = match self.read().await {
            Ok(g) => g,
            Err(e) => {
                warn!(
                    ?e,
                    "Mempool read lock contention; is_address_in_a_whitelist returning false"
                );
                return false;
            }
        };
        let whitelist = &read_guard.stake_and_pledge_whitelist;
        whitelist.is_empty() || whitelist.contains(address)
    }

    /// Returns true if the commitment tx is already known in the mempool caches/maps.
    pub async fn is_known_commitment_in_mempool(&self, tx_id: &H256, signer: IrysAddress) -> bool {
        let guard = match self.read().await {
            Ok(g) => g,
            Err(e) => {
                warn!(
                    ?e,
                    "Mempool read lock contention; is_known_commitment_in_mempool returning false"
                );
                return false;
            }
        };
        // Only treat recent valid entries as known. Invalid must not block legitimate re-ingress.
        if guard.recent_valid_tx.contains(tx_id) {
            return true;
        }
        if guard
            .valid_commitment_tx
            .get(&signer)
            .is_some_and(|txs| txs.iter().any(|c| c.id() == *tx_id))
        {
            return true;
        }
        false
    }

    /// should really only be called by persist_mempool_to_disk, all other scenarios need a more
    /// subtle filtering of commitment state, recently confirmed? pending? valid? etc.
    pub async fn get_all_commitment_tx(&self) -> HashMap<IrysTransactionId, CommitmentTransaction> {
        let mut hash_map = HashMap::new();

        // first flat_map all the commitment transactions
        let mempool_state_guard = match self.read().await {
            Ok(g) => g,
            Err(e) => {
                warn!(
                    ?e,
                    "Mempool read lock contention; get_all_commitment_tx returning empty"
                );
                return hash_map;
            }
        };

        // Get any CommitmentTransactions from the valid commitments
        mempool_state_guard
            .valid_commitment_tx
            .values()
            .flat_map(|txs| txs.iter())
            .for_each(|tx| {
                hash_map.insert(tx.id(), tx.clone());
            });

        // Get any CommitmentTransactions from the pending commitments
        mempool_state_guard
            .pending_pledges
            .iter()
            .flat_map(|(_, inner)| inner.iter())
            .for_each(|(tx_id, tx)| {
                hash_map.insert(*tx_id, tx.clone());
            });

        hash_map
    }

    pub async fn pop_pending_pledges_for_signer(
        &self,
        signer: &IrysAddress,
    ) -> Option<LruCache<IrysTransactionId, CommitmentTransaction>> {
        match self.write().await {
            Ok(mut g) => g.pending_pledges.pop(signer),
            Err(e) => {
                warn!(
                    ?e,
                    "Mempool write lock contention; pop_pending_pledges_for_signer returning None"
                );
                None
            }
        }
    }

    /// Caches an unstaked pledge in the two-level LRU structure.
    pub async fn cache_unstaked_pledge(
        &self,
        tx: &CommitmentTransaction,
        max_pending_pledge_items: usize,
    ) {
        match self.write().await {
            Ok(mut g) => g.cache_unstaked_pledge(tx, max_pending_pledge_items),
            Err(e) => warn!(
                ?e,
                "Mempool write lock contention; skipping cache_unstaked_pledge"
            ),
        }
    }

    /// Inserts a commitment into the mempool valid map and marks it as recently valid.
    /// Uses bounded insertion which may evict transactions when limits are exceeded.
    async fn insert_commitment_and_mark_valid(
        &self,
        tx: &CommitmentTransaction,
    ) -> Result<(), TxIngressError> {
        self.write().await?.insert_commitment_and_mark_valid(tx)
    }

    async fn is_there_a_pledge_for_unstaked_address(&self, signer: &IrysAddress) -> bool {
        // For unstaked addresses, check for pending stake transactions
        let mempool_state_guard = match self.read().await {
            Ok(g) => g,
            Err(e) => {
                warn!(
                    ?e,
                    "Mempool read lock contention; is_there_a_pledge_for_unstaked_address returning false"
                );
                return false;
            }
        };
        // Get pending transactions for this address
        if let Some(pending) = mempool_state_guard.valid_commitment_tx.get(signer) {
            // Check if there's at least one pending stake transaction
            if pending
                .iter()
                .any(|c| c.commitment_type() == CommitmentTypeV2::Stake)
            {
                return true;
            }
        }

        false
    }

    // --- Batch methods for reduced lock contention ---

    /// Batch lookup data transactions from mempool in a single READ lock.
    pub async fn batch_valid_submit_ledger_tx_cloned(
        &self,
        tx_ids: &[H256],
    ) -> Vec<Option<DataTransactionHeader>> {
        let state = match self.read().await {
            Ok(g) => g,
            Err(e) => {
                warn!(
                    ?e,
                    "Mempool read lock contention; batch_valid_submit_ledger_tx_cloned returning all-None"
                );
                return vec![None; tx_ids.len()];
            }
        };
        tx_ids
            .iter()
            .map(|tx_id| state.valid_submit_ledger_tx.get(tx_id).cloned())
            .collect()
    }

    /// Returns a write guard for callers that need to hold the lock across
    /// multiple MempoolState method calls (e.g., reorg revalidation).
    pub(crate) async fn write_for_reorg(
        &self,
    ) -> Result<tokio::sync::RwLockWriteGuard<'_, MempoolState>, MempoolError> {
        self.write().await
    }

    /// Do not call this function from anywhere outside AtomicMempoolState.
    /// Returns `MempoolError::LockContention` and triggers a graceful node
    /// shutdown on timeout — lock contention beyond `LOCK_TIMEOUT` indicates
    /// the mempool can no longer make progress (deadlock, runaway holder,
    /// IO stall) and the node should wind down rather than serve stale data.
    #[instrument(skip_all)]
    async fn read(&self) -> Result<tokio::sync::RwLockReadGuard<'_, MempoolState>, MempoolError> {
        let timeout = Self::LOCK_TIMEOUT;
        match tokio::time::timeout(timeout, self.state.read()).await {
            Ok(guard) => Ok(guard),
            Err(_) => {
                self.signal_fatal_shutdown("read");
                Err(MempoolError::LockContention { timeout })
            }
        }
    }

    /// Do not call this function from anywhere outside AtomicMempoolState.
    /// Returns `MempoolError::LockContention` and triggers a graceful node
    /// shutdown on timeout — see `read()` for the rationale.
    #[instrument(skip_all)]
    async fn write(&self) -> Result<tokio::sync::RwLockWriteGuard<'_, MempoolState>, MempoolError> {
        let timeout = Self::LOCK_TIMEOUT;
        match tokio::time::timeout(timeout, self.state.write()).await {
            Ok(guard) => Ok(guard),
            Err(_) => {
                self.signal_fatal_shutdown("write");
                Err(MempoolError::LockContention { timeout })
            }
        }
    }

    const LOCK_TIMEOUT: Duration = Duration::from_secs(10);
}

#[derive(Debug)]
pub struct MempoolState {
    /// bounded map with manual capacity enforcement
    pub valid_submit_ledger_tx: HashMap<H256, DataTransactionHeader>,
    /// Subset of `valid_submit_ledger_tx` whose canonical-chain funding was NOT verified on ingress
    /// (e.g., fork-relative gossiped transactions). These entries cannot evict existing mempool
    /// entries and are always evicted before funded transactions regardless of claimed `term_fee`.
    pub unfunded_submit_txs: HashSet<H256>,
    pub max_submit_txs: usize,
    /// bounded map with manual capacity enforcement
    pub valid_commitment_tx: HashMap<IrysAddress, Vec<CommitmentTransaction>>,
    pub max_commitment_addresses: usize,
    pub max_commitments_per_address: usize,
    /// The miner's signer instance, used to sign ingress proofs
    pub recent_invalid_tx: LruCache<H256, ()>,
    /// Tracks recent invalid payload fingerprints (e.g., keccak(prehash + signature)) for signature-invalid payloads
    /// Prevents poisoning legitimate txids via mismatched id/signature pairs
    pub recent_invalid_payload_fingerprints: LruCache<H256, ()>,
    /// Tracks recent valid txids from either data or commitment
    pub recent_valid_tx: LruCache<H256, ()>,
    pub pending_pledges: LruCache<IrysAddress, LruCache<IrysTransactionId, CommitmentTransaction>>,
    pub stake_and_pledge_whitelist: HashSet<IrysAddress>,
}

/// Create a new instance of the mempool state passing in a reference
/// counted reference to a `DatabaseEnv` and the miner's signer
pub fn create_state(
    config: &MempoolConfig,
    stake_and_pledge_whitelist: &[IrysAddress],
) -> MempoolState {
    let max_pending_pledge_items = config.max_pending_pledge_items;
    MempoolState {
        valid_submit_ledger_tx: HashMap::new(),
        unfunded_submit_txs: HashSet::new(),
        max_submit_txs: config.max_valid_submit_txs,
        valid_commitment_tx: HashMap::new(),
        max_commitment_addresses: config.max_valid_commitment_addresses,
        max_commitments_per_address: config.max_commitments_per_address,
        recent_invalid_tx: LruCache::new(NonZeroUsize::new(config.max_invalid_items).unwrap()),
        recent_invalid_payload_fingerprints: LruCache::new(
            NonZeroUsize::new(config.max_invalid_items).unwrap(),
        ),
        recent_valid_tx: LruCache::new(NonZeroUsize::new(config.max_valid_items).unwrap()),
        pending_pledges: LruCache::new(NonZeroUsize::new(max_pending_pledge_items).unwrap()),
        stake_and_pledge_whitelist: HashSet::from_iter(stake_and_pledge_whitelist.iter().copied()),
    }
}

impl MempoolState {
    /// Insert a funding-verified data tx with bounds enforcement.
    /// Evicts lowest fee tx if at capacity (preferring unfunded txs first).
    /// Returns error only if capacity is exceeded and no transaction can be evicted.
    pub fn bounded_insert_data_tx(
        &mut self,
        tx: DataTransactionHeader,
    ) -> Result<(), TxIngressError> {
        self.bounded_insert_data_tx_with_funding(tx, true)
    }

    /// Insert data tx with bounds enforcement and funding-aware eviction policy.
    ///
    /// - When `funding_verified == false` (e.g., a gossiped tx whose signer is unfunded on the
    ///   canonical chain), the tx is admitted only if there is spare capacity; it can never evict
    ///   existing transactions by claiming an arbitrary `term_fee`.
    /// - When `funding_verified == true` and the pool is at capacity, any unfunded tx is evicted
    ///   first regardless of its claimed `term_fee`; only when all resident txs are funded does
    ///   standard lowest-`user_fee` eviction apply.
    pub fn bounded_insert_data_tx_with_funding(
        &mut self,
        tx: DataTransactionHeader,
        funding_verified: bool,
    ) -> Result<(), TxIngressError> {
        use std::collections::hash_map::Entry;

        // If tx already exists we still update it.
        // the new entry might have the `is_promoted` flag set on it, which is needed for correct promotion logic
        // Preserve metadata when updating
        if let Entry::Occupied(mut entry) = self.valid_submit_ledger_tx.entry(tx.id) {
            // Merge metadata: prefer incoming metadata fields when set, preserve existing otherwise
            let merged_metadata = entry.get().metadata().merge(tx.metadata());
            let mut new_tx = tx;
            new_tx.set_metadata(merged_metadata);
            if funding_verified {
                self.unfunded_submit_txs.remove(&new_tx.id);
            }
            entry.insert(new_tx);
            return Ok(());
        }

        // If at capacity, enforce funding-aware eviction
        if self.valid_submit_ledger_tx.len() >= self.max_submit_txs {
            if !funding_verified {
                warn!(
                    new.tx_id = ?tx.id,
                    new.fee = ?tx.user_fee(),
                    "Rejecting unfunded gossip tx: mempool full"
                );
                return Err(TxIngressError::MempoolFull(
                    "Mempool full and transaction is not funded on canonical chain".to_string(),
                ));
            }

            if let Some((evict_id, evicted_fee)) = self.find_lowest_fee_unfunded_data_tx() {
                self.valid_submit_ledger_tx.remove(&evict_id);
                self.unfunded_submit_txs.remove(&evict_id);
                warn!(
                    evicted.tx_id = ?evict_id,
                    evicted.fee = ?evicted_fee,
                    new.tx_id = ?tx.id,
                    new.fee = ?tx.user_fee(),
                    "Mempool full: evicted unfunded data tx for funded tx"
                );
            } else if let Some((evict_id, evicted_fee)) = self.find_lowest_fee_data_tx() {
                let new_fee = tx.user_fee();
                // Only evict if new tx has higher fee
                if new_fee <= evicted_fee {
                    warn!(
                        new.tx_id = ?tx.id,
                        new.fee = ?new_fee,
                        lowest.fee = ?evicted_fee,
                        "Rejecting lower-fee tx: mempool full"
                    );
                    return Err(TxIngressError::MempoolFull(
                        "Mempool full and new transaction fee too low".to_string(),
                    ));
                }

                self.valid_submit_ledger_tx.remove(&evict_id);
                self.unfunded_submit_txs.remove(&evict_id);
                warn!(
                    evicted.tx_id = ?evict_id,
                    evicted.fee = ?evicted_fee,
                    new.tx_id = ?tx.id,
                    new.fee = ?new_fee,
                    "Mempool full: evicted lowest fee data tx"
                );
            } else {
                return Err(TxIngressError::MempoolFull(
                    "Mempool full and no evictable data tx found".to_string(),
                ));
            }
        }

        let tx_id = tx.id;
        self.valid_submit_ledger_tx.insert(tx_id, tx);
        if funding_verified {
            self.unfunded_submit_txs.remove(&tx_id);
        } else {
            self.unfunded_submit_txs.insert(tx_id);
        }
        Ok(())
    }

    /// Find lowest fee unfunded data transaction for eviction.
    /// Returns (tx_id, fee) tuple. Ties are broken by tx id for determinism.
    fn find_lowest_fee_unfunded_data_tx(&self) -> Option<(H256, BoundedFee)> {
        self.unfunded_submit_txs
            .iter()
            .filter_map(|id| self.valid_submit_ledger_tx.get(id).map(|tx| (id, tx)))
            .min_by(|(id_a, tx_a), (id_b, tx_b)| {
                BoundedFee::cmp_fee_then_id((&tx_a.user_fee(), id_a), (&tx_b.user_fee(), id_b))
            })
            .map(|(id, wrapped_tx)| (*id, wrapped_tx.user_fee()))
    }

    /// Find lowest fee data transaction for eviction.
    /// Returns (tx_id, fee) tuple. Ties are broken by tx id for determinism.
    fn find_lowest_fee_data_tx(&self) -> Option<(H256, BoundedFee)> {
        self.valid_submit_ledger_tx
            .iter()
            .min_by(|(id_a, tx_a), (id_b, tx_b)| {
                BoundedFee::cmp_fee_then_id((&tx_a.user_fee(), id_a), (&tx_b.user_fee(), id_b))
            })
            .map(|(id, wrapped_tx)| (*id, wrapped_tx.user_fee()))
    }

    /// Insert commitment tx with bounds enforcement.
    /// Enforces per-address limit and global address limit.
    /// Rejects new commitments when per-address limit is exceeded (preserves existing commitments).
    /// Evicts lowest-value addresses when global address limit is exceeded.
    pub fn bounded_insert_commitment_tx(
        &mut self,
        tx: &CommitmentTransaction,
    ) -> Result<(), TxIngressError> {
        let address = tx.signer();
        let tx_id = tx.id();

        // Check for duplicate tx.id - if already exists, just return Ok()
        if let Some(existing_txs) = self.valid_commitment_tx.get(&address)
            && existing_txs.iter().any(|t| t.id() == tx_id)
        {
            return Ok(()); // Duplicate, already have this commitment
        }

        // Check if we need to create a new address entry
        let address_exists = self.valid_commitment_tx.contains_key(&address);

        // If address doesn't exist and we're at global address limit, evict lowest value address
        if !address_exists && self.valid_commitment_tx.len() >= self.max_commitment_addresses {
            if let Some((evict_address, evict_total_value)) = self.find_lowest_value_address() {
                let new_value = tx.total_cost();

                // Only evict if new commitment has higher value than the address being evicted
                if new_value <= evict_total_value {
                    warn!(
                        new.address = ?address,
                        new.value = ?new_value,
                        evict.address = ?evict_address,
                        evict.total_value = ?evict_total_value,
                        "Rejecting new commitment: value not higher than lowest existing address"
                    );
                    return Err(TxIngressError::MempoolFull(format!(
                        "Mempool address limit reached. New commitment value {} not higher than lowest address value {}",
                        new_value, evict_total_value
                    )));
                }

                let evicted_txs = self.valid_commitment_tx.remove(&evict_address);
                warn!(
                    evicted.address = ?evict_address,
                    evicted.total_value = ?evict_total_value,
                    evicted.count = ?evicted_txs.as_ref().map(std::vec::Vec::len),
                    new.address = ?address,
                    new.value = ?new_value,
                    "Mempool address limit reached: evicted lowest value address"
                );
            } else {
                return Err(TxIngressError::MempoolFull(
                    "Mempool address limit reached and no evictable address found".to_string(),
                ));
            }
        }

        // Get or create vec for this address
        let txs = self.valid_commitment_tx.entry(address).or_default();

        // Check if address vec is at capacity - reject new commitment rather than evicting old ones
        // This preserves the stake/pledge lifecycle and prevents breaking protocol invariants
        if txs.len() >= self.max_commitments_per_address {
            warn!(
                address = ?address,
                current_count = txs.len(),
                max_allowed = self.max_commitments_per_address,
                new.tx_id = ?tx_id,
                "Address commitment pool full: rejecting new commitment"
            );
            return Err(TxIngressError::MempoolFull(format!(
                "Address {} has reached maximum commitments limit ({}/{})",
                address,
                txs.len(),
                self.max_commitments_per_address
            )));
        }

        txs.push(tx.clone());
        Ok(())
    }

    /// Find address with lowest total commitment value for eviction.
    /// Returns (Address, total_value) tuple. Ties are broken by address for determinism.
    fn find_lowest_value_address(&self) -> Option<(IrysAddress, U256)> {
        self.valid_commitment_tx
            .iter()
            .map(|(addr, txs)| {
                let total = txs
                    .iter()
                    .map(irys_types::CommitmentTransaction::total_cost)
                    .fold(U256::zero(), irys_types::U256::saturating_add);
                (*addr, total)
            })
            .min_by(|(addr_a, total_a), (addr_b, total_b)| {
                total_a.cmp(total_b).then_with(|| addr_a.cmp(addr_b))
            })
    }

    /// Marks a given tx as invalid, adding its ID to `recent_invalid_tx` and removing it from `recent_valid_tx`.
    pub fn mark_tx_as_invalid(&mut self, tx_id: IrysTransactionId, err_reason: impl ToString) {
        warn!("Tx {} is invalid: {:?}", &tx_id, &err_reason.to_string());
        self.recent_invalid_tx.put(tx_id, ());
        self.recent_valid_tx.pop(&tx_id);
    }

    /// Batch-removes expired data txs.
    /// Each entry is (tx_id, anchor) — the anchor is used for the InvalidAnchor error reason.
    pub fn batch_prune_data_txs(&mut self, expired: &[(H256, H256)]) {
        for &(tx_id, anchor) in expired {
            self.valid_submit_ledger_tx.remove(&tx_id);
            self.unfunded_submit_txs.remove(&tx_id);
            warn!(
                "Tx {} is invalid: {:?}",
                &tx_id,
                &TxIngressError::InvalidAnchor(anchor).to_string()
            );
            self.recent_invalid_tx.put(tx_id, ());
            self.recent_valid_tx.pop(&tx_id);
        }
    }

    /// Batch-removes expired commitment txs.
    /// Each entry is (tx_id, anchor) — the anchor is used for the InvalidAnchor error reason.
    pub fn batch_prune_commitment_txs(&mut self, expired: &[(H256, H256)]) {
        let txids_set: HashSet<H256> = expired.iter().map(|&(tx_id, _)| tx_id).collect();

        // Mark all as invalid and remove from recent_valid_tx
        for &(tx_id, anchor) in expired {
            warn!(
                "Tx {} is invalid: {:?}",
                &tx_id,
                &TxIngressError::InvalidAnchor(anchor).to_string()
            );
            self.recent_invalid_tx.put(tx_id, ());
            self.recent_valid_tx.pop(&tx_id);
        }

        // Remove from valid_commitment_tx map
        let addresses_to_check: Vec<IrysAddress> =
            self.valid_commitment_tx.keys().copied().collect();
        for address in addresses_to_check {
            if let Some(transactions) = self.valid_commitment_tx.get_mut(&address) {
                transactions.retain(|tx| !txids_set.contains(&tx.id()));
                if transactions.is_empty() {
                    self.valid_commitment_tx.remove(&address);
                }
            }
        }
    }

    /// Inserts tx into the mempool and marks it as recently valid.
    /// Uses bounded insertion which may evict lowest-fee transactions when at capacity.
    pub fn insert_tx_and_mark_valid(
        &mut self,
        tx: &DataTransactionHeader,
    ) -> Result<(), TxIngressError> {
        self.insert_tx_and_mark_valid_with_funding(tx, true)
    }

    /// Inserts tx into the mempool with funding status and marks it as recently valid.
    pub fn insert_tx_and_mark_valid_with_funding(
        &mut self,
        tx: &DataTransactionHeader,
        funding_verified: bool,
    ) -> Result<(), TxIngressError> {
        self.bounded_insert_data_tx_with_funding(tx.clone(), funding_verified)?;
        self.recent_valid_tx.put(tx.id, ());
        Ok(())
    }

    /// Adds a tx ID to the recent invalid set, removing it from recent valid if present.
    pub fn put_recent_invalid(&mut self, tx_id: H256) {
        self.recent_valid_tx.pop(&tx_id);
        self.recent_invalid_tx.put(tx_id, ());
    }

    /// Caches an unstaked pledge in the two-level LRU structure.
    pub fn cache_unstaked_pledge(
        &mut self,
        tx: &CommitmentTransaction,
        max_pending_pledge_items: usize,
    ) {
        if let Some(pledges_cache) = self.pending_pledges.get_mut(&tx.signer()) {
            // Address already exists in cache - add this pledge transaction to its lru cache
            pledges_cache.put(tx.id(), tx.clone());
        } else {
            // First pledge from this address - create a new nested lru cache
            let mut new_address_cache =
                LruCache::new(NonZeroUsize::new(max_pending_pledge_items).unwrap());

            // Add the pledge transaction to the new lru cache for the address
            new_address_cache.put(tx.id(), tx.clone());

            // Add the address cache to the primary lru cache
            self.pending_pledges.put(tx.signer(), new_address_cache);
        }
    }

    /// Inserts a commitment into the mempool valid map and marks it as recently valid.
    /// Uses bounded insertion which may evict transactions when limits are exceeded.
    pub fn insert_commitment_and_mark_valid(
        &mut self,
        tx: &CommitmentTransaction,
    ) -> Result<(), TxIngressError> {
        self.bounded_insert_commitment_tx(tx)?;
        self.recent_valid_tx.put(tx.id(), ());
        Ok(())
    }

    /// Revalidates data txs in-place against the current canonical chain.
    /// Removes those that fail `should_prune` and returns a map of
    /// `data_commitment → [pruned txids]` so the caller can send a
    /// `PruneTxidsFromCachedDataRoots` message to clean up stale references.
    pub fn revalidate_data_txs(
        &mut self,
        geometry: &irys_types::data_tree::Geometry,
        mut should_prune: impl FnMut(&DataTransactionHeader) -> bool,
    ) -> HashMap<DataCommitment, Vec<H256>> {
        let mut expired: Vec<(H256, H256)> = Vec::new();
        let mut expired_by_data_commitment: HashMap<DataCommitment, Vec<H256>> = HashMap::new();

        for tx in self.valid_submit_ledger_tx.values() {
            if should_prune(tx) {
                expired.push((tx.id, tx.anchor));
                expired_by_data_commitment
                    .entry(tx.data_commitment(geometry))
                    .or_default()
                    .push(tx.id);
            }
        }

        if !expired.is_empty() {
            self.batch_prune_data_txs(&expired);
        }

        expired_by_data_commitment
    }

    /// Revalidates commitment txs in-place. Removes those with expired anchors.
    /// Moves Unstaked commitments (with no pending Stake in the valid set) to pending_pledges
    /// using the same cache_unstaked_pledge method that ingress uses.
    ///
    /// Note: `pending_pledges` is intentionally not revalidated here. Those txs are
    /// already parked waiting for a future Stake; anchor expiry will be checked when
    /// they are re-ingested via `process_pending_pledges_for_new_stake`.
    pub fn revalidate_commitment_txs(
        &mut self,
        mut should_prune: impl FnMut(&CommitmentTransaction) -> bool,
        mut get_snapshot_status: impl FnMut(&CommitmentTransaction) -> CommitmentSnapshotStatus,
        max_pending_pledge_items: usize,
    ) {
        // Pass 1: Identify pruned txs and addresses with valid Stake txs
        let mut pruned: Vec<(H256, H256)> = Vec::new();
        let mut addresses_with_valid_stake: HashSet<IrysAddress> = HashSet::new();

        for txs in self.valid_commitment_tx.values() {
            for tx in txs {
                if should_prune(tx) {
                    pruned.push((tx.id(), tx.anchor()));
                } else if tx.commitment_type() == CommitmentTypeV2::Stake {
                    addresses_with_valid_stake.insert(tx.signer());
                }
            }
        }

        // Pass 2: Identify txs to move to pending (Unstaked without pending Stake)
        let pruned_set: HashSet<H256> = pruned.iter().map(|(id, _)| *id).collect();
        let mut to_pending: Vec<CommitmentTransaction> = Vec::new();
        for txs in self.valid_commitment_tx.values() {
            for tx in txs {
                if pruned_set.contains(&tx.id()) {
                    continue;
                }
                if get_snapshot_status(tx) == CommitmentSnapshotStatus::Unstaked
                    && !addresses_with_valid_stake.contains(&tx.signer())
                {
                    to_pending.push(tx.clone());
                }
            }
        }

        // Phase 3: Apply mutations using shared methods
        if !pruned.is_empty() {
            self.batch_prune_commitment_txs(&pruned); // same method as prune_pending_txs
        }

        // Remove moved-to-pending txs from valid set
        let moved_set: HashSet<H256> = to_pending.iter().map(CommitmentTransaction::id).collect();
        if !moved_set.is_empty() {
            self.valid_commitment_tx.retain(|_addr, txs| {
                txs.retain(|tx| !moved_set.contains(&tx.id()));
                !txs.is_empty()
            });

            // Clear recent_valid_tx for moved txs so re-ingress via
            // process_pending_pledges_for_new_stake is not blocked by
            // is_known_commitment_in_mempool seeing a stale entry.
            for tx_id in &moved_set {
                self.recent_valid_tx.pop(tx_id);
            }
        }

        // Cache as unstaked using same method as ingress Unstaked path
        for tx in &to_pending {
            self.cache_unstaked_pledge(tx, max_pending_pledge_items);
        }
    }
}

/// Reasons why reading a transaction might fail
#[derive(Debug, Clone)]
pub enum TxReadError {
    /// Some database error occurred when reading
    DatabaseError,
    /// The service is uninitialized
    ServiceUninitialized,
    /// The commitment transaction is not found in the mempool
    CommitmentTxNotInMempool,
    /// The transaction is not found in the mempool
    DataTxNotInMempool,
    /// Catch-all variant for other errors.
    Other(String),
}

impl TxReadError {
    /// Returns an other error with the given message.
    pub fn other(err: impl Into<String>) -> Self {
        Self::Other(err.into())
    }
    /// Allows converting an error that implements Display into an Other error
    pub fn other_display(err: impl Display) -> Self {
        Self::Other(err.to_string())
    }
}

/// Reasons why Transaction Ingress might fail
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TxIngressError {
    /// The transaction's signature is invalid
    #[error("Transaction signature is invalid for address {0}")]
    InvalidSignature(IrysAddress),
    /// The commitment transaction version is below minimum required after hardfork activation
    #[error("Commitment transaction version {version} is below minimum required version {minimum}")]
    InvalidVersion { version: u8, minimum: u8 },
    /// UpdateRewardAddress commitment type is not allowed before Borealis hardfork activation
    #[error("UpdateRewardAddress commitment type not allowed before Borealis hardfork")]
    UpdateRewardAddressNotAllowed,
    /// The account does not have enough tokens to fund this transaction
    #[error("Account has insufficient funds for transaction {tx_id}")]
    Unfunded {
        tx_id: H256,
        required: U256,
        balance: U256,
    },
    /// This transaction id is already in the cache
    #[error("Transaction already exists in cache")]
    Skipped,
    /// Invalid anchor value (unknown or too old)
    #[error("Anchor {0} is either unknown or has expired")]
    InvalidAnchor(H256),
    /// Invalid ledger type specified in transaction
    #[error("Invalid or unsupported ledger ID: {0}")]
    InvalidLedger(u32),
    /// Data transaction carries no data (`data_size == 0`). Such a tx is meaningless and
    /// would inject a zero-width leaf into the ledger `tx_root` tree; rejected at ingress
    /// to mirror the `ZeroSizeDataTx` consensus prevalidation check.
    #[error("Data transaction {0} has zero data_size")]
    ZeroDataSize(H256),
    /// Data transaction's committed `prefix_size` exceeds its `data_size`. `prefix_hash`
    /// commits to the first `prefix_size` data bytes, so `prefix_size > data_size` is a
    /// structurally impossible claim; rejected at ingress to mirror the
    /// `PrefixSizeExceedsDataSize` consensus prevalidation check.
    #[error("Data transaction {0} has prefix_size greater than data_size")]
    PrefixSizeExceedsDataSize(H256),
    /// A transaction (data or commitment) carries a `chain_id` that differs from this node's.
    /// A tx signed for another chain must never be admitted or gossiped; mirrors the
    /// `DataTxChainIdMismatch` / `CommitmentChainIdMismatch` consensus prevalidation checks.
    #[error("Transaction {tx_id} has chain_id {actual}, expected {expected}")]
    ChainIdMismatch {
        tx_id: H256,
        expected: u64,
        actual: u64,
    },
    /// A data transaction's size exceeds the consensus-enforced maximum: its chunk count
    /// `ceil(data_size / chunk_size)` is greater than `max_data_tx_chunks`. Rejected at
    /// ingress to mirror the `DataSizeExceedsMax` consensus prevalidation check.
    #[error("Data transaction {tx_id} spans {chunks} chunks, exceeding the max of {max_chunks}")]
    DataSizeExceedsMax {
        tx_id: H256,
        chunks: u64,
        max_chunks: u64,
    },
    /// Some database error occurred
    #[error("Database operation failed: {0}")]
    DatabaseError(String),
    /// The service is uninitialized
    #[error("Mempool service is not initialized")]
    ServiceUninitialized,
    /// Mempool is at capacity and cannot accept new transactions
    #[error("Mempool is at capacity: {0}")]
    MempoolFull(String),
    /// Catch-all variant for other errors.
    #[error("Transaction ingress error: {0}")]
    Other(String),
    /// Transaction has encountered a fee calculation issue
    #[error("Transaction misaligned funds: {0}")]
    FundMisalignment(String),
    /// Commitment transaction validation error
    #[error("Commitment validation failed: {0}")]
    CommitmentValidationError(#[from] CommitmentValidationError),
    /// Failed to fetch account balance from RPC
    #[error("Failed to fetch balance for address {address}: {reason}")]
    BalanceFetchError { address: String, reason: String },
}

impl TxIngressError {
    /// Returns an other error with the given message.
    pub fn other(err: impl Into<String>) -> Self {
        Self::Other(err.into())
    }
    /// Allows converting an error that implements Display into an Other error
    pub fn other_display(err: impl Display) -> Self {
        Self::Other(err.to_string())
    }
}

/// Mempool-level operational errors, distinct from the per-transaction
/// `TxIngressError`. Currently only carries `LockContention`, which fires when
/// the mempool RwLock cannot be acquired within the configured timeout — so
/// callers can drop / retry / fail the request instead of aborting the node.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MempoolError {
    #[error("mempool lock contention timed out after {timeout:?}")]
    LockContention { timeout: Duration },
}

impl From<MempoolError> for TxIngressError {
    fn from(e: MempoolError) -> Self {
        match e {
            MempoolError::LockContention { timeout } => Self::Other(format!(
                "mempool lock contention timed out after {timeout:?}"
            )),
        }
    }
}

#[derive(Debug, Clone)]
pub struct MempoolTxs {
    pub commitment_tx: Vec<CommitmentTransaction>,
    pub submit_tx: Vec<DataTransactionHeader>,
    pub one_year_tx: Vec<DataTransactionHeader>,
    pub thirty_day_tx: Vec<DataTransactionHeader>,
    pub publish_tx: PublishLedgerWithTxs,
}

/// The Mempool oversees pending transactions and validation of incoming tx.
#[derive(Debug)]
pub struct MempoolService {
    shutdown: Shutdown,
    msg_rx: UnboundedReceiver<Traced<MempoolServiceMessage>>, // mempool message receiver
    reorg_rx: broadcast::Receiver<ReorgEvent>,                // reorg broadcast receiver
    inner: Arc<Inner>,
}

impl MempoolService {
    /// Spawn a new Mempool service
    pub fn spawn_service(
        irys_db: DatabaseProvider,
        reth_node_adapter: IrysRethNodeAdapter,
        block_tree_read_guard: &BlockTreeReadGuard,
        rx: UnboundedReceiver<Traced<MempoolServiceMessage>>,
        config: &Config,
        service_senders: &ServiceSenders,
        runtime_handle: tokio::runtime::Handle,
        chunk_ingress_state: ChunkIngressState,
        shutdown_token: CancellationToken,
    ) -> eyre::Result<TokioServiceHandle> {
        info!("Spawning mempool service");

        let (shutdown_tx, shutdown_rx) = reth::tasks::shutdown::signal();

        let initial_stake_and_pledge_whitelist = config
            .node_config
            .initial_stake_and_pledge_whitelist
            .clone();
        let block_tree_read_guard = block_tree_read_guard.clone();
        let config = config.clone();
        let mempool_config = &config.mempool;
        let raw_max_concurrent = mempool_config.max_concurrent_mempool_tasks;
        const MAX_PERMITS: usize = u32::MAX as usize;
        const MIN_CONCURRENT: usize = 20;
        let max_concurrent_mempool_tasks = raw_max_concurrent.clamp(MIN_CONCURRENT, MAX_PERMITS);
        if max_concurrent_mempool_tasks != raw_max_concurrent {
            warn!(
                configured = raw_max_concurrent,
                effective = max_concurrent_mempool_tasks,
                "Adjusted max_concurrent_mempool_tasks to supported range {MIN_CONCURRENT}..=u32::MAX"
            );
        }
        let mempool_state = create_state(mempool_config, &initial_stake_and_pledge_whitelist);
        let service_senders = service_senders.clone();
        let reorg_rx = service_senders.subscribe_reorgs();

        let handle_for_inner = runtime_handle.clone();
        let handle = runtime_handle.spawn(
            async move {
                let mempool_state = AtomicMempoolState::new(mempool_state);
                // Install the node-wide cancellation token so a fatal lock
                // contention requests a graceful node shutdown instead of
                // silently degrading.
                mempool_state.install_shutdown_token(shutdown_token);
                let pledge_provider = MempoolPledgeProvider::new(
                    mempool_state.clone(),
                    block_tree_read_guard.clone(),
                );

                let mut stake_and_pledge_whitelist = HashSet::new();
                stake_and_pledge_whitelist.extend(initial_stake_and_pledge_whitelist);

                let mempool_service = Self {
                    shutdown: shutdown_rx,
                    msg_rx: rx,
                    reorg_rx,
                    inner: Arc::new(Inner {
                        block_tree_read_guard,
                        config,
                        irys_db,
                        mempool_state,
                        reth_node_adapter,
                        service_senders,
                        pledge_provider,
                        message_handler_semaphore: Arc::new(Semaphore::new(
                            max_concurrent_mempool_tasks,
                        )),
                        max_concurrent_tasks: u32::try_from(max_concurrent_mempool_tasks)
                            .expect("clamped to u32::MAX above"),
                        chunk_ingress_state,
                    }),
                };
                // 30-second sweep that backs the
                // `irys.mempool.pending_submit_unresolvable_anchors` gauge.
                // Path B from B6's gating decision — recompute the count
                // out-of-band rather than on every Submit-tx ingress.
                let sweep_inner = Arc::clone(&mempool_service.inner);
                let sweep_handle = handle_for_inner.spawn(async move {
                    debug!("Starting 30s anchor-resolution sweep (irys.mempool.pending_submit_unresolvable_anchors)");
                    let mut interval = tokio::time::interval(std::time::Duration::from_secs(30));
                    interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
                    interval.tick().await; // first tick fires immediately; skip it
                    loop {
                        interval.tick().await;
                        let count = sweep_inner.count_unresolvable_submit_anchors().await;
                        let count_i64 = i64::try_from(count).unwrap_or(i64::MAX);
                        crate::metrics::set_anchor_unresolvable(count_i64);
                    }
                });

                if let Err(e) = mempool_service.start(handle_for_inner).await {
                    // Do not panic: the contention paths inside the mempool
                    // already call `signal_fatal_shutdown`, which cancels the
                    // lifecycle's shutdown token and drives an ordered wind-down.
                    // Panicking here would short-circuit that path. Logging and
                    // exiting hands control to the spawn wrapper / `ServiceSet`
                    // which surfaces this as `ShutdownReason::ServiceExited`.
                    error!(
                        error = ?e,
                        "Mempool service exited with an error; lifecycle will treat \
                         this as ServiceExited and run the ordered-shutdown path"
                    );
                }
                sweep_handle.abort();
            }
            .instrument(tracing::Span::current()),
        );

        Ok(TokioServiceHandle {
            name: "mempool_service".to_string(),
            handle,
            shutdown_signal: shutdown_tx,
        })
    }

    async fn start(mut self, runtime_handle: tokio::runtime::Handle) -> eyre::Result<()> {
        tracing::info!("starting Mempool service");

        self.inner.restore_mempool_from_disk().await;
        self.inner.reconstruct_metadata_from_db().await;

        let mut shutdown_future = pin!(self.shutdown);
        loop {
            tokio::select! {
                // Handle regular mempool messages
                traced = self.msg_rx.recv() => {
                    match traced {
                        Some(traced) => {
                            let (msg, parent_span) = traced.into_parts();
                            let msg_type = msg.variant_name();
                            let span = tracing::info_span!(parent: &parent_span, "mempool_handle_message", msg_type = %msg_type);

                            let semaphore = self.inner.message_handler_semaphore.clone();
                            match semaphore.try_acquire_owned() {
                                Ok(permit) => {
                                    let inner = Arc::clone(&self.inner);
                                    runtime_handle.spawn(async move {
                                        let _permit = permit;
                                        let task_info = format!("Mempool message handler for {}", msg_type);
                                        if let Err(err) = wait_with_progress(
                                            inner.handle_message(msg),
                                            20,
                                            &task_info,
                                        ).await {
                                            error!("Error handling mempool message {}: {:?}", msg_type, err);
                                        }
                                    }.instrument(span));
                                }
                                Err(tokio::sync::TryAcquireError::Closed) => {
                                    error!("Mempool message handler semaphore closed");
                                    break;
                                }
                                Err(tokio::sync::TryAcquireError::NoPermits) => {
                                    // Spawn the wait+handle on a worker so the
                                    // select! loop keeps polling reorg_rx and
                                    // shutdown_future. Previously this arm
                                    // awaited a 60s timeout inline, which let
                                    // the broadcast channel fill (H1 trigger)
                                    // and delayed shutdown by up to 60s.
                                    warn!(
                                        msg_type,
                                        "Mempool message handler semaphore at capacity; spawning waiter"
                                    );
                                    let inner = Arc::clone(&self.inner);
                                    let semaphore = inner.message_handler_semaphore.clone();
                                    runtime_handle.spawn(async move {
                                        match tokio::time::timeout(Duration::from_secs(60), semaphore.acquire_owned()).await {
                                            Ok(Ok(permit)) => {
                                                let _permit = permit;
                                                let task_info = format!("Mempool message handler for {}", msg_type);
                                                if let Err(err) = wait_with_progress(
                                                    inner.handle_message(msg),
                                                    20,
                                                    &task_info,
                                                ).await {
                                                    error!("Error handling mempool message {}: {:?}", msg_type, err);
                                                }
                                            }
                                            Ok(Err(err)) => {
                                                error!("Failed to acquire mempool message handler permit: {:?}", err);
                                            }
                                            Err(_) => {
                                                error!(msg_type, "Timed out waiting for mempool message handler permit");
                                            }
                                        }
                                    }.instrument(span));
                                }
                            }
                        }
                        None => {
                            warn!("receiver channel closed");
                            break;
                        }
                    }
                }

                // Handle reorg events. Unlike most broadcast channels, lagging
                // here is unrecoverable: a missed `ReorgEvent` leaves the
                // mempool's `included_height` / `promoted_height` desynced
                // from fork choice, and `tx_selector` will subsequently drop
                // orphaned txs from block-production candidates with no other
                // signal that they should be re-considered. We treat Lagged
                // as fatal and trigger a controlled shutdown so the node
                // re-bootstraps cleanly rather than running on with a
                // diverged mempool.
                reorg_result = self.reorg_rx.recv() => {
                    match reorg_result {
                        Ok(event) => {
                            self.inner.handle_reorg(event).await?;
                        }
                        Err(broadcast::error::RecvError::Closed) => {
                            tracing::debug!("Reorg channel closed");
                        }
                        Err(broadcast::error::RecvError::Lagged(n)) => {
                            tracing::error!(
                                lagged_by = n,
                                "Reorg broadcast lagged; mempool may have missed canonical fork \
                                 changes. Triggering controlled shutdown to avoid serving stale data"
                            );
                            self.inner.mempool_state.signal_fatal_shutdown("reorg_broadcast_lag");
                        }
                    }
                }

                // Handle shutdown signal
                _ = &mut shutdown_future => {
                    info!("Shutdown signal received for mempool service");
                    break;
                }
            }
        }

        tracing::debug!(custom.amount_of_messages = ?self.msg_rx.len(), "processing last in-bound messages before shutdown");

        async {
            // Phase 1: drain queued messages, spawning concurrently when permits are available
            while let Ok(traced) = self.msg_rx.try_recv() {
                let (msg, parent_span) = traced.into_parts();
                let msg_type = msg.variant_name();
                let span = tracing::info_span!(parent: &parent_span, "mempool_handle_message", msg_type = %msg_type);

                let inner = Arc::clone(&self.inner);
                match inner.message_handler_semaphore.clone().try_acquire_owned() {
                    Ok(permit) => {
                        runtime_handle.spawn(async move {
                            let _permit = permit;
                            let task_info = format!("shutdown drain: {}", msg_type);
                            if let Err(e) = wait_with_progress(
                                inner.handle_message(msg),
                                20,
                                &task_info,
                            ).await {
                                tracing::error!("Error handling message during shutdown drain: {:?}", e);
                            }
                        }.instrument(span));
                    }
                    Err(tokio::sync::TryAcquireError::Closed) => {
                        tracing::error!("Semaphore closed during shutdown drain");
                        break;
                    }
                    Err(tokio::sync::TryAcquireError::NoPermits) => {
                        let task_info = format!("shutdown drain (inline): {}", msg_type);
                        if let Err(e) = wait_with_progress(
                            inner.handle_message(msg),
                            20,
                            &task_info,
                        )
                        .instrument(span)
                        .await
                        {
                            tracing::error!("Error handling message during shutdown drain: {:?}", e);
                        }
                    }
                }
            }

            // Phase 2: acquire all permits to wait for in-flight + drain-spawned handlers
            let acquire_fut = self
                .inner
                .message_handler_semaphore
                .acquire_many(self.inner.max_concurrent_tasks);
            let handlers_quiesced = match tokio::time::timeout(Duration::from_secs(30), acquire_fut).await {
                Ok(Ok(permits)) => {
                    tracing::debug!("All message handlers completed");
                    let _all_permits = permits;
                    true
                }
                Ok(Err(_)) => {
                    tracing::error!("Semaphore closed during mempool shutdown drain");
                    false
                }
                Err(_) => {
                    tracing::warn!("Timed out waiting for in-flight mempool handlers; skipping persistence");
                    false
                }
            };

            if handlers_quiesced {
                match tokio::time::timeout(
                    Duration::from_secs(10),
                    self.inner.persist_mempool_to_disk(),
                )
                .await
                {
                    Ok(Ok(())) => tracing::debug!("Persisted mempool to disk successfully"),
                    Ok(Err(e)) => tracing::error!("Error persisting mempool to disk: {:?}", e),
                    Err(_) => tracing::warn!("Timeout persisting mempool to disk, continuing shutdown"),
                }
            }

            tracing::info!("shutting down Mempool service");
        }
        .instrument(tracing::info_span!("mempool_shutdown"))
        .await;

        Ok(())
    }
}

#[tracing::instrument(level = "trace", skip_all)]
pub fn handle_broadcast_recv<T>(
    result: Result<T, broadcast::error::RecvError>,
    channel_name: &str,
) -> Option<T> {
    match result {
        Ok(event) => Some(event),
        Err(broadcast::error::RecvError::Closed) => {
            tracing::debug!("{} channel closed", channel_name);
            None
        }
        Err(broadcast::error::RecvError::Lagged(n)) => {
            tracing::warn!("{} lagged by {} events", channel_name, n);
            if n > 5 {
                tracing::error!("{} significantly lagged", channel_name);
            }
            None
        }
    }
}

/// Waits for `fut` to finish while printing every `n_secs`.
pub(crate) async fn wait_with_progress<F, T>(fut: F, n_secs: u64, task_info: &str) -> T
where
    F: std::future::Future<Output = T>,
{
    let span = Span::current();
    let fut = fut.instrument(Span::current());
    tokio::pin!(fut);

    let mut ticker = tokio::time::interval(Duration::from_secs(n_secs));
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);

    // Don't do an immediate tick
    ticker.tick().await;

    loop {
        tokio::select! {
            _ = ticker.tick() => {
                let _guard = span.enter();
                warn!("Task {task_info} takes too long to complete, possible deadlock detected...");
            }
            res = &mut fut => {
                break res;
            }
        }
    }
}

#[cfg(test)]
mod bounded_mempool_tests {
    use super::*;
    use irys_types::DataRoot;
    use irys_types::{
        CommitmentTransactionV2, CommitmentTypeV2, DataLedger, DataTransactionHeaderV1,
        DataTransactionMetadata, IrysSignature,
    };

    // ========================================================================
    // Test Helpers
    // ========================================================================

    /// Creates a test data transaction with specified fee
    fn create_test_data_tx(fee: u64) -> DataTransactionHeader {
        DataTransactionHeader::V1(irys_types::DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1 {
                id: H256::random(),
                anchor: H256::zero(),
                signer: IrysAddress::random(),
                data_root: DataRoot(H256::random()),
                data_size: 1024,
                prefix_size: 0,
                prefix_hash: H256::zero(),
                term_fee: U256::from(fee).into(),
                perm_fee: Some(U256::from(100).into()),
                ledger_id: DataLedger::Publish as u32,
                metadata_format: 0,
                signature: IrysSignature::default(),
                chain_id: 1,
            },
            metadata: DataTransactionMetadata::new(),
        })
    }

    /// Creates a test commitment transaction with specified signer and value
    fn create_test_commitment_tx(signer: IrysAddress, value: u64) -> CommitmentTransaction {
        CommitmentTransaction::V2(irys_types::CommitmentV2WithMetadata {
            tx: CommitmentTransactionV2 {
                id: H256::random(), // Random ID for testing
                anchor: H256::zero(),
                signer,
                signature: IrysSignature::default(),
                fee: 100,
                value: U256::from(value),
                commitment_type: CommitmentTypeV2::Stake,
                chain_id: 1,
            },
            metadata: Default::default(),
        })
    }

    /// Creates a test mempool state with specified capacities
    fn create_test_mempool_state(
        max_data: usize,
        max_addresses: usize,
        max_per_address: usize,
    ) -> MempoolState {
        MempoolState {
            valid_submit_ledger_tx: HashMap::new(),
            unfunded_submit_txs: HashSet::new(),
            max_submit_txs: max_data,
            valid_commitment_tx: HashMap::new(),
            max_commitment_addresses: max_addresses,
            max_commitments_per_address: max_per_address,
            recent_invalid_tx: LruCache::new(NonZeroUsize::new(100).unwrap()),
            recent_invalid_payload_fingerprints: LruCache::new(NonZeroUsize::new(100).unwrap()),
            recent_valid_tx: LruCache::new(NonZeroUsize::new(100).unwrap()),
            pending_pledges: LruCache::new(NonZeroUsize::new(10).unwrap()),
            stake_and_pledge_whitelist: HashSet::new(),
        }
    }

    // ========================================================================
    // Data Transaction Capacity Tests
    // ========================================================================

    #[test]
    fn test_data_tx_evicts_lowest_fee_when_full() {
        // Setup: Fill mempool to capacity with 3 txs
        let mut state = create_test_mempool_state(3, 10, 10);

        let tx1 = create_test_data_tx(100); // Lowest fee - should be evicted
        let tx2 = create_test_data_tx(200);
        let tx3 = create_test_data_tx(300);
        let tx_new = create_test_data_tx(250); // Higher than lowest

        state.bounded_insert_data_tx(tx1.clone()).unwrap();
        state.bounded_insert_data_tx(tx2.clone()).unwrap();
        state.bounded_insert_data_tx(tx3.clone()).unwrap();

        assert_eq!(state.valid_submit_ledger_tx.len(), 3);

        // Act: Insert new tx with fee 250 (should evict tx1 with fee 100)
        let result = state.bounded_insert_data_tx(tx_new.clone());

        // Assert: Insertion succeeded
        assert!(result.is_ok(), "Should successfully evict lowest fee tx");

        // Assert: Mempool still at capacity
        assert_eq!(state.valid_submit_ledger_tx.len(), 3);

        // Assert: Lowest fee tx evicted
        assert!(!state.valid_submit_ledger_tx.contains_key(&tx1.id));

        // Assert: New tx inserted
        assert!(state.valid_submit_ledger_tx.contains_key(&tx_new.id));

        // Assert: Other txs preserved
        assert!(state.valid_submit_ledger_tx.contains_key(&tx2.id));
        assert!(state.valid_submit_ledger_tx.contains_key(&tx3.id));
    }

    #[test]
    fn test_data_tx_rejects_lower_fee_when_full() {
        // Setup: Fill mempool to capacity
        let mut state = create_test_mempool_state(3, 10, 10);

        let tx1 = create_test_data_tx(100);
        let tx2 = create_test_data_tx(200);
        let tx3 = create_test_data_tx(300);
        let tx_low_fee = create_test_data_tx(50); // Lower than all existing

        state.bounded_insert_data_tx(tx1.clone()).unwrap();
        state.bounded_insert_data_tx(tx2.clone()).unwrap();
        state.bounded_insert_data_tx(tx3.clone()).unwrap();

        // Act: Try to insert tx with lower fee than all existing
        let result = state.bounded_insert_data_tx(tx_low_fee.clone());

        // Assert: Insertion rejected
        assert!(matches!(result, Err(TxIngressError::MempoolFull(_))));

        // Assert: Mempool unchanged
        assert_eq!(state.valid_submit_ledger_tx.len(), 3);
        assert!(state.valid_submit_ledger_tx.contains_key(&tx1.id));
        assert!(state.valid_submit_ledger_tx.contains_key(&tx2.id));
        assert!(state.valid_submit_ledger_tx.contains_key(&tx3.id));
        assert!(!state.valid_submit_ledger_tx.contains_key(&tx_low_fee.id));
    }

    #[test]
    fn test_unfunded_data_tx_cannot_evict_funded_tx_regardless_of_fee() {
        let mut state = create_test_mempool_state(2, 10, 10);

        let funded_a = create_test_data_tx(100);
        let funded_b = create_test_data_tx(200);
        let unfunded_whale = create_test_data_tx(u64::MAX);

        state
            .bounded_insert_data_tx_with_funding(funded_a.clone(), true)
            .unwrap();
        state
            .bounded_insert_data_tx_with_funding(funded_b.clone(), true)
            .unwrap();

        let result = state.bounded_insert_data_tx_with_funding(unfunded_whale.clone(), false);
        assert!(
            matches!(result, Err(TxIngressError::MempoolFull(_))),
            "unfunded gossip tx must not evict funded txs; got {result:?}"
        );
        assert_eq!(state.valid_submit_ledger_tx.len(), 2);
        assert!(state.valid_submit_ledger_tx.contains_key(&funded_a.id));
        assert!(state.valid_submit_ledger_tx.contains_key(&funded_b.id));
        assert!(
            !state
                .valid_submit_ledger_tx
                .contains_key(&unfunded_whale.id)
        );
        assert!(state.unfunded_submit_txs.is_empty());
    }

    #[test]
    fn test_funded_data_tx_evicts_unfunded_tx_regardless_of_claimed_fee() {
        let mut state = create_test_mempool_state(2, 10, 10);

        // Attacker fills spare capacity with unfunded gossip txs claiming huge term_fee.
        let unfunded_a = create_test_data_tx(10_000_000);
        let unfunded_b = create_test_data_tx(20_000_000);
        state
            .bounded_insert_data_tx_with_funding(unfunded_a.clone(), false)
            .unwrap();
        state
            .bounded_insert_data_tx_with_funding(unfunded_b.clone(), false)
            .unwrap();

        // Another unfunded tx cannot churn the pool when at capacity.
        let unfunded_c = create_test_data_tx(30_000_000);
        assert!(matches!(
            state.bounded_insert_data_tx_with_funding(unfunded_c, false),
            Err(TxIngressError::MempoolFull(_))
        ));

        // An honest funded tx with a modest fee evicts the lowest-fee unfunded tx immediately.
        let honest_funded = create_test_data_tx(50);
        state
            .bounded_insert_data_tx_with_funding(honest_funded.clone(), true)
            .unwrap();
        assert_eq!(state.valid_submit_ledger_tx.len(), 2);
        assert!(state.valid_submit_ledger_tx.contains_key(&honest_funded.id));
        assert!(!state.valid_submit_ledger_tx.contains_key(&unfunded_a.id));
        assert!(!state.unfunded_submit_txs.contains(&unfunded_a.id));
        assert!(state.unfunded_submit_txs.contains(&unfunded_b.id));
        assert!(!state.unfunded_submit_txs.contains(&honest_funded.id));
    }

    #[tokio::test]
    async fn test_remove_unfunded_submit_txs_drops_only_unconfirmed() {
        let state = AtomicMempoolState::new(create_test_mempool_state(4, 10, 10));

        let unconfirmed_unfunded = create_test_data_tx(500);
        let mut confirmed_tx = create_test_data_tx(600);
        confirmed_tx.metadata_mut().included_height = Some(10);

        state
            .insert_tx_and_mark_valid_with_funding(&unconfirmed_unfunded, false)
            .await
            .unwrap();
        state
            .insert_tx_and_mark_valid_with_funding(&confirmed_tx, true)
            .await
            .unwrap();

        state
            .remove_unfunded_submit_txs(&[unconfirmed_unfunded.id, confirmed_tx.id])
            .await;

        let guard = state.read().await.unwrap();
        assert!(
            !guard
                .valid_submit_ledger_tx
                .contains_key(&unconfirmed_unfunded.id)
        );
        assert!(!guard.unfunded_submit_txs.contains(&unconfirmed_unfunded.id));
        // Still tracked in recent_valid_tx so identical unfunded gossip isn't immediately re-admitted.
        assert!(guard.recent_valid_tx.contains(&unconfirmed_unfunded.id));
        // Confirmed tx is never dropped by selector cleanup.
        assert!(guard.valid_submit_ledger_tx.contains_key(&confirmed_tx.id));
    }

    // ========================================================================
    // Commitment Transaction Per-Address Limit Tests
    // ========================================================================

    #[test]
    fn test_commitment_tx_rejects_when_address_limit_reached() {
        // Setup: Create state with max 3 commitments per address
        let mut state = create_test_mempool_state(10, 10, 3);

        let address = IrysAddress::random();
        let tx1 = create_test_commitment_tx(address, 100);
        let tx2 = create_test_commitment_tx(address, 200);
        let tx3 = create_test_commitment_tx(address, 300);
        let tx4 = create_test_commitment_tx(address, 400); // Should be rejected

        // Act: Insert 3 commitments (fill address limit)
        state.bounded_insert_commitment_tx(&tx1).unwrap();
        state.bounded_insert_commitment_tx(&tx2).unwrap();
        state.bounded_insert_commitment_tx(&tx3).unwrap();

        // Assert: 3 commitments stored
        assert_eq!(state.valid_commitment_tx.get(&address).unwrap().len(), 3);

        // Act: Try to insert 4th commitment for same address
        let result = state.bounded_insert_commitment_tx(&tx4);

        // Assert: Rejected with MempoolFull error
        assert!(matches!(result, Err(TxIngressError::MempoolFull(_))));

        // Assert: Original 3 commitments preserved (no eviction)
        let txs = state.valid_commitment_tx.get(&address).unwrap();
        assert_eq!(txs.len(), 3);
        assert!(txs.iter().any(|t| t.id() == tx1.id()));
        assert!(txs.iter().any(|t| t.id() == tx2.id()));
        assert!(txs.iter().any(|t| t.id() == tx3.id()));
        assert!(!txs.iter().any(|t| t.id() == tx4.id()));
    }

    #[test]
    fn test_commitment_tx_different_addresses_independent_limits() {
        // Setup: Max 2 commitments per address
        let mut state = create_test_mempool_state(10, 10, 2);

        let addr_a = IrysAddress::random();
        let addr_b = IrysAddress::random();

        let tx_a1 = create_test_commitment_tx(addr_a, 100);
        let tx_a2 = create_test_commitment_tx(addr_a, 200);
        let tx_a3 = create_test_commitment_tx(addr_a, 300);

        let tx_b1 = create_test_commitment_tx(addr_b, 100);
        let tx_b2 = create_test_commitment_tx(addr_b, 200);
        let tx_b3 = create_test_commitment_tx(addr_b, 300);

        // Act: Fill both addresses to limit
        state.bounded_insert_commitment_tx(&tx_a1).unwrap();
        state.bounded_insert_commitment_tx(&tx_a2).unwrap();
        state.bounded_insert_commitment_tx(&tx_b1).unwrap();
        state.bounded_insert_commitment_tx(&tx_b2).unwrap();

        // Assert: Both addresses have 2 commitments
        assert_eq!(state.valid_commitment_tx.get(&addr_a).unwrap().len(), 2);
        assert_eq!(state.valid_commitment_tx.get(&addr_b).unwrap().len(), 2);

        // Act: Try to add 3rd to each address
        let result_a3 = state.bounded_insert_commitment_tx(&tx_a3);
        let result_b3 = state.bounded_insert_commitment_tx(&tx_b3);

        // Assert: Both rejected independently
        assert!(matches!(result_a3, Err(TxIngressError::MempoolFull(_))));
        assert!(matches!(result_b3, Err(TxIngressError::MempoolFull(_))));

        // Assert: Limits still at 2 per address
        assert_eq!(state.valid_commitment_tx.get(&addr_a).unwrap().len(), 2);
        assert_eq!(state.valid_commitment_tx.get(&addr_b).unwrap().len(), 2);
    }

    // ========================================================================
    // Commitment Transaction Global Address Limit Tests
    // ========================================================================

    #[test]
    fn test_commitment_tx_evicts_lowest_value_address_when_global_limit_reached() {
        // Setup: Max 3 addresses globally
        let mut state = create_test_mempool_state(10, 3, 10);

        let addr_a = IrysAddress::random();
        let addr_b = IrysAddress::random();
        let addr_c = IrysAddress::random();
        let addr_d = IrysAddress::random();

        // Create commitments with different total values per address
        let tx_a = create_test_commitment_tx(addr_a, 100); // Lowest total value
        let tx_b1 = create_test_commitment_tx(addr_b, 200);
        let tx_b2 = create_test_commitment_tx(addr_b, 300); // Total: 500
        let tx_c = create_test_commitment_tx(addr_c, 300);
        let tx_d = create_test_commitment_tx(addr_d, 200); // Should evict addr_a

        // Act: Fill 3 addresses
        state.bounded_insert_commitment_tx(&tx_a).unwrap();
        state.bounded_insert_commitment_tx(&tx_b1).unwrap();
        state.bounded_insert_commitment_tx(&tx_b2).unwrap();
        state.bounded_insert_commitment_tx(&tx_c).unwrap();

        assert_eq!(state.valid_commitment_tx.len(), 3); // 3 addresses

        // Act: Insert commitment for 4th address (should evict addr_a with lowest value)
        let result = state.bounded_insert_commitment_tx(&tx_d);

        // Assert: Insertion succeeded
        assert!(result.is_ok());

        // Assert: Still 3 addresses total
        assert_eq!(state.valid_commitment_tx.len(), 3);

        // Assert: Lowest value address (addr_a) evicted
        assert!(!state.valid_commitment_tx.contains_key(&addr_a));

        // Assert: New address inserted
        assert!(state.valid_commitment_tx.contains_key(&addr_d));

        // Assert: Other addresses preserved
        assert!(state.valid_commitment_tx.contains_key(&addr_b));
        assert!(state.valid_commitment_tx.contains_key(&addr_c));

        // Assert: addr_b still has both commitments
        assert_eq!(state.valid_commitment_tx.get(&addr_b).unwrap().len(), 2);
    }

    #[test]
    fn test_commitment_tx_updates_existing_address_no_global_limit_check() {
        // Setup: Fill global address limit
        let mut state = create_test_mempool_state(10, 3, 10);

        let addr_a = IrysAddress::random();
        let addr_b = IrysAddress::random();
        let addr_c = IrysAddress::random();

        state
            .bounded_insert_commitment_tx(&create_test_commitment_tx(addr_a, 100))
            .unwrap();
        state
            .bounded_insert_commitment_tx(&create_test_commitment_tx(addr_b, 200))
            .unwrap();
        state
            .bounded_insert_commitment_tx(&create_test_commitment_tx(addr_c, 300))
            .unwrap();

        assert_eq!(state.valid_commitment_tx.len(), 3);

        // Act: Add another commitment to existing address
        let tx_a2 = create_test_commitment_tx(addr_a, 150);
        let result = state.bounded_insert_commitment_tx(&tx_a2);

        // Assert: Succeeds without triggering global limit check
        assert!(result.is_ok());

        // Assert: Still 3 addresses
        assert_eq!(state.valid_commitment_tx.len(), 3);

        // Assert: Address A now has 2 commitments
        assert_eq!(state.valid_commitment_tx.get(&addr_a).unwrap().len(), 2);
    }
}

/// Shared mempool test fixtures. Three test modules in this file constructed
/// the same `MempoolState` skeleton and the same `DataTransactionHeader` /
/// `CommitmentTransaction` factories — extracting them here keeps the
/// behavioural assertions in each test module easier to read and prevents
/// drift when the underlying types change.
#[cfg(test)]
mod test_helpers {
    use super::*;
    use irys_types::DataRoot;
    use irys_types::{
        CommitmentTransactionV2, CommitmentTypeV2, DataLedger, DataTransactionHeaderV1,
        DataTransactionMetadata, IrysSignature,
    };

    pub(super) fn empty_mempool_state() -> MempoolState {
        MempoolState {
            valid_submit_ledger_tx: HashMap::new(),
            unfunded_submit_txs: HashSet::new(),
            max_submit_txs: 100,
            valid_commitment_tx: HashMap::new(),
            max_commitment_addresses: 100,
            max_commitments_per_address: 10,
            recent_invalid_tx: LruCache::new(NonZeroUsize::new(100).unwrap()),
            recent_invalid_payload_fingerprints: LruCache::new(NonZeroUsize::new(100).unwrap()),
            recent_valid_tx: LruCache::new(NonZeroUsize::new(100).unwrap()),
            pending_pledges: LruCache::new(NonZeroUsize::new(10).unwrap()),
            stake_and_pledge_whitelist: HashSet::new(),
        }
    }

    pub(super) fn data_tx_with_id(id: H256) -> DataTransactionHeader {
        data_tx_with_ledger(id, DataLedger::Submit)
    }

    pub(super) fn data_tx_with_ledger(id: H256, ledger: DataLedger) -> DataTransactionHeader {
        DataTransactionHeader::V1(irys_types::DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1 {
                id,
                anchor: H256::zero(),
                signer: IrysAddress::random(),
                data_root: DataRoot(H256::random()),
                data_size: 1024,
                prefix_size: 0,
                prefix_hash: H256::zero(),
                term_fee: U256::from(1_u64).into(),
                perm_fee: Some(U256::from(1_u64).into()),
                ledger_id: ledger as u32,
                metadata_format: 0,
                signature: IrysSignature::default(),
                chain_id: 1,
            },
            metadata: DataTransactionMetadata::new(),
        })
    }

    pub(super) fn commitment_tx_with_id(id: H256, signer: IrysAddress) -> CommitmentTransaction {
        CommitmentTransaction::V2(irys_types::CommitmentV2WithMetadata {
            tx: CommitmentTransactionV2 {
                id,
                anchor: H256::zero(),
                signer,
                signature: IrysSignature::default(),
                fee: 100,
                value: U256::from(1_u64),
                commitment_type: CommitmentTypeV2::Stake,
                chain_id: 1,
            },
            metadata: Default::default(),
        })
    }
}

#[cfg(test)]
mod lock_contention_tests {
    use super::test_helpers::empty_mempool_state;
    use super::*;
    use std::time::Instant;
    use tokio::sync::RwLock as TokioRwLock;

    /// Construct an `AtomicMempoolState` with a short lock-contention timeout so
    /// the tests don't have to actually wait 10 seconds. We do this by hand
    /// because the production `LOCK_TIMEOUT` is intentionally constant.
    struct ShortTimeoutMempool {
        inner: Arc<TokioRwLock<MempoolState>>,
    }

    impl ShortTimeoutMempool {
        fn new() -> Self {
            Self {
                inner: Arc::new(TokioRwLock::new(empty_mempool_state())),
            }
        }

        async fn read(
            &self,
            timeout: Duration,
        ) -> Result<tokio::sync::RwLockReadGuard<'_, MempoolState>, MempoolError> {
            match tokio::time::timeout(timeout, self.inner.read()).await {
                Ok(g) => Ok(g),
                Err(_) => Err(MempoolError::LockContention { timeout }),
            }
        }

        async fn write(
            &self,
            timeout: Duration,
        ) -> Result<tokio::sync::RwLockWriteGuard<'_, MempoolState>, MempoolError> {
            match tokio::time::timeout(timeout, self.inner.write()).await {
                Ok(g) => Ok(g),
                Err(_) => Err(MempoolError::LockContention { timeout }),
            }
        }
    }

    /// When a writer holds the lock longer than the read timeout, the reader
    /// returns `MempoolError::LockContention` rather than panicking. Mirrors
    /// the production read() helper: the only difference is the configurable
    /// timeout used here so the test runs in milliseconds.
    #[tokio::test]
    async fn read_returns_lock_contention_when_writer_holds_lock_too_long() {
        let mempool = Arc::new(ShortTimeoutMempool::new());
        let timeout = Duration::from_millis(10);
        let acquired = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());

        let holder_inner = mempool.inner.clone();
        let holder_acquired = acquired.clone();
        let holder_release = release.clone();
        let holder = tokio::spawn(async move {
            let _w = holder_inner.write().await;
            holder_acquired.notify_one();
            holder_release.notified().await;
        });

        // Wait until the holder actually holds the write lock.
        acquired.notified().await;

        let started = Instant::now();
        let result = mempool.read(timeout).await;
        let elapsed = started.elapsed();

        assert!(
            matches!(result, Err(MempoolError::LockContention { timeout: t }) if t == timeout),
            "expected LockContention; got {:?}",
            result.err()
        );
        assert!(
            elapsed >= timeout,
            "must wait for the timeout before failing; elapsed={:?}",
            elapsed
        );

        release.notify_one();
        holder.await.unwrap();
    }

    /// Symmetric test for the write path.
    #[tokio::test]
    async fn write_returns_lock_contention_when_reader_holds_lock_too_long() {
        let mempool = Arc::new(ShortTimeoutMempool::new());
        let timeout = Duration::from_millis(10);
        let acquired = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());

        let holder_inner = mempool.inner.clone();
        let holder_acquired = acquired.clone();
        let holder_release = release.clone();
        let holder = tokio::spawn(async move {
            let _r = holder_inner.read().await;
            holder_acquired.notify_one();
            holder_release.notified().await;
        });

        acquired.notified().await;

        // Hold a second reader so a writer cannot acquire the lock.
        let _blocker = mempool.inner.read().await;

        let started = Instant::now();
        let result = mempool.write(timeout).await;
        let elapsed = started.elapsed();

        assert!(
            matches!(result, Err(MempoolError::LockContention { timeout: t }) if t == timeout),
            "expected LockContention; got {:?}",
            result.err()
        );
        assert!(
            elapsed >= timeout,
            "must wait for the timeout before failing; elapsed={:?}",
            elapsed
        );

        drop(_blocker);
        release.notify_one();
        holder.await.unwrap();
    }

    /// `MempoolError::LockContention` converts to `TxIngressError::Other` so
    /// existing Result-returning callers can propagate via `?` without losing
    /// context.
    #[test]
    fn from_mempool_error_into_tx_ingress_error_preserves_context() {
        let timeout = Duration::from_secs(7);
        let me = MempoolError::LockContention { timeout };
        let tie: TxIngressError = me.into();
        match tie {
            TxIngressError::Other(s) => assert!(
                s.contains("7s"),
                "expected formatted Duration `7s` in error string; got: {s}"
            ),
            other => panic!("expected TxIngressError::Other, got {:?}", other),
        }
    }

    /// Read-lock contention on the production AtomicMempoolState cancels the
    /// installed shutdown token so the lifecycle's `select!` triggers a
    /// graceful node shutdown. Uses a tiny override on `LOCK_TIMEOUT` via a
    /// test helper that mirrors the production `read()` path so the test
    /// finishes in milliseconds rather than 10 seconds.
    #[tokio::test]
    async fn read_contention_cancels_shutdown_token() {
        let mempool_state = AtomicMempoolState::new(empty_mempool_state());
        let token = CancellationToken::new();
        mempool_state.install_shutdown_token(token.clone());

        // Manually drive a contended read against the inner RwLock with a
        // short timeout that calls signal_fatal_shutdown on contention,
        // mirroring the production helper. The point is to exercise the
        // signal_fatal_shutdown wiring; the production timeout itself is
        // tested by the dedicated read/write LockContention tests above.
        let inner = mempool_state.state.clone();
        let acquired = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let holder_acquired = acquired.clone();
        let holder_release = release.clone();
        let holder = tokio::spawn(async move {
            let _w = inner.write().await;
            holder_acquired.notify_one();
            holder_release.notified().await;
        });
        acquired.notified().await;

        let timeout = Duration::from_millis(10);
        let attempt = tokio::time::timeout(timeout, mempool_state.state.read()).await;
        if attempt.is_err() {
            mempool_state.signal_fatal_shutdown("read");
        }

        assert!(
            token.is_cancelled(),
            "shutdown token must be cancelled on contention"
        );
        release.notify_one();
        holder.await.unwrap();
    }

    /// `signal_fatal_shutdown` is a no-op when no token has been installed so
    /// test fixtures that construct an AtomicMempoolState without wiring up a
    /// node lifecycle don't crash.
    #[test]
    fn signal_fatal_shutdown_is_noop_without_token() {
        let mempool_state = AtomicMempoolState::new(empty_mempool_state());
        // No install_shutdown_token call. Must not panic.
        mempool_state.signal_fatal_shutdown("test");
    }
}

/// Regression tests for `apply_block_confirmed_updates`.
///
/// Previously this function returned `()` and silently swallowed lock
/// contention with a `warn!`, so the caller (`handle_block_confirmed_message`)
/// would proceed with DB cache writes, chunk-ingress notifications, and
/// pending-tx pruning while the mempool itself still treated the block's txs
/// as un-included — a partial application that left the mempool diverged from
/// the confirmed canonical chain.
#[cfg(test)]
mod apply_block_confirmed_updates_tests {
    use super::test_helpers::{
        commitment_tx_with_id, data_tx_with_id, data_tx_with_ledger, empty_mempool_state,
    };
    use super::*;
    use irys_types::DataLedger;

    /// Success path: all three update phases (term-ledger tx included_height,
    /// commitment tx included_height, publish tx promoted_height) apply
    /// atomically under a single write lock and the function returns Ok.
    ///
    /// Crucially, `publish_id` receives `promoted_height` (phase 3) but NOT
    /// `included_height` (phase 1) — the phase-1 slice only contains term-ledger
    /// txids, mirroring the call-site filtering in `handle_block_confirmed_message`.
    #[tokio::test]
    async fn success_path_applies_all_three_update_phases_atomically() {
        let data_id = H256::random();
        let commitment_id = H256::random();
        let publish_id = H256::random();
        let signer = IrysAddress::random();

        let mut state = empty_mempool_state();
        state
            .valid_submit_ledger_tx
            .insert(data_id, data_tx_with_id(data_id));
        state
            .valid_submit_ledger_tx
            .insert(publish_id, data_tx_with_id(publish_id));
        state
            .valid_commitment_tx
            .insert(signer, vec![commitment_tx_with_id(commitment_id, signer)]);

        let mempool_state = AtomicMempoolState::new(state);
        let height = 42_u64;

        // phase-1 only contains term-ledger txids; publish_id is excluded
        let result = mempool_state
            .apply_block_confirmed_updates(&[data_id], &[commitment_id], &[publish_id], height)
            .await;
        assert!(
            result.is_ok(),
            "expected Ok on success path; got {result:?}"
        );

        let guard = mempool_state.state.read().await;
        assert_eq!(
            guard
                .valid_submit_ledger_tx
                .get(&data_id)
                .unwrap()
                .metadata()
                .included_height,
            Some(height),
            "term-ledger tx must have included_height set"
        );
        assert_eq!(
            guard
                .valid_submit_ledger_tx
                .get(&publish_id)
                .unwrap()
                .metadata()
                .promoted_height,
            Some(height),
            "publish tx must have promoted_height set"
        );
        assert_eq!(
            guard
                .valid_submit_ledger_tx
                .get(&publish_id)
                .unwrap()
                .metadata()
                .included_height,
            None,
            "publish tx must NOT have included_height set by the Publish-block confirmation"
        );
        assert_eq!(
            guard
                .valid_commitment_tx
                .get(&signer)
                .unwrap()
                .iter()
                .find(|t| t.id() == commitment_id)
                .unwrap()
                .metadata()
                .included_height,
            Some(height),
            "commitment tx must have included_height set"
        );
        assert!(
            guard.recent_valid_tx.contains(&data_id),
            "data tx must be marked recent_valid"
        );
        assert!(
            guard.recent_valid_tx.contains(&commitment_id),
            "commitment tx must be marked recent_valid"
        );
        assert!(
            guard.recent_valid_tx.contains(&publish_id),
            "publish tx must be marked recent_valid"
        );
    }

    /// Per-tx absence is normal: txids in the input slices that are not
    /// present in the mempool (e.g., already pruned) are silently skipped
    /// without affecting the rest of the batch or the Result. The function
    /// still returns Ok and the txs that ARE present still get updated.
    #[tokio::test]
    async fn missing_txids_are_silently_skipped_without_failing_the_batch() {
        let present_id = H256::random();
        let absent_id = H256::random();

        let mut state = empty_mempool_state();
        state
            .valid_submit_ledger_tx
            .insert(present_id, data_tx_with_id(present_id));
        let mempool_state = AtomicMempoolState::new(state);

        let result = mempool_state
            .apply_block_confirmed_updates(&[present_id, absent_id], &[], &[], 7)
            .await;
        assert!(result.is_ok(), "absent txids must not fail the batch");

        let guard = mempool_state.state.read().await;
        assert_eq!(
            guard
                .valid_submit_ledger_tx
                .get(&present_id)
                .unwrap()
                .metadata()
                .included_height,
            Some(7),
            "present tx must still get its update"
        );
    }

    /// A Submit→Publish promotion: the Publish-block `apply_block_confirmed_updates`
    /// call must NOT overwrite the `included_height` that was set when the tx was
    /// first confirmed in a Submit block.
    ///
    /// Sequence:
    ///   1. Submit-block confirmation sets included_height = submit_height.
    ///   2. Publish-block confirmation sets promoted_height but must leave
    ///      included_height unchanged.
    #[tokio::test]
    async fn publish_confirmation_does_not_overwrite_submit_included_height() {
        let tx_id = H256::random();
        let submit_height = 10_u64;
        let publish_height = 20_u64;

        let mut state = empty_mempool_state();
        state
            .valid_submit_ledger_tx
            .insert(tx_id, data_tx_with_ledger(tx_id, DataLedger::Publish));
        let mempool_state = AtomicMempoolState::new(state);

        // Step 1: simulate Submit-block confirmation (tx_id is a term-ledger txid here)
        mempool_state
            .apply_block_confirmed_updates(&[tx_id], &[], &[], submit_height)
            .await
            .unwrap();

        // Step 2: simulate Publish-block confirmation (tx_id only in publish_txids,
        // not in term_ledger_txids)
        mempool_state
            .apply_block_confirmed_updates(&[], &[], &[tx_id], publish_height)
            .await
            .unwrap();

        let guard = mempool_state.state.read().await;
        let meta = guard.valid_submit_ledger_tx.get(&tx_id).unwrap().metadata();
        assert_eq!(
            meta.included_height,
            Some(submit_height),
            "included_height must remain at Submit-block height after Publish confirmation"
        );
        assert_eq!(
            meta.promoted_height,
            Some(publish_height),
            "promoted_height must be set to Publish-block height"
        );
    }

    /// A OneYear-ledger tx confirmed directly: `apply_block_confirmed_updates` must
    /// set `included_height` to the OneYear-block height.
    #[tokio::test]
    async fn oneyear_direct_confirmation_sets_included_height() {
        let tx_id = H256::random();
        let height = 15_u64;

        let mut state = empty_mempool_state();
        state
            .valid_submit_ledger_tx
            .insert(tx_id, data_tx_with_ledger(tx_id, DataLedger::OneYear));
        let mempool_state = AtomicMempoolState::new(state);

        mempool_state
            .apply_block_confirmed_updates(&[tx_id], &[], &[], height)
            .await
            .unwrap();

        let guard = mempool_state.state.read().await;
        assert_eq!(
            guard
                .valid_submit_ledger_tx
                .get(&tx_id)
                .unwrap()
                .metadata()
                .included_height,
            Some(height),
            "OneYear tx must have included_height set to its confirmation block height"
        );
    }

    /// A ThirtyDay-ledger tx confirmed directly: `apply_block_confirmed_updates` must
    /// set `included_height` to the ThirtyDay-block height.
    #[tokio::test]
    async fn thirtyday_direct_confirmation_sets_included_height() {
        let tx_id = H256::random();
        let height = 25_u64;

        let mut state = empty_mempool_state();
        state
            .valid_submit_ledger_tx
            .insert(tx_id, data_tx_with_ledger(tx_id, DataLedger::ThirtyDay));
        let mempool_state = AtomicMempoolState::new(state);

        mempool_state
            .apply_block_confirmed_updates(&[tx_id], &[], &[], height)
            .await
            .unwrap();

        let guard = mempool_state.state.read().await;
        assert_eq!(
            guard
                .valid_submit_ledger_tx
                .get(&tx_id)
                .unwrap()
                .metadata()
                .included_height,
            Some(height),
            "ThirtyDay tx must have included_height set to its confirmation block height"
        );
    }

    /// A Publish-only tx (never in Submit; `ledger_id == Publish`) confirmed in a
    /// Publish block must receive `promoted_height` but NOT `included_height`.
    #[tokio::test]
    async fn publish_only_tx_gets_promoted_height_not_included_height() {
        let tx_id = H256::random();
        let height = 30_u64;

        let mut state = empty_mempool_state();
        state
            .valid_submit_ledger_tx
            .insert(tx_id, data_tx_with_ledger(tx_id, DataLedger::Publish));
        let mempool_state = AtomicMempoolState::new(state);

        // Publish-block confirmation: tx_id only in publish_txids, not in term_ledger_txids
        mempool_state
            .apply_block_confirmed_updates(&[], &[], &[tx_id], height)
            .await
            .unwrap();

        let guard = mempool_state.state.read().await;
        let meta = guard.valid_submit_ledger_tx.get(&tx_id).unwrap().metadata();
        assert_eq!(
            meta.included_height, None,
            "Publish-only tx must not have included_height set"
        );
        assert_eq!(
            meta.promoted_height,
            Some(height),
            "Publish-only tx must have promoted_height set"
        );
    }
}

/// Regression tests for `batch_prune_data_txs` / `batch_prune_commitment_txs`
/// returning `Result<(), MempoolError>` so the prune_pending_txs flow can keep
/// the mempool in sync with `CachedDataRoots`.
///
/// Previously these returned `()` and swallowed lock-contention errors with a
/// `warn!`, so `prune_pending_txs` would proceed to Phase 4 (cache
/// invalidation) even when Phase 3 silently no-op'd — the cache would drop
/// txid references that the mempool still held, silently filtering valid
/// publish candidates.
#[cfg(test)]
mod batch_prune_result_tests {
    use super::test_helpers::{commitment_tx_with_id, data_tx_with_id, empty_mempool_state};
    use super::*;

    /// Success path: data tx prune returns Ok, mempool state is updated, and
    /// the txid moves from valid → invalid sets so subsequent ingress rejects
    /// duplicates.
    #[tokio::test]
    async fn data_tx_prune_success_returns_ok_and_updates_state() {
        let id = H256::random();
        let mut state = empty_mempool_state();
        state.valid_submit_ledger_tx.insert(id, data_tx_with_id(id));
        state.recent_valid_tx.put(id, ());
        let mempool_state = AtomicMempoolState::new(state);

        let result = mempool_state
            .batch_prune_data_txs(&[(id, H256::zero())])
            .await;
        assert!(
            result.is_ok(),
            "expected Ok on success path; got {result:?}"
        );

        let guard = mempool_state.state.read().await;
        assert!(
            !guard.valid_submit_ledger_tx.contains_key(&id),
            "tx must be removed from valid set"
        );
        assert!(
            guard.recent_invalid_tx.contains(&id),
            "tx must be marked recent_invalid"
        );
        assert!(
            !guard.recent_valid_tx.contains(&id),
            "tx must be removed from recent_valid"
        );
    }

    /// Success path: commitment tx prune returns Ok and removes the tx from
    /// the per-address vector.
    #[tokio::test]
    async fn commitment_tx_prune_success_returns_ok_and_updates_state() {
        let id = H256::random();
        let signer = IrysAddress::random();
        let mut state = empty_mempool_state();
        state
            .valid_commitment_tx
            .insert(signer, vec![commitment_tx_with_id(id, signer)]);
        state.recent_valid_tx.put(id, ());
        let mempool_state = AtomicMempoolState::new(state);

        let result = mempool_state
            .batch_prune_commitment_txs(&[(id, H256::zero())])
            .await;
        assert!(
            result.is_ok(),
            "expected Ok on success path; got {result:?}"
        );

        let guard = mempool_state.state.read().await;
        assert!(
            !guard.valid_commitment_tx.contains_key(&signer),
            "address entry must be removed when its only tx is pruned"
        );
        assert!(
            guard.recent_invalid_tx.contains(&id),
            "tx must be marked recent_invalid"
        );
    }

    /// Empty input is a no-op success — caller can pass an empty slice without
    /// triggering write-lock contention or spurious errors.
    #[tokio::test]
    async fn empty_input_is_a_noop_success() {
        let mempool_state = AtomicMempoolState::new(empty_mempool_state());

        assert!(
            mempool_state.batch_prune_data_txs(&[]).await.is_ok(),
            "empty data prune must succeed"
        );
        assert!(
            mempool_state.batch_prune_commitment_txs(&[]).await.is_ok(),
            "empty commitment prune must succeed"
        );
    }

    #[tokio::test]
    async fn mempool_commitment_tx_status_prefers_live_entries_over_recent_valid_lru() {
        let mut state = empty_mempool_state();
        let signer = IrysAddress::random();

        let live_tx = commitment_tx_with_id(H256::repeat_byte(0x01), signer);
        state
            .valid_commitment_tx
            .entry(signer)
            .or_default()
            .push(live_tx.clone());
        state.recent_valid_tx.put(live_tx.id(), ());

        let pending_tx = commitment_tx_with_id(H256::repeat_byte(0x02), signer);
        let mut pending_inner = LruCache::new(NonZeroUsize::new(10).unwrap());
        pending_inner.put(pending_tx.id(), pending_tx.clone());
        state.pending_pledges.put(signer, pending_inner);
        state.recent_valid_tx.put(pending_tx.id(), ());

        let seen_only_id = H256::repeat_byte(0x03);
        state.recent_valid_tx.put(seen_only_id, ());

        let invalid_id = H256::repeat_byte(0x04);
        state.recent_invalid_tx.put(invalid_id, ());

        let mempool = AtomicMempoolState::new(state);

        let live_status = mempool.mempool_commitment_tx_status(&live_tx.id()).await;
        assert!(
            matches!(live_status, Some(TxKnownStatus::Valid)),
            "expected Valid, got {live_status:?}"
        );
        assert!(live_status.unwrap().is_known_valid_and_present());

        let pending_status = mempool.mempool_commitment_tx_status(&pending_tx.id()).await;
        assert!(
            matches!(pending_status, Some(TxKnownStatus::Valid)),
            "expected Valid, got {pending_status:?}"
        );

        let seen_status = mempool.mempool_commitment_tx_status(&seen_only_id).await;
        assert!(
            matches!(seen_status, Some(TxKnownStatus::ValidSeen)),
            "expected ValidSeen, got {seen_status:?}"
        );

        let invalid_status = mempool.mempool_commitment_tx_status(&invalid_id).await;
        assert!(
            matches!(invalid_status, Some(TxKnownStatus::InvalidSeen)),
            "expected InvalidSeen, got {invalid_status:?}"
        );

        assert!(
            mempool
                .mempool_commitment_tx_status(&H256::repeat_byte(0xFF))
                .await
                .is_none()
        );
    }
}

/// Pins the classification logic used by `handle_confirmed_data_tx_reorg` to
/// decide whether a failed re-ingress leaves a CDR tombstone that must be scrubbed.
/// `Skipped` means "already in mempool" — no scrub needed.  All other errors mean
/// the tx is absent from the mempool and the CDR txid_set entry is a tombstone.
#[cfg(test)]
mod reorg_reingress_classification_tests {
    use super::*;

    #[test]
    fn skipped_is_detected_by_direct_pattern_match() {
        let err = TxIngressError::Skipped;
        assert!(
            matches!(err, TxIngressError::Skipped),
            "Skipped must match TxIngressError::Skipped so the reorg handler can skip CDR scrub"
        );
    }

    #[test]
    fn non_skipped_errors_do_not_match_skipped() {
        let errors = [
            TxIngressError::InvalidSignature(irys_types::IrysAddress::random()),
            TxIngressError::Unfunded {
                tx_id: H256::zero(),
                required: U256::zero(),
                balance: U256::zero(),
            },
            TxIngressError::InvalidAnchor(H256::zero()),
            TxIngressError::MempoolFull("test".to_owned()),
            TxIngressError::Other("test".to_owned()),
        ];
        for e in &errors {
            assert!(
                !matches!(e, TxIngressError::Skipped),
                "variant {:?} must NOT match Skipped — it means the tx is absent from mempool",
                e
            );
        }
    }
}
