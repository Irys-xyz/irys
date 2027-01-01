use crate::{
    block_tree_service::BlockTreeServiceMessage,
    block_validation::{
        PreValidationError, decode_publish_ingress_proof_groups, prevalidate_block,
    },
    mempool_guard::MempoolReadGuard,
    validation_service::ValidationServiceMessage,
};

use crate::metrics;
use async_trait::async_trait;
use futures::future::BoxFuture;
use irys_database::DatabaseProvider;
use irys_database::{
    block_header_by_hash, commitment_tx_by_txid, db::IrysDatabaseExt as _, tx_header_by_txid,
};
use irys_domain::{
    BlockTreeReadGuard, CommitmentSnapshotStatus, block_index_guard::BlockIndexReadGuard,
};
use irys_reward_curve::HalvingCurve;
use irys_types::v2::GossipBroadcastMessageV2;
use irys_types::{
    BlockBody, BlockHash, CommitmentTransaction, Config, DataLedger, DataTransactionHeader, H256,
    IrysBlockHeader, IrysTransactionId, SealedBlock, SendTraced as _, SystemLedger, Traced,
};
use irys_vdf::state::VdfStateReadonly;
use reth_db::Database as _;
use std::{
    collections::HashMap,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};
use tokio::sync::{Mutex, mpsc::UnboundedSender, oneshot};
use tracing::{Instrument as _, debug, info, trace, warn};

fn decode_discovered_publish_groups(
    publish_ledger: &irys_types::DataTransactionLedger,
    publish_txs: &[DataTransactionHeader],
    chain_id: u64,
    max_ingress_proofs_per_tx: u16,
    geometry: &irys_data_tree::Geometry,
) -> Result<Vec<crate::ingress_proof_coverage::IngressProofGroup<'static>>, BlockDiscoveryError> {
    decode_publish_ingress_proof_groups(
        publish_ledger,
        publish_txs,
        chain_id,
        geometry,
        max_ingress_proofs_per_tx,
    )
    .map_err(BlockDiscoveryError::BlockValidationError)
}

#[derive(Debug, thiserror::Error)]
pub enum BlockDiscoveryError {
    #[error("Validation error: {0}")]
    BlockValidationError(PreValidationError),
    #[error("Failed to get previous block header. Previous block hash: {previous_block_hash:?}")]
    PreviousBlockNotFound {
        /// The hash of the previous block that was not found
        previous_block_hash: BlockHash,
    },
    #[error("{0}")]
    InternalError(BlockDiscoveryInternalError),
    #[error("Duplicate data transaction detected: {0}")]
    DuplicateTransaction(IrysTransactionId),
    #[error("Missing transactions: {0:?}")]
    MissingTransactions(Vec<IrysTransactionId>),
    #[error("Invalid epoch block: {0}")]
    InvalidEpochBlock(String),
    #[error("Invalid commitment transaction: {0}")]
    InvalidCommitmentTransaction(String),
    #[error("Invalid data ledgers length: expected {0} ledgers, got {1}")]
    InvalidDataLedgersLength(u32, usize),
    #[error("Invalid block height: expected {expected} (parent height + 1), got {got}")]
    InvalidBlockHeight { expected: u64, got: u64 },
    #[error("Anchor {anchor} for {item_type:?} is unknown/not part of this block's fork")]
    InvalidAnchor {
        item_type: AnchorItemType,
        anchor: BlockHash,
    },
    #[error("Invalid signature for transaction {0}")]
    InvalidSignature(IrysTransactionId),
    #[error("Transaction ID mismatch: expected {expected}, got {actual}")]
    TransactionIdMismatch {
        expected: IrysTransactionId,
        actual: IrysTransactionId,
    },
}

