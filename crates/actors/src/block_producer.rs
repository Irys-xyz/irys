use crate::{
    block_discovery::{BlockDiscoveryError, BlockDiscoveryFacade as _, BlockDiscoveryFacadeImpl},
    block_reward::{BlockRewardSplit, full_block_reward, split_block_reward},
    block_validation::{
        PreValidationError, block_header_fields_are_canonical, poa_fields_are_canonical,
        poa_partition_is_owned_by_miner,
    },
    chunk_ingress_service::ChunkIngressState,
    mempool_guard::MempoolReadGuard,
    mempool_service::MempoolTxs,
    metrics,
    mining_bus::{BroadcastDifficultyUpdate, MiningBus},
    services::ServiceSenders,
    shadow_tx_generator::{PublishLedgerWithTxs, ShadowTxGenError, ShadowTxGenerator},
};
use alloy_consensus::{
    EthereumTxEnvelope, SignableTransaction as _, TxEip4844, transaction::SignerRecoverable as _,
};
use alloy_eips::BlockHashOrNumber;
use alloy_network::TxSignerSync as _;
use alloy_rpc_types_engine::{
    ExecutionData, ExecutionPayload, ExecutionPayloadSidecar, PayloadAttributes, PayloadStatusEnum,
};
use alloy_signer_local::LocalSigner;
use eyre::{OptionExt as _, eyre};
use irys_database::DatabaseProvider;
use irys_domain::{
    BlockIndex, BlockTreeReadGuard, CommitmentSnapshot, EmaSnapshot, EpochSnapshot,
    ExponentialMarketAvgCalculation, HardforkConfigExt as _,
};
use irys_price_oracle::IrysPriceOracle;
use irys_reth::{
    IrysEthereumNode, IrysPayloadAttributes, IrysPayloadBuilderAttributes, IrysPayloadTypes,
    reth_node_ethereum::EthEngineTypes,
};
use irys_reth_node_bridge::IrysRethNodeAdapter;
use irys_reth_node_bridge::node::NodeProvider;
use irys_reward_curve::HalvingCurve;
use irys_types::SystemLedger;
use irys_types::{
    AdjustmentStats, Base64, BlockBody, CommitmentTransaction, Config, DataLedger,
    DataTransactionHeader, DataTransactionLedger, H256, H256List, IrysAddress, IrysBlockHeader,
    IrysTokenPrice, PoaData, SealedBlock as IrysSealedBlock, SendTraced as _, Signature,
    SystemTransactionLedger, TokioServiceHandle, Traced, U256, UnixTimestamp, UnixTimestampMs,
    VDFLimiterInfo, block_production::SolutionContext, checked_ledger_total_chunks,
    compute_solution_hash, storage_pricing::Amount, u256_from_le_bytes as hash_to_number,
};
use irys_vdf::state::VdfStateReadonly;
use ledger_expiry::LedgerExpiryBalanceDelta;
use nodit::interval::ii;
use reth::{
    api::{ConsensusEngineHandle, NodeTypes, PayloadKind},
    core::primitives::SealedBlock,
    payload::{EthBuiltPayload, PayloadBuilderHandle},
    revm::primitives::B256,
    tasks::shutdown::Shutdown,
};
use reth_payload_primitives::{PayloadBuilderAttributes as _, PayloadBuilderError};
use reth_transaction_pool::EthPooledTransaction;
use std::{sync::Arc, time::Duration};
use tokio::sync::{mpsc, oneshot};
use tracing::{Instrument as _, debug, error, error_span, info, warn};

/// Error type for block production. The variant decides what the producer
/// does with the solution; there is no blanket conversion from `eyre::Report`,
/// so each fallible step states which class its failure belongs to.
#[derive(Debug, thiserror::Error)]
pub enum BlockProductionError {
    /// Retryable errors that should trigger a rebuild attempt with a new parent
    #[error("retryable error during block production")]
    Retryable {
        #[source]
        source: eyre::Error,
    },
    /// This attempt failed. The service logs it, drops the solution and keeps
    /// serving the next one. Nothing is published before the attempt succeeds,
    /// so dropping it is always safe.
    #[error("block production attempt dropped ({reason})")]
    Recoverable {
        /// Low-cardinality label for logs and the dropped-blocks metric.
        reason: &'static str,
        #[source]
        source: eyre::Error,
    },
    /// Local state is proven inconsistent, so continuing would be unsafe.
    /// Stops the producer service, which stops the node.
    #[error("irrecoverable error during block production")]
    Irrecoverable {
        #[source]
        source: eyre::Error,
    },
}

impl BlockProductionError {
    /// `map_err` adapter that classifies an error as [`Self::Recoverable`].
    pub fn recoverable<E: Into<eyre::Report>>(reason: &'static str) -> impl FnOnce(E) -> Self {
        move |source| Self::Recoverable {
            reason,
            source: source.into(),
        }
    }

    /// `map_err` adapter for a local failure that every attempt hits again,
    /// classified as [`Self::Irrecoverable`].
    pub fn irrecoverable<E: Into<eyre::Report>>(source: E) -> Self {
        Self::Irrecoverable {
            source: source.into(),
        }
    }

    /// Label for logs and metrics.
    pub fn reason(&self) -> &'static str {
        match self {
            Self::Retryable { .. } => "retryable",
            Self::Recoverable { reason, .. } => reason,
            Self::Irrecoverable { .. } => "irrecoverable",
        }
    }

    pub fn source_report(&self) -> &eyre::Report {
        match self {
            Self::Retryable { source }
            | Self::Recoverable { source, .. }
            | Self::Irrecoverable { source } => source,
        }
    }
}

/// Cold header reads finish in a few milliseconds. This bound only stops a
/// stuck read from holding block production after the overlap window.
const TX_PATH_DERIVE_WAIT: Duration = Duration::from_secs(2);

/// The payload builder drops a shadow tx that fails to execute, and validators
/// reject a block without it. The cause is deterministic, so a retry cannot
/// help: drop this attempt instead of publishing a block no node accepts.
fn ensure_payload_starts_with_shadow_txs(
    built_tx_hashes: &[B256],
    expected_shadow_tx_hashes: &[B256],
) -> Result<(), BlockProductionError> {
    if built_tx_hashes.starts_with(expected_shadow_tx_hashes) {
        return Ok(());
    }
    Err(BlockProductionError::Recoverable {
        reason: "payload_missing_shadow_tx",
        source: eyre!(
            "built payload does not start with the {} expected shadow txs",
            expected_shadow_tx_hashes.len()
        ),
    })
}

/// The header version the parent epoch's Fission state selects.
///
/// Activation block E stays version 1. Its children use version 2.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProducedHeaderVersion {
    V1,
    V2,
}

fn produced_header_version(
    fission: irys_types::hardfork_config::Activation<irys_types::partition_resize::Fission>,
) -> ProducedHeaderVersion {
    match fission {
        irys_types::hardfork_config::Activation::Active(_) => ProducedHeaderVersion::V2,
        irys_types::hardfork_config::Activation::Inactive => ProducedHeaderVersion::V1,
    }
}

/// Build PoA fields from a solution. `Ok(None)` means the tx path is not safe
/// to publish.
///
/// A version 2 capacity solution from a data partition still carries that
/// partition's `ledger_id`. Validation does not read the id when both paths
/// are absent, so the producer clears it. Version 1 keeps the id.
fn assemble_poa(
    solution: &SolutionContext,
    ledger_id: Option<u32>,
    header_version: ProducedHeaderVersion,
) -> eyre::Result<Option<(PoaData, H256)>> {
    // `wait` can return timeout in the same instant the worker stores the
    // path. One non-blocking read keeps that path.
    let resolved = match solution.tx_path.resolve(TX_PATH_DERIVE_WAIT) {
        Err(irys_types::block_production::TxPathError::TimedOut) => solution
            .tx_path
            .try_get()
            .unwrap_or(Err(irys_types::block_production::TxPathError::TimedOut)),
        other => other,
    };
    let tx_path = match resolved {
        Ok(path) => path,
        Err(error) => {
            warn!(
                solution.hash = %solution.solution_hash,
                error = %error,
                "dropping solution: tx path derive failed"
            );
            metrics::record_tx_path_derive_failed(error.metric_reason());
            return Ok(None);
        }
    };
    let poa_chunk = Base64(solution.chunk.clone());
    let poa_chunk_hash = H256(irys_types::hash_sha256(&poa_chunk.0));
    let capacity = tx_path.is_none() && solution.data_path.is_none();
    let v2_capacity = match header_version {
        ProducedHeaderVersion::V1 => false,
        ProducedHeaderVersion::V2 => capacity,
    };
    let ledger_id = if v2_capacity { None } else { ledger_id };
    // The header hashes still come from the local chunk. A version 2 capacity
    // header does not carry those bytes.
    let chunk = if v2_capacity { None } else { Some(poa_chunk) };
    let poa = PoaData {
        tx_path: tx_path.map(Base64),
        data_path: solution.data_path.clone().map(Base64),
        chunk,
        ledger_id,
        partition_chunk_offset: solution.chunk_offset,
        partition_hash: solution.partition_hash,
    };
    Ok(Some((poa, poa_chunk_hash)))
}

/// Classifies PayloadBuilderError into retryable or recoverable categories
fn classify_payload_error(err: PayloadBuilderError) -> BlockProductionError {
    match err {
        // Retryable errors - parent block/header not yet available
        e @ (PayloadBuilderError::MissingParentHeader(_)
        | PayloadBuilderError::MissingParentBlock(_)) => {
            BlockProductionError::Retryable { source: e.into() }
        }

        // The payload is only ours until it is published: drop it.
        e => BlockProductionError::recoverable("payload_builder")(e),
    }
}

/// Our own payload must come back `Valid` from the engine. Any other status
/// (Syncing/Accepted while the EL catches up or reorgs, Invalid) drops this
/// attempt: the payload is not published, so nothing is left to undo.
fn check_new_payload_status(status: &PayloadStatusEnum) -> Result<(), BlockProductionError> {
    if *status == PayloadStatusEnum::Valid {
        return Ok(());
    }
    Err(BlockProductionError::Recoverable {
        reason: "payload_not_valid",
        source: eyre!("engine returned {status:?} for our own payload"),
    })
}

/// Shadow-tx generation errors on the producer side. Snapshot invariant
/// violations prove the local snapshots disagree with canonical state (the
/// validator treats the same errors as node faults), so they stay fatal. The
/// rest are fee-calculation faults in this one block: drop it.
fn classify_shadow_tx_error(err: ShadowTxGenError) -> BlockProductionError {
    match err {
        e @ (ShadowTxGenError::SnapshotInvariant(_)
        | ShadowTxGenError::SnapshotTreasuryUnderflow(_)) => {
            BlockProductionError::Irrecoverable { source: e.into() }
        }
        e @ (ShadowTxGenError::TreasuryArithmetic(_) | ShadowTxGenError::Structural(_)) => {
            BlockProductionError::recoverable("shadow_tx_generation")(e)
        }
    }
}

/// Why our own block failed block discovery. It decides what the producer
/// does with the attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OwnBlockRejectionCause {
    /// Proven local fault: stop the node.
    LocalFault,
    /// A tx the producer selected, which a peer can supply: drop the attempt.
    SelectedTx,
    /// Local state that can change between attempts (stored chunk data,
    /// partition assignments, the VDF state, the clock, the block tree): drop
    /// the attempt.
    ChangingLocalState,
}

/// Block-discovery errors for our own block. A node fault stops the node, as
/// it does for a peer's block, and so does a failed check that our own block
/// passes by construction (see [`own_block_rejection_cause`]). A discovery
/// `InternalError` (local DB or channel failure) is always a node fault. Any
/// other error rejects only this block: drop it.
fn classify_own_block_discovery_error(
    err: BlockDiscoveryError,
    block_header: &IrysBlockHeader,
) -> BlockProductionError {
    // SAFETY: no `_` wildcard. A new variant must be classified here.
    let cause = match &err {
        BlockDiscoveryError::BlockValidationError(pre_err) => own_block_rejection_cause(pre_err),
        BlockDiscoveryError::InternalError(_) => OwnBlockRejectionCause::LocalFault,
        // The producer sets these from the parent and builds the header and
        // the body from the same tx lists.
        BlockDiscoveryError::MissingTransactions(_)
        | BlockDiscoveryError::InvalidEpochBlock(_)
        | BlockDiscoveryError::InvalidDataLedgersLength(_, _)
        | BlockDiscoveryError::InvalidBlockHeight { .. }
        | BlockDiscoveryError::InvalidSignature(_)
        | BlockDiscoveryError::TransactionIdMismatch { .. } => OwnBlockRejectionCause::LocalFault,
        // The mempool view can lag the chain, and a peer supplies the tx.
        BlockDiscoveryError::DuplicateTransaction(_)
        | BlockDiscoveryError::InvalidCommitmentTransaction(_)
        | BlockDiscoveryError::InvalidAnchor { .. } => OwnBlockRejectionCause::SelectedTx,
        // The block tree can prune the parent.
        BlockDiscoveryError::PreviousBlockNotFound { .. } => {
            OwnBlockRejectionCause::ChangingLocalState
        }
    };
    let source = eyre!(
        "Newly produced block {} ({}) failed block discovery: {:?}",
        &block_header.block_hash,
        &block_header.height,
        err
    );
    let reason = match cause {
        OwnBlockRejectionCause::LocalFault => {
            return BlockProductionError::Irrecoverable { source };
        }
        OwnBlockRejectionCause::SelectedTx => "own_block_rejected_by_tx",
        OwnBlockRejectionCause::ChangingLocalState => "own_block_rejected",
    };
    BlockProductionError::Recoverable { reason, source }
}

/// Why a pre-validation failure of our own block happened.
/// `PreValidationError::classify` decides node faults as it does for a peer's
/// block. A mismatch on a field the producer derives from the same inputs
/// that pre-validation reads is also a local fault: every attempt fails again.
fn own_block_rejection_cause(err: &PreValidationError) -> OwnBlockRejectionCause {
    // SAFETY: no `_` wildcard. A new variant must be classified here.
    match err {
        // Derived from the parent header, the parent snapshots, config, the
        // solution or our own key, and checked against the same inputs. The
        // tx checks compare the header with the body, which the producer
        // builds from the same tx lists.
        PreValidationError::BlockHeaderVersionMismatch { .. }
        | PreValidationError::BlockSignatureInvalid
        | PreValidationError::CumulativeDifficultyMismatch { .. }
        | PreValidationError::DataLedgersNotEmptyWhilePendingResize { .. }
        | PreValidationError::DifficultyMismatch { .. }
        | PreValidationError::EmaMismatch
        | PreValidationError::HeightInvalid { .. }
        | PreValidationError::InvalidDataLedgersLength { .. }
        | PreValidationError::InvalidLedgerId { .. }
        | PreValidationError::InvalidTransactionSignature(_)
        | PreValidationError::LastDiffTimestampMismatch { .. }
        | PreValidationError::LastEpochHashMismatch { .. }
        | PreValidationError::MissingTransactions(_)
        | PreValidationError::NonPublishLedgerHasIngressProofFields { .. }
        | PreValidationError::OraclePriceInvalid
        | PreValidationError::PoAChunkMissing
        | PreValidationError::PoALedgerIdMissing
        | PreValidationError::PoAPathsNotCanonical
        | PreValidationError::PoACapacityLedgerId
        | PreValidationError::PoACapacityChunkPresent
        | PreValidationError::SystemLedgerEmpty { .. }
        | PreValidationError::PoALedgerMismatch { .. }
        | PreValidationError::PoAPartitionNotOwned { .. }
        | PreValidationError::PreviousCumulativeDifficultyMismatch { .. }
        | PreValidationError::PreviousSolutionHashMismatch { .. }
        | PreValidationError::RewardAddressMismatch { .. }
        | PreValidationError::RewardMismatch { .. }
        | PreValidationError::SolutionHashBelowDifficulty { .. }
        | PreValidationError::TermLedgerExpiryMismatch { .. }
        | PreValidationError::TimestampOlderThanParent { .. }
        | PreValidationError::TotalChunksMismatch { .. }
        | PreValidationError::LedgerChunkTotalOverflow { .. }
        | PreValidationError::TransactionIdMismatch { .. }
        | PreValidationError::TxRootMismatch { .. }
        | PreValidationError::VDFPreviousOutputMismatch { .. } => {
            OwnBlockRejectionCause::LocalFault
        }

        // A selected tx's content, fees, ingress proofs or history. The
        // mempool view can lag the chain, and a peer supplies the tx.
        PreValidationError::AssignedProofCountMismatch { .. }
        | PreValidationError::CascadeNotConfigured { .. }
        | PreValidationError::CommitmentChainIdMismatch { .. }
        | PreValidationError::CommitmentVersionInvalid { .. }
        | PreValidationError::DataSizeExceedsMax { .. }
        | PreValidationError::DataTxChainIdMismatch { .. }
        | PreValidationError::IngressProofCountMismatch { .. }
        | PreValidationError::IngressProofCoverageRule { .. }
        | PreValidationError::IngressProofMismatch { .. }
        | PreValidationError::IngressProofSignatureInvalid(_)
        | PreValidationError::IngressProofsMissing
        | PreValidationError::InsufficientPermFee { .. }
        | PreValidationError::InsufficientTermFee { .. }
        | PreValidationError::InvalidIngressProof { .. }
        | PreValidationError::InvalidLedgerIdForTx { .. }
        | PreValidationError::InvalidPermFeeStructure { .. }
        | PreValidationError::InvalidPromotionPath { .. }
        | PreValidationError::InvalidTermFeeStructure { .. }
        | PreValidationError::PrefixSizeExceedsDataSize { .. }
        | PreValidationError::PublishLedgerProofCountMismatch { .. }
        | PreValidationError::PublishLedgerProofGroupCountMismatch { .. }
        | PreValidationError::PublishTxAlreadyIncluded { .. }
        | PreValidationError::PublishTxMissingPriorSubmit { .. }
        | PreValidationError::PublishTxProofLengthMismatch
        | PreValidationError::SubmitTxAlreadyIncluded { .. }
        | PreValidationError::SubmitTxHasPromotedHeight { .. }
        | PreValidationError::TermLedgerTxHasPermFee { .. }
        | PreValidationError::TooManyCommitmentTxs { .. }
        | PreValidationError::TooManyDataTxs { .. }
        | PreValidationError::TooManyPublishTxs { .. }
        | PreValidationError::TooManyIngressProofs { .. }
        | PreValidationError::TxFoundInMultipleBlocks { .. }
        | PreValidationError::TxInMultipleLedgers { .. }
        | PreValidationError::UnstakedIngressProofSigner { .. }
        | PreValidationError::ZeroSizeDataTx { .. } => OwnBlockRejectionCause::SelectedTx,

        // Local state that can change between attempts: stored chunk data
        // and partition assignments (an epoch change or a reorg), the VDF
        // state, the clock, or header checks with no matching recomputation
        // in the producer.
        PreValidationError::DataLedgerExtractionFailed(_)
        | PreValidationError::InvalidEpochSnapshot { .. }
        | PreValidationError::LedgerIdInvalid { .. }
        | PreValidationError::MerkleProofInvalid(_)
        | PreValidationError::PartitionAssignmentMissing { .. }
        | PreValidationError::PartitionAssignmentSlotIndexMissing { .. }
        | PreValidationError::PartitionAssignmentSlotIndexTooLarge { .. }
        | PreValidationError::PoACapacityChunkMismatch { .. }
        | PreValidationError::PoAChunkHashMismatch { .. }
        | PreValidationError::PoAChunkOffsetOutOfBlockBounds
        | PreValidationError::PoAChunkOffsetOutOfDataChunksBounds
        | PreValidationError::PoAChunkOffsetOutOfTxBounds
        | PreValidationError::PoAChunkPaddingNotZero { .. }
        | PreValidationError::PoAChunkTooLong { .. }
        | PreValidationError::PoAChunkTooShort { .. }
        | PreValidationError::PoADataPartitionExpired { .. }
        | PreValidationError::PoALedgerInactive { .. }
        | PreValidationError::PoAOffCanonicalAncestor { .. }
        | PreValidationError::SolutionHashLinkInvalid { .. }
        | PreValidationError::TimestampTooFarInFuture { .. }
        | PreValidationError::UnexpectedCommitmentTransactions
        | PreValidationError::VDFCheckpointsInvalid(_) => {
            OwnBlockRejectionCause::ChangingLocalState
        }

        // Node faults and prune races: decided as for a peer's block.
        PreValidationError::AddBlockFailed { .. }
        | PreValidationError::BlockBoundsLookupError(_)
        | PreValidationError::BlockEmaSnapshotNotFound { .. }
        | PreValidationError::CachePoisoned { .. }
        | PreValidationError::DatabaseError { .. }
        | PreValidationError::EmaSnapshotError(_)
        | PreValidationError::FeeCalculationFailed(_)
        | PreValidationError::InternalTaskJoin(_)
        | PreValidationError::ParentEpochSnapshotNotFound { .. }
        | PreValidationError::ParentNotInCache { .. }
        | PreValidationError::PreviousTxInclusionsFailed(_)
        | PreValidationError::RewardCurveError(_)
        | PreValidationError::SystemTimeError(_)
        | PreValidationError::UpdateCacheForScheduledValidationError(_)
        | PreValidationError::ValidationServiceUnreachable => {
            if err.is_node_fault() {
                OwnBlockRejectionCause::LocalFault
            } else {
                OwnBlockRejectionCause::ChangingLocalState
            }
        }
    }
}

mod block_validation_tracker;
pub mod ledger_expiry;
pub use block_validation_tracker::BlockValidationTracker;
use irys_types::v2::GossipBroadcastMessageV2;

/// Result of checking parent validity and solution compatibility
#[derive(Debug)]
pub enum ParentCheckResult {
    /// Parent is still the best canonical block - keep current block
    ParentStillBest,
    /// Parent changed but solution is valid - must rebuild on new parent
    MustRebuild { new_parent: H256 },
    /// Solution is completely invalid and must be discarded
    SolutionInvalid {
        new_parent: H256,
        reason: InvalidReason,
    },
}

/// Reason why a solution is completely invalid
#[derive(Debug)]
pub enum InvalidReason {
    /// Solution VDF step is at or before the new parent's VDF step
    VdfTooOld {
        parent_vdf_step: u64,
        solution_vdf_step: u64,
    },
    /// Solution hash no longer clears the new parent's difficulty (e.g. the tip
    /// advanced onto a difficulty-adjustment block that raised `diff`).
    BelowDifficulty {
        parent_diff: U256,
        solution_diff: U256,
    },
}

/// Commands that can be sent to the block producer service
#[derive(Debug)]
pub enum BlockProducerCommand {
    /// Announce to the node a mining solution has been found
    SolutionFound {
        solution: SolutionContext,
        response: oneshot::Sender<eyre::Result<Option<(Arc<IrysSealedBlock>, EthBuiltPayload)>>>,
    },
    /// Set the test blocks remaining (for testing)
    SetTestBlocksRemaining(Option<u64>),
}

/// Block producer service that creates blocks from mining solutions
#[derive(Debug)]
pub struct BlockProducerService {
    /// Graceful shutdown handle
    shutdown: Shutdown,
    /// Command receiver
    cmd_rx: mpsc::UnboundedReceiver<Traced<BlockProducerCommand>>,
    /// Inner logic
    inner: Arc<BlockProducerInner>,
    /// Enforces block production limits during testing.
    ///
    /// Counts **canonical height increments** the test still wants, NOT the raw
    /// number of blocks produced. The distinction matters because a block
    /// consumes its budget slot when it is *published* (below), but a published
    /// block can still fail prevalidation and be discarded — then rebuilt at the
    /// same height. Under fast autonomous test mining (`start_mining()` +
    /// multiple partitions + fast VDF) this is observable: the producer can
    /// build a block that re-includes a transaction already confirmed in a
    /// recent block (its mempool view hasn't caught up), which fails
    /// prevalidation with `DuplicateTransaction`; the replacement is produced at
    /// the same height. Counting both productions would stop one height short of
    /// the target and deadlock `mine_blocks`/`wait_for_block_at_height`. See
    /// `highest_test_block_height_produced`.
    blocks_remaining_for_test: Option<u64>,
    /// Highest block height already produced under the test budget. Used to
    /// decrement `blocks_remaining_for_test` only when production advances to a
    /// new height, so a second block produced at an already-seen height (a
    /// rejected block's same-height replacement) does not consume the budget.
    highest_test_block_height_produced: Option<u64>,
}

#[derive(Debug)]
pub struct BlockProducerInner {
    /// Reference to the global database
    pub db: DatabaseProvider,
    /// Message the block discovery actor when a block is produced locally
    pub block_discovery: BlockDiscoveryFacadeImpl,
    /// Mining broadcast service
    pub mining_broadcaster: MiningBus,
    /// Reference to all the services we can send messages to
    pub service_senders: ServiceSenders,
    /// Global config
    pub config: Config,
    /// The block reward curve
    pub reward_curve: Arc<HalvingCurve>,
    /// Store last VDF Steps
    pub vdf_steps_guard: VdfStateReadonly,
    /// Get the head of the chain
    pub block_tree_guard: BlockTreeReadGuard,
    /// The Irys price oracle
    pub price_oracle: Arc<IrysPriceOracle>,
    /// Reth node payload builder
    pub reth_payload_builder: PayloadBuilderHandle<EthEngineTypes<IrysPayloadTypes>>,
    /// Reth blockchain provider
    pub reth_provider: NodeProvider,
    /// Reth beacon engine handle
    pub consensus_engine_handle: ConsensusEngineHandle<<IrysEthereumNode as NodeTypes>::Payload>,
    /// Block index
    pub block_index: BlockIndex,
    /// Read guard for mempool state
    pub mempool_guard: MempoolReadGuard,
    /// Reth node adapter for RPC queries (balance checks during tx selection)
    pub reth_node_adapter: IrysRethNodeAdapter,
    /// Shared state handle for chunk ingress (used by tx selection)
    pub chunk_ingress_state: ChunkIngressState,
    /// Consecutive PoA drops caused by a tx-path derive. Reset when a PoA is built.
    pub tx_path_fail_streak: std::sync::atomic::AtomicU32,
    /// Hash-keyed cache of historical recall-range step windows shared across
    /// solutions so Fission-era geometry checks avoid re-walking MDBX headers.
    pub recall_window_cache: Arc<crate::block_validation::RecallWindowCache>,
}

/// Event emitted on epoch blocks to refund Unpledge commitments (fee charged at inclusion; value refunded at epoch).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnpledgeRefundEvent {
    pub account: IrysAddress,
    pub amount: U256,
    pub irys_ref_txid: H256,
}

impl Ord for UnpledgeRefundEvent {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.amount
            .cmp(&other.amount)
            .then(self.irys_ref_txid.cmp(&other.irys_ref_txid))
    }
}

impl PartialOrd for UnpledgeRefundEvent {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Event emitted on epoch blocks to refund Unstake commitments (fee charged at inclusion; value refunded at epoch).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnstakeRefundEvent {
    pub account: IrysAddress,
    pub amount: U256,
    pub irys_ref_txid: H256,
}

impl Ord for UnstakeRefundEvent {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.amount
            .cmp(&other.amount)
            .then(self.irys_ref_txid.cmp(&other.irys_ref_txid))
    }
}

impl PartialOrd for UnstakeRefundEvent {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Named result bundle for mempool-derived inputs to block production.
#[derive(Debug, Clone)]
pub struct MempoolTxsBundle {
    /// Commitment txs included in the commitment ledger
    pub commitment_txs: Vec<CommitmentTransaction>,

    /// commitment txs included in the commitment ledger and billed to
    /// the user during shadow tx processing (empty on epochs)
    pub commitment_txs_to_bill: Vec<CommitmentTransaction>,

    pub submit_txs: Vec<DataTransactionHeader>,
    pub one_year_txs: Vec<DataTransactionHeader>,
    pub thirty_day_txs: Vec<DataTransactionHeader>,
    pub publish_txs: PublishLedgerWithTxs,
    pub aggregated_miner_fees: LedgerExpiryBalanceDelta,

    /// Unpledge refund events to emit on epoch blocks; empty on non-epoch blocks
    pub commitment_refund_events: Vec<UnpledgeRefundEvent>,
    /// Unstake refund events to emit on epoch blocks; empty on non-epoch blocks
    pub unstake_refund_events: Vec<UnstakeRefundEvent>,

    /// Epoch snapshot for the parent block - used to resolve reward addresses
    pub epoch_snapshot: Arc<EpochSnapshot>,
}

fn submit_order_matches_proof_selection(
    submit_tx_ids_used_for_offsets: &[H256],
    sealed_submit_tx_ids: &[H256],
    publish_uses_ingress_proofs: bool,
) -> bool {
    !publish_uses_ingress_proofs || submit_tx_ids_used_for_offsets == sealed_submit_tx_ids
}

impl BlockProducerService {
    /// Spawn a new block producer service
    #[tracing::instrument(level = "trace", skip_all, name = "spawn_service_block_producer")]
    pub fn spawn_service(
        inner: Arc<BlockProducerInner>,
        blocks_remaining_for_test: Option<u64>,
        rx: mpsc::UnboundedReceiver<Traced<BlockProducerCommand>>,
        runtime_handle: tokio::runtime::Handle,
    ) -> TokioServiceHandle {
        info!(
            "Spawning block producer service with blocks_remaining_for_test: {:?}",
            blocks_remaining_for_test
        );

        let (shutdown_tx, shutdown_rx) = reth::tasks::shutdown::signal();
        let handle = runtime_handle.spawn(
            async move {
                let service = Self {
                    shutdown: shutdown_rx,
                    cmd_rx: rx,
                    inner,
                    blocks_remaining_for_test,
                    highest_test_block_height_produced: None,
                };
                service
                    .start()
                    .await
                    .expect("Block producer service encountered an irrecoverable error")
            }
            .instrument(tracing::Span::current()),
        );

        TokioServiceHandle {
            name: "block_producer_service".to_string(),
            handle,
            shutdown_signal: shutdown_tx,
        }
    }

    #[tracing::instrument(
        name = "block_producer_service_start",
        level = "trace",
        skip_all,
        ret,
        err
    )]
    async fn start(mut self) -> eyre::Result<()> {
        info!("Starting block producer service");
        debug!(
            "Service configuration - reward_address: {}, chain_id: {}",
            self.inner.config.node_config.reward_address, self.inner.config.consensus.chain_id
        );
        loop {
            tokio::select! {
                biased;

                _ = &mut self.shutdown => {
                    info!("Shutdown signal received for block producer service");
                    break;
                }
                cmd = self.cmd_rx.recv() => {
                    match cmd {
                        Some(traced) => {
                            let (cmd, parent_span) = traced.into_parts();
                            let span = tracing::trace_span!(parent: &parent_span, "block_producer_handle_command");
                            if self.handle_command(cmd).instrument(span).await? {
                                break;
                            }
                        }
                        None => {
                            warn!("Command channel closed unexpectedly");
                            break;
                        }
                    }
                }
            }
        }

        info!("Shutting down block producer service gracefully");
        Ok(())
    }

    /// Handles a single command. Returns `true` if the service should shut down.
    async fn handle_command(&mut self, cmd: BlockProducerCommand) -> eyre::Result<bool> {
        match cmd {
            BlockProducerCommand::SolutionFound { solution, response } => {
                let solution_hash = solution.solution_hash;
                info!(
                    solution.hash = %solution_hash,
                    solution.vdf_step = solution.vdf_step,
                    solution.mining_address = %solution.mining_address,
                    "Block producer received mining solution"
                );

                if let Some(blocks_remaining) = self.blocks_remaining_for_test {
                    if blocks_remaining == 0 {
                        info!(
                            solution.hash = %solution_hash,
                            "No more blocks needed for test, skipping block production"
                        );
                        let _ = response.send(Ok(None));
                        return Ok(false);
                    }
                    debug!("Test blocks remaining: {}", blocks_remaining);
                }

                let production_strategy = ProductionStrategy {
                    inner: self.inner.clone(),
                };

                let solution_vdf_step = solution.vdf_step;
                // Race production against shutdown so we don't block graceful shutdown.
                let result = tokio::select! {
                    biased;
                    _ = &mut self.shutdown => {
                        info!("Shutdown during block production, cancelling");
                        let _ = response.send(Ok(None));
                        return Ok(true);
                    }
                    r = production_strategy.fully_produce_new_block(solution) => r
                };

                // One failed attempt ends this solution, not the service.
                // Only a proven local inconsistency stops the service (and so the node).
                let result = match result {
                    Ok(result) => result,
                    Err(err @ BlockProductionError::Irrecoverable { .. }) => {
                        return Err(err.into());
                    }
                    Err(err) => {
                        error!(
                            solution.hash = %solution_hash,
                            solution.vdf_step = solution_vdf_step,
                            error.reason = err.reason(),
                            error.source = %format_args!("{:#}", err.source_report()),
                            "Dropping solution after block production error"
                        );
                        metrics::record_block_producer_dropped(err.reason());
                        let _ = response.send(Err(err.into()));
                        return Ok(false);
                    }
                };

                if let Some((block, eth_built_payload)) = result {
                    // Final guard: ensure tests haven't exhausted quota
                    if matches!(self.blocks_remaining_for_test, Some(0)) {
                        info!("Test guard exhausted; dropping candidate block before publication");
                        let _ = response.send(Ok(None));
                        return Ok(false);
                    }

                    let produced_height = block.header().height;
                    info!(
                        block.hash = %block.header().block_hash,
                        block.height = produced_height,
                        "Block publication completed successfully"
                    );
                    metrics::record_block_produced();

                    // The test budget counts canonical height increments, not raw
                    // blocks produced. Only spend a budget slot when this block
                    // advances to a height we haven't produced before. A block
                    // published at an already-seen height is the same-height
                    // replacement for an earlier block that was published
                    // (spending a slot here) and then rejected at its own
                    // prevalidation, e.g. for re-including an already-confirmed tx
                    // under fast mining. That replacement must not consume a
                    // second slot, or production stops one height short of the
                    // target and deadlocks the waiting helper.
                    if let Some(remaining) = self.blocks_remaining_for_test {
                        let (highest, remaining) = apply_test_budget_after_production(
                            self.highest_test_block_height_produced,
                            remaining,
                            produced_height,
                        );
                        self.highest_test_block_height_produced = highest;
                        self.blocks_remaining_for_test = Some(remaining);
                        debug!("Test blocks remaining after publication: {}", remaining);
                    }

                    let _ = response.send(Ok(Some((block, eth_built_payload))));
                    return Ok(false);
                } else {
                    info!("Block production skipped (solution outdated or invalid)");
                    let _ = response.send(Ok(None));
                    return Ok(false);
                }
            }
            BlockProducerCommand::SetTestBlocksRemaining(remaining) => {
                debug!(
                    custom.old_value = ?self.blocks_remaining_for_test,
                    custom.new_value = ?remaining,
                    "Updating test blocks remaining"
                );
                self.blocks_remaining_for_test = remaining;
                // A (re)set marks a new test-controlled mining phase. Reset the
                // height tracker so the budget is measured against heights
                // produced *in this phase*, not a stale tip from a previous
                // batch or an abandoned fork (which would otherwise let
                // post-reorg blocks at already-seen heights skip the decrement).
                self.highest_test_block_height_produced = None;
            }
        }
        Ok(false)
    }
}

#[async_trait::async_trait]
pub trait BlockProdStrategy {
    fn inner(&self) -> &BlockProducerInner;

    /// Creates PoA data from the solution context.
    ///
    /// `Ok(None)` drops the solution: the tx path derive failed or timed out, or
    /// the PoA fields are not in the one form block validation accepts.
    /// A stored path, or a derive that has already finished, is read on this
    /// task. A running derive waits on the blocking pool so shutdown can drop
    /// this future without pinning a tokio worker on the condvar.
    async fn create_poa_data(
        &self,
        solution: &SolutionContext,
        ledger_id: Option<u32>,
        fission: irys_types::hardfork_config::Activation<irys_types::partition_resize::Fission>,
    ) -> eyre::Result<Option<(PoaData, H256)>> {
        let header_version = produced_header_version(fission);
        let built = if solution.tx_path.try_get().is_some() {
            assemble_poa(solution, ledger_id, header_version)?
        } else {
            let solution = solution.clone();
            tokio::task::spawn_blocking(move || assemble_poa(&solution, ledger_id, header_version))
                .await
                .map_err(|error| eyre!("tx path assemble task failed: {error}"))??
        };
        self.note_tx_path_streak(built.is_some());
        if let Some((poa, _)) = &built
            && let Err(error) = poa_fields_are_canonical(poa)
        {
            // Block validation rejects this PoA. With `PoALedgerIdMissing`, the
            // solution has data paths, but the parent epoch snapshot gives its
            // partition no data ledger: the partition left its ledger at an epoch
            // boundary after the solution was mined. Otherwise one path is missing
            // or empty. A data PoA cannot be turned into a capacity PoA, so drop
            // the solution.
            warn!(
                solution.hash = %solution.solution_hash,
                partition.hash = %solution.partition_hash,
                %error,
                "dropping solution: its PoA fields are not canonical"
            );
            return Ok(None);
        }
        Ok(built)
    }

    /// Error once a run of derive drops reaches 8, then on every later drop
    /// in that run. One success clears the run.
    fn note_tx_path_streak(&self, built: bool) {
        const REPORT_AT: u32 = 8;
        let streak = &self.inner().tx_path_fail_streak;
        if built {
            streak.store(0, std::sync::atomic::Ordering::Relaxed);
            return;
        }
        let count = streak
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            .saturating_add(1);
        if count >= REPORT_AT {
            error!(
                streak = count,
                "tx path derive failed on consecutive solutions"
            );
        }
    }