impl BlockDiscoveryError {
    pub(crate) fn metric_label(&self) -> &'static str {
        match self {
            Self::BlockValidationError(_) => "validation",
            Self::PreviousBlockNotFound { .. } => "previous_block_not_found",
            Self::InternalError(_) => "internal",
            Self::DuplicateTransaction(_) => "duplicate_transaction",
            Self::MissingTransactions(_) => "missing_transactions",
            Self::InvalidEpochBlock(_) => "invalid_epoch_block",
            Self::InvalidCommitmentTransaction(_) => "invalid_commitment_transaction",
            Self::InvalidDataLedgersLength(_, _) => "invalid_data_ledgers_length",
            Self::InvalidBlockHeight { .. } => "invalid_block_height",
            Self::InvalidAnchor { .. } => "invalid_anchor",
            Self::InvalidSignature(_) => "invalid_signature",
            Self::TransactionIdMismatch { .. } => "transaction_id_mismatch",
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum AnchorItemType {
    DataTransaction { tx_id: H256 },
    IngressProof { promotion_target_id: H256, id: H256 },
    SystemTransaction { tx_id: H256 },
}

impl From<BlockDiscoveryInternalError> for BlockDiscoveryError {
    fn from(err: BlockDiscoveryInternalError) -> Self {
        Self::InternalError(err)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum BlockDiscoveryInternalError {
    #[error("Failed to communicate with the mempool: {0}")]
    MempoolRequestFailed(String),
    #[error("Database error: {0:?}")]
    DatabaseError(eyre::Report),
    #[error("BlockDiscovery handle has not been initialized")]
    NotInitialized,
    #[error("BlockDiscovery is shutting down")]
    ShuttingDown,
    #[error("BlockDiscovery task terminated before returning a result")]
    TaskAborted,
    #[error("Failed to send message to the epoch service: {0}")]
    EpochRequestFailed(String),
    #[error("Failed to send message to the block tree service: {0}")]
    BlockTreeRequestFailed(String),
    #[error("Block index anchor-walk inconsistency: {0}")]
    BlockIndexInconsistency(String),
}

#[async_trait::async_trait]
pub trait BlockDiscoveryFacade: Clone + Unpin + Send + Sync + 'static {
    async fn handle_block(
        &self,
        block: Arc<SealedBlock>,
        skip_vdf: bool,
    ) -> Result<(), BlockDiscoveryError>;
}

#[derive(Debug)]
struct BlockDiscoveryHandleInner {
    service: OnceLock<Arc<BlockDiscoveryServiceInner>>,
    /// Serializes concurrent producer/P2P calls, matching the prior
    /// single-actor execution order and acting as a drain barrier on shutdown.
    gate: Arc<Mutex<()>>,
    /// Set by [`BlockDiscoveryHandle::shutdown`] to reject new calls while
    /// draining any in-flight discovery task to completion.
    shutting_down: AtomicBool,
}

/// Late-initialized handle to [`BlockDiscoveryServiceInner`].
///
/// Created empty inside [`crate::services::ServiceSenders::new`] and populated
/// once during node startup via [`Self::init`]. Preserves the prior actor's
/// serialized execution order and cancellation safety (accepted work runs to
/// completion on a spawned task so caller cancellation cannot tear down
/// `BlockPreValidated` -> gossip mid-flight) without keeping an idle actor
/// loop running.
#[derive(Debug, Clone)]
pub struct BlockDiscoveryHandle(Arc<BlockDiscoveryHandleInner>);

impl BlockDiscoveryHandle {
    pub fn new_uninitialized() -> Self {
        Self(Arc::new(BlockDiscoveryHandleInner {
            service: OnceLock::new(),
            gate: Arc::new(Mutex::new(())),
            shutting_down: AtomicBool::new(false),
        }))
    }

    pub fn init(&self, inner: Arc<BlockDiscoveryServiceInner>) {
        assert!(
            self.0.service.set(inner).is_ok(),
            "BlockDiscoveryHandle initialized more than once"
        );
    }

    /// Reject new discovery requests and wait for any in-flight discovery task
    /// to complete cleanly before downstream services shut down.
    pub async fn shutdown(&self) {
        self.0.shutting_down.store(true, Ordering::Release);
        let _drain = self.0.gate.lock().await;
    }

    async fn run_serialized<F, Fut>(&self, work: F) -> Result<(), BlockDiscoveryError>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<(), BlockDiscoveryError>> + Send + 'static,
    {
        if self.0.shutting_down.load(Ordering::Acquire) {
            return Err(BlockDiscoveryInternalError::ShuttingDown.into());
        }

        // Acquire the owned serialization permit before spawning so a caller
        // cancelled while queued exits cleanly without starting work, while
        // accepted work always holds the permit until completion.
        let permit = Arc::clone(&self.0.gate).lock_owned().await;
        if self.0.shutting_down.load(Ordering::Acquire) {
            return Err(BlockDiscoveryInternalError::ShuttingDown.into());
        }

        let (tx, rx) = oneshot::channel();
        tokio::spawn(async move {
            let _permit = permit;
            let result = work().await;
            if tx.send(result).is_err() {
                debug!("BlockDiscovery caller dropped before receiving result; work completed");
            }
        });

        rx.await
            .map_err(|_| BlockDiscoveryInternalError::TaskAborted)?
    }

    pub async fn handle_block(
        &self,
        block: Arc<SealedBlock>,
        skip_vdf: bool,
    ) -> Result<(), BlockDiscoveryError> {
        if self.0.shutting_down.load(Ordering::Acquire) {
            return Err(BlockDiscoveryInternalError::ShuttingDown.into());
        }
        let inner = self
            .0
            .service
            .get()
            .cloned()
            .ok_or(BlockDiscoveryInternalError::NotInitialized)?;
        let parent_span = tracing::Span::current();
        self.run_serialized(move || async move {
            Self::run_discovery(&inner, block, skip_vdf, &parent_span).await
        })
        .await
    }

    async fn run_discovery(
        inner: &BlockDiscoveryServiceInner,
        block: Arc<SealedBlock>,
        skip_vdf: bool,
        parent_span: &tracing::Span,
    ) -> Result<(), BlockDiscoveryError> {
        let block_hash = block.header().block_hash;
        let block_height = block.header().height;
        let started = Instant::now();
        let result = inner
            .block_discovered(block, skip_vdf)
            .instrument(tracing::info_span!(
                parent: parent_span,
                "block_discovery.process",
                block.hash = %block_hash,
                block.height = block_height
            ))
            .await;
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        metrics::record_prevalidation_duration_ms(elapsed_ms);
        match result.as_ref() {
            Ok(()) => {
                metrics::record_block_discovery_success();
                metrics::record_validation_result("prevalidation", "valid");
            }
            Err(e) => {
                metrics::record_block_discovery_error(e.metric_label());
                // Internal/runtime failures don't tell us anything about block
                // validity — recording "invalid" would inflate the rejection
                // rate metric and obscure real consensus failures.
                let result_label = match e {
                    BlockDiscoveryError::BlockValidationError(pe) => {
                        if pe.is_internal_failure() {
                            "internal_error"
                        } else {
                            "invalid"
                        }
                    }
                    // Database, channel and index-consistency faults say
                    // nothing about the block; `metric_label` already
                    // counts them as "internal" on the error counter.
                    BlockDiscoveryError::InternalError(_) => "internal_error",
                    BlockDiscoveryError::PreviousBlockNotFound { .. }
                    | BlockDiscoveryError::DuplicateTransaction(_)
                    | BlockDiscoveryError::MissingTransactions(_)
                    | BlockDiscoveryError::InvalidEpochBlock(_)
                    | BlockDiscoveryError::InvalidCommitmentTransaction(_)
                    | BlockDiscoveryError::InvalidDataLedgersLength(_, _)
                    | BlockDiscoveryError::InvalidBlockHeight { .. }
                    | BlockDiscoveryError::InvalidAnchor { .. }
                    | BlockDiscoveryError::InvalidSignature(_)
                    | BlockDiscoveryError::TransactionIdMismatch { .. } => "invalid",
                };
                metrics::record_validation_result("prevalidation", result_label);
            }
        }
        result
    }
}

#[derive(Debug, Clone)]
pub struct BlockDiscoveryFacadeImpl {
    handle: BlockDiscoveryHandle,
}

impl BlockDiscoveryFacadeImpl {
    pub fn new(handle: BlockDiscoveryHandle) -> Self {
        Self { handle }
    }
}

#[async_trait]
impl BlockDiscoveryFacade for BlockDiscoveryFacadeImpl {
    async fn handle_block(
        &self,
        block: Arc<SealedBlock>,
        skip_vdf: bool,
    ) -> Result<(), BlockDiscoveryError> {
        self.handle.handle_block(block, skip_vdf).await
    }
}

/// Validates discovered blocks before forwarding them to `BlockTreeService`
/// and the gossip bus.
///
/// Holds individual downstream senders instead of `ServiceSenders` so storing
/// this struct inside `ServiceSenders.block_discovery` never creates an `Arc`
/// reference cycle.
#[derive(Debug)]
pub struct BlockDiscoveryServiceInner {
    /// Read only view of the block index
    pub block_index_guard: BlockIndexReadGuard,
    /// Read only view of the block_tree
    pub block_tree_guard: BlockTreeReadGuard,
    /// Read only view of the mempool state
    pub mempool_guard: MempoolReadGuard,
    /// Reference to the global config
    pub config: Config,
    /// Rayon pool for parallel prevalidation work: VDF last-step checkpoints,
    /// transaction signature verification, and ingress proof ECDSA recovery.
    pub pool: Arc<rayon::ThreadPool>,
    /// The block reward curve
    pub reward_curve: Arc<HalvingCurve>,
    /// Database provider for accessing transaction headers and related data.
    pub db: DatabaseProvider,
    /// Store last VDF Steps
    pub vdf_steps_guard: VdfStateReadonly,
    /// Channel to `BlockTreeService` for `BlockPreValidated`.
    pub block_tree_sender: UnboundedSender<Traced<BlockTreeServiceMessage>>,
    /// Channel to the gossip broadcaster for validated headers.
    pub gossip_broadcast_sender: UnboundedSender<Traced<GossipBroadcastMessageV2>>,
    /// Channel to `ValidationService` for pre-validated ingress signers.
    pub validation_service_sender: UnboundedSender<Traced<ValidationServiceMessage>>,
}

impl BlockDiscoveryServiceInner {
    #[tracing::instrument(level = "trace", skip_all, fields(block.height = %block.header().height, block.hash = %block.header().block_hash))]
    pub async fn block_discovered(
        &self,
        block: Arc<SealedBlock>,
        skip_vdf: bool,
    ) -> Result<(), BlockDiscoveryError> {
        // Validate discovered block
        let new_block_header = block.header();
        let parent_block_hash = new_block_header.previous_block_hash;
        let transactions = block.transactions();
        let block_hash = new_block_header.block_hash;

        //====================================
        // Block header pre-validation
        //------------------------------------
        let block_tree_guard = self.block_tree_guard.clone();
        let config = self.config.clone();
        let db = self.db.clone();
        let epoch_config = self.config.consensus.epoch.clone();
        let block_tree_sender = self.block_tree_sender.clone();
        let blocks_in_epoch = epoch_config.num_blocks_in_epoch;

        let is_epoch_block =
            new_block_header.height > 0 && new_block_header.height.is_multiple_of(blocks_in_epoch);

        debug!(
            block.height = ?new_block_header.height,
            block.hash = %new_block_header.block_hash,
            block.global_step_counter = new_block_header.vdf_limiter_info.global_step_number,
            block.output = ?new_block_header.vdf_limiter_info.output,
            block.prev_output = ?new_block_header.vdf_limiter_info.prev_output,
            "\nPre Validating block height {} hash {} (epoch block? {})",
            new_block_header.height,
            new_block_header.block_hash,
            is_epoch_block
        );

        let gossip_sender = self.gossip_broadcast_sender.clone();
        let reward_curve = Arc::clone(&self.reward_curve);
        let mempool_config = self.config.consensus.mempool.clone();

        let previous_block_header = crate::block_tree_service::get_block_header(
            &block_tree_guard,
            &db,
            parent_block_hash,
            false,
        )
        .map_err(BlockDiscoveryInternalError::DatabaseError)?
        .ok_or_else(|| BlockDiscoveryError::PreviousBlockNotFound {
            previous_block_hash: parent_block_hash,
        })?;
        let (parent_ema_snapshot, parent_epoch_snapshot) = {
            let read = block_tree_guard.read();
            let Some(parent_block) = read.blocks.get(&parent_block_hash) else {
                return Err(BlockDiscoveryError::PreviousBlockNotFound {
                    previous_block_hash: parent_block_hash,
                });
            };
            (
                parent_block.ema_snapshot.clone(),
                parent_block.epoch_snapshot.clone(),
            )
        };

        //====================================
        // Publish ledger TX validation
        //------------------------------------
        // Get all the Publish ledger transactions for the new block, error if not found.
        // The ingress-proof cap and decoder must read the Publish entry by ledger id;
        // peer-controlled header order does not identify a ledger.
        let publish_ledger = new_block_header
            .data_ledger(DataLedger::Publish)
            .ok_or_else(|| {
                BlockDiscoveryError::InvalidDataLedgersLength(
                    2,
                    new_block_header.data_ledgers.len(),
                )
            })?;
        if new_block_header.data_ledger(DataLedger::Submit).is_none() {
            return Err(BlockDiscoveryError::InvalidDataLedgersLength(
                2,
                new_block_header.data_ledgers.len(),
            ));
        }

        // Get references to transactions for anchor validation
        let publish_txs = transactions.get_ledger_txs(DataLedger::Publish);
        let commitment_txs = transactions.get_ledger_system_txs(SystemLedger::Commitment);
        let publish_tx_ids_to_check = publish_ledger.tx_ids.0.clone();

        if publish_txs.len() != publish_tx_ids_to_check.len() {
            let missing_txs = publish_tx_ids_to_check
                .into_iter()
                .filter(|id| !publish_txs.iter().any(|tx| tx.id == *id))
                .collect();
            return Err(BlockDiscoveryError::MissingTransactions(missing_txs));
        }

        let max_ingress_proofs_per_tx = config
            .consensus
            .hardforks
            .max_ingress_proofs_per_tx_at(new_block_header.timestamp_secs());
        let max_ingress_proofs_per_block = config
            .consensus
            .hardforks
            .max_ingress_proofs_per_block_at(new_block_header.timestamp_secs());
        let proof_count = publish_ledger
            .proofs
            .as_ref()
            .map_or(0, irys_types::IngressProofsList::total_proof_count);
        if proof_count > usize::from(max_ingress_proofs_per_block) {
            return Err(BlockDiscoveryError::BlockValidationError(
                PreValidationError::TooManyIngressProofs {
                    max: max_ingress_proofs_per_block,
                    got: proof_count,
                },
            ));
        }
        #[cfg(feature = "test-utils")]
        DISCOVERY_POST_INGRESS_CAP_BLOCKS
            .lock()
            .unwrap()
            .insert(block_hash);
        let decoded_ingress_proofs = decode_discovered_publish_groups(
            publish_ledger,
            publish_txs,
            config.consensus.chain_id,
            max_ingress_proofs_per_tx,
            &config.data_tree_geometry(),
        )?;

        let binding = new_block_header.get_data_ledger_tx_ids().map_err(|e| {
            BlockDiscoveryError::BlockValidationError(
                PreValidationError::DataLedgerExtractionFailed(e.to_string()),
            )
        })?;

        info!(
            "Pre-validating block {:?} {}\ncommitments:\n{:#?}\ntransactions:\n{:?}",
            new_block_header.block_hash,
            new_block_header.height,
            new_block_header.commitment_tx_ids(),
            binding
        );

        //====================================
        // Anchor validation
        //------------------------------------

        // Walk the this blocks ancestors up to the anchor depth checking to see if any of the transactions
        // have already been included in a recent parent.
        let block_height = new_block_header.height;

        // The claimed height must be exactly one above the resolved parent.
        // Anchor-window floors (and the index-walk range below) are derived from
        // this height; an inflated height whose parent is the real tip would drive
        // the index walk into unmigrated heights. Reject before that walk.
        // `prevalidate_block` re-checks height (`height_is_valid`) as the
        // authoritative gate, but it runs after the walk — this earlier check is
        // deliberate and must not be removed as "redundant".
        let expected_height = previous_block_header.height + 1;
        if block_height != expected_height {
            return Err(BlockDiscoveryError::InvalidBlockHeight {
                expected: expected_height,
                got: block_height,
            });
        }

        // Per-item anchor windows: an item's anchor must resolve to a canonical
        // block no older than its floor. Data txs get the shortest window;
        // commitments a longer one (custody workflows need time to broadcast a
        // signed commitment, and it may exceed `block_tree_depth`); ingress proofs
        // their own (often longer) window.
        let min_tx_anchor_height =
            block_height.saturating_sub(mempool_config.tx_anchor_expiry_depth.into());
        let min_commitment_anchor_height =
            block_height.saturating_sub(mempool_config.commitment_anchor_expiry_depth.into());
        let min_ingress_proof_anchor_height =
            block_height.saturating_sub(mempool_config.ingress_proof_anchor_expiry_depth.into());

        // The eager anchor map (`valid_anchor_block_heights`, built below) only
        // needs to cover the reorg window branch-correctly (by-hash walk + NC-0042
        // index handoff). Below the reorg floor the chain is finalized, so an older
        // anchor is resolved on demand in `anchor_valid_for` via an MBH-verified
        // lookup — we never pre-walk the whole (possibly ~commitment window). Anchors
        // reach the map down to `reorg_floor`; `map_floor` is the height below which
        // the map ends and the fallback takes over (it equals `reorg_floor` in
        // production, where `tx_anchor_expiry_depth <= block_tree_depth`).
        let reorg_floor = block_height.saturating_sub(config.consensus.block_tree_depth);
        let map_floor = reorg_floor.min(min_tx_anchor_height);

        let incoming_data_tx_ids = binding.get(&DataLedger::Submit);

        // TODO: we can remove cloning (here and in the loop)
        // by extracting out just the metadata we need (height, hash, data ledger tx ids)
        let mut parent_block = previous_block_header.clone();

        // Map of valid anchor block hash -> height, computed from the block tree &
        // database. Each item type range-checks the resolved height against its
        // own minimum-anchor floor (data txs: tx window; ingress: ingress window;
        // commitment: commitment window). The by-hash walk populates the tx
        // window; the block-index pass below extends it down to `reorg_floor`.
        // Anchors older than the floor are finalized and resolved on demand.
        // Walk this block's ancestry over the tx-anchor window, populating the
        // branch-correct anchor map. This walk always runs: the map is needed by
        // commitment and ingress anchors too, not just submit txs. Along the way,
        // if the block carries submit txs, reject any already included in an
        // ancestor (submit-ledger duplicate detection within the tx window).
        // Sized for the reorg window plus a small margin (the walk covers the
        // tx-anchor window, the index pass extends down to `reorg_floor`), to
        // avoid rehash churn as anchors are inserted.
        let mut valid_anchor_block_heights: HashMap<H256, u64> =
            HashMap::with_capacity(config.consensus.block_tree_depth as usize + 8);
        let bt_finished_height = {
            // explicit drop(block_tree) isn't good enough for the compiler
            let block_tree = block_tree_guard.read();
            while parent_block.height >= min_tx_anchor_height {
                if let Some(incoming_data_tx_ids) = incoming_data_tx_ids {
                    let parent_data_tx_ids =
                        parent_block.get_data_ledger_tx_ids().map_err(|e| {
                            BlockDiscoveryError::InternalError(
                                BlockDiscoveryInternalError::BlockIndexInconsistency(e.to_string()),
                            )
                        })?;
                    if let Some(parent_txids) = parent_data_tx_ids.get(&DataLedger::Submit) {
                        for txid in incoming_data_tx_ids {
                            if parent_txids.contains(txid) {
                                return Err(BlockDiscoveryError::DuplicateTransaction(*txid));
                            }
                        }
                    }
                }
                valid_anchor_block_heights.insert(parent_block.block_hash, parent_block.height);

                if parent_block.height == 0 {
                    break;
                }

                // Move to the next parent (block tree, falling back to the database).
                parent_block = match block_tree.get_block(&parent_block.previous_block_hash) {
                    Some(header) => header.clone(),
                    None => match db.view_eyre(|tx| {
                        block_header_by_hash(tx, &parent_block.previous_block_hash, false)
                    }) {
                        Ok(Some(header)) => header,
                        Ok(None) => {
                            return Err(BlockDiscoveryError::PreviousBlockNotFound {
                                previous_block_hash: parent_block.previous_block_hash,
                            });
                        }
                        Err(e) => {
                            return Err(BlockDiscoveryError::InternalError(
                                BlockDiscoveryInternalError::DatabaseError(e),
                            ));
                        }
                    },
                };
            }
            parent_block.height
        };

        // get any remaining valid anchor block hashes from the block index
        // we do not need the full block headers, so we use the block index
        {
            // NC-0042: the deepest by-hash ancestor we reached above
            // (`parent_block`, at `bt_finished_height`) is on THIS block's chain.
            // Insert its hash BY-HASH — it sits ABOVE the index handoff below, so it
            // must NOT be taken from the (reorg-mutable) block index, which is only
            // branch-invariant below the reorg floor. Everything strictly deeper is
            // read from the index, anchored to this by-hash boundary by the handoff
            // check at `last_bt_safe_parent_height`: a matching hash there makes the
            // whole linear index suffix branch-correct (or the assertion fires). This
            // covers the reorg window `[reorg_floor, bt_finished_height]`
            // branch-correctly; anchors older than the floor are resolved on demand
            // (finalized) rather than pre-walked here.
            if bt_finished_height >= reorg_floor {
                valid_anchor_block_heights.insert(parent_block.block_hash, bt_finished_height);
            }

            // how many blocks do we need the block index to get to `reorg_floor`?
            let remaining = bt_finished_height.saturating_sub(reorg_floor);
            debug!(
                target = "preval-anchor",
                "reorg_floor {reorg_floor} (ingress {min_ingress_proof_anchor_height} commitment {min_commitment_anchor_height}) block_height {} block_hash {} block tree finished height {bt_finished_height} remaining blocks to fetch as anchors {remaining}",
                &new_block_header.height,
                &new_block_header.block_hash
            );

            // get from the block index
            let block_index = self.block_index_guard.read();
            // this is the last block header we got from the above loop
            // we use this to ensure that
            let last_bt_safe_parent_height = parent_block.height.checked_sub(1);
            // EXCLUSIVE of `bt_finished_height`: that boundary is supplied by-hash
            // above (the index entry there is above the handoff and unverified). The
            // top of this range is `last_bt_safe_parent_height`, where the handoff
            // check ties the index to the by-hash chain. The lower bound is the
            // reorg floor — the eager map only needs branch-correct coverage of the
            // reorg window; anchors below the floor are finalized and resolved on
            // demand in `anchor_valid_for`.
            for height in reorg_floor..bt_finished_height {
                // these block index assertions should always hold (we enforce that the block tree must at least go to the boundary for migration in Config::validate); treat a violation as internal inconsistency rather than aborting
                let block_index_item = match block_index.get_item(height) {
                    Some(item) => item,
                    None => {
                        return Err(BlockDiscoveryError::InternalError(
                            BlockDiscoveryInternalError::BlockIndexInconsistency(format!(
                                "Unable to get entry for height {height} from block index (reorg_floor {reorg_floor}, validating block height {}, hash {}, block tree finished height {bt_finished_height}, remaining {remaining})",
                                new_block_header.height, new_block_header.block_hash
                            )),
                        ));
                    }
                };

                if last_bt_safe_parent_height.is_some_and(|s| s == height)
                    && block_index_item.block_hash != parent_block.previous_block_hash
                {
                    // this indicates some sort of block index corruption
                    return Err(BlockDiscoveryError::InternalError(
                        BlockDiscoveryInternalError::BlockIndexInconsistency(format!(
                            "block height: {} hash: {} doesn't match block_index height: {} hash: {}",
                            &parent_block.height - 1,
                            parent_block.previous_block_hash,
                            height,
                            block_index_item.block_hash
                        )),
                    ));
                }
                valid_anchor_block_heights.insert(block_index_item.block_hash, height);
            }
        }
        trace!(
            "Valid anchor blocks for {}: {:?}",
            &new_block_header.block_hash, &valid_anchor_block_heights
        );

        // validate anchors for data txs (Submit/OneYear/ThirtyDay), commitments, and ingress proofs
        // (in this context, it means that anchors must be part of the fork/chain that the currently validating block is on)
        // all txs (commitment, data) use the same anchor
        // ingress proofs have a different, oftentimes longer, anchor

        // The eager map covers the reorg window branch-correctly down to
        // `map_floor`. An anchor found there is valid iff it is no older than the
        // item's window floor. An anchor NOT in the map is only valid if it
        // resolves (MBH-verified) to a height strictly below `map_floor` that is
        // still within the item's window. That MBH lookup is branch-correct without
        // a by-hash walk: `validate_reorg_within_cache_window` forbids any
        // node-retained validatable fork from diverging more than `block_tree_depth`
        // below the tip, so at any height below `reorg_floor` the block-under-
        // validation's ancestor is necessarily the node-canonical block there —
        // hence `MBH[h] == anchor` implies the anchor is on THIS block's ancestry.
        // (`map_floor` may itself sit slightly above the node's own finality floor
        // during sync; the cache-window bound, not `map_floor`'s position, is what
        // makes the below-`map_floor` region unforkable.) A not-in-map anchor
        // at/above `map_floor` is a sibling-branch block and is rejected. This
        // resolves deep (finalized) anchors on demand instead of pre-walking the
        // whole (possibly ~commitment_anchor_expiry_depth) window every block.
        // One read txn shared across every on-demand anchor resolution below.
        // Not-in-map is the EXPECTED case for commitment anchors (their window
        // can exceed `block_tree_depth`), so a fresh txn per miss would open a new
        // MDBX read transaction on the hot path for the common case.
        let ro_tx = db
            .tx()
            .map_err(|e| BlockDiscoveryInternalError::DatabaseError(e.into()))?;
        let anchor_valid_for =
            |anchor: &H256, min_height: u64| -> Result<bool, BlockDiscoveryInternalError> {
                if let Some(h) = valid_anchor_block_heights.get(anchor) {
                    return Ok(*h >= min_height);
                }
                let resolved = irys_database::canonical_block_height_by_hash(&ro_tx, anchor)
                    .map_err(BlockDiscoveryInternalError::DatabaseError)?;
                Ok(resolved.is_some_and(|h| h >= min_height && h < map_floor))
            };

        // check anchors for data txs (bounded by the tx anchor window).
        // `get_previous_tx_inclusions` only looks back `prior_inclusion_walk_depth`
        // blocks, and term txs have no fallback below it, so an unchecked anchor
        // would let a tx be included again below that bound.
        // The match is exhaustive so a new ledger must decide here whether its
        // anchor is checked; `DataLedger::iter()` is checked at compile time to
        // yield every ledger, in ledger-id order.
        for ledger in DataLedger::iter() {
            match ledger {
                // Promotions: the anchor was checked on Submit inclusion; the
                // ingress proof anchors are checked below.
                DataLedger::Publish => continue,
                DataLedger::Submit | DataLedger::OneYear | DataLedger::ThirtyDay => {}
            }
            for tx in transactions.get_ledger_txs(ledger) {
                if !anchor_valid_for(&tx.anchor, min_tx_anchor_height)? {
                    return Err(BlockDiscoveryError::InvalidAnchor {
                        item_type: AnchorItemType::DataTransaction { tx_id: tx.id },
                        anchor: tx.anchor,
                    });
                }
            }
        }

        // for commitments, only validate if we're not an epoch block
        // epoch blocks rollup all the commitment txs from the epoch - which means they can have anchors from anywhere in the epoch. we assume if they're in the snapshot their anchor has been validated previously.
        if !is_epoch_block {
            // Anchor validity (in-memory): commitments accept anchors over the
            // (longer) commitment window.
            for tx in commitment_txs.iter() {
                if !anchor_valid_for(&tx.anchor(), min_commitment_anchor_height)? {
                    return Err(BlockDiscoveryError::InvalidAnchor {
                        item_type: AnchorItemType::SystemTransaction { tx_id: tx.id() },
                        anchor: tx.anchor(),
                    });
                }
            }
            // Durable commitment replay protection — see
            // `commitment_dedup::find_replayed_commitment` for why the snapshot
            // check alone is insufficient and how the two ranges meet at the floor.
            if let Some(tx_id) = crate::commitment_dedup::find_replayed_commitment(
                &block_tree_guard,
                &db,
                new_block_header,
                commitment_txs,
                config.consensus.block_tree_depth,
            )
            .map_err(BlockDiscoveryInternalError::DatabaseError)?
            {
                return Err(BlockDiscoveryError::DuplicateTransaction(tx_id));
            }
        }

        // and for ingress proofs
        let geometry = config.data_tree_geometry();
        for group in &decoded_ingress_proofs {
            let promotion_target_id = publish_txs[group.tx_index].id;
            // Validate the anchors (bounded by the ingress-proof window)
            for proof in group.proofs.iter() {
                if !anchor_valid_for(&proof.anchor, min_ingress_proof_anchor_height)? {
                    let proof_id = proof.id(&geometry);
                    info!(
                        "valid anchor blocks: {:?},  bt_finished_height {} min_ingress_proof_anchor_height {} anchor {}, ID {}",
                        &valid_anchor_block_heights,
                        &bt_finished_height,
                        &min_ingress_proof_anchor_height,
                        &proof.anchor,
                        &proof_id
                    );
                    return Err(BlockDiscoveryError::InvalidAnchor {
                        item_type: AnchorItemType::IngressProof {
                            promotion_target_id,
                            id: proof_id,
                        },
                        anchor: proof.anchor,
                    });
                }
            }
        }

        let validation_result = prevalidate_block(
            &block,
            &previous_block_header,
            parent_epoch_snapshot.clone(),
            config,
            Arc::clone(&self.pool),
            reward_curve,
            &parent_ema_snapshot,
        )
        .in_current_span()
        .await;

        match validation_result {
            Ok(validated_ingress_signers) => {
                let _ = self.validation_service_sender.send_traced(
                    ValidationServiceMessage::StoreValidatedIngressSigners(
                        validated_ingress_signers,
                    ),
                );
                // Check if we've reached the end of an epoch and should finalize commitments

                let (epoch_snapshot, mut parent_commitment_snapshot) = {
                    let read = block_tree_guard.read();
                    let Some(parent_block) = read.blocks.get(&parent_block_hash) else {
                        warn!(
                            block.hash = %new_block_header.block_hash,
                            block.height = new_block_header.height,
                            parent.hash = %parent_block_hash,
                            // The block may already be gone if an invalid ancestor was removed recursively.
                            "Parent block disappeared from the block tree after prevalidation completed"
                        );
                        return Err(BlockDiscoveryError::PreviousBlockNotFound {
                            previous_block_hash: parent_block_hash,
                        });
                    };
                    let epoch_snapshot = parent_block.epoch_snapshot.clone();
                    let parent_commitment_snapshot =
                        parent_block.commitment_snapshot.as_ref().clone();
                    (epoch_snapshot, parent_commitment_snapshot)
                };

                if is_epoch_block {
                    let expected_commitment_tx = parent_commitment_snapshot.get_epoch_commitments();

                    // Validate epoch block has expected commitments in correct order
                    // Compare using Deref - versioned types deref to inner types
                    let commitments_match = expected_commitment_tx.iter().eq(commitment_txs.iter());
                    if !commitments_match {
                        debug!(
                            "Epoch block commitment tx for block height: {block_height} hash: {}\nexpected: {:#?}\nactual: {:#?}",
                            new_block_header.block_hash,
                            expected_commitment_tx
                                .iter()
                                .map(CommitmentTransaction::id)
                                .collect::<Vec<_>>(),
                            commitment_txs
                                .iter()
                                .map(CommitmentTransaction::id)
                                .collect::<Vec<_>>()
                        );
                        return Err(BlockDiscoveryError::InvalidEpochBlock(
                            "Epoch block commitments don't match expected".to_string(),
                        ));
                    }
                } else {
                    // Validate and add each commitment transaction for non-epoch blocks
                    for commitment_tx in commitment_txs.iter() {
                        let status = parent_commitment_snapshot
                            .get_commitment_status(commitment_tx, &epoch_snapshot);

                        // Ensure commitment is unknown (new) and from staked address
                        match status {
                            CommitmentSnapshotStatus::Accepted => {
                                return Err(BlockDiscoveryError::InvalidCommitmentTransaction(
                                    format!(
                                        "{:?} Commitment tx {:?} included in prior block",
                                        commitment_tx.commitment_type(),
                                        commitment_tx.id()
                                    ),
                                ));
                            }
                            CommitmentSnapshotStatus::Unstaked => {
                                return Err(BlockDiscoveryError::InvalidCommitmentTransaction(
                                    format!(
                                        "Commitment tx {} from unstaked address {:?}",
                                        commitment_tx.id(),
                                        commitment_tx.signer()
                                    ),
                                ));
                            }
                            CommitmentSnapshotStatus::InvalidPledgeCount => {
                                return Err(BlockDiscoveryError::InvalidCommitmentTransaction(
                                    "Invalid pledge count in commitment transaction".to_string(),
                                ));
                            }
                            CommitmentSnapshotStatus::Unowned => {
                                return Err(BlockDiscoveryError::InvalidCommitmentTransaction(
                                    "Unpledge target capacity partition not owned by signer"
                                        .to_string(),
                                ));
                            }
                            CommitmentSnapshotStatus::UnpledgePending => {
                                return Err(BlockDiscoveryError::InvalidCommitmentTransaction(
                                    "Duplicate unpledge for the same capacity partition in snapshot".to_string(),
                                ));
                            }
                            CommitmentSnapshotStatus::UnstakePending => {
                                return Err(BlockDiscoveryError::InvalidCommitmentTransaction(
                                    "Unstake already pending for signer".to_string(),
                                ));
                            }
                            CommitmentSnapshotStatus::HasActivePledges => {
                                return Err(BlockDiscoveryError::InvalidCommitmentTransaction(
                                    "Unstake not allowed while pledges are active".to_string(),
                                ));
                            }
                            CommitmentSnapshotStatus::AlreadyStaked => {
                                return Err(BlockDiscoveryError::InvalidCommitmentTransaction(
                                    format!(
                                        "Stake tx {} from signer {} that already has an active or pending stake",
                                        commitment_tx.id(),
                                        commitment_tx.signer()
                                    ),
                                ));
                            }
                            CommitmentSnapshotStatus::Unknown => {} // Success case
                        }

                        // Add commitment and validate it's accepted
                        let add_status = parent_commitment_snapshot
                            .add_commitment(commitment_tx, &epoch_snapshot);
                        if add_status != CommitmentSnapshotStatus::Accepted {
                            return Err(BlockDiscoveryError::InvalidCommitmentTransaction(
                                "Commitment tx is invalid".to_string(),
                            ));
                        }
                    }
                }

                // WARNING: All block pre-validation needs to be completed before
                // sending this message.
                info!("Block is valid, sending to block tree");

                let (oneshot_tx, oneshot_rx) = tokio::sync::oneshot::channel();
                let header_for_broadcast = Arc::clone(new_block_header);
                block_tree_sender
                    .send_traced(BlockTreeServiceMessage::BlockPreValidated {
                        block,
                        skip_vdf_validation: skip_vdf,
                        response: oneshot_tx,
                    })
                    .map_err(|channel_error| {
                        BlockDiscoveryInternalError::BlockTreeRequestFailed(format!(
                            "Failed to send BlockPreValidated message: {}",
                            channel_error
                        ))
                    })?;

                oneshot_rx
                    .await
                    .map_err(|e| {
                        BlockDiscoveryInternalError::BlockTreeRequestFailed(format!(
                            "Failed to receive response for BlockPreValidated: {}",
                            e
                        ))
                    })?
                    .map_err(BlockDiscoveryError::BlockValidationError)?;

                // Send the block to the gossip bus
                tracing::trace!("sending block to bus: block height {:?}", &block_height);
                if let Err(error) =
                    gossip_sender.send_traced(GossipBroadcastMessageV2::from(header_for_broadcast))
                {
                    tracing::error!(
                        "Failed to send gossip message for block {} (height {}): {}",
                        block_hash,
                        block_height,
                        error
                    );
                }

                Ok(())
            }
            Err(err) => {
                tracing::error!(
                    "Block validation error for block {} (height {}): {:?}",
                    block_hash,
                    block_height,
                    err
                );
                Err(BlockDiscoveryError::BlockValidationError(err))
            }
        }
    }
}

#[cfg(feature = "test-utils")]
static DISCOVERY_POST_INGRESS_CAP_BLOCKS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::BTreeSet<BlockHash>>,
> = std::sync::LazyLock::new(Default::default);

#[cfg(feature = "test-utils")]
pub fn discovery_post_ingress_cap_work_seen(block_hash: BlockHash) -> bool {
    DISCOVERY_POST_INGRESS_CAP_BLOCKS
        .lock()
        .unwrap()
        .contains(&block_hash)
}

/// Query database for commitment transactions by IDs
async fn query_commitment_txs_from_db(
    commitment_tx_ids: &[IrysTransactionId],
    db: &DatabaseProvider,
) -> eyre::Result<HashMap<IrysTransactionId, CommitmentTransaction>> {
    let db_ref = db.clone();
    let tx_ids = commitment_tx_ids.to_vec();

    tokio::task::spawn_blocking(move || {
        let db_tx = db_ref.tx()?;
        let mut results = HashMap::new();
        for tx_id in &tx_ids {
            if let Some(header) = commitment_tx_by_txid(&db_tx, tx_id)? {
                results.insert(*tx_id, header);
            }
        }
        Ok::<HashMap<IrysTransactionId, CommitmentTransaction>, eyre::Report>(results)
    })
    .await
    .map_err(|e| eyre::eyre!("Database task join error: {}", e))?
}

/// Merge commitment transactions from mempool and database, returning ordered vec
fn merge_commitment_tx_results(
    commitment_tx_ids: &[IrysTransactionId],
    mempool_map: HashMap<IrysTransactionId, CommitmentTransaction>,
    db_map: HashMap<IrysTransactionId, CommitmentTransaction>,
) -> eyre::Result<Vec<CommitmentTransaction>> {
    let mut headers = Vec::with_capacity(commitment_tx_ids.len());
    let mut missing = Vec::new();

    // Combine results, preferring mempool over database
    for tx_id in commitment_tx_ids {
        if let Some(header) = mempool_map.get(tx_id) {
            headers.push(header.clone());
        } else if let Some(header) = db_map.get(tx_id) {
            headers.push(header.clone());
        } else {
            missing.push(tx_id);
        }
    }

    if missing.is_empty() {
        Ok(headers)
    } else {
        Err(eyre::eyre!("Missing transactions: {:?}", missing))
    }
}

/// Get all commitment transactions from the mempool and database using direct read guard access.
pub async fn get_commitment_tx_in_parallel(
    commitment_tx_ids: &[IrysTransactionId],
    mempool_guard: &MempoolReadGuard,
    db: &DatabaseProvider,
) -> eyre::Result<Vec<CommitmentTransaction>> {
    let mempool_future = {
        let guard = mempool_guard.clone();
        let tx_ids = commitment_tx_ids.to_vec();
        async move {
            // Propagate `MempoolError::LockContention` as an eyre error so
            // peer-attribution paths upstream can distinguish "tx absent" from
            // "local mempool contended" and avoid penalising the peer.
            let mempool_map = guard
                .get_commitment_txs(&tx_ids)
                .await
                .map_err(|e| eyre::eyre!("mempool commitment lookup failed: {e}"))?;
            Ok::<HashMap<IrysTransactionId, CommitmentTransaction>, eyre::Report>(mempool_map)
        }
    };

    let (mempool_result, db_result) = tokio::join!(
        mempool_future,
        query_commitment_txs_from_db(commitment_tx_ids, db)
    );

    merge_commitment_tx_results(commitment_tx_ids, mempool_result?, db_result?)
}

/// Result of a parallel tx lookup across mempool and DB.
#[derive(Debug)]
pub struct TxLookupResult {
    /// Tx headers found in the mempool or DB, in the same order as the input ids
    /// (missing ids are absent, not represented as gaps).
    pub found: Vec<DataTransactionHeader>,
    /// Ids that were absent from both the mempool and the DB.
    pub missing: Vec<IrysTransactionId>,
}

/// Get all data transactions from the mempool and database using direct read guard access.
pub async fn get_data_tx_in_parallel(
    data_tx_ids: Vec<IrysTransactionId>,
    mempool_guard: &MempoolReadGuard,
    db: &DatabaseProvider,
) -> eyre::Result<Vec<DataTransactionHeader>> {
    let guard = mempool_guard.clone();

    let get_data_txs = move |tx_ids: Vec<IrysTransactionId>| -> BoxFuture<
        'static,
        eyre::Result<Vec<Option<DataTransactionHeader>>>,
    > {
        let guard = guard.clone();
        Box::pin(async move {
            // Propagate `MempoolError::LockContention` so the caller can
            // distinguish "tx absent" from "local mempool contended" — a
            // contended lookup must not surface as InvalidData and penalise
            // the peer for our own contention.
            let mempool_map = guard
                .get_data_txs(&tx_ids)
                .await
                .map_err(|e| eyre::eyre!("mempool data lookup failed: {e}"))?;
            let results: Vec<Option<DataTransactionHeader>> = tx_ids
                .iter()
                .map(|id| mempool_map.get(id).cloned())
                .collect();
            Ok(results)
        })
    };

    let TxLookupResult { found, missing } =
        get_data_tx_in_parallel_inner(data_tx_ids, get_data_txs, db).await?;
    if !missing.is_empty() {
        return Err(eyre::eyre!("Missing transactions: {:?}", missing));
    }
    Ok(found)
}

pub async fn build_block_body_for_processed_block_header(
    block_header: &IrysBlockHeader,
    mempool_read_guard: &MempoolReadGuard,
    db: &DatabaseProvider,
) -> eyre::Result<BlockBody> {
    let data_transaction_ids = block_header
        .data_ledgers
        .iter()
        .flat_map(|data_ledger| &data_ledger.tx_ids.0)
        .copied()
        .collect::<Vec<_>>();
    let commitment_transaction_ids = block_header
        .system_ledgers
        .iter()
        .flat_map(|commitment_ledger| &commitment_ledger.tx_ids.0)
        .copied()
        .collect::<Vec<_>>();

    let (data_txs, commitment_txs) = tokio::join!(
        get_data_tx_in_parallel(data_transaction_ids, mempool_read_guard, db),
        get_commitment_tx_in_parallel(&commitment_transaction_ids, mempool_read_guard, db)
    );
    let data_txs = data_txs?;
    let commitment_txs = commitment_txs?;

    let block_body = BlockBody {
        block_hash: block_header.block_hash,
        data_transactions: data_txs,
        commitment_transactions: commitment_txs,
    };

    Ok(block_body)
}

/// Get all data transactions from the mempool and database
/// with a custom get_data_txs function (this is used by the mempool)
///
/// Returns a [`TxLookupResult`] containing:
/// - `found`: tx headers located in either the mempool or the DB
/// - `missing`: ids absent from both sources
///
/// Callers own the policy for missing txids (e.g. warn-and-skip or hard error).
#[tracing::instrument(level = "trace", skip_all, fields(tx.count = data_tx_ids.len()))]
pub async fn get_data_tx_in_parallel_inner<F>(
    data_tx_ids: Vec<IrysTransactionId>,
    get_data_txs: F,
    db: &DatabaseProvider,
) -> eyre::Result<TxLookupResult>
where
    F: Fn(
        Vec<IrysTransactionId>,
    ) -> BoxFuture<'static, eyre::Result<Vec<Option<DataTransactionHeader>>>>,
{
    let tx_ids_clone = data_tx_ids.clone();

    // Set up a function to query the mempool for data transactions
    let mempool_future = {
        let tx_ids = tx_ids_clone.clone();
        async move {
            let results = get_data_txs(tx_ids.clone())
                .await
                .map_err(|e| eyre::eyre!("Mempool response error: {}", e))?;

            let x: HashMap<IrysTransactionId, DataTransactionHeader> = tx_ids
                .into_iter()
                .zip(results.into_iter())
                .fold(HashMap::new(), |mut map, (id, opt)| {
                    if let Some(header) = opt {
                        map.insert(id, header);
                    }
                    map
                });

            Ok::<HashMap<IrysTransactionId, DataTransactionHeader>, eyre::Report>(x)
        }
    };

    // Set up a function to query the database for data transactions
    let db_future = {
        let tx_ids = data_tx_ids.clone();
        let db_ref = db.clone();
        async move {
            tokio::task::spawn_blocking(move || {
                let db_tx = db_ref.tx()?;
                let mut results = HashMap::new();
                for tx_id in &tx_ids {
                    if let Some(header) = tx_header_by_txid(&db_tx, tx_id)? {
                        results.insert(*tx_id, header);
                    }
                }
                Ok::<HashMap<IrysTransactionId, DataTransactionHeader>, eyre::Report>(results)
            })
            .await
            .map_err(|e| eyre::eyre!("Database task join error: {}", e))?
        }
    };

    // Query mempool and database in parallel
    let (mempool_results, db_results) = tokio::join!(mempool_future, db_future);

    let mempool_map = mempool_results?;
    let db_map = db_results?;

    debug!(
        mempool_count = mempool_map.len(),
        db_count = db_map.len(),
        "Query results retrieved"
    );
    trace!(
        mempool_keys = ?mempool_map.keys().collect::<Vec<_>>(),
        db_keys = ?db_map.keys().collect::<Vec<_>>(),
        "Detailed query results"
    );

    // Combine results, preferring mempool
    // this is because unmigrated promoted txs get their promoted_height updated in the mempool ONLY
    // so we need to prefer it.
    let mut headers = Vec::with_capacity(data_tx_ids.len());
    let mut missing = Vec::new();

    for tx_id in data_tx_ids {
        if let Some(header) = mempool_map.get(&tx_id) {
            headers.push(header.clone());
        } else if let Some(header) = db_map.get(&tx_id) {
            headers.push(header.clone());
        } else {
            missing.push(tx_id);
        }
    }

    Ok(TxLookupResult {
        found: headers,
        missing,
    })
}

#[cfg(test)]
mod data_tx_lookup_tests {
    use super::*;
    use crate::ingress_proof_coverage::CoverageRuleError;
    use irys_database::DatabaseProviderTestExt as _;
    use irys_database::insert_tx_header;
    use irys_testing_utils::TempDirBuilder;
    use irys_types::ingress::{IngressProof, IngressProofV2};
    use irys_types::{
        ConsensusConfig, DataRoot, DataTransactionLedger, H256, H256List, IngressProofsList,
    };

    fn discovery_test_tx(id: u8, root: u8) -> DataTransactionHeader {
        let mut tx = DataTransactionHeader::default();
        tx.id = H256::repeat_byte(id);
        tx.data_root = DataRoot(H256::repeat_byte(root));
        tx.data_size = 10;
        tx
    }

    fn discovery_test_proof(tx_id: H256, root: u8) -> IngressProof {
        IngressProof::V2(IngressProofV2 {
            tx_id,
            data_root: DataRoot(H256::repeat_byte(root)),
            data_size: 10,
            chunk_start: 0,
            chunk_end: 1,
            ..Default::default()
        })
    }

    #[test]
    fn hostile_groups_fail_in_discovery_before_signature_recovery() {
        let consensus = ConsensusConfig::testing();
        let max_proofs_per_tx = consensus.hardforks.frontier.max_ingress_proofs_per_tx;
        let over_limit = usize::from(max_proofs_per_tx) + 1;
        let txs = vec![discovery_test_tx(1, 11), discovery_test_tx(2, 12)];
        let ledger = |proofs: Vec<Vec<IngressProof>>| DataTransactionLedger {
            tx_ids: H256List(txs.iter().map(|tx| tx.id).collect()),
            proofs: Some(IngressProofsList::from_full_proofs(&proofs)),
            required_proof_count: Some(1),
            ..Default::default()
        };
        let proof_a = discovery_test_proof(txs[0].id, 11);
        let proof_b = discovery_test_proof(txs[1].id, 12);
        let geometry = irys_types::data_tree::Geometry::TESTING;

        assert!(matches!(
            decode_discovered_publish_groups(
                &ledger(vec![vec![proof_a.clone()]]),
                &txs,
                consensus.chain_id,
                max_proofs_per_tx,
                &geometry,
            ),
            Err(BlockDiscoveryError::BlockValidationError(
                PreValidationError::IngressProofCoverageRule {
                    rule: CoverageRuleError::MissingGroup { tx_id },
                    ..
                }
            )) if tx_id == txs[1].id
        ));
        assert!(matches!(
            decode_discovered_publish_groups(
                &ledger(vec![vec![proof_a.clone(); over_limit], vec![proof_b.clone()]]),
                &txs,
                consensus.chain_id,
                max_proofs_per_tx,
                &geometry
            ),
            Err(BlockDiscoveryError::BlockValidationError(
                PreValidationError::IngressProofCoverageRule {
                    rule: CoverageRuleError::GroupTooLarge { actual, limit, .. },
                    ..
                }
            )) if actual == over_limit && limit == usize::from(max_proofs_per_tx)
        ));
        assert!(matches!(
            decode_discovered_publish_groups(
                &ledger(vec![vec![proof_a.clone()], vec![proof_b], vec![proof_a]]),
                &txs,
                consensus.chain_id,
                max_proofs_per_tx,
                &geometry,
            ),
            Err(BlockDiscoveryError::BlockValidationError(
                PreValidationError::IngressProofCoverageRule {
                    rule: CoverageRuleError::ProofsAfterLastGroup { count: 1 },
                    ..
                }
            ))
        ));
        assert!(matches!(
            decode_discovered_publish_groups(
                &ledger(vec![Vec::new(), vec![discovery_test_proof(txs[1].id, 12)]]),
                &txs,
                consensus.chain_id,
                max_proofs_per_tx,
                &geometry,
            ),
            Err(BlockDiscoveryError::BlockValidationError(
                PreValidationError::IngressProofCoverageRule {
                    rule: CoverageRuleError::MissingGroup { tx_id },
                    ..
                }
            )) if tx_id == txs[0].id
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn swapped_ledgers_over_cap_is_rejected_before_post_cap_work() -> eyre::Result<()> {
        use crate::mempool_service::{AtomicMempoolState, create_state};
        use irys_domain::{BlockIndex, BlockTree, BlockTreeReadGuard};
        use irys_reward_curve::HalvingCurve;
        use irys_testing_utils::IrysBlockHeaderTestExt as _;
        use irys_types::{NodeConfig, U256};
        use irys_vdf::state::VdfState;
        use std::sync::{RwLock, atomic::AtomicBool};

        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let mut genesis = IrysBlockHeader::new_mock_header();
        genesis.height = 0;
        genesis.previous_block_hash = H256::zero();
        genesis.cumulative_diff = U256::from(0);
        genesis.test_sign();

        let mut header = IrysBlockHeader::new_mock_header();
        header.height = 2;
        header.previous_block_hash = genesis.block_hash;
        let max_proofs = config
            .consensus
            .hardforks
            .max_ingress_proofs_per_block_at(header.timestamp_secs());
        let proof_count = usize::from(max_proofs) + 1;
        header.data_ledgers = vec![
            DataTransactionLedger {
                ledger_id: DataLedger::Submit as u32,
                ..Default::default()
            },
            DataTransactionLedger {
                ledger_id: DataLedger::Publish as u32,
                proofs: Some(IngressProofsList(vec![vec![
                    IngressProof::default()
                        .to_block_proof();
                    proof_count
                ]])),
                ..Default::default()
            },
        ];
        header.test_sign();
        let body = BlockBody {
            block_hash: header.block_hash,
            data_transactions: vec![],
            commitment_transactions: vec![],
        };
        let block = Arc::new(SealedBlock::new(
            header,
            body,
            irys_types::ConsensusConfig::testing().chain_id,
        )?);
        let block_hash = block.header().block_hash;

        let tmp_dir = TempDirBuilder::new()
            .prefix("discovery_swapped_ledgers")
            .build();
        let db = DatabaseProvider::for_testing(tmp_dir.path(), &tmp_dir.path().join("cache"))?;
        let block_index_guard = BlockIndexReadGuard::new(BlockIndex::new_for_testing(db.clone()));
        let block_tree_guard = BlockTreeReadGuard::new(Arc::new(RwLock::new(BlockTree::new(
            &genesis,
            config.consensus.clone(),
        ))));
        let mempool_guard =
            MempoolReadGuard::new(AtomicMempoolState::new(create_state(&config.mempool, &[])));
        let (service_senders, _receivers) = crate::services::ServiceSenders::new();
        let validator = BlockDiscoveryServiceInner {
            block_index_guard,
            block_tree_guard,
            mempool_guard,
            pool: Arc::new(rayon::ThreadPoolBuilder::new().num_threads(1).build()?),
            reward_curve: Arc::new(HalvingCurve {
                inflation_cap: config.consensus.block_reward_config.inflation_cap,
                half_life_secs: config.consensus.block_reward_config.half_life_secs as u128,
            }),
            db,
            vdf_steps_guard: VdfStateReadonly::new(Arc::new(RwLock::new(VdfState::new(
                10,
                0,
                Arc::new(AtomicBool::new(false)),
            )))),
            block_tree_sender: service_senders.block_tree.clone(),
            gossip_broadcast_sender: service_senders.gossip_broadcast.clone(),
            validation_service_sender: service_senders.validation_service.clone(),
            config,
        };

        let verdict = validator.block_discovered(block, true).await;
        assert!(matches!(
            verdict,
            Err(BlockDiscoveryError::BlockValidationError(
                PreValidationError::TooManyIngressProofs { max, got }
            )) if max == max_proofs && got == proof_count
        ));
        assert!(
            !discovery_post_ingress_cap_work_seen(block_hash),
            "group decoding or ancestry work started for an over-cap block"
        );
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn db_lookup_finds_stored_txs_and_reports_missing() -> eyre::Result<()> {
        let tmp_dir = TempDirBuilder::new().prefix("data_tx_lookup").build();
        let db = DatabaseProvider::for_testing(tmp_dir.path(), &tmp_dir.path().join("cache"))?;
        let mut stored = DataTransactionHeader::new(&ConsensusConfig::testing());
        stored.id = H256::repeat_byte(1);
        db.update_eyre(|tx| insert_tx_header(tx, &stored))?;
        let absent = H256::repeat_byte(2);

        let result = get_data_tx_in_parallel_inner(
            vec![stored.id, absent],
            |ids| Box::pin(async move { Ok(vec![None; ids.len()]) }),
            &db,
        )
        .await?;

        assert_eq!(
            result
                .found
                .iter()
                .map(|header| header.id)
                .collect::<Vec<_>>(),
            vec![stored.id]
        );
        assert_eq!(result.missing, vec![absent]);
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn promotion_discovery_ignores_node_local_cached_data() -> eyre::Result<()> {
        use crate::mempool_service::{AtomicMempoolState, create_state};
        use irys_database::{
            db::DatabaseProviderCacheExt as _, db_cache::CachedDataRoot, tables::CachedDataRoots,
        };
        use irys_domain::{BlockIndex, BlockTree, BlockTreeReadGuard};
        use irys_reward_curve::HalvingCurve;
        use irys_testing_utils::IrysBlockHeaderTestExt as _;
        use irys_types::{
            BoundedFee, DataTransactionLedger, H256List, IngressProofsList, NodeConfig, U256,
            UnixTimestamp, ingress::generate_ingress_proof, irys::IrysSigner,
        };
        use irys_vdf::state::VdfState;
        use std::sync::{RwLock, atomic::AtomicBool};

        let mut node_config = NodeConfig::testing();
        // Synthetic legacy tree: it has no partition-resize activation state.
        node_config.consensus.get_mut().hardforks.fission = None;
        let config = Config::new_with_random_peer_id(node_config);

        let mut genesis = IrysBlockHeader::new_mock_header();
        genesis.height = 0;
        genesis.previous_block_hash = H256::zero();
        genesis.cumulative_diff = U256::from(0);
        genesis.test_sign();

        // Build a height-correct promotion block with a signed Publish transaction
        // and a valid ingress proof.
        let signer = IrysSigner::random_signer(&config.consensus);
        let data = vec![7_u8; 256];
        let unsigned_tx = signer.create_publish_transaction(
            data.clone(),
            genesis.block_hash,
            BoundedFee::new(U256::from(1000)),
            BoundedFee::new(U256::from(1000)),
        )?;
        let publish_tx = signer.sign_transaction(unsigned_tx)?.header;
        let geometry = config.data_tree_geometry();
        let data_commitment = publish_tx.data_commitment(&geometry);

        let chunk_size = usize::try_from(config.consensus.chunk_size)?;
        let proof = generate_ingress_proof(
            &signer,
            publish_tx.id,
            publish_tx.data_root,
            publish_tx.data_size,
            0,
            geometry.chunk_count(publish_tx.data_size)?,
            data.chunks(chunk_size).map(Ok::<_, eyre::Report>),
            config.consensus.chain_id,
            genesis.block_hash,
        )?;

        let mut header = IrysBlockHeader::new_mock_header();
        header.height = 1;
        header.previous_block_hash = genesis.block_hash;
        header.data_ledgers = vec![
            DataTransactionLedger {
                ledger_id: DataLedger::Publish as u32,
                total_chunks: 1,
                tx_root: H256::zero(),
                tx_ids: H256List(vec![publish_tx.id]),
                proofs: Some(IngressProofsList(vec![vec![proof.to_block_proof()]])),
                expires: None,
                required_proof_count: Some(1),
            },
            DataTransactionLedger {
                ledger_id: DataLedger::Submit as u32,
                total_chunks: 0,
                tx_root: H256::zero(),
                tx_ids: H256List(vec![]),
                proofs: None,
                expires: None,
                required_proof_count: None,
            },
        ];
        header.test_sign();

        let body = BlockBody {
            block_hash: header.block_hash,
            data_transactions: vec![publish_tx.clone()],
            commitment_transactions: vec![],
        };
        let block = Arc::new(SealedBlock::new(
            header,
            body,
            irys_types::ConsensusConfig::testing().chain_id,
        )?);

        let tmp_with_cdr = TempDirBuilder::new().prefix("disc_with_cdr").build();
        let tmp_without_cdr = TempDirBuilder::new().prefix("disc_no_cdr").build();

        let build_validator = |tmp_path: &std::path::Path,
                               with_local_cached_data: bool|
         -> eyre::Result<BlockDiscoveryServiceInner> {
            let db = DatabaseProvider::for_testing(tmp_path, &tmp_path.join("cache"))?;

            if with_local_cached_data {
                let cached_data_root = CachedDataRoot {
                    data_size: publish_tx.data_size,
                    data_root: publish_tx.data_root,
                    txid_set: vec![publish_tx.id],
                    block_set: vec![genesis.block_hash],
                    expiry_height: Some(100),
                    cached_at: UnixTimestamp::from_secs(0),
                };
                db.update_cache_eyre(|tx| {
                    tx.put::<CachedDataRoots>(data_commitment, cached_data_root)?;
                    Ok(())
                })?;
            }

            let block_index = BlockIndex::new_for_testing(db.clone());
            let block_index_guard = BlockIndexReadGuard::new(block_index);
            let mut tree = BlockTree::new(&genesis, config.consensus.clone());
            let mut epoch_snapshot = (*tree.canonical_epoch_snapshot()).clone();
            epoch_snapshot.config = config.clone();
            tree.blocks
                .get_mut(&genesis.block_hash)
                .expect("genesis metadata")
                .epoch_snapshot = Arc::new(epoch_snapshot);
            let block_tree_guard = BlockTreeReadGuard::new(Arc::new(RwLock::new(tree)));
            let mempool_state = AtomicMempoolState::new(create_state(&config.mempool, &[]));
            let mempool_guard = MempoolReadGuard::new(mempool_state);
            let (service_senders, _receivers) = crate::services::ServiceSenders::new();
            let vdf_steps_guard = VdfStateReadonly::new(Arc::new(RwLock::new(VdfState::new(
                10,
                0,
                Arc::new(AtomicBool::new(false)),
            ))));
            let reward_curve = Arc::new(HalvingCurve {
                inflation_cap: config.consensus.block_reward_config.inflation_cap,
                half_life_secs: config.consensus.block_reward_config.half_life_secs as u128,
            });
            let pool = Arc::new(rayon::ThreadPoolBuilder::new().num_threads(1).build()?);

            Ok(BlockDiscoveryServiceInner {
                block_index_guard,
                block_tree_guard,
                mempool_guard,
                config: config.clone(),
                pool,
                reward_curve,
                db,
                vdf_steps_guard,
                block_tree_sender: service_senders.block_tree.clone(),
                gossip_broadcast_sender: service_senders.gossip_broadcast.clone(),
                validation_service_sender: service_senders.validation_service.clone(),
            })
        };

        let validator_with_cdr = build_validator(tmp_with_cdr.path(), true)?;
        let validator_without_cdr = build_validator(tmp_without_cdr.path(), false)?;

        let verdict_with_cdr = validator_with_cdr
            .block_discovered(Arc::clone(&block), true)
            .await;
        let verdict_without_cdr = validator_without_cdr
            .block_discovered(Arc::clone(&block), true)
            .await;

        assert!(
            matches!(
                verdict_with_cdr,
                Err(BlockDiscoveryError::BlockValidationError(
                    PreValidationError::PreviousCumulativeDifficultyMismatch {
                        expected,
                        got
                    }
                )) if expected == U256::from(0) && got == U256::from(4000)
            ),
            "validator with local CachedDataRoot must not reject on local cache state; got {verdict_with_cdr:?}"
        );
        assert!(
            matches!(
                verdict_without_cdr,
                Err(BlockDiscoveryError::BlockValidationError(
                    PreValidationError::PreviousCumulativeDifficultyMismatch {
                        expected,
                        got
                    }
                )) if expected == U256::from(0) && got == U256::from(4000)
            ),
            "validator without CachedDataRoot must reach the same verdict; got {verdict_without_cdr:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn block_discovery_handle_serializes_survives_caller_drop_and_drains_on_shutdown() {
        let handle = BlockDiscoveryHandle::new_uninitialized();

        // 1. Start work item 1, wait until it enters the critical section, then drop the caller.
        let (entered1_tx, entered1_rx) = oneshot::channel();
        let (release1_tx, release1_rx) = oneshot::channel();
        let (finished1_tx, finished1_rx) = oneshot::channel();
        let handle1 = handle.clone();
        let mut caller1 = Box::pin(handle1.run_serialized(move || async move {
            let _ = entered1_tx.send(());
            let _ = release1_rx.await;
            let _ = finished1_tx.send(());
            Ok(())
        }));

        // Poll caller1 until work item 1 holds the gate and has spawned its detached task.
        tokio::select! {
            _ = &mut caller1 => panic!("caller1 should wait for release1"),
            _ = entered1_rx => {}
        }
        // Drop caller1 before work item 1 finishes (simulating caller cancellation).
        drop(caller1);

        // 2. While item 1 is still in flight, item 2 must queue behind the serialization gate.
        let started2 = Arc::new(AtomicBool::new(false));
        let started2_clone = Arc::clone(&started2);
        let handle2 = handle.clone();
        let caller2 = tokio::spawn(async move {
            handle2
                .run_serialized(move || async move {
                    started2_clone.store(true, Ordering::Release);
                    Ok(())
                })
                .await
        });
        tokio::task::yield_now().await;
        assert!(
            !started2.load(Ordering::Acquire),
            "second caller must not run concurrently while first discovery task is in flight"
        );

        // Release item 1: it must still run to completion even though caller1 was dropped,
        // and only then allow caller2 to execute.
        let _ = release1_tx.send(());
        finished1_rx
            .await
            .expect("accepted discovery task must complete even after caller is dropped");
        caller2
            .await
            .expect("caller2 join")
            .expect("caller2 should succeed after item 1 completes");
        assert!(started2.load(Ordering::Acquire));

        // 3. Shutdown drains in-flight work and rejects new callers with ShuttingDown.
        let (entered3_tx, entered3_rx) = oneshot::channel();
        let (release3_tx, release3_rx) = oneshot::channel();
        let handle3 = handle.clone();
        let caller3 = tokio::spawn(async move {
            handle3
                .run_serialized(move || async move {
                    let _ = entered3_tx.send(());
                    let _ = release3_rx.await;
                    Ok(())
                })
                .await
        });
        entered3_rx.await.expect("item 3 entered");

        let handle_shutdown = handle.clone();
        let shutdown_task = tokio::spawn(async move { handle_shutdown.shutdown().await });
        tokio::task::yield_now().await;
        assert!(
            !shutdown_task.is_finished(),
            "shutdown must wait for in-flight discovery work to drain"
        );

        use irys_testing_utils::IrysBlockHeaderTestExt as _;

        // New calls during/after shutdown are rejected immediately.
        let mut header = IrysBlockHeader::new_mock_header();
        header.test_sign();
        let block = Arc::new(
            SealedBlock::new(
                header.clone(),
                BlockBody {
                    block_hash: header.block_hash,
                    data_transactions: vec![],
                    commitment_transactions: vec![],
                },
                irys_types::ConsensusConfig::testing().chain_id,
            )
            .expect("sealed block"),
        );
        let rejected = handle.handle_block(block, true).await;
        assert!(matches!(
            rejected,
            Err(BlockDiscoveryError::InternalError(
                BlockDiscoveryInternalError::ShuttingDown
            ))
        ));

        let _ = release3_tx.send(());
        caller3
            .await
            .expect("caller3 join")
            .expect("in-flight item 3 completes cleanly");
        shutdown_task.await.expect("shutdown completes after drain");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn v1_header_missing_submit_is_rejected_without_entering_block_tree() -> eyre::Result<()>
    {
        use crate::mempool_service::{AtomicMempoolState, create_state};
        use irys_domain::{BlockIndex, BlockTree, BlockTreeReadGuard};
        use irys_reward_curve::HalvingCurve;
        use irys_testing_utils::IrysBlockHeaderTestExt as _;
        use irys_types::{DataTransactionLedger, NodeConfig, U256};
        use irys_vdf::state::VdfState;
        use std::sync::{RwLock, atomic::AtomicBool};

        let mut node_config = NodeConfig::testing();
        node_config.consensus.get_mut().hardforks.fission = None;
        let config = Config::new_with_random_peer_id(node_config);

        let mut genesis = IrysBlockHeader::new_mock_header();
        genesis.height = 0;
        genesis.previous_block_hash = H256::zero();
        genesis.cumulative_diff = U256::from(0);
        genesis.test_sign();

        let mut header = IrysBlockHeader::new_mock_header();
        header.height = 1;
        header.previous_block_hash = genesis.block_hash;
        header.data_ledgers = vec![DataTransactionLedger {
            ledger_id: u32::from(DataLedger::Publish),
            ..Default::default()
        }];
        header.test_sign();
        assert!(matches!(header, IrysBlockHeader::V1(_)));
        let block_hash = header.block_hash;
        let body = BlockBody {
            block_hash,
            data_transactions: vec![],
            commitment_transactions: vec![],
        };
        let block = Arc::new(SealedBlock::new(header, body, config.consensus.chain_id)?);

        let tmp_dir = TempDirBuilder::new()
            .prefix("discovery_missing_submit")
            .build();
        let db = DatabaseProvider::for_testing(tmp_dir.path(), &tmp_dir.path().join("cache"))?;
        let block_index_guard = BlockIndexReadGuard::new(BlockIndex::new_for_testing(db.clone()));
        let block_tree_guard = BlockTreeReadGuard::new(Arc::new(RwLock::new(BlockTree::new(
            &genesis,
            config.consensus.clone(),
        ))));
        let mempool_guard =
            MempoolReadGuard::new(AtomicMempoolState::new(create_state(&config.mempool, &[])));
        let (service_senders, mut receivers) = crate::services::ServiceSenders::new();
        let validator = BlockDiscoveryServiceInner {
            block_index_guard,
            block_tree_guard: block_tree_guard.clone(),
            mempool_guard,
            pool: Arc::new(rayon::ThreadPoolBuilder::new().num_threads(1).build()?),
            reward_curve: Arc::new(HalvingCurve {
                inflation_cap: config.consensus.block_reward_config.inflation_cap,
                half_life_secs: config.consensus.block_reward_config.half_life_secs as u128,
            }),
            db,
            vdf_steps_guard: VdfStateReadonly::new(Arc::new(RwLock::new(VdfState::new(
                10,
                0,
                Arc::new(AtomicBool::new(false)),
            )))),
            block_tree_sender: service_senders.block_tree.clone(),
            gossip_broadcast_sender: service_senders.gossip_broadcast.clone(),
            validation_service_sender: service_senders.validation_service.clone(),
            config,
        };

        let verdict = validator.block_discovered(block, true).await;
        assert!(
            matches!(
                verdict,
                Err(BlockDiscoveryError::InvalidDataLedgersLength(2, 1))
            ),
            "expected InvalidDataLedgersLength(2, 1), got {verdict:?}"
        );
        assert!(block_tree_guard.read().get_block(&block_hash).is_none());
        assert!(
            receivers.block_tree.try_recv().is_err(),
            "Submit-less V1 header must not be sent to block tree"
        );
        Ok(())
    }
}