    /// Fetches a block header from mempool or database
    async fn fetch_block_header(&self, block_hash: H256) -> eyre::Result<IrysBlockHeader> {
        crate::block_tree_service::get_block_header(
            &self.inner().block_tree_guard,
            &self.inner().db,
            block_hash,
            false,
        )?
        .ok_or_else(|| eyre!("No block header found for hash {}", block_hash))
    }

    /// Gets the EMA snapshot for a given block
    fn get_block_ema_snapshot(&self, block_hash: &H256) -> eyre::Result<Arc<EmaSnapshot>> {
        let read = self.inner().block_tree_guard.read();
        read.get_ema_snapshot(block_hash)
            .ok_or_else(|| eyre!("EMA snapshot not found for block {}", block_hash))
    }

    /// Checks parent validity and determines if the solution is still valid.
    /// Returns a descriptive result indicating the required action.
    async fn check_parent_and_solution_validity(
        &self,
        parent_hash: &H256,
        solution: &SolutionContext,
    ) -> ParentCheckResult {
        let tree = self.inner().block_tree_guard.read();
        let (_max_difficulty, current_best) = tree.get_max_cumulative_difficulty_block();

        // Check if parent is still the best
        if current_best == *parent_hash {
            return ParentCheckResult::ParentStillBest;
        }

        // Parent changed - inspect the new parent's VDF step and difficulty.
        let new_parent_block = tree.get_block(&current_best);
        let new_parent_vdf_step =
            new_parent_block.map_or(0, |b| b.vdf_limiter_info.global_step_number);

        // Check if solution is too old (at or before new parent's VDF step)
        if solution.vdf_step <= new_parent_vdf_step {
            return ParentCheckResult::SolutionInvalid {
                new_parent: current_best,
                reason: InvalidReason::VdfTooOld {
                    parent_vdf_step: new_parent_vdf_step,
                    solution_vdf_step: solution.vdf_step,
                },
            };
        }

        // Check the solution still clears the new parent's difficulty. When the tip
        // advances onto a difficulty-adjustment block that raised `diff`, a solution
        // mined against the lower target no longer qualifies — discard it instead of
        // rebuilding into a block that can only fail its own pre-validation.
        if let Some(new_parent_block) = new_parent_block {
            let solution_diff = hash_to_number(&solution.solution_hash.0);
            if solution_diff < new_parent_block.diff {
                return ParentCheckResult::SolutionInvalid {
                    new_parent: current_best,
                    reason: InvalidReason::BelowDifficulty {
                        parent_diff: new_parent_block.diff,
                        solution_diff,
                    },
                };
            }
        }

        // Parent changed but solution is valid - must rebuild on new parent
        ParentCheckResult::MustRebuild {
            new_parent: current_best,
        }
    }

    async fn capture_post_parent_steps(
        &self,
        prev_block_header: &IrysBlockHeader,
        solution: &SolutionContext,
    ) -> Result<Option<H256List>, BlockProductionError> {
        let inner = self.inner();
        capture_post_parent_steps_from_state(
            &inner.vdf_steps_guard,
            &inner.config.vdf,
            prev_block_header,
            solution,
        )
        .await
    }

    /// Core block production logic that can be used for both initial production and rebuilds.
    async fn produce_block_with_parent(
        &self,
        solution: &SolutionContext,
        prev_block_header: IrysBlockHeader,
        prev_block_ema_snapshot: Arc<EmaSnapshot>,
    ) -> Result<
        Option<(
            Arc<IrysSealedBlock>,
            Option<AdjustmentStats>,
            EthBuiltPayload,
        )>,
        BlockProductionError,
    > {
        if solution.vdf_step <= prev_block_header.vdf_limiter_info.global_step_number {
            warn!(
                "Skipping solution for old step number {}, previous block step number {} for block {}",
                solution.vdf_step,
                prev_block_header.vdf_limiter_info.global_step_number,
                prev_block_header.block_hash
            );
            return Ok(None);
        }

        // Reject solutions that don't clear the parent's difficulty before building.
        // A miner targets its own (possibly stale) difficulty, so a solution can clear
        // that target yet fall below the canonical parent's `diff`; the same can happen
        // on a rebuild against a higher-difficulty parent. Without this gate the block is
        // built and only rejected at terminal pre-validation (`SolutionHashBelowDifficulty`),
        // after the Reth payload work is already spent. Discard early and re-mine,
        // mirroring `solution_hash_is_valid` exactly: valid iff `solution_diff >= diff`.
        let solution_diff = hash_to_number(&solution.solution_hash.0);
        if solution_diff < prev_block_header.diff {
            warn!(
                "Skipping solution {} below parent difficulty (got {}, need >= {}) for block {}",
                solution.solution_hash,
                solution_diff,
                prev_block_header.diff,
                prev_block_header.block_hash
            );
            return Ok(None);
        }

        let parent_epoch_snapshot = self
            .inner()
            .block_tree_guard
            .read()
            .get_epoch_snapshot(&prev_block_header.block_hash)
            .ok_or_else(|| {
                eyre!(
                    "parent epoch snapshot missing for {}",
                    prev_block_header.block_hash
                )
            })
            // The block tree can prune the parent after it was selected.
            .map_err(BlockProductionError::recoverable(
                "parent_state_unavailable",
            ))?;

        // Validators reject a PoA over a partition the parent epoch snapshot does
        // not assign to this miner. A solution can go stale this way when an epoch
        // block unpledges the partition, so discard it rather than build a block
        // that fails our own pre-validation.
        if let Err(err) = poa_partition_is_owned_by_miner(
            solution.partition_hash,
            solution.mining_address,
            &parent_epoch_snapshot,
        ) {
            warn!(
                "Skipping solution {} on parent {}: {err}",
                solution.solution_hash, prev_block_header.block_hash
            );
            return Ok(None);
        }

        // Capture the post-parent VDF suffix once before geometry check and
        // Reth payload build, verifying `solution.seed` still matches the buffer.
        let Some(captured_post_parent_steps) = self
            .capture_post_parent_steps(&prev_block_header, solution)
            .await?
        else {
            return Ok(None);
        };

        // After Fission the parent epoch's geometry decides which recall range
        // the solution may come from. Checked before the Reth payload is built.
        let inner = self.inner();
        if !check_solution_fits_partition_geometry(
            solution,
            &prev_block_header,
            &parent_epoch_snapshot,
            &inner.block_tree_guard,
            &inner.db,
            &captured_post_parent_steps,
            &inner.recall_window_cache,
        )
        .await
        .map_err(BlockProductionError::recoverable("partition_geometry"))?
        {
            return Ok(None);
        }

        let prev_evm_block = self.get_evm_block(&prev_block_header).await?;
        let current_timestamp =
            current_timestamp(&prev_block_header, irys_types::global_clock()).await;

        // The miner took the hash order from its clock. Validators take it from
        // this block's timestamp, which can be on the other side of Delta
        // activation. A hash in the wrong order fails `solution_hash_link_is_valid`.
        let block_solution_hash = compute_solution_hash(
            &solution.chunk,
            solution.chunk_offset,
            &solution.seed.0,
            self.inner()
                .config
                .consensus
                .hardforks
                .delta_for_block(current_timestamp.to_secs()),
        );
        if block_solution_hash != solution.solution_hash {
            warn!(
                "Skipping solution {} hashed in the wrong order for block timestamp {} on parent {}",
                solution.solution_hash,
                current_timestamp.to_secs(),
                prev_block_header.block_hash
            );
            return Ok(None);
        }

        let mempool_bundle = self
            .get_mempool_txs(&prev_block_header, current_timestamp)
            .await?;

        // Registered payout for this miner on the parent epoch snapshot must be
        // what we declare on the Irys header and pay via EVM coinbase.
        let reward_address = parent_epoch_snapshot.resolve_reward_address(solution.mining_address);
        let ledger_id = parent_epoch_snapshot
            .get_data_partition_assignment(solution.partition_hash)
            .and_then(|assignment| assignment.ledger_id);

        // A failed or late derive must not build a Reth payload. The call
        // inside `produce_block_without_broadcasting` then reads the finished job.
        let fission = parent_epoch_snapshot.consensus_context().fission();
        let Some((poa, _)) = self
            .create_poa_data(solution, ledger_id, fission)
            .await
            .map_err(BlockProductionError::recoverable("poa_data"))?
        else {
            return Ok(None);
        };
        // Reward-curve arithmetic and the PoA-kind split read only the parent
        // height, the block timestamp, the PoA kind and config.
        let block_reward = split_block_reward(
            self.block_reward(&prev_block_header)
                .map_err(BlockProductionError::irrecoverable)?,
            &self.inner().config.consensus,
            current_timestamp.to_secs(),
            !poa.is_data_poa(),
        )
        .map_err(BlockProductionError::irrecoverable)?;

        let (eth_built_payload, final_treasury) = self
            .create_evm_block(
                &prev_block_header,
                &prev_evm_block,
                &mempool_bundle,
                block_reward,
                current_timestamp,
                solution.solution_hash,
                reward_address,
            )
            .await?;
        let evm_block = eth_built_payload.block();

        let block_result = self
            .produce_block_without_broadcasting(
                solution,
                &prev_block_header,
                mempool_bundle,
                current_timestamp,
                block_reward.miner,
                evm_block,
                &prev_block_ema_snapshot,
                final_treasury,
                reward_address,
                captured_post_parent_steps,
            )
            .await?;

        let Some((block, stats)) = block_result else {
            return Ok(None);
        };

        Ok(Some((block, stats, eth_built_payload)))
    }

    /// Selects the parent block for new block production.
    ///
    /// Targets the block with highest cumulative difficulty, but only if fully validated.
    /// Waits indefinitely for validation to complete, switching targets if a new block
    /// with higher cumulative difficulty appears.
    ///
    /// Returns the selected parent block header and its EMA snapshot.
    #[tracing::instrument(skip_all, level = "debug")]
    async fn parent_irys_block(&self) -> eyre::Result<(IrysBlockHeader, Arc<EmaSnapshot>)> {
        let inner = self.inner();
        // Use BlockValidationTracker to select the parent block
        let parent_block_hash = BlockValidationTracker::new(
            inner.block_tree_guard.clone(),
            inner.service_senders.clone(),
        )
        .wait_for_validation()
        .await?;

        // Fetch the parent block header
        let header = self.fetch_block_header(parent_block_hash).await?;

        // Get the EMA snapshot
        let ema_snapshot = self.get_block_ema_snapshot(&header.block_hash)?;

        Ok((header, ema_snapshot))
    }

    async fn fully_produce_new_block_without_gossip(
        &self,
        solution: &SolutionContext,
    ) -> Result<
        Option<(
            Arc<IrysSealedBlock>,
            Option<AdjustmentStats>,
            EthBuiltPayload,
        )>,
        BlockProductionError,
    > {
        const MAX_RETRY_ATTEMPTS: usize = 5;
        let mut retry_count = 0;

        loop {
            // Fetch the current best parent block
            let (prev_block_header, prev_block_ema_snapshot) = self
                .parent_irys_block()
                .await
                .map_err(BlockProductionError::recoverable("parent_selection"))?;
            let block_hash = prev_block_header.block_hash;
            let block_height = prev_block_header.height + 1;

            // Attempt to produce the block
            match self
                .produce_block_with_parent(solution, prev_block_header, prev_block_ema_snapshot)
                .instrument(error_span!("produce_block_with_parent", parent.block = ?block_hash))
                .await
            {
                Ok(result) => {
                    if retry_count > 0 {
                        error!(
                            solution.hash = %solution.solution_hash,
                            solution.vdf_step = solution.vdf_step,
                            retry.count = retry_count,
                            "RETRY_SUCCESS: Block produced after retryable errors"
                        );
                    }
                    return Ok(result);
                }
                Err(BlockProductionError::Retryable { source }) => {
                    retry_count += 1;
                    metrics::record_block_producer_retry();
                    if retry_count >= MAX_RETRY_ATTEMPTS {
                        error!(
                            solution.hash = %solution.solution_hash,
                            solution.vdf_step = solution.vdf_step,
                            block.parent = %block_hash,
                            block.height = block_height,
                            error.type = "retryable",
                            error.source = %source,
                            retry.count = retry_count,
                            retry.max_attempts = MAX_RETRY_ATTEMPTS,
                            "Max retry attempts reached for retryable error, aborting"
                        );
                        return Err(BlockProductionError::Recoverable {
                            reason: "retries_exhausted",
                            source: source
                                .wrap_err(format!("max retries ({}) exceeded", MAX_RETRY_ATTEMPTS)),
                        });
                    }

                    warn!(
                        solution.hash = %solution.solution_hash,
                        solution.vdf_step = solution.vdf_step,
                        error.type = "retryable",
                        error.source = %source,
                        retry.attempt = retry_count,
                        retry.max_attempts = MAX_RETRY_ATTEMPTS,
                        "Retryable error during block production, will retry with new parent"
                    );
                    // Continue loop to retry with fresh parent
                }
                Err(
                    e @ (BlockProductionError::Recoverable { .. }
                    | BlockProductionError::Irrecoverable { .. }),
                ) => {
                    error!(
                        solution.hash = %solution.solution_hash,
                        solution.vdf_step = solution.vdf_step,
                        block.parent = %block_hash,
                        block.height = block_height,
                        error.type = e.reason(),
                        error.source = %format_args!("{:#}", e.source_report()),
                        "Block production failed on parent, aborting"
                    );
                    return Err(e);
                }
            }
        }
    }

    /// Produces a new block candidate with automatic parent chain rebuild capability.
    /// This does NOT broadcast or publish the block.
    ///
    /// # Race Condition Handling
    /// This function addresses a critical race condition where the canonical parent block
    /// can change while we're producing a block, which would waste the valuable mining solution.
    ///
    /// After producing a block, we check if the parent is still the best canonical block.
    /// If not, we rebuild the block on the new parent, reusing the same solution hash.
    #[tracing::instrument(level = "trace", skip_all, err)]
    async fn fully_produce_new_block_candidate(
        &self,
        solution: SolutionContext,
    ) -> Result<
        Option<(
            Arc<IrysSealedBlock>,
            Option<AdjustmentStats>,
            EthBuiltPayload,
        )>,
        BlockProductionError,
    > {
        // Cap on parent-chain rebuilds per solution. This is distinct from
        // MAX_RETRY_ATTEMPTS (5) in fully_produce_new_block_without_gossip,
        // which retries transient errors (e.g. stale parent during tx selection).
        // Here we handle the case where the canonical tip keeps advancing while
        // we're building: each rebuild reuses the same mining solution on the
        // new parent. 20 is a generous upper bound — in practice even a few
        // consecutive tip changes are rare.
        const MAX_REBUILD_ATTEMPTS: usize = 20;
        let mut rebuild_attempts = 0;

        // Initial block production
        let mut result = self
            .fully_produce_new_block_without_gossip(&solution)
            .await?;

        // Check if we need to rebuild on a new parent
        while let Some((ref block, _, _)) = result {
            let parent_hash = &block.header().previous_block_hash;

            match self
                .check_parent_and_solution_validity(parent_hash, &solution)
                .await
            {
                ParentCheckResult::ParentStillBest => {
                    // Parent is still the best, keep the current block
                    break;
                }

                ParentCheckResult::MustRebuild { new_parent } => {
                    if rebuild_attempts >= MAX_REBUILD_ATTEMPTS {
                        warn!(
                            solution.hash = %solution.solution_hash,
                            solution.vdf_step = solution.vdf_step,
                            rebuild.count = rebuild_attempts,
                            rebuild.max_attempts = MAX_REBUILD_ATTEMPTS,
                            "Max rebuild attempts reached, discarding solution"
                        );
                        return Ok(None);
                    }

                    info!(
                        solution.hash = %solution.solution_hash,
                        solution.vdf_step = solution.vdf_step,
                        block.new_parent = %new_parent,
                        block.rebuild_attempt = rebuild_attempts + 1,
                        "Parent changed but solution is valid - rebuilding on new parent"
                    );

                    // Rebuild the block on the new parent
                    result = self
                        .fully_produce_new_block_without_gossip(&solution)
                        .await?;
                    rebuild_attempts += 1;
                }

                ParentCheckResult::SolutionInvalid { new_parent, reason } => {
                    // Log the specific reason why solution is invalid
                    match &reason {
                        InvalidReason::VdfTooOld {
                            parent_vdf_step,
                            solution_vdf_step,
                        } => {
                            warn!(
                                solution.hash = %solution.solution_hash,
                                solution.vdf_step = solution.vdf_step,
                                block.new_parent = %new_parent,
                                block.parent_vdf_step = parent_vdf_step,
                                "Solution is too old for new parent (vdf_step {} <= {}), discarding",
                                solution_vdf_step,
                                parent_vdf_step
                            );
                        }
                        InvalidReason::BelowDifficulty {
                            parent_diff,
                            solution_diff,
                        } => {
                            warn!(
                                solution.hash = %solution.solution_hash,
                                solution.vdf_step = solution.vdf_step,
                                block.new_parent = %new_parent,
                                "Solution below new parent difficulty (got {} < {}), discarding",
                                solution_diff,
                                parent_diff
                            );
                        }
                    }
                    // Solution is completely invalid, cannot produce a block
                    return Ok(None);
                }
            }
        }

        let Some((block, stats, eth_built_payload)) = result else {
            return Ok(None);
        };

        if rebuild_attempts > 0 {
            info!(
                block.solution_hash = %solution.solution_hash,
                block.final_parent = %block.header().previous_block_hash,
                block.block_height = block.header().height,
                block.rebuild_count = rebuild_attempts,
                "REBUILD_SUCCESS: Block successfully rebuilt after parent changes"
            );
            metrics::record_block_producer_rebuild(rebuild_attempts as u64);
        }

        if !block.header().data_ledgers[DataLedger::Publish]
            .tx_ids
            .is_empty()
        {
            debug!(
                "Publish Block:\n hash:{}\n height: {}\n solution_hash: {}\n global_step:{}\n parent: {}\n publish txids: {:#?}",
                block.header().block_hash,
                block.header().height,
                block.header().solution_hash,
                block.header().vdf_limiter_info.global_step_number,
                block.header().previous_block_hash,
                block.header().data_ledgers[DataLedger::Publish].tx_ids,
            );
        }

        Ok(Some((block, stats, eth_built_payload)))
    }

    /// Produces and broadcasts a new block. Kept for tests and direct strategies.
    async fn fully_produce_new_block(
        &self,
        solution: SolutionContext,
    ) -> Result<Option<(Arc<IrysSealedBlock>, EthBuiltPayload)>, BlockProductionError> {
        let Some((block, stats, eth_built_payload)) =
            self.fully_produce_new_block_candidate(solution).await?
        else {
            return Ok(None);
        };

        let block = self
            .broadcast_block(block, stats, &eth_built_payload)
            .await?;
        let Some(block) = block else { return Ok(None) };
        Ok(Some((block, eth_built_payload)))
    }

    /// Extracts and collects all transactions that should be included in a block
    /// Returns the EthBuiltPayload and the final treasury balance
    async fn create_evm_block(
        &self,
        prev_block_header: &IrysBlockHeader,
        perv_evm_block: &reth_ethereum_primitives::Block,
        mempool: &MempoolTxsBundle,
        block_reward: BlockRewardSplit,
        timestamp_ms: UnixTimestampMs,
        solution_hash: H256,
        // Registered / declared payout (must match stake entry and EVM coinbase).
        reward_address: IrysAddress,
    ) -> Result<(EthBuiltPayload, U256), BlockProductionError> {
        let block_height = prev_block_header.height + 1;
        let local_signer = LocalSigner::from(self.inner().config.irys_signer().signer);

        // Get treasury balance from previous block
        let initial_treasury_balance = prev_block_header.treasury;

        // Generate expected shadow transactions using shared logic
        let mut shadow_tx_generator = ShadowTxGenerator::new(
            &block_height,
            &reward_address,
            &block_reward.miner.amount,
            block_reward.treasury.amount,
            timestamp_ms.to_secs(),
            &solution_hash,
            &self.inner().config.consensus,
            &mempool.commitment_txs_to_bill,
            &mempool.submit_txs,
            &mempool.one_year_txs,
            &mempool.thirty_day_txs,
            &mempool.publish_txs,
            initial_treasury_balance,
            &mempool.aggregated_miner_fees,
            &mempool.commitment_refund_events,
            &mempool.unstake_refund_events,
            &mempool.epoch_snapshot,
        )
        // See `classify_shadow_tx_error`; the validator-side typed routing in
        // `block_validation.rs` does the consensus/node-fault classification.
        .map_err(classify_shadow_tx_error)?;

        let mut shadow_txs = Vec::new();
        for tx_result in shadow_tx_generator.by_ref() {
            let metadata = tx_result.map_err(classify_shadow_tx_error)?;
            let mut tx_raw = metadata.shadow_tx.compose(
                self.inner().config.consensus.chain_id,
                metadata.transaction_fee,
            );
            let signature = local_signer
                .sign_transaction_sync(&mut tx_raw)
                .expect("shadow tx must always be signable");
            let tx = EthereumTxEnvelope::<TxEip4844>::Eip1559(tx_raw.into_signed(signature))
                .try_into_recovered()
                .expect("shadow tx must always be signable");

            shadow_txs.push(EthPooledTransaction::new(tx, 300));
        }

        // Get the final treasury balance after all transactions
        let final_treasury_balance = shadow_tx_generator.treasury_balance();

        let payload = self
            .build_and_submit_reth_payload(
                prev_block_header,
                timestamp_ms,
                shadow_txs,
                perv_evm_block.header.mix_hash,
                reward_address,
            )
            .await?;

        Ok((payload, final_treasury_balance))
    }

    #[tracing::instrument(level = "trace", skip_all, fields(
        payload.parent_evm_hash = %prev_block_header.evm_block_hash,
        payload.timestamp_sec = timestamp_ms.to_secs().as_secs(),
        payload.shadow_tx_count = shadow_txs.len()
    ))]
    async fn build_and_submit_reth_payload(
        &self,
        prev_block_header: &IrysBlockHeader,
        timestamp_ms: UnixTimestampMs,
        shadow_txs: Vec<EthPooledTransaction>,
        parent_mix_hash: B256,
        reward_address: IrysAddress,
    ) -> Result<EthBuiltPayload, BlockProductionError> {
        debug!("Building Reth payload attributes");

        // generate payload attributes with shadow transactions
        let rpc_attributes = IrysPayloadAttributes {
            inner: PayloadAttributes {
                timestamp: timestamp_ms.to_secs().as_secs(), // **THIS HAS TO BE SECONDS**
                prev_randao: parent_mix_hash,
                // Coinbase must match registered + Irys header reward_address.
                suggested_fee_recipient: reward_address.into(),
                withdrawals: None, // these should ALWAYS be none
                parent_beacon_block_root: Some(prev_block_header.block_hash.into()),
            },
            shadow_txs,
        };

        debug!(
            payload.timestamp_sec = rpc_attributes.inner.timestamp,
            payload.fee_recipient = %rpc_attributes.inner.suggested_fee_recipient,
            payload.parent_beacon_root = ?rpc_attributes.inner.parent_beacon_block_root,
            payload.shadow_tx_count = rpc_attributes.shadow_txs.len(),
            "Payload attributes created"
        );

        // Convert to builder attributes - this computes the payload ID including shadow txs
        let attributes = IrysPayloadBuilderAttributes::try_new(
            prev_block_header.evm_block_hash,
            rpc_attributes,
            0, // version
        )
        .expect("IrysPayloadBuilderAttributes::try_new is infallible");

        let payload_builder = &self.inner().reth_payload_builder;
        let consensus_engine_handle = &self.inner().consensus_engine_handle;

        tracing::debug!(
            payload.id = %attributes.payload_id(),
            prev_height = prev_block_header.height,
            "Built payload attributes with shadow transactions"
        );

        // send & await the payload
        info!("Sending new payload to Reth");

        let expected_shadow_tx_hashes = attributes
            .shadow_txs
            .iter()
            .map(|tx| *tx.transaction.hash())
            .collect::<Vec<_>>();

        let payload_id = payload_builder
            .send_new_payload(attributes.clone())
            .await
            .map_err(|e| eyre!("Failed to send payload to builder: {}", e))
            .map_err(BlockProductionError::recoverable("payload_builder"))?
            .map_err(classify_payload_error)?;

        debug!(
            payload.id = %payload_id,
            "Payload accepted by builder"
        );

        let built_payload = payload_builder
            .resolve_kind(payload_id, PayloadKind::WaitForPending)
            .await
            .ok_or_else(|| {
                eyre!("Failed to resolve payload future - payload builder returned None")
            })
            .map_err(BlockProductionError::recoverable("payload_builder"))?
            .map_err(classify_payload_error)?;

        let built_tx_hashes = built_payload
            .block()
            .body()
            .transactions
            .iter()
            .map(|tx| *tx.tx_hash())
            .collect::<Vec<_>>();
        ensure_payload_starts_with_shadow_txs(&built_tx_hashes, &expected_shadow_tx_hashes)?;

        let evm_block_hash = built_payload.block().hash();
        tracing::debug!(payload.evm_block_hash = ?evm_block_hash, "produced a new evm block");
        let sidecar = ExecutionPayloadSidecar::from_block(&built_payload.block().clone().unseal());
        let payload = built_payload.clone().try_into_v5().unwrap_or_else(|e| {
            panic!(
                "failed to convert built payload to v5 for evm block hash {:?}: {:?}",
                evm_block_hash, e
            )
        });
        let new_payload_result = consensus_engine_handle
            .new_payload(ExecutionData {
                payload: ExecutionPayload::V3(payload.execution_payload),
                sidecar,
            })
            .await
            .map_err(|e| eyre!("beacon engine error: {}", e))
            .map_err(BlockProductionError::recoverable("engine_new_payload"))?;

        check_new_payload_status(&new_payload_result.status)?;

        info!(
            payload.block_hash = %built_payload.block().hash(),
            payload.tx_count = built_payload.block().body().transactions.len(),
            "Reth payload built successfully"
        );

        Ok(built_payload)
    }

    #[tracing::instrument(level = "trace", skip_all, err)]
    async fn produce_block_without_broadcasting(
        &self,
        solution: &SolutionContext,
        prev_block_header: &IrysBlockHeader,
        mempool_bundle: MempoolTxsBundle,
        current_timestamp: UnixTimestampMs,
        block_reward: Amount<irys_types::storage_pricing::phantoms::Irys>,
        eth_built_payload: &SealedBlock<reth_ethereum_primitives::Block>,
        perv_block_ema_snapshot: &EmaSnapshot,
        final_treasury: U256,
        reward_address: IrysAddress,
        captured_post_parent_steps: H256List,
    ) -> Result<Option<(Arc<IrysSealedBlock>, Option<AdjustmentStats>)>, BlockProductionError> {
        let prev_block_hash = prev_block_header.block_hash;
        let block_height = prev_block_header.height + 1;
        let evm_block_hash = eth_built_payload.hash();

        // Publish Ledger Transactions
        let chunk_size = self.inner().config.consensus.chunk_size;
        let publish_total_chunks = ledger_total_chunks(
            prev_block_header.data_ledgers[DataLedger::Publish].total_chunks,
            &mempool_bundle.publish_txs.txs,
            chunk_size,
        )?;
        let opt_proofs = mempool_bundle.publish_txs.proofs.clone();

        // Difficulty adjustment logic
        let epoch_snapshot = self
            .inner()
            .block_tree_guard
            .read()
            .get_epoch_snapshot(&prev_block_hash)
            .ok_or_eyre("parent epoch snapshot to be retrievable")
            // The block tree can prune the parent after it was selected.
            .map_err(BlockProductionError::recoverable(
                "parent_state_unavailable",
            ))?;
        let consensus_context = epoch_snapshot.consensus_context();
        let (diff, stats) =
            consensus_context.child_difficulty(block_height, current_timestamp, prev_block_header);

        let last_diff_timestamp = consensus_context.child_last_diff_timestamp(
            block_height,
            current_timestamp,
            prev_block_header,
        );

        let cumulative_difficulty = consensus_context.child_cumulative_diff(
            block_height,
            current_timestamp,
            prev_block_header,
            diff,
        );

        // Use the partition hash to figure out what ledger it belongs to
        let ledger_id = epoch_snapshot
            .get_data_partition_assignment(solution.partition_hash)
            .and_then(|pa| pa.ledger_id);

        // Create PoA data using the trait method. A failed derive drops the
        // solution instead of sealing a PoA with an unverified tx path.
        let Some((poa, poa_chunk_hash)) = self
            .create_poa_data(solution, ledger_id, consensus_context.fission())
            .await
            .map_err(BlockProductionError::recoverable("poa_data"))?
        else {
            return Ok(None);
        };

        let mut steps = captured_post_parent_steps;
        steps.push(solution.seed.0);

        // From here on each step is a local computation over inputs already in
        // hand, so a failure repeats on every attempt.
        let ema_calculation = self
            .get_ema_price(
                prev_block_header,
                perv_block_ema_snapshot,
                current_timestamp,
            )
            .await
            .map_err(BlockProductionError::irrecoverable)?;

        // Update the last_epoch_hash field, which tracks the most recent epoch boundary
        //
        // The logic works as follows:
        // 1. Start with the previous block's last_epoch_hash as default
        // 2. Special case: At the first block after an epoch boundary (block_height % blocks_in_epoch == 1),
        //    update last_epoch_hash to point to the epoch block itself (prev_block_hash)
        // 3. This creates a chain of references where each block knows which epoch it belongs to,
        //    and which block marked the beginning of that epoch
        let mut last_epoch_hash = prev_block_header.last_epoch_hash;

        // If this is the first block following an epoch boundary block
        if block_height > 0
            && block_height % self.inner().config.consensus.epoch.num_blocks_in_epoch == 1
        {
            // Record the hash of the epoch block (previous block) as our epoch reference
            last_epoch_hash = prev_block_hash;
        }
        let submit_total_chunks = ledger_total_chunks(
            prev_block_header.data_ledgers[DataLedger::Submit].total_chunks,
            &mempool_bundle.submit_txs,
            chunk_size,
        )?;

        let cascade_for_epoch = self
            .inner()
            .config
            .consensus
            .hardforks
            .cascade_for_epoch(&epoch_snapshot);
        let cascade = if cascade_for_epoch.is_active() {
            self.inner().config.consensus.hardforks.cascade.as_ref()
        } else {
            None
        };

        let system_ledgers = if !mempool_bundle.commitment_txs.is_empty() {
            let mut txids = H256List::new();
            for ctx in mempool_bundle.commitment_txs.iter() {
                txids.push(ctx.id());
            }
            vec![SystemTransactionLedger {
                ledger_id: SystemLedger::Commitment.into(),
                tx_ids: txids,
            }]
        } else {
            vec![]
        };

        // Build the common fields before the branch-local Fission state selects
        // the signing format. Activation block E uses version 1. Its children
        // and later descendants use version 2.
        let header = irys_types::IrysBlockHeaderV1 {
            block_hash: H256::zero(), // block_hash is initialized after signing
            height: block_height,
            diff,
            cumulative_diff: cumulative_difficulty,
            last_diff_timestamp,
            solution_hash: solution.solution_hash,
            previous_solution_hash: prev_block_header.solution_hash,
            last_epoch_hash,
            chunk_hash: poa_chunk_hash,
            previous_block_hash: prev_block_hash,
            previous_cumulative_diff: prev_block_header.cumulative_diff,
            poa,
            reward_address,
            reward_amount: block_reward.amount,
            miner_address: solution.mining_address,
            // The mining signer replaces this temporary value.
            signature: Signature::test_signature().into(),
            timestamp: current_timestamp,
            system_ledgers,
            data_ledgers: {
                let mut ledgers = vec![
                    // Permanent Publish Ledger
                    DataTransactionLedger {
                        ledger_id: DataLedger::Publish.into(),
                        tx_root: DataTransactionLedger::compute_tx_root(
                            DataLedger::Publish.get_id(),
                            &mempool_bundle.publish_txs.txs,
                            chunk_size,
                        )
                        .map_err(BlockProductionError::recoverable("invalid_tx_entry"))?,
                        tx_ids: H256List(
                            mempool_bundle
                                .publish_txs
                                .txs
                                .iter()
                                .map(|t| t.id)
                                .collect::<Vec<_>>(),
                        ),
                        total_chunks: publish_total_chunks,
                        expires: None,
                        proofs: opt_proofs,
                        // Same N the selector sized the proofs with: the
                        // configured total clamped to the parent epoch's stakes.
                        required_proof_count: Some(
                            crate::block_validation::required_ingress_proofs_total(
                                &self.inner().config.consensus.hardforks,
                                current_timestamp.to_secs(),
                                &epoch_snapshot,
                            ),
                        ),
                    },
                    // Term Submit Ledger
                    DataTransactionLedger {
                        ledger_id: DataLedger::Submit.into(),
                        tx_root: DataTransactionLedger::compute_tx_root(
                            DataLedger::Submit.get_id(),
                            &mempool_bundle.submit_txs,
                            chunk_size,
                        )
                        .map_err(BlockProductionError::recoverable("invalid_tx_entry"))?,
                        tx_ids: H256List(
                            mempool_bundle
                                .submit_txs
                                .iter()
                                .map(|t| t.id)
                                .collect::<Vec<_>>(),
                        ),
                        total_chunks: submit_total_chunks,
                        expires: Some(
                            self.inner()
                                .config
                                .consensus
                                .epoch
                                .submit_ledger_epoch_length,
                        ),
                        proofs: None,
                        required_proof_count: None,
                    },
                ];
                if let Some(cascade) = &cascade {
                    let one_year_total_chunks = ledger_total_chunks(
                        prev_block_header
                            .data_ledgers
                            .iter()
                            .find(|l| l.ledger_id == DataLedger::OneYear as u32)
                            .map(|l| l.total_chunks)
                            .unwrap_or(0),
                        &mempool_bundle.one_year_txs,
                        chunk_size,
                    )?;
                    let thirty_day_total_chunks = ledger_total_chunks(
                        prev_block_header
                            .data_ledgers
                            .iter()
                            .find(|l| l.ledger_id == DataLedger::ThirtyDay as u32)
                            .map(|l| l.total_chunks)
                            .unwrap_or(0),
                        &mempool_bundle.thirty_day_txs,
                        chunk_size,
                    )?;

                    ledgers.push(DataTransactionLedger {
                        ledger_id: DataLedger::OneYear.into(),
                        tx_root: DataTransactionLedger::compute_tx_root(
                            DataLedger::OneYear.get_id(),
                            &mempool_bundle.one_year_txs,
                            chunk_size,
                        )
                        .map_err(BlockProductionError::recoverable("invalid_tx_entry"))?,
                        tx_ids: H256List(
                            mempool_bundle
                                .one_year_txs
                                .iter()
                                .map(|t| t.id)
                                .collect::<Vec<_>>(),
                        ),
                        total_chunks: one_year_total_chunks,
                        expires: Some(cascade.one_year_epoch_length),
                        proofs: None,
                        required_proof_count: None,
                    });
                    ledgers.push(DataTransactionLedger {
                        ledger_id: DataLedger::ThirtyDay.into(),
                        tx_root: DataTransactionLedger::compute_tx_root(
                            DataLedger::ThirtyDay.get_id(),
                            &mempool_bundle.thirty_day_txs,
                            chunk_size,
                        )
                        .map_err(BlockProductionError::recoverable("invalid_tx_entry"))?,
                        tx_ids: H256List(
                            mempool_bundle
                                .thirty_day_txs
                                .iter()
                                .map(|t| t.id)
                                .collect::<Vec<_>>(),
                        ),
                        total_chunks: thirty_day_total_chunks,
                        expires: Some(cascade.thirty_day_epoch_length),
                        proofs: None,
                        required_proof_count: None,
                    });
                }
                ledgers
            },
            evm_block_hash,
            vdf_limiter_info: VDFLimiterInfo::new(
                solution,
                prev_block_header,
                steps,
                &self.inner().config,
            ),
            oracle_irys_price: ema_calculation.oracle_price_for_block_inclusion,
            ema_irys_price: ema_calculation.ema,
            treasury: final_treasury,
        };
        let mut irys_block = match produced_header_version(consensus_context.fission()) {
            ProducedHeaderVersion::V1 => IrysBlockHeader::V1(header),
            ProducedHeaderVersion::V2 => IrysBlockHeader::V2(header),
        };

        // Validators reject a header whose signed bytes fit more than one value;
        // the producer must emit the one form they accept.
        debug_assert_eq!(block_header_fields_are_canonical(&irys_block), Ok(()));

        // Sign the complete canonical header and set its block hash.
        let block_signer = self.inner().config.irys_signer();
        block_signer
            .sign_block_header(&mut irys_block)
            .map_err(BlockProductionError::irrecoverable)?;

        // Build BlockTransactions from the mempool bundle.
        // Clear internal metadata (promoted_height, included_height) on both data
        // and commitment txs so block contents match wire format — metadata is
        // mempool-internal state and must not leak into produced blocks.
        let mut all_data_txs = Vec::new();
        all_data_txs.extend(mempool_bundle.submit_txs);
        all_data_txs.extend(mempool_bundle.one_year_txs);
        all_data_txs.extend(mempool_bundle.thirty_day_txs);
        all_data_txs.extend(mempool_bundle.publish_txs.txs);
        for tx in &mut all_data_txs {
            *tx.metadata_mut() = Default::default();
        }
        let mut commitment_txs = mempool_bundle.commitment_txs;
        for tx in &mut commitment_txs {
            *tx.metadata_mut() = Default::default();
        }

        let block_body = BlockBody {
            block_hash: irys_block.block_hash,
            commitment_transactions: commitment_txs,
            data_transactions: all_data_txs,
        };

        let sealed_block = IrysSealedBlock::new(
            irys_block,
            block_body,
            self.inner().config.consensus.chain_id,
        )
        .map_err(BlockProductionError::irrecoverable)?;

        Ok(Some((Arc::new(sealed_block), stats)))
    }

    #[tracing::instrument(level = "trace", skip_all, err)]
    async fn broadcast_block(
        &self,
        block: Arc<IrysSealedBlock>,
        stats: Option<AdjustmentStats>,
        eth_built_payload: &EthBuiltPayload,
    ) -> Result<Option<Arc<IrysSealedBlock>>, BlockProductionError> {
        let mut is_difficulty_updated = false;
        let block_header = block.header();

        if let Some(stats) = stats {
            if stats.is_adjusted {
                info!(
                    "🧊 block_time: {:?} is {}% off the target block_time of {:?} and above the minimum threshold of {:?}%, adjusting difficulty. ",
                    stats.actual_block_time,
                    stats.percent_different,
                    stats.target_block_time,
                    stats.min_threshold
                );
                info!(
                    block.max_difficulty = ?U256::MAX,
                    block.previous_cumulative_diff = ?block_header.previous_cumulative_diff,
                    block.current_diff = ?block_header.diff,
                    "Difficulty data",
                );
                is_difficulty_updated = true;
            } else {
                info!(
                    "🧊 block_time: {:?} is {}% off the target block_time of {:?} and below the minimum threshold of {:?}%. No difficulty adjustment.",
                    stats.actual_block_time,
                    stats.percent_different,
                    stats.target_block_time,
                    stats.min_threshold
                );
            }
        }

        // Block discovery gossips the header only after `handle_block`
        // succeeds, so a block that fails here was never published and
        // dropping it is safe. Pre-validation rejects a bad block before it
        // enters the tree. After the block enters the tree, validation
        // scheduling or the reply to block discovery can still fail; the block
        // then stays in the tree but is not gossiped.
        if let Err(e) = self
            .inner()
            .block_discovery
            .handle_block(block.clone(), false)
            .await
        {
            error!(
                block.hash = %block_header.block_hash,
                block.height = block_header.height,
                block.parent = %block_header.previous_block_hash,
                block.solution_hash = %block_header.solution_hash,
                "Newly produced block failed block discovery: {:?}",
                e
            );
            return Err(classify_own_block_discovery_error(e, block_header));
        }

        // Gossip the EVM payload
        let execution_payload_gossip_data =
            GossipBroadcastMessageV2::from(eth_built_payload.block().clone());
        if let Err(payload_broadcast_error) = self
            .inner()
            .service_senders
            .gossip_broadcast
            .send_traced(execution_payload_gossip_data)
        {
            error!(
                block.hash = ?block.header().block_hash,
                block.height = ?block.header().height,
                payload.hash = ?eth_built_payload.block().hash(),
                "Failed to broadcast execution payload: {:?}",
                payload_broadcast_error
            );
        }

        if is_difficulty_updated {
            self.inner()
                .mining_broadcaster
                .send_difficulty(BroadcastDifficultyUpdate(Arc::clone(block.header())));
        }

        info!(
            block.height = ?block.header().height,
            block.hash = ?block.header().block_hash(),
            block.timestamp_ms = block.header().timestamp.as_millis(),
            "Finished producing block",
        );

        Ok(Some(block.clone()))
    }

    /// Full reward-curve amount of the block on top of `prev_block_header`,
    /// before the PoA-kind split.
    fn block_reward(
        &self,
        prev_block_header: &IrysBlockHeader,
    ) -> Result<Amount<irys_types::storage_pricing::phantoms::Irys>, eyre::Error> {
        let inner = self.inner();
        full_block_reward(
            &inner.reward_curve,
            inner.config.consensus.difficulty_adjustment.block_time,
            prev_block_header.height(),
        )
    }

    async fn get_ema_price(
        &self,
        parent_block: &IrysBlockHeader,
        parent_block_ema_snapshot: &EmaSnapshot,
        block_timestamp: UnixTimestampMs,
    ) -> eyre::Result<ExponentialMarketAvgCalculation> {
        let oracle_irys_price = match self.inner().price_oracle.current_snapshot() {
            Ok((fresh_price, oracle_updated_at)) => choose_oracle_price(
                parent_block.timestamp.to_secs(),
                parent_block.oracle_irys_price,
                fresh_price,
                oracle_updated_at,
            ),

            Err(irys_price_oracle::PriceOracleError::NoOraclesConfigured) => {
                // No oracles configured — carry forward the parent block's price.
                tracing::debug!(
                    parent_price = %parent_block.oracle_irys_price,
                    "no oracle available, reusing parent block price"
                );
                parent_block.oracle_irys_price
            }
        };

        // The rules of the block being produced, which can be on the other side
        // of Delta activation from its parent.
        let ema_rules = self
            .inner()
            .config
            .consensus
            .ema_rules_at(block_timestamp.to_secs());
        let ema_calculation = parent_block_ema_snapshot.calculate_ema_for_new_block(
            parent_block,
            oracle_irys_price,
            &ema_rules,
        );

        Ok(ema_calculation)
    }

    #[tracing::instrument(level = "trace", skip_all, err)]
    async fn get_mempool_txs(
        &self,
        prev_block_header: &IrysBlockHeader,
        block_timestamp: UnixTimestampMs,
    ) -> Result<MempoolTxsBundle, crate::tx_selector::TxSelectorError> {
        // Fetch mempool once
        let mut mempool_txs = self
            .fetch_best_mempool_txs(prev_block_header, block_timestamp)
            .await?;
        let submit_tx_ids_used_for_offsets = mempool_txs
            .submit_tx
            .iter()
            .map(|tx| tx.id)
            .collect::<Vec<_>>();
        // Sort txs to be of deterministic order
        mempool_txs
            .submit_tx
            .sort_by(irys_types::DataTransactionHeader::compare_tx);
        mempool_txs
            .one_year_tx
            .sort_by(irys_types::DataTransactionHeader::compare_tx);
        mempool_txs
            .thirty_day_tx
            .sort_by(irys_types::DataTransactionHeader::compare_tx);
        mempool_txs.commitment_tx.sort();

        let block_height = prev_block_header.height + 1;
        let is_epoch = self.is_epoch_block(block_height);

        // Fetch epoch snapshot (needed for reward address resolution)
        let (parent_epoch_snapshot, parent_commitment_snapshot) =
            self.fetch_parent_snapshots(prev_block_header)?;

        // While Fission is scheduled but not yet active on this branch, blocks
        // must keep the data ledgers empty (validators enforce the same rule),
        // so activation block E can never fail `NonEmptyLedgers`. The
        // transactions stay in the mempool until activation.
        if parent_epoch_snapshot
            .consensus_context()
            .pending_activation()
        {
            mempool_txs.submit_tx.clear();
            mempool_txs.one_year_tx.clear();
            mempool_txs.thirty_day_tx.clear();
            mempool_txs.publish_tx = PublishLedgerWithTxs::default();
        }

        let sealed_submit_tx_ids = mempool_txs
            .submit_tx
            .iter()
            .map(|tx| tx.id)
            .collect::<Vec<_>>();
        if !submit_order_matches_proof_selection(
            &submit_tx_ids_used_for_offsets,
            &sealed_submit_tx_ids,
            !mempool_txs.publish_tx.txs.is_empty(),
        ) {
            error!(
                ?submit_tx_ids_used_for_offsets,
                ?sealed_submit_tx_ids,
                "Submit order changed after ingress proof selection; dropping block attempt"
            );
            return Err(eyre!(
                "sealed Submit order does not match the order used for ingress proof selection"
            )
            .into());
        }

        if !is_epoch {
            // Filter commitments by version using block timestamp
            self.inner()
                .config
                .consensus
                .hardforks
                .retain_valid_commitment_versions(
                    &mut mempool_txs.commitment_tx,
                    block_timestamp.to_secs(),
                );

            // Filter UpdateRewardAddress by Borealis activation
            if !self
                .inner()
                .config
                .consensus
                .hardforks
                .is_update_reward_address_allowed_for_epoch(&parent_epoch_snapshot)
            {
                mempool_txs.commitment_tx.retain(|tx| {
                    !matches!(
                        tx.commitment_type(),
                        irys_types::CommitmentTypeV2::UpdateRewardAddress { .. }
                    )
                });
            }

            debug!(
                block.height = block_height,
                custom.commitment_ids = ?mempool_txs
                    .commitment_tx
                    .iter()
                    .map(CommitmentTransaction::id)
                    .collect::<Vec<_>>(),
                "Selected best mempool txs"
            );
            return Ok(self.build_non_epoch_bundle(mempool_txs, parent_epoch_snapshot));
        }

        // =====
        // ONLY EPOCH BLOCK PROCESSING
        // =====

        let aggregated_miner_fees = self
            .calculate_expired_ledger_fees(
                &parent_epoch_snapshot,
                block_height,
                block_timestamp,
                prev_block_header,
                &mempool_txs,
            )
            .await?;

        let commitment_refund_events = self.derive_unpledge_refunds(&parent_commitment_snapshot)?;
        // Commitment-refund snapshot invariants prove the local snapshot is
        // corrupt — surfaces as `TxSelectorError::CommitmentRefund` and
        // ultimately `BlockProductionError::Irrecoverable`. The validator-side
        // mapping in `block_validation.rs` classifies them as node faults.
        let unstake_refund_events =
            crate::commitment_refunds::derive_unstake_refunds_from_snapshot(
                &parent_commitment_snapshot,
                &self.inner().config.consensus,
            )?;

        // note: we do not filter txs by version for epoch blocks
        let commitment_txs = parent_commitment_snapshot.get_epoch_commitments();

        Ok(MempoolTxsBundle {
            // on epoch blocks we don't bill the end-user
            commitment_txs,
            commitment_txs_to_bill: vec![],
            submit_txs: mempool_txs.submit_tx,
            one_year_txs: mempool_txs.one_year_tx,
            thirty_day_txs: mempool_txs.thirty_day_tx,
            publish_txs: mempool_txs.publish_tx,
            aggregated_miner_fees,
            commitment_refund_events,
            unstake_refund_events,
            epoch_snapshot: parent_epoch_snapshot,
        })
    }

    fn is_epoch_block(&self, height: u64) -> bool {
        height.is_multiple_of(self.inner().config.consensus.epoch.num_blocks_in_epoch)
    }

    #[tracing::instrument(level = "trace", skip_all, err)]
    async fn fetch_best_mempool_txs(
        &self,
        prev_block_header: &IrysBlockHeader,
        block_timestamp: UnixTimestampMs,
    ) -> Result<MempoolTxs, crate::tx_selector::TxSelectorError> {
        // NC-0042 §4b: the tx selector drops any publish candidate whose Submit
        // -ledger storage has expired as of the block we're about to produce
        // (`expired_submit_range` once, then `submit_tx_expired` per candidate), so
        // the producer never both promotes and refunds the same tx (panic) or
        // promotes a tx that was refunded in an earlier block (silent cross-block
        // double-pay). It resolves that from `block_index` + the parent epoch
        // snapshot — the same inputs the refund walk uses.
        let ctx = crate::tx_selector::TxSelectionContext {
            block_tree: &self.inner().block_tree_guard,
            db: &self.inner().db,
            reth_adapter: &self.inner().reth_node_adapter,
            config: &self.inner().config,
            mempool_state: self.inner().mempool_guard.atomic_state(),
            chunk_ingress_state: &self.inner().chunk_ingress_state,
            block_index: &self.inner().block_index,
            mempool_guard: &self.inner().mempool_guard,
        };
        crate::tx_selector::select_best_txs(
            prev_block_header.block_hash,
            block_timestamp.to_secs(),
            &ctx,
        )
        .await
    }

    #[tracing::instrument(level = "trace", skip_all, err)]
    fn fetch_parent_snapshots(
        &self,
        prev_block_header: &IrysBlockHeader,
    ) -> eyre::Result<(Arc<EpochSnapshot>, Arc<CommitmentSnapshot>)> {
        let read = self.inner().block_tree_guard.read();
        let epoch = read
            .get_epoch_snapshot(&prev_block_header.block_hash)
            .ok_or_eyre("parent blocks epoch snapshot must be available")?;
        let commit = read
            .get_commitment_snapshot(&prev_block_header.block_hash)
            .map_err(|e| {
                eyre!(
                    "Could not find commitment snapshot for current epoch: {}",
                    e
                )
            })?;
        Ok((epoch, commit))
    }

    #[tracing::instrument(level = "trace", skip_all)]
    fn build_commitment_ledger_epoch(
        &self,
        commit_snapshot: &CommitmentSnapshot,
    ) -> SystemTransactionLedger {
        let mut txids = H256List::new();
        let commitments = commit_snapshot.get_epoch_commitments();
        for tx in commitments.iter() {
            txids.push(tx.id());
        }
        debug!(
            custom.tx_count = commitments.len(),
            "Producing epoch rollup for commitment ledger"
        );
        SystemTransactionLedger {
            ledger_id: SystemLedger::Commitment.into(),
            tx_ids: txids,
        }
    }

    #[tracing::instrument(level = "trace", skip_all)]
    fn derive_unpledge_refunds(
        &self,
        commit_snapshot: &CommitmentSnapshot,
    ) -> Result<Vec<UnpledgeRefundEvent>, crate::commitment_refunds::CommitmentRefundError> {
        // Producer treats commitment-refund snapshot invariants as local
        // corruption (see comment on the call site at `get_mempool_txs`); the
        // validator-side mapping in `block_validation.rs` classifies them as
        // node faults.
        crate::commitment_refunds::derive_unpledge_refunds_from_snapshot(
            commit_snapshot,
            &self.inner().config.consensus,
        )
    }

    fn build_non_epoch_bundle(
        &self,
        mempool_txs: MempoolTxs,
        epoch_snapshot: Arc<EpochSnapshot>,
    ) -> MempoolTxsBundle {
        MempoolTxsBundle {
            commitment_txs_to_bill: mempool_txs.commitment_tx.clone(),
            commitment_txs: mempool_txs.commitment_tx,
            submit_txs: mempool_txs.submit_tx,
            one_year_txs: mempool_txs.one_year_tx,
            thirty_day_txs: mempool_txs.thirty_day_tx,
            publish_txs: mempool_txs.publish_tx,
            aggregated_miner_fees: LedgerExpiryBalanceDelta::default(),
            commitment_refund_events: Vec::new(),
            unstake_refund_events: Vec::new(),
            epoch_snapshot,
        }
    }

    #[tracing::instrument(level = "trace", skip_all, err)]
    async fn get_evm_block(
        &self,
        prev_block_header: &IrysBlockHeader,
    ) -> Result<reth_ethereum_primitives::Block, BlockProductionError> {
        use reth::providers::BlockReader as _;

        let parent = {
            let mut attempts = 0;
            loop {
                if attempts > 50 {
                    break None;
                }
                // NOTE: using BlockReader trait will only read the block from the existing reth instance.
                // whereas, if we use the reth rpc, it will fetch the block from reth peers (not what we want)!
                let result = self
                    .inner()
                    .reth_provider
                    .block(BlockHashOrNumber::Hash(prev_block_header.evm_block_hash))
                    .map_err(BlockProductionError::recoverable(
                        "parent_evm_block_unavailable",
                    ))?;
                match result {
                    Some(block) => {
                        info!(
                            "Got parent EVM block {} after {} attempts",
                            &prev_block_header.evm_block_hash, &attempts
                        );
                        break Some(block);
                    }
                    None => {
                        attempts += 1;
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                }
            }
        }
        .ok_or_else(|| BlockProductionError::Recoverable {
            reason: "parent_evm_block_unavailable",
            source: eyre!(
                "parent EVM block {} for height {} not found in Reth",
                prev_block_header.evm_block_hash,
                prev_block_header.height
            ),
        })?;
        // TODO: fix genesis hash computation when using init-state (persist modified chainspec?)
        // for now we just skip the check for the genesis block
        if prev_block_header.height > 0 {
            let computed_parent_evm_hash = parent.header.hash_slow();
            // Reth returned a block under a hash that block does not have: the
            // local EL store is inconsistent, and validation reads the same store.
            if computed_parent_evm_hash != prev_block_header.evm_block_hash {
                return Err(BlockProductionError::Irrecoverable {
                    source: eyre!(
                        "reth parent block hash mismatch for height {} - computed {} got {}",
                        &prev_block_header.height,
                        &computed_parent_evm_hash,
                        &prev_block_header.evm_block_hash
                    ),
                });
            }
        }
        Ok(parent)
    }

    /// Calculates the aggregated fees owed to miners when data ledgers expire.
    ///
    /// Delegates to the dedicated ledger_expiry module for processing.
    /// Processes Submit ledger (with promotion/perm_fee refund) and, when Cascade
    /// is active, also OneYear and ThirtyDay ledgers (no promotion expected).
    async fn calculate_expired_ledger_fees(
        &self,
        parent_epoch_snapshot: &EpochSnapshot,
        block_height: u64,
        block_timestamp: UnixTimestampMs,
        prev_block_header: &IrysBlockHeader,
        mempool_txs: &MempoolTxs,
    ) -> Result<LedgerExpiryBalanceDelta, ledger_expiry::LedgerExpiryError> {
        let chunk_size = self.inner().config.consensus.chunk_size;
        // Cascade status of THIS block (its own timestamp — the value
        // `perform_epoch_tasks` reads to gate the `touch_active_ledger_slots` that
        // rescues slots written this epoch). Gates the write-window exclusion, and
        // must NOT be the parent-snapshot helper `cascade_for_epoch`
        // below, which lags by an epoch at the activation boundary.
        let cascade_for_block = self
            .inner()
            .config
            .consensus
            .hardforks
            .cascade_for_block(block_timestamp.to_secs());
        let cascade_for_epoch = self
            .inner()
            .config
            .consensus
            .hardforks
            .cascade_for_epoch(parent_epoch_snapshot);

        // The producer's per-ledger `total_chunks` at this block = parent total +
        // chunks added by this block's selected txs. This is the exact value that
        // lands in the block header (see produce_block_*), so the validator — which
        // reads it from that header — settles the identical expiring set.
        // Overflow drops this solution. A later selection can add fewer
        // chunks. A saturated total would settle the wrong slots. The
        // validator still rejects the overflow. Term
        // ledgers are settled only while Cascade is active for the epoch.
        // Their txs are not in the block otherwise, so a bad term tx must not
        // drop the attempt here.
        let chunk_total = |ledger: DataLedger, txs: &[DataTransactionHeader]| {
            checked_expiry_ledger_total(
                prev_block_header.ledger_total_chunks(ledger),
                txs,
                chunk_size,
                ledger,
            )
        };
        let submit_total = chunk_total(DataLedger::Submit, &mempool_txs.submit_tx)?;
        let (one_year_total, thirty_day_total) = if cascade_for_epoch.is_active() {
            (
                chunk_total(DataLedger::OneYear, &mempool_txs.one_year_tx)?,
                chunk_total(DataLedger::ThirtyDay, &mempool_txs.thirty_day_tx)?,
            )
        } else {
            (
                prev_block_header.ledger_total_chunks(DataLedger::OneYear),
                prev_block_header.ledger_total_chunks(DataLedger::ThirtyDay),
            )
        };
        // The fee walk does not settle Publish.
        let publish_total = prev_block_header.ledger_total_chunks(DataLedger::Publish);
        ledger_expiry::calculate_all_expired_ledger_fees(
            parent_epoch_snapshot,
            prev_block_header,
            block_height,
            &self.inner().config,
            &self.inner().block_index,
            &self.inner().block_tree_guard,
            &self.inner().mempool_guard,
            &self.inner().db,
            cascade_for_block,
            cascade_for_epoch,
            |ledger| match ledger {
                DataLedger::Submit => submit_total,
                DataLedger::OneYear => one_year_total,
                DataLedger::ThirtyDay => thirty_day_total,
                DataLedger::Publish => publish_total,
            },
        )
        .in_current_span()
        .await
    }
}

/// Chooses between parent block price and fresh oracle price for EMA calculation.
///
/// Oracle prices are preferred if they were updated within the last 3 minutes,
/// accounting for typical reporting delays from oracle providers.
#[inline]
#[tracing::instrument(level = "trace", skip_all)]
fn choose_oracle_price(
    parent_ts: UnixTimestamp,
    parent_price: IrysTokenPrice,
    oracle_price: IrysTokenPrice,
    oracle_updated_at: UnixTimestamp,
) -> IrysTokenPrice {
    // Allow 3 minutes grace period for oracle prices to account for reporting delays
    const ORACLE_MAX_AGE_SECS: u64 = 3 * 60;

    // Prefer oracle if it was updated within the grace period
    let oracle_is_fresh = parent_ts.as_secs()
        <= oracle_updated_at
            .as_secs()
            .saturating_add(ORACLE_MAX_AGE_SECS);

    let (chosen, source) = if oracle_is_fresh {
        (oracle_price, "oracle_fresh")
    } else {
        (parent_price, "parent_fallback")
    };

    // `oracle_price_is_valid` rejects zero. A 100% safe range would otherwise
    // bound 0 to 0 and the producer would include a price it then rejects.
    let (chosen, source) = if chosen.amount.is_zero() {
        tracing::warn!(
            parent_price = %parent_price,
            oracle_price = %oracle_price,
            "oracle price is zero; using parent price so the block passes prevalidation"
        );
        (parent_price, "parent_zero_oracle")
    } else {
        (chosen, source)
    };

    tracing::debug!(
        parent_secs = parent_ts.as_secs(),
        oracle_secs = oracle_updated_at.as_secs(),
        parent_price = %parent_price,
        oracle_price = %oracle_price,
        chosen_price = %chosen,
        source,
        "selected oracle price for EMA calculation"
    );

    chosen
}

/// Applies a produced block to the test block budget.
///
/// The budget (`blocks_remaining_for_test`) counts **canonical height
/// increments** the test still wants, not the raw number of blocks produced.
/// A budget slot is consumed only when the produced block advances to a height
/// not produced before in this mining phase. A second block produced at an
/// already-seen height must not consume a slot: it is the replacement for a
/// block that was published (and counted) but then rejected at prevalidation —
/// under fast autonomous test mining the producer can build a block that
/// re-includes an already-confirmed transaction, which fails prevalidation and
/// is rebuilt at the same height. Counting both would stop production one height
/// short of the target and deadlock `mine_blocks`/`wait_for_block_at_height`.
///
/// Returns the updated `(highest_height_produced, blocks_remaining)`.
fn apply_test_budget_after_production(
    highest_produced: Option<u64>,
    blocks_remaining: u64,
    produced_height: u64,
) -> (Option<u64>, u64) {
    if highest_produced.is_none_or(|highest| produced_height > highest) {
        (Some(produced_height), blocks_remaining.saturating_sub(1))
    } else {
        (highest_produced, blocks_remaining)
    }
}

pub struct ProductionStrategy {
    pub inner: Arc<BlockProducerInner>,
}

impl BlockProdStrategy for ProductionStrategy {
    fn inner(&self) -> &BlockProducerInner {
        &self.inner
    }
}

#[tracing::instrument(level = "trace", skip_all)]
pub async fn current_timestamp(
    prev_block_header: &IrysBlockHeader,
    clock: &irys_types::Clock,
) -> UnixTimestampMs {
    let prev_secs = prev_block_header.timestamp.to_secs();

    // EVM block timestamps are seconds-precision and must be strictly greater
    // than the parent's. Loop until the clock has actually crossed the parent's
    // second, re-checking after each sleep (tokio sleep is monotonic; the clock
    // is wall-clock — never assume one sleep advances it by the wanted amount).
    // With a free-running accelerated clock this normally returns on the first
    // iteration; the sleep is factor-scaled so the wait stays tiny under
    // acceleration and ~sub-second under the real clock.
    loop {
        let now_ms = clock.now_ms().expect("system clock before UNIX epoch");
        if now_ms.to_secs() > prev_secs {
            return now_ms;
        }
        let virtual_wait = 1001 - (now_ms.as_millis() % 1000) as u64;
        let wait = clock.real_duration_for_virtual_ms(virtual_wait);
        info!("Waiting {:.2?} to prevent EVM timestamp overlap", &wait);
        tokio::time::sleep(wait).await;
    }
}

pub use irys_types::calculate_chunks_added;

/// Parent ledger total plus the chunks in `txs`.
///
/// This is the same sum block assembly and validation use. Overflow drops
/// this solution. A later selection can add fewer chunks.
fn checked_expiry_ledger_total(
    parent_total: u64,
    txs: &[DataTransactionHeader],
    chunk_size: u64,
    ledger: DataLedger,
) -> Result<u64, ledger_expiry::LedgerExpiryError> {
    checked_ledger_total_chunks(parent_total, txs, chunk_size).map_err(|error| match error {
        irys_types::data_tree::NotedError::ChunkRangeOverflow { .. } => {
            ledger_expiry::LedgerExpiryError::TotalChunksOverflow { ledger }
        }
        other => ledger_expiry::LedgerExpiryError::Other(eyre!(
            "{ledger:?} chunk total does not fit in u64: {other}"
        )),
    })
}

/// Parent total plus the chunks in `txs`, or a recoverable production failure.
///
/// Overflow and a zero size both drop the attempt. The same sum is what the
/// validator requires in the header.
fn ledger_total_chunks(
    parent_total: u64,
    txs: &[DataTransactionHeader],
    chunk_size: u64,
) -> Result<u64, BlockProductionError> {
    checked_ledger_total_chunks(parent_total, txs, chunk_size).map_err(|error| {
        let reason = match error {
            irys_types::data_tree::NotedError::ChunkRangeOverflow { .. } => {
                "ledger_chunk_total_overflow"
            }
            _ => "invalid_tx_entry",
        };
        BlockProductionError::recoverable(reason)(error)
    })
}

/// Capture post-parent VDF steps `[prev_last + 1 ..= solution.vdf_step - 1]`
/// and verify both `vdf_steps_guard[solution.vdf_step] == solution.seed` and
/// continuity from `prev_block_header.vdf_limiter_info.output` under one read
/// lock. Returns `Ok(None)` if a tail rewrite/re-anchor or fork switch invalidated
/// the solution. When `prev_last` aged past the retained window, reconstructs
/// `(prev_last + 1)..stored_first` on a cancellable `spawn_blocking` worker and
/// verifies continuity at the buffer seam.
async fn capture_post_parent_steps_from_state(
    vdf_steps_guard: &VdfStateReadonly,
    vdf_config: &irys_types::VdfConfig,
    prev_block_header: &IrysBlockHeader,
    solution: &SolutionContext,
) -> Result<Option<H256List>, BlockProductionError> {
    struct CancelOnDrop(Arc<std::sync::atomic::AtomicBool>);
    impl Drop for CancelOnDrop {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }

    let prev_last = prev_block_header.vdf_limiter_info.global_step_number;
    let prev_output = prev_block_header.vdf_limiter_info.output;
    let prev_seed = prev_block_header.vdf_limiter_info.seed;
    let prev_next_seed = prev_block_header.vdf_limiter_info.next_seed;
    let vdf_step = solution.vdf_step;
    let block_height = prev_block_header.height + 1;
    let unavailable = |e: eyre::Report| {
        BlockProductionError::recoverable("vdf_steps_unavailable")(eyre!(
            "VDF steps {}..={} unavailable for block {block_height}: {e:?}",
            prev_last + 1,
            vdf_step
        ))
    };

    enum CapturePlan {
        Fast(H256List),
        Slow {
            stored_first: u64,
            buffered: H256List,
            seam_expected: H256,
        },
    }

    let plan = {
        let guard = vdf_steps_guard.read();
        let Some((stored_first, _)) = guard.stored_window_bounds() else {
            return Err(unavailable(eyre!("VDF step buffer is empty")));
        };
        let current_seed = guard
            .get_steps(ii(vdf_step, vdf_step))
            .map_err(unavailable)?;
        if current_seed.0.first().copied() != Some(solution.seed.0) {
            warn!(
                solution.vdf_step,
                "Skipping stale solution: VDF buffer step no longer matches solution seed"
            );
            return Ok(None);
        }
        // Fast path: parent's output is still in the retained window (or parent
        // is genesis at step 0 with step 1 retained). Verify `buffer[prev_last] ==
        // prev_output` under the same lock so a fork switch cannot splice an old
        // buffer suffix onto a new parent.
        if (prev_last == 0 && stored_first == 1) || (prev_last > 0 && prev_last >= stored_first) {
            if prev_last > 0 {
                let buffered_prev = guard
                    .get_steps(ii(prev_last, prev_last))
                    .map_err(unavailable)?;
                if buffered_prev.0.first().copied() != Some(prev_output) {
                    warn!(
                        prev_last,
                        solution.vdf_step,
                        "Skipping stale solution: VDF buffer disagrees with selected parent output"
                    );
                    return Ok(None);
                }
            }
            let steps = if prev_last + 1 > vdf_step.saturating_sub(1) {
                H256List::new()
            } else {
                guard
                    .get_steps(ii(prev_last + 1, vdf_step - 1))
                    .map_err(unavailable)?
            };
            CapturePlan::Fast(steps)
        } else {
            // Slow path: `prev_last < stored_first <= vdf_step` (either `prev_last`
            // just aged out or a stalled tip aged past `2 * capacity`). Reconstruct
            // `(prev_last + 1)..=stored_first` from `prev_output` and verify the seam.
            let (buffered, seam_expected) = if stored_first < vdf_step {
                let buffered = guard
                    .get_steps(ii(stored_first, vdf_step - 1))
                    .map_err(unavailable)?;
                let seam = buffered.0[0];
                (buffered, seam)
            } else {
                (H256List::new(), solution.seed.0)
            };
            CapturePlan::Slow {
                stored_first,
                buffered,
                seam_expected,
            }
        }
    };

    let (stored_first, buffered, seam_expected) = match plan {
        CapturePlan::Fast(steps) => {
            let rf = vdf_config.reset_frequency as u64;
            let first_boundary = if rf > 0 {
                prev_last.max(1).div_ceil(rf).saturating_mul(rf)
            } else {
                u64::MAX
            };
            if first_boundary >= vdf_step {
                return Ok(Some(steps));
            }
            // Verify each positive reset boundary in `[prev_last .. vdf_step)` folded
            // the seed required by the selected parent and solution step.
            let vdf_config = vdf_config.clone();
            let solution_seed = solution.seed.0;
            let cancel_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let _cancel_guard = CancelOnDrop(Arc::clone(&cancel_flag));
            let valid = tokio::task::spawn_blocking(move || {
                verify_captured_boundary_seeds(
                    &vdf_config,
                    prev_last,
                    prev_output,
                    prev_seed,
                    prev_next_seed,
                    vdf_step,
                    solution_seed,
                    &steps.0,
                    first_boundary,
                    &cancel_flag,
                )
                .then_some(steps)
            })
            .await
            .map_err(|e| unavailable(eyre!("VDF boundary verification task failed: {e}")))?;
            if valid.is_none() {
                warn!(
                    prev_last,
                    vdf_step,
                    "Skipping stale solution: buffered reset boundary used wrong reset seed for selected parent"
                );
            }
            return Ok(valid);
        }
        CapturePlan::Slow {
            stored_first,
            buffered,
            seam_expected,
        } => (stored_first, buffered, seam_expected),
    };
    let vdf_config = vdf_config.clone();
    let solution_seed = solution.seed.0;
    let cancel_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let _cancel_guard = CancelOnDrop(Arc::clone(&cancel_flag));
    let reconstructed = tokio::task::spawn_blocking(move || -> eyre::Result<Option<H256List>> {
        let rf = vdf_config.reset_frequency as u64;
        let mut running = prev_output;
        let mut checkpoints = vec![H256::default(); vdf_config.num_checkpoints_in_vdf_step];
        let prefix_len = usize::try_from(stored_first - (prev_last + 1))?;
        let mut steps = Vec::with_capacity(prefix_len + buffered.0.len() + 1);
        for step in (prev_last + 1)..=stored_first {
            if cancel_flag.load(std::sync::atomic::Ordering::Relaxed) {
                return Ok(None);
            }
            let prev_step = step - 1;
            let reset_seed = if rf > 0 && prev_step > 0 && prev_step.is_multiple_of(rf) {
                irys_vdf::vdf_utils::tip_child_reset_seed(
                    prev_last,
                    prev_seed,
                    prev_next_seed,
                    prev_step,
                    vdf_step,
                    rf,
                )
            } else {
                H256::zero()
            };
            running = irys_vdf::compute_step_into(
                &vdf_config,
                step,
                running,
                reset_seed,
                &mut checkpoints,
            );
            if step < stored_first {
                steps.push(running);
            }
        }
        if running != seam_expected {
            return Ok(None);
        }
        steps.extend_from_slice(&buffered.0);
        if rf > 0 {
            let first_buffered_boundary = stored_first.div_ceil(rf).saturating_mul(rf);
            if first_buffered_boundary < vdf_step
                && !verify_captured_boundary_seeds(
                    &vdf_config,
                    prev_last,
                    prev_output,
                    prev_seed,
                    prev_next_seed,
                    vdf_step,
                    solution_seed,
                    &steps,
                    first_buffered_boundary,
                    &cancel_flag,
                )
            {
                return Ok(None);
            }
        }
        Ok(Some(H256List(steps)))
    })
    .await
    .map_err(|e| unavailable(eyre!("stalled-tip VDF reconstruction task failed: {e}")))?
    .map_err(unavailable)?;

    if reconstructed.is_none() {
        warn!(
            prev_last,
            stored_first,
            vdf_step,
            "Skipping stale solution: reconstructed stalled-tip prefix disagreed at buffer seam"
        );
    }
    Ok(reconstructed)
}

#[expect(clippy::too_many_arguments, reason = "boundary-seed check inputs")]
fn verify_captured_boundary_seeds(
    vdf_config: &irys_types::VdfConfig,
    prev_last: u64,
    prev_output: H256,
    prev_seed: H256,
    prev_next_seed: H256,
    vdf_step: u64,
    solution_seed: H256,
    steps: &[H256],
    first_boundary: u64,
    cancel_flag: &std::sync::atomic::AtomicBool,
) -> bool {
    let rf = vdf_config.reset_frequency as u64;
    if rf == 0 {
        return true;
    }
    let mut checkpoints = vec![H256::default(); vdf_config.num_checkpoints_in_vdf_step];
    for boundary in (first_boundary..vdf_step).step_by(vdf_config.reset_frequency) {
        if cancel_flag.load(std::sync::atomic::Ordering::Relaxed) {
            return false;
        }
        let raw_b = if boundary == prev_last {
            prev_output
        } else {
            let Ok(idx) = usize::try_from(boundary - prev_last - 1) else {
                return false;
            };
            let Some(&h) = steps.get(idx) else {
                return false;
            };
            h
        };
        let post_b = if boundary + 1 == vdf_step {
            solution_seed
        } else {
            let Ok(idx) = usize::try_from(boundary - prev_last) else {
                return false;
            };
            let Some(&h) = steps.get(idx) else {
                return false;
            };
            h
        };
        let expected_seed = irys_vdf::vdf_utils::tip_child_reset_seed(
            prev_last,
            prev_seed,
            prev_next_seed,
            boundary,
            vdf_step,
            rf,
        );
        if irys_vdf::compute_step_into(
            vdf_config,
            boundary + 1,
            raw_b,
            expected_seed,
            &mut checkpoints,
        ) != post_b
        {
            return false;
        }
    }
    true
}

/// Offloaded, hash-cached Fission partition-geometry recall check using the
/// immutable `post_parent_steps` captured once before payload building.
async fn check_solution_fits_partition_geometry(
    solution: &SolutionContext,
    prev_block_header: &IrysBlockHeader,
    parent_epoch_snapshot: &EpochSnapshot,
    block_tree_guard: &BlockTreeReadGuard,
    db: &DatabaseProvider,
    post_parent_steps: &H256List,
    recall_window_cache: &Arc<crate::block_validation::RecallWindowCache>,
) -> eyre::Result<bool> {
    let consensus_context = parent_epoch_snapshot.consensus_context();
    if !consensus_context.resize_configured() {
        return Ok(true);
    }
    let geometry = consensus_context.geometry();
    if solution.vdf_step < geometry.sampling_origin
        || u64::from(solution.chunk_offset) >= geometry.partition_chunks
    {
        warn!(
            solution.vdf_step,
            solution.chunk_offset, "dropping solution outside active partition geometry"
        );
        return Ok(false);
    }
    let count = geometry.recall_ranges();
    let start = irys_efficient_sampling::reset_step_from_origin(
        solution.vdf_step,
        count,
        geometry.sampling_origin,
    )?;
    let prev_last = prev_block_header.vdf_limiter_info.global_step_number;
    let mut seeds = H256List::new();
    if start < solution.vdf_step {
        if start <= prev_last {
            let (parent_owned, tree_guard, db_owned, cache_owned) = (
                prev_block_header.clone(),
                block_tree_guard.clone(),
                db.clone(),
                Arc::clone(recall_window_cache),
            );
            let hist_window = tokio::task::spawn_blocking(move || {
                crate::block_validation::build_fork_local_step_window_arc(
                    &parent_owned,
                    start,
                    &tree_guard,
                    &db_owned,
                    Some(cache_owned.as_ref()),
                )
            })
            .await
            .map_err(|e| eyre!("producer recall-range ancestry task failed: {e}"))?;
            let Some(hist_window) = hist_window else {
                warn!(
                    solution.vdf_step,
                    window.start = start,
                    "recall-range ancestry window unavailable; dropping solution"
                );
                return Ok(false);
            };
            seeds.0.extend_from_slice(&hist_window.0);
        }
        let post_start = (prev_last + 1).max(start);
        if post_start < solution.vdf_step {
            let expected_len = usize::try_from(solution.vdf_step.saturating_sub(prev_last + 1))?;
            if post_parent_steps.0.len() != expected_len {
                warn!(
                    solution.vdf_step,
                    captured = post_parent_steps.0.len(),
                    expected = expected_len,
                    "captured post-parent VDF window mismatch; dropping solution"
                );
                return Ok(false);
            }
            let offset = usize::try_from(post_start - (prev_last + 1))?;
            seeds.0.extend_from_slice(&post_parent_steps.0[offset..]);
        }
    }
    seeds.push(solution.seed.0);
    let expected = u64::try_from(irys_efficient_sampling::get_recall_range(
        usize::try_from(count)?,
        &seeds,
        &solution.partition_hash,
    )?)?;
    let actual = u64::from(solution.chunk_offset) / geometry.recall_chunks;
    if actual != expected {
        warn!(
            solution.vdf_step,
            solution.chunk_offset, expected, actual, "dropping solution from wrong recall range"
        );
        return Ok(false);
    }
    Ok(true)
}

#[cfg(test)]
mod test_budget_tests {
    use super::apply_test_budget_after_production;

    #[test]
    fn advancing_height_consumes_one_slot() {
        let (highest, remaining) = apply_test_budget_after_production(Some(2), 5, 3);
        assert_eq!(highest, Some(3));
        assert_eq!(remaining, 4);
    }

    #[test]
    fn first_block_consumes_one_slot() {
        let (highest, remaining) = apply_test_budget_after_production(None, 6, 1);
        assert_eq!(highest, Some(1));
        assert_eq!(remaining, 5);
    }

    #[test]
    fn replacement_at_same_height_does_not_consume_a_slot() {
        // Already produced height 3; a second block published at height 3 (the
        // replacement for a rejected one) must not spend budget and must not
        // lower the high-water mark.
        let (highest, remaining) = apply_test_budget_after_production(Some(3), 4, 3);
        assert_eq!(highest, Some(3));
        assert_eq!(remaining, 4);
    }

    #[test]
    fn lower_height_does_not_consume_a_slot() {
        let (highest, remaining) = apply_test_budget_after_production(Some(5), 2, 4);
        assert_eq!(highest, Some(5));
        assert_eq!(remaining, 2);
    }

    /// Replays the exact CI deadlock: `mine_blocks(6)` from height 1 (target 7)
    /// where height 3 is produced twice — the first published block was rejected
    /// at prevalidation (duplicate tx) and rebuilt at the same height. With
    /// height-increment accounting the budget reaches 0 only after height 7 is
    /// produced, so the waiting helper observes the target. Counting both
    /// height-3 productions (the old behaviour) would exhaust the budget at
    /// height 6 and hang.
    #[test]
    fn rejected_and_replaced_block_still_reaches_target_height() {
        // produced heights in order, including the rejected-then-replaced height 3
        let produced = [2_u64, 3, 3, 4, 5, 6, 7];
        let mut highest = None;
        let mut remaining = 6_u64;
        let mut max_height_reached_while_budget_positive = 1_u64;

        for h in produced {
            // The real producer only builds while budget > 0 (the gate at the
            // top of the SolutionFound handler); model that here.
            if remaining == 0 {
                break;
            }
            (highest, remaining) = apply_test_budget_after_production(highest, remaining, h);
            max_height_reached_while_budget_positive = h;
        }

        assert_eq!(
            max_height_reached_while_budget_positive, 7,
            "must reach the target height (1 + 6) despite the rejected-and-replaced height 3"
        );
        assert_eq!(remaining, 0, "budget fully spent exactly at the target");
        assert_eq!(highest, Some(7));
    }
}

#[cfg(test)]
mod submit_order_guard_tests {
    use super::submit_order_matches_proof_selection;
    use irys_types::H256;

    #[test]
    fn publish_selection_requires_the_exact_sealed_submit_order() {
        let first = H256::repeat_byte(1);
        let second = H256::repeat_byte(2);

        assert!(submit_order_matches_proof_selection(
            &[first, second],
            &[first, second],
            true,
        ));
        assert!(!submit_order_matches_proof_selection(
            &[first, second],
            &[second, first],
            true,
        ));
        assert!(submit_order_matches_proof_selection(
            &[first, second],
            &[],
            false,
        ));
    }
}

#[cfg(test)]
mod oracle_choice_tests {
    use super::choose_oracle_price;
    use irys_types::{UnixTimestamp, storage_pricing::Amount};
    use rstest::rstest;
    use rust_decimal_macros::dec;

    const MAX_AGE_SECS: u64 = 3 * 60;

    #[rstest]
    // Oracle is more than 3 minutes behind parent - use parent
    #[case::stale_oracle(1000, 1000 - MAX_AGE_SECS - 1, true)]
    // Oracle is exactly at the 3-minute tolerance boundary - still use oracle
    #[case::at_tolerance_boundary(1000, 1000 - MAX_AGE_SECS, false)]
    // Oracle is fresher than parent - definitely use oracle
    #[case::fresher_oracle(100, 200, false)]
    // Both at same second - prefer oracle (authoritative source)
    #[case::equal_timestamps(500, 500, false)]
    // Timestamp near u64::MAX must not overflow - use oracle
    #[case::max_oracle_timestamp(1000, u64::MAX, false)]
    fn choose_oracle_price_scenarios(
        #[case] parent_ts_secs: u64,
        #[case] oracle_ts_secs: u64,
        #[case] expect_parent: bool,
    ) {
        let parent_price = Amount::token(dec!(2.0)).unwrap();
        let oracle_price = Amount::token(dec!(1.0)).unwrap();

        let chosen = choose_oracle_price(
            UnixTimestamp::from_secs(parent_ts_secs),
            parent_price,
            oracle_price,
            UnixTimestamp::from_secs(oracle_ts_secs),
        );

        let expected = if expect_parent {
            parent_price
        } else {
            oracle_price
        };
        assert_eq!(chosen, expected);
    }

    #[test]
    fn fresh_zero_oracle_price_uses_parent() {
        let parent_price = Amount::token(dec!(0.05)).unwrap();
        let oracle_price = Amount::token(dec!(0.0)).unwrap();

        let chosen = choose_oracle_price(
            UnixTimestamp::from_secs(1000),
            parent_price,
            oracle_price,
            UnixTimestamp::from_secs(1000),
        );

        assert_eq!(chosen, parent_price);
        assert!(!chosen.amount.is_zero());
    }
}

#[cfg(test)]
mod current_timestamp_tests {
    use super::current_timestamp;
    use irys_types::{Clock, IrysBlockHeader, TestClock, UnixTimestampMs};
    use std::sync::Arc;
    use std::time::Duration;

    #[tokio::test]
    async fn accelerated_clock_returns_now_past_parent_without_long_sleep() {
        // Anchor ahead of the parent so the free-running clock is already past it.
        let clock = Clock::Test(Arc::new(TestClock::new(1_767_225_600_000, 25)));
        let mut parent = IrysBlockHeader::new_mock_header();
        parent.timestamp = UnixTimestampMs::from_millis(1_767_225_500_000); // 100s before anchor

        let start = std::time::Instant::now();
        let ts = current_timestamp(&parent, &clock).await;

        assert!(ts.to_secs().as_secs() > parent.timestamp.to_secs().as_secs());
        assert!(
            start.elapsed() < Duration::from_millis(500),
            "accelerated path must not do a ~1s real sleep"
        );
    }

    #[tokio::test]
    async fn real_mode_returns_now_when_already_past_parent() {
        let mut parent = IrysBlockHeader::new_mock_header();
        parent.timestamp = UnixTimestampMs::from_millis(1_000); // 1970-ish
        let before = UnixTimestampMs::now().unwrap().as_millis();

        let ts = current_timestamp(&parent, &Clock::Real).await;

        assert!(ts.as_millis() >= before);
        assert!(ts.to_secs().as_secs() > parent.timestamp.to_secs().as_secs());
    }
}

#[cfg(test)]
mod shadow_tx_presence_tests {
    use super::{B256, BlockProductionError, ensure_payload_starts_with_shadow_txs};

    #[test]
    fn payload_missing_a_shadow_tx_is_a_recoverable_error() {
        let (a, b, pool) = (
            B256::repeat_byte(1),
            B256::repeat_byte(2),
            B256::repeat_byte(3),
        );
        ensure_payload_starts_with_shadow_txs(&[a, b, pool], &[a, b]).expect("all present");
        ensure_payload_starts_with_shadow_txs(&[pool], &[]).expect("none expected");
        for built in [vec![a, pool], vec![b, a], vec![]] {
            let err = ensure_payload_starts_with_shadow_txs(&built, &[a, b]).unwrap_err();
            assert!(matches!(
                err,
                BlockProductionError::Recoverable {
                    reason: "payload_missing_shadow_tx",
                    ..
                }
            ));
        }
    }
}

#[cfg(test)]
mod tx_path_poa_tests {
    use super::{BlockProdStrategy, BlockProducerInner, ProducedHeaderVersion, assemble_poa};
    use crate::block_validation::{PreValidationError, poa_fields_are_canonical};
    use irys_types::{
        H256,
        block_production::{SolutionContext, TxPathJob, TxPathSource},
    };

    #[test]
    fn failed_derive_does_not_build_a_poa() {
        let job = TxPathJob::finished(Err(eyre::eyre!("header missing at height 3")));
        let solution = SolutionContext {
            tx_path: TxPathSource::Derive(job),
            data_path: Some(vec![1, 2, 3]),
            chunk: vec![4, 5],
            solution_hash: H256::repeat_byte(0x11),
            ..SolutionContext::default()
        };
        let built =
            assemble_poa(&solution, Some(1), ProducedHeaderVersion::V1).expect("a drop is Ok");
        assert!(built.is_none());
    }

    #[test]
    fn derive_result_is_reused_by_a_second_build() {
        let job = TxPathJob::finished(Ok(vec![1, 2, 3, 4]));
        let solution = SolutionContext {
            tx_path: TxPathSource::Derive(job),
            chunk: vec![9],
            ..SolutionContext::default()
        };
        let (first, _) = assemble_poa(&solution, None, ProducedHeaderVersion::V1)
            .expect("ok")
            .expect("path");
        let (second, _) = assemble_poa(&solution, None, ProducedHeaderVersion::V1)
            .expect("ok")
            .expect("path");
        assert_eq!(first.tx_path.expect("first").0, vec![1, 2, 3, 4]);
        assert_eq!(second.tx_path.expect("second").0, vec![1, 2, 3, 4]);
    }

    #[test]
    // MDBX-SUBMODULE-INDEX: delete this test with Stored(Some). Capacity still uses Stored(None), which carries no bytes.
    fn stored_path_is_copied_into_the_poa() {
        let bytes = vec![9, 8, 7];
        let solution = SolutionContext {
            tx_path: TxPathSource::Stored(Some(bytes.clone())),
            data_path: Some(vec![1]),
            chunk: vec![2],
            ..SolutionContext::default()
        };
        let (poa, _) = assemble_poa(&solution, None, ProducedHeaderVersion::V1)
            .expect("ok")
            .expect("poa");
        assert_eq!(poa.tx_path.expect("tx path").0, bytes);
    }

    fn assembled_poa_check(
        tx_path: Option<Vec<u8>>,
        data_path: Option<Vec<u8>>,
        ledger_id: Option<u32>,
    ) -> Result<(), PreValidationError> {
        let solution = SolutionContext {
            tx_path: TxPathSource::Stored(tx_path),
            data_path,
            chunk: vec![3],
            ..SolutionContext::default()
        };
        let (poa, _) = assemble_poa(&solution, ledger_id, ProducedHeaderVersion::V1)
            .expect("ok")
            .expect("poa");
        poa_fields_are_canonical(&poa)
    }

    /// A data solution whose partition has no ledger in the parent epoch snapshot
    /// gives a PoA that block validation rejects, so the producer drops it. A
    /// capacity PoA (no paths) and a data PoA with its ledger id are kept.
    #[test]
    fn data_poa_without_ledger_id_is_detected() {
        assert_eq!(
            assembled_poa_check(Some(vec![1]), Some(vec![2]), None),
            Err(PreValidationError::PoALedgerIdMissing)
        );
        assert_eq!(
            assembled_poa_check(Some(vec![1]), Some(vec![2]), Some(1)),
            Ok(())
        );
        assert_eq!(assembled_poa_check(None, None, None), Ok(()));
        assert_eq!(assembled_poa_check(None, None, Some(1)), Ok(()));
    }

    /// Runs `create_poa_data` only: `inner()` is never read.
    struct PoaOnly;

    #[async_trait::async_trait]
    impl BlockProdStrategy for PoaOnly {
        fn inner(&self) -> &BlockProducerInner {
            unreachable!("create_poa_data reads only the overridden methods")
        }

        fn note_tx_path_streak(&self, _built: bool) {}
    }

    /// `create_poa_data` keeps the honest forms and drops a PoA that block
    /// validation rejects.
    #[rstest::rstest]
    #[case::capacity(None, None, None, true)]
    #[case::entropy_on_data_partition(None, None, Some(1), true)]
    #[case::data(Some(vec![1]), Some(vec![2]), Some(1), true)]
    #[case::paths_without_ledger(Some(vec![1]), Some(vec![2]), None, false)]
    #[case::only_tx_path(Some(vec![1]), None, Some(1), false)]
    #[case::only_data_path(None, Some(vec![2]), Some(1), false)]
    #[case::empty_tx_path(Some(vec![]), Some(vec![2]), Some(1), false)]
    #[case::empty_data_path(Some(vec![1]), Some(vec![]), Some(1), false)]
    #[tokio::test]
    async fn create_poa_data_drops_non_canonical_poa(
        #[case] tx_path: Option<Vec<u8>>,
        #[case] data_path: Option<Vec<u8>>,
        #[case] ledger_id: Option<u32>,
        #[case] kept: bool,
    ) {
        let solution = SolutionContext {
            tx_path: TxPathSource::Stored(tx_path),
            data_path,
            chunk: vec![3],
            ..SolutionContext::default()
        };
        let built = PoaOnly
            .create_poa_data(
                &solution,
                ledger_id,
                irys_types::hardfork_config::Activation::Inactive,
            )
            .await
            .expect("ok");
        assert_eq!(built.is_some(), kept);
    }

    /// A version 2 capacity solution mined on a data partition keeps the PoA
    /// and clears `ledger_id`. Version 1 keeps the id. Validation accepts the
    /// cleared form and rejects the id on version 2.
    #[test]
    fn v2_capacity_solution_from_a_data_partition_clears_ledger_id() {
        let solution = SolutionContext {
            tx_path: TxPathSource::Stored(None),
            data_path: None,
            chunk: vec![3],
            ..SolutionContext::default()
        };
        let (v2_poa, v2_hash) = assemble_poa(&solution, Some(1), ProducedHeaderVersion::V2)
            .expect("ok")
            .expect("kept");
        assert_eq!(v2_poa.ledger_id, None);
        assert!(v2_poa.chunk.is_none());
        assert_eq!(v2_hash, H256(irys_types::hash_sha256(&solution.chunk)));
        assert!(poa_fields_are_canonical(&v2_poa).is_ok());

        let (v1_poa, v1_hash) = assemble_poa(&solution, Some(1), ProducedHeaderVersion::V1)
            .expect("ok")
            .expect("kept");
        assert_eq!(v1_poa.ledger_id, Some(1));
        assert!(v1_poa.chunk.is_some());
        assert_eq!(v1_hash, v2_hash);

        let mut header =
            irys_types::IrysBlockHeader::V2(irys_types::IrysBlockHeaderV1::new_mock_header());
        header.poa = v2_poa;
        assert!(crate::block_validation::block_header_fields_are_canonical(&header).is_ok());

        header.poa.ledger_id = Some(1);
        assert_eq!(
            crate::block_validation::block_header_fields_are_canonical(&header),
            Err(PreValidationError::PoACapacityLedgerId)
        );
    }

    /// A solution with one path, or an empty path, gives a PoA that block
    /// validation rejects, so the producer drops it.
    #[rstest::rstest]
    #[case::only_tx_path(Some(vec![1]), None)]
    #[case::only_data_path(None, Some(vec![2]))]
    #[case::empty_tx_path(Some(vec![]), Some(vec![2]))]
    #[case::empty_data_path(Some(vec![1]), Some(vec![]))]
    fn data_poa_with_non_canonical_paths_is_detected(
        #[case] tx_path: Option<Vec<u8>>,
        #[case] data_path: Option<Vec<u8>>,
    ) {
        assert_eq!(
            assembled_poa_check(tx_path, data_path, Some(1)),
            Err(PreValidationError::PoAPathsNotCanonical)
        );
    }
}

#[cfg(test)]
mod error_classification_tests {
    use super::{
        BlockProductionError, check_new_payload_status, classify_own_block_discovery_error,
        classify_payload_error, classify_shadow_tx_error,
    };
    use crate::block_discovery::{BlockDiscoveryError, BlockDiscoveryInternalError};
    use crate::block_producer::ledger_expiry::LedgerExpiryError;
    use crate::block_validation::PreValidationError;
    use crate::shadow_tx_generator::ShadowTxGenError;
    use crate::tx_selector::TxSelectorError;
    use alloy_rpc_types_engine::PayloadStatusEnum;
    use irys_types::{DataLedger, DataTransactionHeader, H256, IrysBlockHeader, U256};
    use reth::revm::primitives::B256;
    use reth_payload_primitives::PayloadBuilderError;
    use rstest::rstest;

    #[test]
    fn valid_payload_status_is_accepted() {
        assert!(check_new_payload_status(&PayloadStatusEnum::Valid).is_ok());
    }

    #[rstest]
    #[case::syncing(PayloadStatusEnum::Syncing)]
    #[case::accepted(PayloadStatusEnum::Accepted)]
    #[case::invalid(PayloadStatusEnum::Invalid { validation_error: "bad".into() })]
    fn non_valid_payload_status_drops_the_attempt(#[case] status: PayloadStatusEnum) {
        let err = check_new_payload_status(&status).expect_err("only Valid is accepted");
        assert!(
            matches!(
                err,
                BlockProductionError::Recoverable {
                    reason: "payload_not_valid",
                    ..
                }
            ),
            "{err:?}"
        );
    }

    #[test]
    fn missing_parent_payload_error_is_retryable() {
        let err = classify_payload_error(PayloadBuilderError::MissingParentHeader(B256::ZERO));
        assert!(
            matches!(err, BlockProductionError::Retryable { .. }),
            "{err:?}"
        );
    }

    #[test]
    fn other_payload_builder_error_drops_the_attempt() {
        let err = classify_payload_error(PayloadBuilderError::MissingPayload);
        assert!(
            matches!(
                err,
                BlockProductionError::Recoverable {
                    reason: "payload_builder",
                    ..
                }
            ),
            "{err:?}"
        );
    }

    // Expected outcome: `None` stops the node, `Some` is the drop reason.
    #[rstest]
    #[case::cache_poisoned(
        BlockDiscoveryError::BlockValidationError(PreValidationError::CachePoisoned { at: "test" }),
        None
    )]
    #[case::add_block_failed(
        BlockDiscoveryError::BlockValidationError(PreValidationError::AddBlockFailed {
            block_hash: H256::zero(),
            reason: "test".into(),
        }),
        None
    )]
    #[case::validation_service_unreachable(
        BlockDiscoveryError::BlockValidationError(
            PreValidationError::ValidationServiceUnreachable
        ),
        None
    )]
    #[case::discovery_database_error(
        BlockDiscoveryError::InternalError(BlockDiscoveryInternalError::DatabaseError(
            eyre::eyre!("test")
        )),
        None
    )]
    #[case::parent_not_in_cache(
        BlockDiscoveryError::BlockValidationError(PreValidationError::ParentNotInCache {
            parent_hash: H256::zero(),
            expected_height: 1,
        }),
        Some("own_block_rejected")
    )]
    #[case::block_signature_invalid(
        BlockDiscoveryError::BlockValidationError(PreValidationError::BlockSignatureInvalid),
        None
    )]
    #[case::ema_mismatch(
        BlockDiscoveryError::BlockValidationError(PreValidationError::EmaMismatch),
        None
    )]
    #[case::poa_paths_not_canonical(
        BlockDiscoveryError::BlockValidationError(PreValidationError::PoAPathsNotCanonical),
        None
    )]
    #[case::reward_mismatch(
        BlockDiscoveryError::BlockValidationError(PreValidationError::RewardMismatch {
            got: U256::one(),
            expected: U256::zero(),
        }),
        None
    )]
    #[case::invalid_block_height(
        BlockDiscoveryError::InvalidBlockHeight {
            expected: 2,
            got: 3
        },
        None
    )]
    #[case::transaction_id_mismatch(
        BlockDiscoveryError::TransactionIdMismatch {
            expected: H256::zero(),
            actual: H256::repeat_byte(1),
        },
        None
    )]
    #[case::poa_chunk_hash_mismatch(
        BlockDiscoveryError::BlockValidationError(PreValidationError::PoAChunkHashMismatch {
            expected: H256::zero(),
            got: H256::repeat_byte(1),
            ledger_id: None,
            ledger_chunk_offset: None,
        }),
        Some("own_block_rejected")
    )]
    #[case::timestamp_too_far_in_future(
        BlockDiscoveryError::BlockValidationError(PreValidationError::TimestampTooFarInFuture {
            current: 2,
            now: 1,
        }),
        Some("own_block_rejected")
    )]
    #[case::duplicate_transaction(
        BlockDiscoveryError::DuplicateTransaction(H256::zero()),
        Some("own_block_rejected_by_tx")
    )]
    #[case::insufficient_perm_fee(
        BlockDiscoveryError::BlockValidationError(PreValidationError::InsufficientPermFee {
            tx_id: H256::zero(),
            expected: U256::one(),
            actual: U256::zero(),
        }),
        Some("own_block_rejected_by_tx")
    )]
    #[case::previous_block_not_found(
        BlockDiscoveryError::PreviousBlockNotFound {
            previous_block_hash: H256::zero(),
        },
        Some("own_block_rejected")
    )]
    fn own_block_discovery_error_is_fatal_only_for_local_faults(
        #[case] err: BlockDiscoveryError,
        #[case] drop_reason: Option<&'static str>,
    ) {
        let header = IrysBlockHeader::new_mock_header();
        let classified = classify_own_block_discovery_error(err, &header);
        match drop_reason {
            None => assert!(
                matches!(classified, BlockProductionError::Irrecoverable { .. }),
                "{classified:?}"
            ),
            Some(expected) => {
                assert_eq!(classified.reason(), expected, "{classified:?}");
            }
        }
    }

    #[rstest]
    #[case::snapshot_invariant(ShadowTxGenError::SnapshotInvariant("x".into()), true)]
    #[case::snapshot_treasury_underflow(
        ShadowTxGenError::SnapshotTreasuryUnderflow("x".into()),
        true
    )]
    #[case::treasury_arithmetic(ShadowTxGenError::TreasuryArithmetic("x".into()), false)]
    #[case::structural(ShadowTxGenError::Structural("x".into()), false)]
    fn shadow_tx_error_is_fatal_only_for_snapshot_invariants(
        #[case] err: ShadowTxGenError,
        #[case] fatal: bool,
    ) {
        let classified = classify_shadow_tx_error(err);
        if fatal {
            assert!(
                matches!(classified, BlockProductionError::Irrecoverable { .. }),
                "{classified:?}"
            );
        } else {
            assert!(
                matches!(
                    classified,
                    BlockProductionError::Recoverable {
                        reason: "shadow_tx_generation",
                        ..
                    }
                ),
                "{classified:?}"
            );
        }
    }

    #[test]
    fn expiry_total_chunks_overflow_drops_the_attempt() {
        use super::checked_expiry_ledger_total;

        let tx = |data_size: u64| {
            let mut header = DataTransactionHeader::default();
            header.data_size = data_size;
            header
        };
        let assert_overflow = |err: LedgerExpiryError| {
            assert!(matches!(
                err,
                LedgerExpiryError::TotalChunksOverflow {
                    ledger: DataLedger::Submit
                }
            ));
            let classified: BlockProductionError = TxSelectorError::LedgerExpiry(err).into();
            assert!(
                matches!(
                    classified,
                    BlockProductionError::Recoverable {
                        reason: "ledger_chunk_total_overflow",
                        ..
                    }
                ),
                "{classified:?}"
            );
        };

        // Two selected sizes overflow before the parent total is added.
        let selected =
            checked_expiry_ledger_total(0, &[tx(u64::MAX), tx(1)], 1, DataLedger::Submit)
                .unwrap_err();
        assert_overflow(selected);

        // One chunk does not fit on a parent total of `u64::MAX`.
        let parent =
            checked_expiry_ledger_total(u64::MAX, &[tx(1)], 1, DataLedger::Submit).unwrap_err();
        assert_overflow(parent);

        assert_eq!(
            checked_expiry_ledger_total(u64::MAX, &[], 1, DataLedger::Submit).unwrap(),
            u64::MAX
        );
        assert_eq!(
            checked_expiry_ledger_total(u64::MAX - 1, &[tx(1)], 1, DataLedger::Submit).unwrap(),
            u64::MAX
        );
    }

    #[test]
    fn expired_tx_attribution_mismatch_is_irrecoverable() {
        let err: BlockProductionError =
            TxSelectorError::LedgerExpiry(LedgerExpiryError::AttributedTxHeadersMismatch {
                ledger: DataLedger::Submit,
            })
            .into();
        assert!(
            matches!(err, BlockProductionError::Irrecoverable { .. }),
            "{err:?}"
        );
    }

    #[test]
    fn other_ledger_expiry_error_drops_the_attempt() {
        let err: BlockProductionError =
            TxSelectorError::LedgerExpiry(LedgerExpiryError::Other(eyre::eyre!("block missing")))
                .into();
        assert!(
            matches!(
                err,
                BlockProductionError::Recoverable {
                    reason: "ledger_expiry",
                    ..
                }
            ),
            "{err:?}"
        );
    }
}

#[cfg(test)]
mod retry_tests {
    use super::{BlockProdStrategy, BlockProducerInner, BlockProductionError};
    use irys_domain::EmaSnapshot;
    use irys_types::{
        AdjustmentStats, IrysBlockHeader, SealedBlock as IrysSealedBlock,
        block_production::SolutionContext,
    };
    use reth::payload::EthBuiltPayload;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    /// Every attempt fails with a retryable error.
    #[derive(Default)]
    struct AlwaysRetryable {
        attempts: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl BlockProdStrategy for AlwaysRetryable {
        fn inner(&self) -> &BlockProducerInner {
            unreachable!("the retry loop reads only the overridden methods")
        }

        async fn parent_irys_block(&self) -> eyre::Result<(IrysBlockHeader, Arc<EmaSnapshot>)> {
            Ok((
                IrysBlockHeader::new_mock_header(),
                Arc::new(EmaSnapshot::default()),
            ))
        }

        async fn produce_block_with_parent(
            &self,
            _solution: &SolutionContext,
            _prev_block_header: IrysBlockHeader,
            _prev_block_ema_snapshot: Arc<EmaSnapshot>,
        ) -> Result<
            Option<(
                Arc<IrysSealedBlock>,
                Option<AdjustmentStats>,
                EthBuiltPayload,
            )>,
            BlockProductionError,
        > {
            self.attempts.fetch_add(1, Ordering::Relaxed);
            Err(BlockProductionError::Retryable {
                source: eyre::eyre!("parent payload not ready"),
            })
        }
    }

    #[tokio::test]
    async fn retries_exhausted_drops_the_attempt() {
        let strategy = AlwaysRetryable::default();
        let Err(err) = strategy
            .fully_produce_new_block_without_gossip(&SolutionContext::default())
            .await
        else {
            panic!("every attempt fails, so the loop must fail");
        };
        assert!(
            matches!(
                err,
                BlockProductionError::Recoverable {
                    reason: "retries_exhausted",
                    ..
                }
            ),
            "{err:?}"
        );
        assert_eq!(strategy.attempts.load(Ordering::Relaxed), 5);
    }

    /// Producer VDF ancestry & post-parent capture scenarios:
    /// 1. Under Fission geometry, historical steps `[start..=prev_last]` come from
    ///    parent ancestry (cached via `RecallWindowCache`), not a poisoned buffer,
    ///    and multi-step post-parent suffixes use the captured immutable slice.
    /// 2. `capture_post_parent_steps_from_state` drops stale pre-rewrite solutions,
    ///    reconstructs evicted stalled-tip prefixes across reset boundaries, rejects
    ///    seam mismatches, and rejects retained-window parent-output mismatches.
    #[tokio::test]
    async fn producer_vdf_ancestry_and_post_parent_capture_scenarios() {
        use super::{capture_post_parent_steps_from_state, check_solution_fits_partition_geometry};
        use irys_database::{DatabaseProvider, DatabaseProviderTestExt as _};
        use irys_domain::{
            BlockTree, BlockTreeReadGuard, ChainState, CommitmentSnapshot, EpochSnapshot,
        };
        use irys_testing_utils::{IrysBlockHeaderTestExt as _, utils::TempDirBuilder};
        use irys_types::{
            BlockBody, Config, ConsensusConfig, ConsensusOptions, H256, H256List, NodeConfig,
            SealedBlock, UnixTimestamp, block_production::Seed, hardfork_config::Fission,
        };
        use nodit::interval::ii;
        use std::sync::{Arc, RwLock, atomic::AtomicBool};

        // 1. Fission partition-geometry ancestry + captured post-parent suffix.
        let tmp = TempDirBuilder::new().prefix("producer-geom-").build();
        let db = DatabaseProvider::for_testing(tmp.path(), &tmp.path().join("cache")).unwrap();
        let mut consensus = ConsensusConfig::testing();
        consensus.num_chunks_in_partition = 40;
        consensus.num_chunks_in_recall_range = 4;
        consensus.hardforks.fission = Some(Fission::proposed(UnixTimestamp::from_secs(10)));
        let mut node_config = NodeConfig::testing();
        node_config.consensus = ConsensusOptions::Custom(consensus.clone());
        let config = Config::new_with_random_peer_id(node_config);

        let mut genesis = IrysBlockHeader::new_mock_header();
        genesis.height = 0;
        genesis.vdf_limiter_info.global_step_number = 0;
        // Before the 10 s activation, so Fission stays pending past genesis.
        genesis.timestamp = irys_types::UnixTimestampMs::from_millis(0);
        genesis.test_sign();

        let (ancestry_1, ancestry_2, poison_1, step_3, step_4, part) = (
            H256::repeat_byte(0x11),
            H256::repeat_byte(0x22),
            H256::repeat_byte(0xAA),
            H256::repeat_byte(0x33),
            H256::repeat_byte(0x44),
            H256::repeat_byte(0x55),
        );
        let mut parent = IrysBlockHeader::new_mock_header();
        parent.height = 1;
        parent.previous_block_hash = genesis.block_hash;
        parent.vdf_limiter_info.global_step_number = 2;
        parent.vdf_limiter_info.steps = H256List(vec![ancestry_1, ancestry_2]);
        parent.test_sign();

        let epoch_snap = Arc::new(EpochSnapshot::new(genesis.clone(), vec![], &config));
        let mut tree = BlockTree::new(&genesis, consensus);
        let sealed = Arc::new(
            SealedBlock::new(
                parent.clone(),
                BlockBody {
                    block_hash: parent.block_hash,
                    ..Default::default()
                },
                irys_types::ConsensusConfig::testing().chain_id,
            )
            .unwrap(),
        );
        tree.add_common(
            parent.block_hash,
            &sealed,
            Arc::new(CommitmentSnapshot::default()),
            Arc::clone(&epoch_snap),
            EmaSnapshot::genesis(&genesis),
            ChainState::Onchain,
        )
        .unwrap();
        let tree_guard = BlockTreeReadGuard::new(Arc::new(RwLock::new(tree)));
        let parent_epoch = tree_guard
            .read()
            .get_epoch_snapshot(&parent.block_hash)
            .unwrap();
        let geom = epoch_snap.consensus_context().geometry();
        let count = usize::try_from(geom.recall_ranges()).unwrap();
        let recall_of = |steps: Vec<H256>| {
            irys_efficient_sampling::get_recall_range(count, &H256List(steps), &part).unwrap()
        };
        let ancestry_range = recall_of(vec![ancestry_1, ancestry_2, step_3]);
        let poisoned_range = (0x10_u8..=0xFF)
            .find_map(|b| {
                let r = recall_of(vec![poison_1, H256::repeat_byte(b), step_3]);
                (r != ancestry_range).then_some(r)
            })
            .expect("distinct poisoned range");
        let cache = Arc::new(crate::block_validation::RecallWindowCache::new());
        let make_sol = |vdf_step: u64, seed: H256, range_idx: usize| SolutionContext {
            vdf_step,
            seed: Seed(seed),
            partition_hash: part,
            chunk_offset: u32::try_from(range_idx as u64 * geom.recall_chunks).unwrap(),
            ..SolutionContext::default()
        };
        let empty = H256List::new();
        let fits = |sol: SolutionContext, suffix: H256List| {
            let (parent, parent_epoch, tree_guard, db, cache) = (
                parent.clone(),
                Arc::clone(&parent_epoch),
                tree_guard.clone(),
                db.clone(),
                Arc::clone(&cache),
            );
            async move {
                check_solution_fits_partition_geometry(
                    &sol,
                    &parent,
                    &parent_epoch,
                    &tree_guard,
                    &db,
                    &suffix,
                    &cache,
                )
                .await
                .unwrap()
            }
        };
        assert!(fits(make_sol(3, step_3, ancestry_range), empty.clone()).await);
        assert!(!fits(make_sol(3, step_3, poisoned_range), empty).await);
        let step4_range = recall_of(vec![ancestry_1, ancestry_2, step_3, step_4]);
        assert!(fits(make_sol(4, step_4, step4_range), H256List(vec![step_3])).await);

        // 2. Post-parent step capture: stale drop, evicted-prefix reconstruction,
        //    seam mismatch, and retained-window parent-output mismatch.
        let mut nc = NodeConfig::testing();
        let vdf = &mut nc.consensus.get_mut().vdf;
        vdf.reset_frequency = 4;
        vdf.sha_1s_difficulty = 4;
        vdf.num_checkpoints_in_vdf_step = 4;
        let vdf_cfg = Config::new_with_random_peer_id(nc).vdf.clone();

        let (tip_seed, tip_next_seed, tip_output) = (
            H256::repeat_byte(0x11),
            H256::repeat_byte(0x22),
            H256::repeat_byte(0x01),
        );
        let mut cap_parent = IrysBlockHeader::new_mock_header();
        cap_parent.height = 1;
        cap_parent.vdf_limiter_info.global_step_number = 1;
        cap_parent.vdf_limiter_info.output = tip_output;
        cap_parent.vdf_limiter_info.seed = tip_seed;
        cap_parent.vdf_limiter_info.next_seed = tip_next_seed;

        // capacity=3 (`2 * capacity = 6`) evicts steps 2..=6 by step 12.
        let mut state = irys_vdf::state::VdfState::new(3, 1, Arc::new(AtomicBool::new(false)));
        state.store_step(Seed(tip_output), 1);
        let mut running = tip_output;
        let mut cps = vec![H256::default(); vdf_cfg.num_checkpoints_in_vdf_step];
        let mut expected_steps = Vec::new();
        for step in 2..=12_u64 {
            running = irys_vdf::compute_step_into(&vdf_cfg, step, running, tip_next_seed, &mut cps);
            expected_steps.push(running);
            state.store_step(Seed(running), step);
        }
        let guard = irys_vdf::state::VdfStateReadonly::new(Arc::new(RwLock::new(state)));
        assert!(guard.get_steps(ii(2, 11)).is_err());

        let capture = |hdr: &IrysBlockHeader, sol: &SolutionContext| {
            let (guard, vdf_cfg, hdr, sol) =
                (guard.clone(), vdf_cfg.clone(), hdr.clone(), sol.clone());
            async move {
                capture_post_parent_steps_from_state(&guard, &vdf_cfg, &hdr, &sol)
                    .await
                    .unwrap()
            }
        };
        let stale_sol = SolutionContext {
            vdf_step: 12,
            seed: Seed(H256::repeat_byte(0xFF)),
            ..SolutionContext::default()
        };
        assert!(capture(&cap_parent, &stale_sol).await.is_none());

        let valid_sol = SolutionContext {
            vdf_step: 12,
            seed: Seed(*expected_steps.last().unwrap()),
            ..SolutionContext::default()
        };
        assert_eq!(
            capture(&cap_parent, &valid_sol).await.unwrap().0,
            expected_steps[..expected_steps.len() - 1]
        );

        let mut wrong_parent = cap_parent.clone();
        wrong_parent.vdf_limiter_info.output = H256::repeat_byte(0x99);
        assert!(capture(&wrong_parent, &valid_sol).await.is_none());

        for prev_step in [10_u64, 11] {
            let mut fork_parent = cap_parent.clone();
            fork_parent.vdf_limiter_info.global_step_number = prev_step;
            fork_parent.vdf_limiter_info.output = H256::repeat_byte(0xAA);
            assert!(capture(&fork_parent, &valid_sol).await.is_none());
        }

        // Fast-path boundary-seed mismatch: parent at retained boundary 8 matches
        // `buffer[8]` and `valid_sol` matches `buffer[12]`, but `next_seed = 0xCC`
        // disagrees with `tip_next_seed` folded into `buffer[9]` -> must drop.
        let mut boundary_parent = cap_parent.clone();
        boundary_parent.vdf_limiter_info.global_step_number = 8;
        boundary_parent.vdf_limiter_info.output = expected_steps[6];
        boundary_parent.vdf_limiter_info.seed = tip_next_seed;
        boundary_parent.vdf_limiter_info.next_seed = H256::repeat_byte(0xCC);
        assert!(capture(&boundary_parent, &valid_sol).await.is_none());
        // With the matching `next_seed`, the same retained-window capture succeeds.
        boundary_parent.vdf_limiter_info.next_seed = tip_next_seed;
        assert_eq!(
            capture(&boundary_parent, &valid_sol).await.unwrap().0,
            expected_steps[7..expected_steps.len() - 1]
        );
    }
}
