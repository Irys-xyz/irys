use crate::block_reward::{full_block_reward, split_block_reward};
use crate::block_tree_service::BlockTreeServiceMessage;
use crate::data_tx_validation::{DataTxStructuralDefect, data_tx_structural_defect};
use crate::{
    block_ancestry::walk_ancestors_tree_then_db,
    block_producer::{calculate_chunks_added, ledger_expiry},
    mempool_guard::MempoolReadGuard,
    services::ServiceSenders,
    shadow_tx_generator::{PublishLedgerWithTxs, ShadowMetadata, ShadowTxGenerator},
};
use alloy_consensus::Transaction as _;
use alloy_consensus::transaction::SignerRecoverable as _;
use alloy_eips::eip7685::{EMPTY_REQUESTS_HASH, Requests, RequestsOrHash};
use alloy_rpc_types_engine::ExecutionData;
use eyre::ensure;
use irys_database::DatabaseProvider;
use irys_database::{
    block_header_by_hash, canonical_promoted_height, canonical_submit_height,
    db::{DatabaseProviderCacheExt as _, IrysDatabaseExt as _},
    tables::MigratedBlockHashes,
};
use irys_domain::{
    BlockBounds, BlockBoundsError, BlockIndex, BlockIndexReadGuard, BlockTreeReadGuard,
    CommitmentSnapshot, CommitmentSnapshotStatus, EmaSnapshot, EpochSnapshot,
    HardforkConfigExt as _, StorageModulesReadGuard, check_peer_chunk_packing,
};
#[cfg(test)]
use irys_packing::capacity_single::compute_entropy_chunk;
use irys_packing::{compute_entropy, xor_vec_u8_arrays_in_place};
use irys_reth::shadow_tx::{ShadowTransaction, ShadowTxError, detect_and_decode};
use irys_reth_node_bridge::IrysRethNodeAdapter;
use irys_reward_curve::HalvingCurve;
use irys_storage::{ie, ii};
use irys_types::storage_pricing::PRECISION_SCALE;
#[cfg(test)]
use irys_types::storage_pricing::ReplicaCount;
#[cfg(test)]
use irys_types::storage_pricing::{
    Amount, calculate_perm_fee_from_config,
    phantoms::{Irys, NetworkFee},
};
use irys_types::{BlockHash, EvmBlockHash, H256List, LedgerChunkRange};
use irys_types::{BlockTransactions, UnixTimestampMs};
use irys_types::{
    BoundedFee, CommitmentTransaction, Config, ConsensusConfig, DataLedger, DataTransactionHeader,
    DataTransactionLedger, H256, IrysAddress, IrysBlockHeader, PoaData, SealedBlock,
    SendTraced as _, SystemLedger, TxChunkOffset, U256, UnixTimestamp,
    consensus_context::EpochConsensusContext,
    ensure_proof_layout, expected_chunk_byte_range,
    hardfork_config::{Activation, Cascade, ForEpoch, IrysHardforkConfig},
    partition_packing::PartitionPacking,
    partition_resize::PartitionGeometry,
    transaction::fee_distribution::{PublishFeeCharges, TermFeeCharges},
    validate_path, validate_path_byte_range,
};
use irys_types::{CommitmentTypeV2, IrysTransactionCommon, VersionDiscriminant as _};
use irys_types::{IngressProof, LedgerChunkOffset, get_ingress_proofs};
use irys_types::{IrysTransactionId, u256_from_le_bytes as hash_to_number};
use irys_vdf::last_step_checkpoints_is_valid;
use irys_vdf::state::VdfStateReadonly;
use itertools::*;
use nodit::InclusiveInterval as _;
use rayon::prelude::*;
use reth::revm::primitives::{Address, FixedBytes};
use reth::rpc::api::EngineApiClient as _;
use reth::rpc::types::engine::ExecutionPayload;
use reth_db::Database as _;
use reth_db::transaction::DbTx as _;
use reth_ethereum_primitives::Block;
use std::{
    collections::{HashMap, HashSet},
    ops::ControlFlow,
    sync::Arc,
    time::Duration,
};
use thiserror::Error;
use tracing::{Instrument as _, debug, error, info, warn};

/// Classification of an error variant's failure mode. Drives whether the
/// block is removed from cache as a consensus rejection (`Consensus`),
/// parked as soft-internal pending passive prune+re-gossip recovery
/// (`SoftInternal`), or whether the node must abort + restart
/// (`NodeFault`).
///
/// SAFETY-CRITICAL: see the enum-level safety doc on `PreValidationError`
/// / `ValidationError`. Misclassification can attribute a local failure to
/// the peer (or vice versa) and corrupt consensus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorClass {
    /// Strict subset of internal: local fault, retry will hit the same
    /// fault. Must abort + supervisor restart.
    NodeFault,
    /// Local condition (eviction race, missing snapshot), recoverable
    /// via passive depth-prune + fresh gossip re-entering the prevalidate
    /// path. Block stays in cache.
    SoftInternal,
    /// Peer's block is genuinely invalid. Discard the block and (where
    /// applicable) the peer.
    Consensus,
}

impl ErrorClass {
    pub fn is_node_fault(self) -> bool {
        match self {
            Self::NodeFault => true,
            Self::SoftInternal => false,
            Self::Consensus => false,
        }
    }
    pub fn is_internal_failure(self) -> bool {
        match self {
            Self::NodeFault => true,
            Self::SoftInternal => true,
            Self::Consensus => false,
        }
    }
}

/// SAFETY-CRITICAL: variants in this enum are returned from `prevalidate_block`
/// and used by callers to decide whether a block is consensus-invalid. Local
/// or runtime failures (I/O, task join errors, lock contention, transient
/// service unavailability, etc.) MUST NEVER be mapped to a variant that
/// describes a consensus-level rejection (`VDFCheckpointsInvalid`,
/// `BlockSignatureInvalid`, `InvalidTransactionSignature`, etc.). Marking a
/// valid block as invalid — or an invalid block as valid — by routing through
/// the wrong variant is catastrophic. When in doubt, add a distinct
/// internal/runtime variant (e.g. `InternalTaskJoin`) rather than reusing a
/// validation variant.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PreValidationError {
    /// Local lookup failure during the PoA-anchored `block_bounds` binary
    /// search. Construction sites map the typed `BlockBoundsError`
    /// out-of-range / inactive-ledger variants to consensus rejections first
    /// (`PoAChunkOffsetOutOfBlockBounds`, `PoALedgerInactive`), and the
    /// walk-off-tree fallback returns `PoAOffCanonicalAncestor` when a
    /// side-fork ancestor falls below the migration boundary; by the time
    /// this variant is constructed the failure is a local-index
    /// inconsistency (empty index, MDBX I/O, missing predecessor that
    /// should be present). Classified as `is_node_fault` — retry will hit
    /// the same broken state.
    #[error("Failed to get block bounds: {0}")]
    BlockBoundsLookupError(String),

    #[error("block signature is not valid")]
    BlockSignatureInvalid,
    #[error("Cascade hardfork not configured but term ledger tx {tx_id} was found")]
    CascadeNotConfigured { tx_id: H256 },
    #[error("Invalid cumulative_difficulty (expected {expected} got {got})")]
    CumulativeDifficultyMismatch { expected: U256, got: U256 },
    #[error(
        "data ledgers must stay empty while the Fission activation is pending: ledger {ledger_id} holds {total_chunks} chunks"
    )]
    DataLedgersNotEmptyWhilePendingResize { ledger_id: u32, total_chunks: u64 },
    #[error("Invalid difficulty (expected {expected} got {got})")]
    DifficultyMismatch { expected: U256, got: U256 },
    #[error("Ema mismatch: recomputed EMA does not match Ema in block header")]
    EmaMismatch,
    #[error("EmaSnapshot creation error: {0}")]
    EmaSnapshotError(String),
    #[error("Ingress proofs missing")]
    IngressProofsMissing,
    #[error("Invalid ingress proof signature: {0}")]
    IngressProofSignatureInvalid(String),
    #[error("Invalid last_diff_timestamp (expected {expected} got {got})")]
    LastDiffTimestampMismatch {
        expected: UnixTimestampMs,
        got: UnixTimestampMs,
    },
    #[error("Invalid ledger id {ledger_id}")]
    LedgerIdInvalid { ledger_id: u32 },
    #[error("Invalid merkle proof: {0}")]
    MerkleProofInvalid(String),
    #[error("Oracle price invalid")]
    OraclePriceInvalid,
    #[error("Unable to update cache for scheduled validation at block_hash: {0}")]
    UpdateCacheForScheduledValidationError(H256),
    #[error("PoA capacity chunk mismatch entropy_first={entropy_first:?} poa_first={poa_first:?}")]
    PoACapacityChunkMismatch {
        entropy_first: Option<u8>,
        poa_first: Option<u8>,
    },
    #[error(
        "PoA chunk hash mismatch: expected {expected:?}, got {got:?}, ledger_id={ledger_id:?}, ledger_chunk_offset={ledger_chunk_offset:?}"
    )]
    PoAChunkHashMismatch {
        expected: H256,
        got: H256,
        ledger_id: Option<u32>,
        ledger_chunk_offset: Option<u64>,
    },
    #[error("Missing PoA chunk to be pre validated")]
    PoAChunkMissing,
    /// A PoA with `tx_path` or `data_path` set must name its ledger. The header
    /// signature cannot tell `ledger_id = None` from `Some(0)`.
    #[error("PoA carries a tx_path or data_path but no ledger_id")]
    PoALedgerIdMissing,
    /// A PoA carries `tx_path` and `data_path` both non-empty, or neither.
    /// PoA validation checks the paths of a data PoA only, so a path on any
    /// other PoA would be unchecked bytes in the signed header.
    #[error("PoA must carry tx_path and data_path both non-empty, or neither")]
    PoAPathsNotCanonical,
    #[error(
        "PoA chunk length {got} exceeds packing limit {limit} (configured chunk size {chunk_size})"
    )]
    PoAChunkTooLong {
        chunk_size: u64,
        limit: usize,
        got: usize,
    },
    #[error("PoA chunk length {got} is shorter than {expected}")]
    PoAChunkTooShort { expected: usize, got: usize },
    /// Unpacked bytes after a short last chunk's data must be zero, as honest
    /// packing leaves them. Free padding would let a miner grind the solution
    /// hash, which covers the whole packed chunk.
    #[error("PoA chunk padding after byte {span} is not zero")]
    PoAChunkPaddingNotZero { span: usize },
    #[error("PoA chunk offset out of tx's data chunks bounds")]
    PoAChunkOffsetOutOfDataChunksBounds,
    #[error("PoA chunk offset out of block bounds")]
    PoAChunkOffsetOutOfBlockBounds,
    /// Peer-supplied PoA references a ledger id that the local chain has
    /// no committed chunks for. Consensus-invalid (the chain hasn't
    /// activated that ledger yet, or the peer is on a different fork).
    /// Distinct from `BlockBoundsLookupError` so the latter only carries
    /// genuine local lookup failures.
    #[error("PoA ledger {ledger_id} inactive in local chain")]
    PoALedgerInactive { ledger_id: u32 },
    /// Peer-supplied block's ancestor chain references `ancestor_hash` at
    /// `height` that is not the canonical block at that height. The
    /// canonical-index PoA-bounds walk in
    /// `get_data_poa_bounds_with_block_tree_fallback` falls off the
    /// bottom of `block_tree`'s window and consults `MigratedBlockHashes`
    /// to gate trust in the height-keyed canonical index; a mismatch here
    /// means the peer's parent lineage branched below the migration
    /// boundary (a side-fork the local node has long abandoned). Peer-
    /// attributable Consensus: the local chain has nothing to validate
    /// against.
    #[error("PoA ancestor {ancestor_hash} at height {height} is off the local canonical chain")]
    PoAOffCanonicalAncestor { ancestor_hash: H256, height: u64 },
    #[error("PoA chunk offset out of tx bounds")]
    PoAChunkOffsetOutOfTxBounds,
    #[error("Missing partition assignment for partition hash {partition_hash}")]
    PartitionAssignmentMissing { partition_hash: H256 },
    #[error("Partition assignment for partition hash {partition_hash} is missing slot index")]
    PartitionAssignmentSlotIndexMissing { partition_hash: H256 },
    #[error(
        "Partition assignment slot index too large for u64: {slot_index} (partition {partition_hash})"
    )]
    PartitionAssignmentSlotIndexTooLarge {
        partition_hash: H256,
        slot_index: usize,
    },
    #[error(
        "Invalid data PoA, partition hash {partition_hash} is not a data partition, it may have expired"
    )]
    PoADataPartitionExpired { partition_hash: H256 },
    /// The PoA partition is not assigned to the block's miner in the parent
    /// epoch snapshot. `owner` is `None` when no miner has the partition.
    #[error("PoA partition {partition_hash} is assigned to {owner:?}, not block miner {miner}")]
    PoAPartitionNotOwned {
        partition_hash: H256,
        miner: IrysAddress,
        owner: Option<IrysAddress>,
    },
    /// A data PoA's `ledger_id` must be the ledger its partition is assigned to;
    /// otherwise the assignment's `slot_index` would resolve offsets in a ledger
    /// the partition does not store.
    #[error(
        "PoA ledger {poa_ledger_id} does not match partition {partition_hash} ledger {assigned_ledger_id:?}"
    )]
    PoALedgerMismatch {
        partition_hash: H256,
        poa_ledger_id: u32,
        assigned_ledger_id: Option<u32>,
    },
    #[error("Invalid previous_cumulative_diff (expected {expected} got {got})")]
    PreviousCumulativeDifficultyMismatch { expected: U256, got: U256 },
    #[error("Invalid previous_solution_hash - expected {expected} got {got}")]
    PreviousSolutionHashMismatch { expected: H256, got: H256 },
    #[error("Reward curve error: {0}")]
    RewardCurveError(String),
    #[error("Reward mismatch: got {got}, expected {expected}")]
    RewardMismatch { got: U256, expected: U256 },
    /// Header `reward_address` must equal the registered payout for `miner_address`
    /// (stake entry via parent epoch snapshot, else the miner address itself).
    #[error(
        "Reward address mismatch: header {got} does not match registered payout {expected} for miner {miner}"
    )]
    RewardAddressMismatch {
        got: IrysAddress,
        expected: IrysAddress,
        miner: IrysAddress,
    },
    #[error("Invalid solution_hash - expected difficulty >={expected} got {got}")]
    SolutionHashBelowDifficulty { expected: U256, got: U256 },
    #[error("Invalid solution_hash link - expected {expected} got {got}")]
    SolutionHashLinkInvalid { expected: H256, got: H256 },
    #[error("system time error: {0}")]
    SystemTimeError(String),
    #[error("Term ledger {ledger_id} expires mismatch: expected {expected:?}, got {actual:?}")]
    TermLedgerExpiryMismatch {
        ledger_id: u32,
        expected: Option<u64>,
        actual: Option<u64>,
    },
    #[error("block timestamp {current} is older than parent block {parent}")]
    TimestampOlderThanParent { current: u128, parent: u128 },
    #[error("block timestamp {current} too far in the future (now {now})")]
    TimestampTooFarInFuture { current: u128, now: u128 },
    #[error("Validation service unreachable")]
    ValidationServiceUnreachable,
    #[error("Internal prevalidation task failed (likely panic): {0}")]
    InternalTaskJoin(String),
    #[error("last_step_checkpoints validation failed: {0}")]
    VDFCheckpointsInvalid(String),
    #[error(
        "vdf_limiter.prev_output ({got}) does not match previous blocks vdf_limiter.output ({expected})"
    )]
    VDFPreviousOutputMismatch { got: H256, expected: H256 },
    #[error("Invalid block height (expected {expected} got {got})")]
    HeightInvalid { expected: u64, got: u64 },
    #[error("Invalid last_epoch_hash - expected {expected} got {got}")]
    LastEpochHashMismatch { expected: BlockHash, got: BlockHash },
    #[error("Transaction {tx_id} in Publish ledger must have a prior Submit ledger inclusion")]
    PublishTxMissingPriorSubmit { tx_id: H256 },

    #[error(
        "Transaction {tx_id} already included in previous Publish ledger in block {block_hash:?}"
    )]
    PublishTxAlreadyIncluded { tx_id: H256, block_hash: BlockHash },
    #[error("Transaction {tx_id} cannot be promoted from {from:?} to {to:?}")]
    InvalidPromotionPath {
        tx_id: H256,
        from: DataLedger,
        to: DataLedger,
    },

    #[error(
        "Transaction {tx_id} in Submit ledger was already included in past {ledger:?} ledger in block {block_hash:?}"
    )]
    SubmitTxAlreadyIncluded {
        tx_id: H256,
        ledger: DataLedger,
        block_hash: BlockHash,
    },

    #[error(
        "Transaction {tx_id} found in multiple previous blocks. First occurrence in {ledger:?} ledger at block {block_hash}"
    )]
    TxFoundInMultipleBlocks {
        tx_id: H256,
        ledger: DataLedger,
        block_hash: BlockHash,
    },
    #[error("Transaction {tx_id} appears in multiple ledgers within the same block")]
    TxInMultipleLedgers { tx_id: H256 },
    #[error(
        "Publish transaction and ingress proof length mismatch, cannot validate publish ledger transaction proofs"
    )]
    PublishTxProofLengthMismatch,
    #[error("Block EMA snapshot not found for block {block_hash}")]
    BlockEmaSnapshotNotFound { block_hash: BlockHash },
    #[error("Parent epoch snapshot not found for block {block_hash}")]
    ParentEpochSnapshotNotFound { block_hash: BlockHash },
    #[error("Failed to extract data ledgers: {0}")]
    DataLedgerExtractionFailed(String),
    #[error("Failed to get previous transaction inclusions: {0}")]
    PreviousTxInclusionsFailed(String),
    #[error("Transaction {tx_id} has invalid ledger_id. Expected: {expected}, Actual: {actual}")]
    InvalidLedgerIdForTx {
        tx_id: H256,
        expected: u32,
        actual: u32,
    },
    #[error("Ledger id :{ledger_id} is invalid at block height: {block_height}")]
    InvalidLedgerId { ledger_id: u32, block_height: u64 },
    #[error("Failed to calculate fees: {0}")]
    FeeCalculationFailed(String),
    #[error(
        "Transaction {tx_id} has insufficient perm_fee. Expected at least: {expected}, Actual: {actual}"
    )]
    InsufficientPermFee {
        tx_id: H256,
        expected: U256,
        actual: U256,
    },
    #[error(
        "Transaction {tx_id} has insufficient term_fee. Expected at least: {expected}, Actual: {actual}"
    )]
    InsufficientTermFee {
        tx_id: H256,
        expected: U256,
        actual: U256,
    },
    #[error("Transaction {tx_id} has invalid term fee structure: {reason}")]
    InvalidTermFeeStructure { tx_id: H256, reason: String },
    #[error("Transaction {tx_id} has invalid perm fee structure: {reason}")]
    InvalidPermFeeStructure { tx_id: H256, reason: String },
    #[error("Transaction {tx_id} in Submit ledger must not have a promoted_height")]
    SubmitTxHasPromotedHeight { tx_id: H256 },
    #[error("Transaction {tx_id} in term-only ledger must not have a perm_fee")]
    TermLedgerTxHasPermFee { tx_id: H256 },
    #[error(
        "Publish ledger proof count ({proof_count}) does not match transaction count ({tx_count})"
    )]
    PublishLedgerProofCountMismatch { proof_count: usize, tx_count: usize },
    #[error(
        "Incorrect Ingress proof count to publish a transaction. Expected: {expected}, Actual: {actual}"
    )]
    IngressProofCountMismatch { expected: usize, actual: usize },
    #[error(
        "Incorrect number of ingress proofs from assigned owners. Expected {expected}, Actual: {actual}"
    )]
    AssignedProofCountMismatch { expected: usize, actual: usize },
    #[error("Transaction {tx_id} has invalid ingress proof: {reason}")]
    InvalidIngressProof { tx_id: H256, reason: String },
    #[error("Ingress proof mismatch for transaction {tx_id}")]
    IngressProofMismatch { tx_id: H256 },
    #[error("Duplicate ingress proof signer {signer} for transaction {tx_id}")]
    DuplicateIngressProofSigner { tx_id: H256, signer: IrysAddress },
    #[error("Ingress proof signer {signer} is not staked for transaction {tx_id}")]
    UnstakedIngressProofSigner { tx_id: H256, signer: IrysAddress },
    #[error("Database Error {error}")]
    DatabaseError { error: String },
    #[error("Invalid Epoch snapshot {error}")]
    InvalidEpochSnapshot { error: String },

    /// Too many data transactions in submit ledger
    #[error("Too many data transactions in submit ledger: max {max}, got {got}")]
    TooManyDataTxs { max: u64, got: usize },

    /// The Publish ledger holds more transactions than `max_publish_txs_per_block`.
    #[error("Too many publish transactions: max {max}, got {got}")]
    TooManyPublishTxs { max: u64, got: usize },

    /// The ledger's `tx_root` does not match the merkle root recomputed from the
    /// included transactions' folded `(data_root, prefix_hash)` leaves. Any tampering
    /// with a tx's `data_root` or `prefix_hash` relative to the signed `tx_root` is
    /// rejected here.
    #[error("tx_root mismatch for ledger {ledger_id}: header {expected}, recomputed {recomputed}")]
    TxRootMismatch {
        ledger_id: u32,
        expected: H256,
        recomputed: H256,
    },

    /// The ledger's cumulative `total_chunks` does not equal
    /// `parent.total_chunks + chunks_added(included txs)`. Producers write this field
    /// from the same formula; without this check a peer can inflate/deflate the frontier
    /// and still pass signature + `tx_root` validation.
    #[error(
        "total_chunks mismatch for ledger {ledger_id}: header {expected}, recomputed {recomputed}"
    )]
    TotalChunksMismatch {
        ledger_id: u32,
        expected: u64,
        recomputed: u64,
    },

    /// The PoA tx_path leaf does not equal the folded `(data_root, prefix_hash)` value of
    /// the recall chunk's owning transaction. The tx_path proof validated against the
    /// block's signed `tx_root`, so this means the owning tx's `data_root`/`prefix_hash`
    /// were tampered with relative to what the `tx_root` commits to.
    #[error("PoA tx_path leaf mismatch: expected folded leaf {expected}, got {got}")]
    PoaTxRootLeafMismatch { expected: H256, got: H256 },

    /// A data transaction with `data_size == 0` was included in a ledger. A zero-size
    /// tx stores no data and would inject a zero-width leaf into the ledger `tx_root`
    /// tree, colliding start offsets with the following tx and breaking PoA owning-tx
    /// recovery (which keys the owner off the tx_path leaf's cumulative start byte).
    #[error("zero-size data tx {txid} in ledger {ledger_id}")]
    ZeroSizeDataTx { ledger_id: u32, txid: H256 },

    /// A data transaction's committed `prefix_size` exceeds its `data_size`. `prefix_hash`
    /// commits to the first `prefix_size` data bytes, so `prefix_size > data_size` is a
    /// structurally impossible claim and is rejected at consensus.
    #[error(
        "prefix_size {prefix_size} exceeds data_size {data_size} for data tx {txid} in ledger {ledger_id}"
    )]
    PrefixSizeExceedsDataSize {
        ledger_id: u32,
        txid: H256,
        prefix_size: u64,
        data_size: u64,
    },

    /// A data transaction carries a `chain_id` that differs from this node's. `chain_id` is
    /// a signed field, so a mismatch means the tx was signed for another chain; rejected at
    /// consensus so a hand-crafted peer block can't smuggle a foreign-chain tx in.
    #[error("data tx {txid} in ledger {ledger_id} has chain_id {actual}, expected {expected}")]
    DataTxChainIdMismatch {
        ledger_id: u32,
        txid: H256,
        expected: u64,
        actual: u64,
    },

    /// A data transaction's size exceeds the consensus-enforced maximum. The tx spans
    /// `chunks = ceil(data_size / chunk_size)` chunks, more than `max_chunks`
    /// (`max_data_tx_chunks`). Rejected at the authoritative gate so a hand-crafted peer
    /// block can't smuggle an oversize tx past what ingress rejects.
    #[error(
        "data tx {txid} in ledger {ledger_id} spans {chunks} chunks, exceeding the max of {max_chunks}"
    )]
    DataSizeExceedsMax {
        ledger_id: u32,
        txid: H256,
        chunks: u64,
        max_chunks: u64,
    },

    /// A commitment transaction carries a `chain_id` that differs from this node's.
    /// `chain_id` is a signed field, so a mismatch means the tx was signed for another
    /// chain; rejected at consensus so a hand-crafted peer block can't smuggle one in.
    #[error(
        "commitment tx {tx_id} at position {position} has chain_id {actual}, expected {expected}"
    )]
    CommitmentChainIdMismatch {
        tx_id: H256,
        position: usize,
        expected: u64,
        actual: u64,
    },

    /// Too many commitment transactions
    #[error("Too many commitment transactions: max {max}, got {got}")]
    TooManyCommitmentTxs { max: u64, got: usize },

    /// Missing transactions that were expected in block header
    #[error("Missing transactions: {0:?}")]
    MissingTransactions(Vec<IrysTransactionId>),

    /// Transaction ID mismatch between provided tx and block header
    #[error("Transaction ID mismatch: expected {expected}, got {actual}")]
    TransactionIdMismatch {
        expected: IrysTransactionId,
        actual: IrysTransactionId,
    },

    /// Invalid transaction signature
    #[error("Invalid signature for transaction {0}")]
    InvalidTransactionSignature(IrysTransactionId),

    /// Commitment transaction version is below minimum required after hardfork activation
    #[error(
        "Commitment {tx_id} at position {position} has version {version}, minimum required is {minimum}"
    )]
    CommitmentVersionInvalid {
        tx_id: H256,
        position: usize,
        version: u8,
        minimum: u8,
    },

    /// Commitment transactions provided but no commitment ledger in block header
    #[error("Commitment transactions provided but no commitment ledger in block header")]
    UnexpectedCommitmentTransactions,

    /// Invalid data ledgers length
    #[error("Invalid data ledgers length: expected {expected} ledgers, got {got}")]
    InvalidDataLedgersLength { expected: u32, got: usize },

    /// Failed to add block to block tree
    #[error("Failed to add block {block_hash} to block tree: {reason}")]
    AddBlockFailed { block_hash: H256, reason: String },

    /// The block tree cache RwLock was poisoned by a prior caller's panic.
    /// Surfaces here so the caller can decide whether to retry, drop, or
    /// escalate — instead of re-panicking at `expect("cache lock poisoned")`.
    #[error("block tree cache lock poisoned at: {at}")]
    CachePoisoned { at: &'static str },

    /// Parent block referenced by an incoming pre-validated block was not
    /// present in the cache. A reorg prune can remove it before this path runs.
    #[error("parent block {parent_hash} not in cache (expected at height {expected_height})")]
    ParentNotInCache {
        parent_hash: H256,
        expected_height: u64,
    },
}

impl PreValidationError {
    /// Single source of truth for failure-mode classification. Drives both
    /// `is_node_fault()` and `is_internal_failure()`.
    ///
    /// Node faults (`NodeFault`) are local failures whose retry will hit the
    /// same fault (verifier panic, MDBX I/O, local arithmetic bug, poisoned
    /// lock, internal channel dead, local cache mutation, OS clock).
    /// Consensus-safe response: abort + supervisor restart — running on with
    /// an undefined-state local failure risks forking off the network with
    /// silent data-level errors.
    ///
    /// Soft-internal failures (`SoftInternal`) are local but peer-innocent
    /// (pruning/eviction races); recovery is passive via depth-prune + fresh
    /// gossip re-entering the prevalidate path.
    ///
    /// SAFETY: every variant MUST appear explicitly in the match below — no
    /// `_` wildcard. Adding a new variant without classifying it here is a
    /// compile error by design: silently defaulting to `Consensus` would
    /// peer-attribute a local fault (or vice versa) and corrupt consensus.
    pub fn classify(&self) -> ErrorClass {
        match self {
            // === Node faults (must abort + restart) ===
            // Verifier-thread panic captured by spawn_blocking.
            Self::InternalTaskJoin(_)
            // Local MDBX I/O failure during prevalidation lookups.
            | Self::DatabaseError { .. }
            // Local channel/actor failure when querying historical inclusions.
            | Self::PreviousTxInclusionsFailed(_)
            // Local in-memory block-tree cache mutation failure.
            | Self::AddBlockFailed { .. }
            | Self::UpdateCacheForScheduledValidationError(_)
            // Local validation-service channel is dead.
            | Self::ValidationServiceUnreachable
            // OS clock failure.
            | Self::SystemTimeError(_)
            // Local arithmetic on locally-derived inputs (height * block_time,
            // curve from config). The Delta split also consumes the
            // peer-supplied timestamp and PoA kind, but cannot fail on them:
            // the miner-share subtraction underflows only if
            // `capacity_chunk_reward_percent > 1.0`, which `Config::validate`
            // rejects at node startup, and the percent multiplication cannot
            // overflow because the full reward is bounded by the inflation cap.
            // The peer-supplied reward is checked separately via RewardMismatch.
            | Self::RewardCurveError(_)
            // Local arithmetic with local config inputs; per-tx fee comparisons
            // use the separate Insufficient*Fee variants.
            | Self::FeeCalculationFailed(_)
            // Local snapshot computation; has no real failure path today, but
            // if it ever fires it's a local bug, not a consensus failure.
            | Self::EmaSnapshotError(_)
            // PoA-anchored block-bounds lookup failure: caller pre-checks
            // peer-supplied offsets against the chain max
            // (`PoAChunkOffsetOutOfBlockBounds`) and peer-supplied ledger ids
            // against the parent's indexed item (`PoALedgerInactive`), so by
            // the time this variant is constructed the failure is a local
            // index inconsistency (empty index, DB I/O, missing predecessor).
            | Self::BlockBoundsLookupError(_)
            // Block-tree RwLock poisoned by a prior panic. Local corruption —
            // callers short-circuit this variant ahead of the generic
            // node-fault panic so it routes to the graceful shutdown path
            // (see `block_pool::process_block`'s dispatch table).
            | Self::CachePoisoned { .. } => ErrorClass::NodeFault,

            // === Soft internal (peer innocent, retry via passive prune+re-gossip) ===
            // Parent missing from the in-memory block-tree cache due to a
            // local prune/reorg race. Peer is innocent.
            Self::ParentNotInCache { .. }
            // Local snapshot store missing the requested block's EMA / parent's
            // epoch snapshot — eviction-race against a parent depth-prune.
            // Peer-innocent; fresh gossip re-entry resolves once the snapshot
            // window catches up.
            | Self::BlockEmaSnapshotNotFound { .. }
            | Self::ParentEpochSnapshotNotFound { .. } => ErrorClass::SoftInternal,

            // === Consensus rejections (peer's block is bad) ===
            Self::AssignedProofCountMismatch { .. }
            | Self::BlockSignatureInvalid
            | Self::CascadeNotConfigured { .. }
            | Self::CommitmentVersionInvalid { .. }
            | Self::CumulativeDifficultyMismatch { .. }
            | Self::DataLedgersNotEmptyWhilePendingResize { .. }
            | Self::DataLedgerExtractionFailed(_)
            | Self::DifficultyMismatch { .. }
            | Self::DuplicateIngressProofSigner { .. }
            | Self::EmaMismatch
            | Self::HeightInvalid { .. }
            | Self::IngressProofCountMismatch { .. }
            | Self::IngressProofMismatch { .. }
            | Self::IngressProofSignatureInvalid(_)
            | Self::IngressProofsMissing
            | Self::InsufficientPermFee { .. }
            | Self::InsufficientTermFee { .. }
            | Self::InvalidDataLedgersLength { .. }
            | Self::InvalidEpochSnapshot { .. }
            | Self::InvalidIngressProof { .. }
            | Self::InvalidLedgerId { .. }
            | Self::InvalidLedgerIdForTx { .. }
            | Self::InvalidPermFeeStructure { .. }
            | Self::InvalidPromotionPath { .. }
            | Self::InvalidTermFeeStructure { .. }
            | Self::InvalidTransactionSignature(_)
            | Self::LastDiffTimestampMismatch { .. }
            | Self::LastEpochHashMismatch { .. }
            | Self::LedgerIdInvalid { .. }
            | Self::MerkleProofInvalid(_)
            | Self::MissingTransactions(_)
            | Self::OraclePriceInvalid
            | Self::PartitionAssignmentMissing { .. }
            | Self::PartitionAssignmentSlotIndexMissing { .. }
            | Self::PartitionAssignmentSlotIndexTooLarge { .. }
            | Self::PoACapacityChunkMismatch { .. }
            | Self::PoAChunkHashMismatch { .. }
            | Self::PoAChunkMissing
            | Self::PoALedgerIdMissing
            | Self::PoAPathsNotCanonical
            | Self::PoAChunkTooLong { .. }
            | Self::PoAChunkTooShort { .. }
            | Self::PoAChunkPaddingNotZero { .. }
            | Self::PoAChunkOffsetOutOfBlockBounds
            | Self::PoAChunkOffsetOutOfDataChunksBounds
            | Self::PoAChunkOffsetOutOfTxBounds
            | Self::PoADataPartitionExpired { .. }
            | Self::PoALedgerInactive { .. }
            | Self::PoALedgerMismatch { .. }
            | Self::PoAPartitionNotOwned { .. }
            | Self::PoAOffCanonicalAncestor { .. }
            | Self::PreviousCumulativeDifficultyMismatch { .. }
            | Self::PreviousSolutionHashMismatch { .. }
            | Self::PublishLedgerProofCountMismatch { .. }
            | Self::PublishTxAlreadyIncluded { .. }
            | Self::PublishTxMissingPriorSubmit { .. }
            | Self::PublishTxProofLengthMismatch
            | Self::RewardMismatch { .. }
            | Self::RewardAddressMismatch { .. }
            | Self::SolutionHashBelowDifficulty { .. }
            | Self::SolutionHashLinkInvalid { .. }
            | Self::SubmitTxAlreadyIncluded { .. }
            | Self::SubmitTxHasPromotedHeight { .. }
            | Self::TermLedgerExpiryMismatch { .. }
            | Self::TermLedgerTxHasPermFee { .. }
            | Self::TimestampOlderThanParent { .. }
            | Self::TimestampTooFarInFuture { .. }
            | Self::TooManyCommitmentTxs { .. }
            | Self::TooManyDataTxs { .. }
            | Self::TooManyPublishTxs { .. }
            | Self::TxRootMismatch { .. }
            | Self::TotalChunksMismatch { .. }
            | Self::PoaTxRootLeafMismatch { .. }
            | Self::ZeroSizeDataTx { .. }
            | Self::PrefixSizeExceedsDataSize { .. }
            | Self::DataTxChainIdMismatch { .. }
            | Self::DataSizeExceedsMax { .. }
            | Self::CommitmentChainIdMismatch { .. }
            | Self::TransactionIdMismatch { .. }
            | Self::TxFoundInMultipleBlocks { .. }
            | Self::TxInMultipleLedgers { .. }
            | Self::UnexpectedCommitmentTransactions
            | Self::UnstakedIngressProofSigner { .. }
            | Self::VDFCheckpointsInvalid(_)
            | Self::VDFPreviousOutputMismatch { .. } => ErrorClass::Consensus,
        }
    }

    pub fn is_node_fault(&self) -> bool {
        self.classify().is_node_fault()
    }

    pub fn is_internal_failure(&self) -> bool {
        self.classify().is_internal_failure()
    }

    /// Per-variant snake_case label for the
    /// `irys.block.pre_validation_failed_total{reason}` counter and used by
    /// [`ValidationError::metric_label`] when delegating the `PreValidation`
    /// arm. Bounded-cardinality (capped at enum size).
    ///
    /// SAFETY: every variant MUST appear explicitly in the match below — no
    /// `_` wildcard. Adding a new variant without labelling it here is a
    /// compile error by design: silently routing through a generic
    /// `"invalid"` would mask per-stage node-fault rates. Mirrors the
    /// SAFETY pattern documented on [`PreValidationError::classify`].
    pub fn metric_reason(&self) -> &'static str {
        match self {
            Self::BlockBoundsLookupError(_) => "block_bounds_lookup",
            Self::BlockSignatureInvalid => "block_signature_invalid",
            Self::CascadeNotConfigured { .. } => "cascade_not_configured",
            Self::CumulativeDifficultyMismatch { .. } => "cumulative_difficulty_mismatch",
            Self::DifficultyMismatch { .. } => "difficulty_mismatch",
            Self::EmaMismatch => "ema_mismatch",
            Self::EmaSnapshotError(_) => "ema_snapshot_error",
            Self::IngressProofsMissing => "ingress_proofs_missing",
            Self::IngressProofSignatureInvalid(_) => "ingress_proof_signature_invalid",
            Self::LastDiffTimestampMismatch { .. } => "last_diff_timestamp_mismatch",
            Self::LedgerIdInvalid { .. } => "ledger_id_invalid",
            Self::MerkleProofInvalid(_) => "merkle_proof_invalid",
            Self::OraclePriceInvalid => "oracle_price_invalid",
            Self::UpdateCacheForScheduledValidationError(_) => "update_cache_scheduled_validation",
            Self::PoACapacityChunkMismatch { .. } => "poa_capacity_chunk_mismatch",
            Self::PoAChunkHashMismatch { .. } => "poa_chunk_hash_mismatch",
            Self::PoAChunkMissing => "poa_chunk_missing",
            Self::PoALedgerIdMissing => "poa_ledger_id_missing",
            Self::PoAPathsNotCanonical => "poa_paths_not_canonical",
            Self::PoAChunkTooLong { .. } => "poa_chunk_too_long",
            Self::PoAChunkTooShort { .. } => "poa_chunk_too_short",
            Self::PoAChunkPaddingNotZero { .. } => "poa_chunk_padding_not_zero",
            Self::PoAChunkOffsetOutOfDataChunksBounds => "poa_chunk_offset_out_of_data_bounds",
            Self::PoAChunkOffsetOutOfBlockBounds => "poa_chunk_offset_out_of_block_bounds",
            Self::PoALedgerInactive { .. } => "poa_ledger_inactive",
            Self::PoAOffCanonicalAncestor { .. } => "poa_off_canonical_ancestor",
            Self::PoAChunkOffsetOutOfTxBounds => "poa_chunk_offset_out_of_tx_bounds",
            Self::PartitionAssignmentMissing { .. } => "partition_assignment_missing",
            Self::PartitionAssignmentSlotIndexMissing { .. } => "partition_slot_index_missing",
            Self::PartitionAssignmentSlotIndexTooLarge { .. } => "partition_slot_index_too_large",
            Self::PoADataPartitionExpired { .. } => "poa_data_partition_expired",
            Self::PoAPartitionNotOwned { .. } => "poa_partition_not_owned",
            Self::PoALedgerMismatch { .. } => "poa_ledger_mismatch",
            Self::PreviousCumulativeDifficultyMismatch { .. } => "prev_cumulative_diff_mismatch",
            Self::PreviousSolutionHashMismatch { .. } => "prev_solution_hash_mismatch",
            Self::RewardCurveError(_) => "reward_curve_error",
            Self::RewardMismatch { .. } => "reward_mismatch",
            Self::RewardAddressMismatch { .. } => "reward_address_mismatch",
            Self::SolutionHashBelowDifficulty { .. } => "solution_hash_below_difficulty",
            Self::SolutionHashLinkInvalid { .. } => "solution_hash_link_invalid",
            Self::SystemTimeError(_) => "system_time_error",
            Self::TermLedgerExpiryMismatch { .. } => "term_ledger_expiry_mismatch",
            Self::TimestampOlderThanParent { .. } => "timestamp_older_than_parent",
            Self::TimestampTooFarInFuture { .. } => "timestamp_too_far_in_future",
            Self::ValidationServiceUnreachable => "validation_service_unreachable",
            Self::InternalTaskJoin(_) => "internal_task_join",
            Self::VDFCheckpointsInvalid(_) => "vdf_checkpoints_invalid",
            Self::VDFPreviousOutputMismatch { .. } => "vdf_prev_output_mismatch",
            Self::HeightInvalid { .. } => "height_invalid",
            Self::LastEpochHashMismatch { .. } => "last_epoch_hash_mismatch",
            Self::PublishTxMissingPriorSubmit { .. } => "publish_tx_missing_prior_submit",
            Self::PublishTxAlreadyIncluded { .. } => "publish_tx_already_included",
            Self::InvalidPromotionPath { .. } => "invalid_promotion_path",
            Self::SubmitTxAlreadyIncluded { .. } => "submit_tx_already_included",
            Self::TxFoundInMultipleBlocks { .. } => "tx_in_multiple_blocks",
            Self::TxInMultipleLedgers { .. } => "tx_in_multiple_ledgers",
            Self::PublishTxProofLengthMismatch => "publish_tx_proof_length_mismatch",
            Self::BlockEmaSnapshotNotFound { .. } => "block_ema_snapshot_not_found",
            Self::ParentEpochSnapshotNotFound { .. } => "parent_epoch_snapshot_not_found",
            Self::DataLedgerExtractionFailed(_) => "data_ledger_extraction_failed",
            Self::PreviousTxInclusionsFailed(_) => "prev_tx_inclusions_failed",
            Self::InvalidLedgerIdForTx { .. } => "invalid_ledger_id_for_tx",
            Self::InvalidLedgerId { .. } => "invalid_ledger_id",
            Self::FeeCalculationFailed(_) => "fee_calculation_failed",
            Self::InsufficientPermFee { .. } => "insufficient_perm_fee",
            Self::InsufficientTermFee { .. } => "insufficient_term_fee",
            Self::InvalidTermFeeStructure { .. } => "invalid_term_fee_structure",
            Self::InvalidPermFeeStructure { .. } => "invalid_perm_fee_structure",
            Self::SubmitTxHasPromotedHeight { .. } => "submit_tx_has_promoted_height",
            Self::TermLedgerTxHasPermFee { .. } => "term_ledger_tx_has_perm_fee",
            Self::PublishLedgerProofCountMismatch { .. } => "publish_ledger_proof_count_mismatch",
            Self::IngressProofCountMismatch { .. } => "ingress_proof_count_mismatch",
            Self::AssignedProofCountMismatch { .. } => "assigned_proof_count_mismatch",
            Self::InvalidIngressProof { .. } => "invalid_ingress_proof",
            Self::IngressProofMismatch { .. } => "ingress_proof_mismatch",
            Self::DuplicateIngressProofSigner { .. } => "duplicate_ingress_proof_signer",
            Self::UnstakedIngressProofSigner { .. } => "unstaked_ingress_proof_signer",
            Self::DatabaseError { .. } => "database_error",
            Self::InvalidEpochSnapshot { .. } => "invalid_epoch_snapshot",
            Self::TooManyDataTxs { .. } => "too_many_data_txs",
            Self::TooManyPublishTxs { .. } => "too_many_publish_txs",
            Self::TxRootMismatch { .. } => "tx_root_mismatch",
            Self::TotalChunksMismatch { .. } => "total_chunks_mismatch",
            Self::DataLedgersNotEmptyWhilePendingResize { .. } => {
                "data_ledgers_not_empty_while_pending_resize"
            }
            Self::PoaTxRootLeafMismatch { .. } => "poa_tx_root_leaf_mismatch",
            Self::ZeroSizeDataTx { .. } => "zero_size_data_tx",
            Self::PrefixSizeExceedsDataSize { .. } => "prefix_size_exceeds_data_size",
            Self::DataTxChainIdMismatch { .. } => "data_tx_chain_id_mismatch",
            Self::DataSizeExceedsMax { .. } => "data_size_exceeds_max",
            Self::CommitmentChainIdMismatch { .. } => "commitment_chain_id_mismatch",
            Self::TooManyCommitmentTxs { .. } => "too_many_commitment_txs",
            Self::MissingTransactions(_) => "missing_transactions",
            Self::TransactionIdMismatch { .. } => "tx_id_mismatch",
            Self::InvalidTransactionSignature(_) => "invalid_tx_signature",
            Self::CommitmentVersionInvalid { .. } => "commitment_version_invalid",
            Self::UnexpectedCommitmentTransactions => "unexpected_commitment_txs",
            Self::InvalidDataLedgersLength { .. } => "invalid_data_ledgers_length",
            Self::AddBlockFailed { .. } => "add_block_failed",
            Self::CachePoisoned { .. } => "cache_poisoned",
            Self::ParentNotInCache { .. } => "parent_not_in_cache",
        }
    }
}

/// Why a block validation task was cancelled before producing a verdict.
///
/// The [`ValidationCancelReason::IS_INTERNAL`] constant is `true` for all
/// variants; `ValidationError::ValidationCancelled` always routes through
/// `ValidationResult::InternalFailure` (validity unknown, retry plausible).
///
/// All reasons are local-side outcomes that say nothing about the peer's
/// block. Every variant routes through `IS_INTERNAL = true` →
/// `InternalFailure` so the peer is never blamed for a "we moved on" event.
/// Historically `HeightDifference` and `ChannelClosed` returned `false`
/// here under the older rationale that "the block can never become
/// canonical, so discard rather than retry" — that rationale conflated
/// "block is bad" with "we're not pursuing it any more". Discard still
/// happens (the block is removed from cache), but it is no longer recorded
/// as a consensus rejection in metrics / logs / any future peer-scoring
/// code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValidationCancelReason {
    /// Canonical tip moved past this block by more than `block_tree_depth`.
    /// The block can never become canonical, but its validity is unknown —
    /// our tip simply advanced past it while validation was in flight.
    /// Routes through `IS_INTERNAL = true` so the block discards as a
    /// soft local outcome rather than peer-attributed Invalid.
    HeightDifference,
    /// Parent block absent from the in-memory block tree during the
    /// parent-wait stage. The parent's absence is never peer-attributable:
    /// either the block_pool failed to gate the child on its parent, the
    /// parent was depth-pruned past `block_tree_depth`, or the parent was
    /// proactively removed by the soft-`InternalFailure` handler. In every
    /// case the cause is local, so this routes through `IS_INTERNAL = true`
    /// → `ValidationResult::InternalFailure` (child removed on the soft path
    /// alongside its parent; fresh gossip can re-enter if/when the parent
    /// returns).
    ParentMissing,
    /// Block-state broadcast channel closed (typically during node shutdown).
    /// A shutdown is a local event, not a statement about the peer's block.
    /// Routes through `IS_INTERNAL = true` so shutdown-induced discards
    /// never poison consensus-rejection metrics.
    ChannelClosed,
    /// Concurrent-stage `JoinError::Cancelled` recurred for the same block
    /// past the per-block retry cap (`MAX_CONCURRENT_CANCEL_RETRIES`) in the
    /// validation-service result loop. A single cancel is a Tokio hiccup we
    /// transparently requeue; sustained recurrence for the same block means
    /// something local keeps tearing the task down (poisoned runtime, a
    /// sibling-worker panic loop, a watchdog edge case) and re-running it
    /// will likely just burn cycles. Routes through `IS_INTERNAL = true`
    /// so the block parks rather than being peer-attributed — the validity
    /// of the child block is still unknown, the cancellation said nothing
    /// about it. Recovery is fresh gossip re-entry (same lane as other
    /// SoftInternal parks) once the local condition clears.
    RepeatedCancellation,
    /// PoA `spawn_blocking` handle was externally aborted (typically by the
    /// outer-stage cancel arm of `validate_block` tearing down the PoA stage
    /// because a sibling stage produced a verdict first, or by the runtime
    /// during shutdown). Local, peer-innocent. Distinct from `ChannelClosed`
    /// so operator logs and the `validation_cancelled` metric can tell the
    /// two apart instead of conflating "broadcast channel closed at shutdown"
    /// with "PoA blocking task aborted mid-flight".
    PoAAborted,
    /// Block absent from the in-memory block tree. Two sites report it:
    /// - node-fault resolution: a stage reported a node fault and the parent
    ///   is fully valid, but the block left the tree during validation. Tree
    ///   walks done by the stages can miss when the block or an ancestor is
    ///   removed during validation, so the fault is not confirmed as a fault
    ///   of this node.
    /// - VDF task: an ancestor's discard, a depth prune or an earlier verdict
    ///   for the same block removed the block before or while its VDF task
    ///   runs.
    ///
    /// Local, peer-innocent: the block's validity is unknown, and nothing
    /// pursues it any more. Fresh gossip can re-enter it.
    BlockMissing,
}

impl ValidationCancelReason {
    /// All variants are local-side outcomes. `HeightDifference`,
    /// `ParentMissing`, `ChannelClosed`, `RepeatedCancellation`,
    /// `PoAAborted`, `BlockMissing` — none are statements about the peer's
    /// block.
    ///
    /// SAFETY CRITICAL: adding a new variant that classifies as Consensus
    /// REQUIRES changing this constant to a method and re-auditing every
    /// caller. The compile-time tripwire below (`_exhaustive_check`) catches
    /// accidental new variants — a new variant must add an arm there, which
    /// forces the author to re-evaluate `IS_INTERNAL`.
    pub const IS_INTERNAL: bool = true;
}

// Compile-time tripwire: if anyone adds a new variant they must update
// this match (and re-evaluate IS_INTERNAL above).
const _: fn() = || {
    fn _exhaustive_check(reason: ValidationCancelReason) {
        match reason {
            ValidationCancelReason::HeightDifference => {}
            ValidationCancelReason::ParentMissing => {}
            ValidationCancelReason::ChannelClosed => {}
            ValidationCancelReason::RepeatedCancellation => {}
            ValidationCancelReason::PoAAborted => {}
            ValidationCancelReason::BlockMissing => {} // New variant? Update IS_INTERNAL above before adding an arm here.
        }
    }
};

impl std::fmt::Display for ValidationCancelReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::HeightDifference => write!(f, "height difference"),
            Self::ParentMissing => write!(f, "parent missing"),
            Self::ChannelClosed => write!(f, "channel closed"),
            Self::RepeatedCancellation => write!(f, "repeated cancellation"),
            Self::PoAAborted => write!(f, "poa aborted"),
            Self::BlockMissing => write!(f, "block missing"),
        }
    }
}

/// Validation error type that covers all block validation failures.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ValidationError {
    /// Pre-validation error (consensus parameter validation)
    #[error("Pre-validation failed: {0}")]
    PreValidation(#[from] PreValidationError),

    /// Validation was cancelled before producing a verdict.
    ///
    /// The `reason` sub-variant determines whether the cancellation is
    /// treated as an internal/runtime failure (validity unknown, retry
    /// plausible) or as a "give up and discard" outcome — see
    /// [`ValidationCancelReason::IS_INTERNAL`].
    #[error("Validation cancelled: {reason}")]
    ValidationCancelled { reason: ValidationCancelReason },

    /// A validation task panicked unexpectedly
    #[error("Validation task panicked: {task}: {details}")]
    TaskPanicked { task: String, details: String },

    /// VDF validation failed
    #[error("VDF validation failed: {0}")]
    VdfValidationFailed(String),

    /// Seed data validation failed
    #[error("Seed data invalid: {0}")]
    SeedDataInvalid(String),

    /// Execution layer (Reth) rejected the payload — consensus rejection
    /// (the block's payload is genuinely invalid: bad state root, structure
    /// mismatch, etc., reported by reth as `PayloadStatusEnum::Invalid`).
    /// Distinct from [`Self::ExecutionLayerTransportFailed`], which is a
    /// local-EL transport hiccup and must NOT be peer-attributed.
    #[error("Execution layer validation failed: {0}")]
    ExecutionLayerFailed(String),

    /// Local reth engine RPC transport failure during payload submission
    /// (engine HTTP client unreachable, request error, etc.). This is a
    /// node-level fault — the EL is broken on this node, not the peer's
    /// block. Classified as `is_node_fault()` so the handler aborts and
    /// the supervisor restarts the node clean.
    #[error("Execution layer transport failure: {0}")]
    ExecutionLayerTransportFailed(String),

    /// Recall range validation failed (consensus mismatch — peer-attributable).
    #[error("Recall range validation failed: {0}")]
    RecallRangeInvalid(String),

    /// Local VDF state did not yet contain the steps required for recall-range
    /// validation. The block's validity is unknown — the node simply hasn't
    /// caught up to the block's VDF position yet. Classified as SoftInternal
    /// (block parks in cache; re-validate once VDF state advances).
    #[error("Recall range VDF steps unavailable: {0}")]
    RecallRangeStepsUnavailable(String),

    /// Shadow transaction validation failed (consensus rejection — the
    /// peer's payload doesn't match the expected shadow transactions, has
    /// invalid structure, or carries a treasury mismatch). Construction
    /// is reserved for genuine consensus mismatches — local DB/mempool/
    /// snapshot failures during shadow-tx *generation* route through
    /// `ShadowTxNodeFault` (hard faults) or early-return typed errors.
    #[error("Shadow transaction validation failed: {0}")]
    ShadowTransactionInvalid(String),

    /// A hard local I/O failure inside the shadow-tx generation pipeline
    /// (block-header DB read, MDBX corruption, lock poisoning, etc.).
    /// Retry cannot help — the DB itself is broken on this node, not the
    /// peer's block — so it is classified as `is_node_fault()` to abort
    /// + supervisor-restart rather than accumulating known-bad blocks
    /// in cache.
    #[error("Shadow transaction generation node fault: {0}")]
    ShadowTxNodeFault(String),

    /// The local `ExecutionPayloadCache` could not deliver the payload
    /// for this block's `evm_block_hash` before the wait completed.
    /// `ExecutionPayloadCache::wait_for_payload` collapses two distinct
    /// `ExecutionPayloadWaitError` variants into this single classified
    /// error (the diagnostic distinction lives in the variant, logged
    /// at the conversion site):
    ///   - `ReceiverDisrupted` — the `payload_senders` LRU evicted our
    ///     slot under heavy catch-up sync
    ///     (>`PAYLOAD_RECEIVERS_CAPACITY = 1000` concurrent waiters in
    ///     flight), or an explicit `remove_payload_from_cache` for the
    ///     same hash.
    ///   - `WaitTimeout` — the bounded
    ///     `sync.execution_payload_wait_timeout_millis` elapsed before
    ///     the payload arrived (peer advertised the header but never
    ///     served the EVM payload). Caps the previously LRU-bounded
    ///     (effectively unbounded under low load) wait.
    ///
    /// Both are local cache / wait disruption — the node is healthy,
    /// the EL is fine, the peer's block may simply be unreachable.
    /// Classified as a soft internal failure (block parks in cache,
    /// retry via fresh gossip re-entry). Specifically NOT a node
    /// fault: panicking here on every cache eviction or timeout would
    /// self-DoS healthy nodes during catch-up. Distinct from
    /// `ExecutionLayerTransportFailed`, which covers genuine local-EL
    /// RPC transport failures (those remain a node fault).
    #[error("Execution payload wait disrupted by local cache (evm_block_hash {evm_block_hash})")]
    ExecutionPayloadCacheEvicted { evm_block_hash: EvmBlockHash },

    /// Commitment transaction has invalid value (stake/pledge/unpledge amount)
    #[error("Commitment transaction {tx_id} at position {position} has invalid value: {reason}")]
    CommitmentValueInvalid {
        tx_id: H256,
        position: usize,
        reason: String,
    },

    /// Commitment transaction fee is below the minimum commitment fee
    #[error("Commitment transaction {tx_id} at position {position} has insufficient fee: {reason}")]
    CommitmentFeeInsufficient {
        tx_id: H256,
        position: usize,
        reason: String,
    },

    /// Commitment transaction version is below minimum required after hardfork activation
    #[error(
        "Commitment {tx_id} at position {position} has version {version}, minimum required is {minimum}"
    )]
    CommitmentVersionInvalid {
        tx_id: H256,
        position: usize,
        version: u8,
        minimum: u8,
    },

    /// Commitment type not allowed before hardfork activation (e.g., UpdateRewardAddress before Borealis)
    #[error(
        "Commitment {tx_id} at position {position} uses type {commitment_type} not allowed before hardfork activation"
    )]
    CommitmentTypeNotAllowed {
        tx_id: H256,
        position: usize,
        commitment_type: String,
    },

    /// Commitment ordering validation failed
    #[error("Commitment ordering validation failed: {0}")]
    CommitmentOrderingFailed(String),

    /// Commitment snapshot validation rejected the commitment
    #[error("Commitment {tx_id} rejected by snapshot validation with status {status:?}")]
    CommitmentSnapshotRejected {
        tx_id: H256,
        status: CommitmentSnapshotStatus,
    },

    /// A commitment tx_id was already included in a canonical ancestor (reorg
    /// window, resolved by-hash) or in a finalized block below the reorg floor
    /// (MBH-verified). The per-block commitment snapshot resets at each epoch
    /// boundary and cannot catch such a replay, so this is a durable,
    /// DB-backed reject. Consensus rejection: the block is invalid and not
    /// re-requestable.
    #[error("Commitment {tx_id} is a replay of an already-included commitment")]
    DuplicateCommitmentTransaction { tx_id: H256 },

    /// Unpledge commitment targets partition not owned by signer
    #[error(
        "Unpledge commitment {tx_id} targets partition {partition_hash} not owned by signer {signer}"
    )]
    UnpledgePartitionNotOwned {
        tx_id: H256,
        partition_hash: H256,
        signer: IrysAddress,
    },

    /// Parent commitment snapshot not found at validation entry.
    ///
    /// Classified as internal: this is an eviction race against the in-memory
    /// snapshot window — the parent's snapshot may have been there moments
    /// before we looked. Validity is unknown; the block stays in cache. There
    /// is no automatic re-scheduler today — recovery is passive (depth-prune
    /// → fresh gossip re-enters the prevalidate path).
    #[error("Parent commitment snapshot missing for block {block_hash}")]
    ParentCommitmentSnapshotMissing { block_hash: H256 },

    /// Parent epoch snapshot not found at validation entry.
    ///
    /// Classified as internal for the same reason as
    /// [`Self::ParentCommitmentSnapshotMissing`].
    #[error("Parent epoch snapshot missing for block {block_hash}")]
    ParentEpochSnapshotMissing { block_hash: H256 },

    /// Parent EMA snapshot not found at validation entry.
    ///
    /// Classified as internal for the same reason as
    /// [`Self::ParentCommitmentSnapshotMissing`].
    #[error("Parent EMA snapshot missing for block {block_hash}")]
    ParentEmaSnapshotMissing { block_hash: H256 },

    /// A DB read backing the durable commitment-replay dedup failed
    /// (ancestor tx_id collection or the finalized-inclusion lookup).
    ///
    /// Classified as internal for the same reason as
    /// [`Self::ParentCommitmentSnapshotMissing`]: a transient local I/O fault
    /// is not peer-attributable. The block's validity is unknown, so it parks
    /// for retry rather than being discarded as invalid — a false reject here
    /// would be a consensus/liveness hazard. A genuine duplicate is a separate
    /// path and still reports [`Self::DuplicateCommitmentTransaction`].
    #[error("Commitment replay dedup lookup failed: {0}")]
    CommitmentDedupLookupFailed(String),

    /// Parent block not found in block tree at validation entry (looked up
    /// during seed-data validation, before the parent-wait stage).
    ///
    /// Classified as internal: the parent could have been present a moment
    /// ago and got evicted just before we looked. The block's validity is
    /// genuinely unknown. Recovery is passive (cache entry persists until
    /// depth-pruning evicts it, then fresh gossip re-enters the prevalidate
    /// path); no automatic re-scheduler today.
    ///
    /// Construction site is prevalidation-time. The cancellation-time analog
    /// is [`ValidationCancelReason::ParentMissing`], which fires from inside
    /// the parent-wait stage; both classify as internal because neither
    /// "parent absent from cache" condition is peer-attributable.
    #[error("Parent block {block_hash} not found in block tree")]
    ParentBlockMissing { block_hash: H256 },

    /// Epoch block commitment mismatch
    #[error("Epoch block commitment mismatch at position {position}")]
    EpochCommitmentMismatch { position: usize },

    /// Epoch block contains extra commitment
    #[error("Epoch block contains extra commitment at position {position}")]
    EpochExtraCommitment { position: usize },

    /// Epoch block missing expected commitment
    #[error("Epoch block missing expected commitment at position {position}")]
    EpochMissingCommitment { position: usize },

    /// Commitment transaction in wrong order
    #[error("Commitment transaction at position {position} in wrong order")]
    CommitmentWrongOrder { position: usize },
}

impl ValidationError {
    /// Single source of truth for failure-mode classification. Drives both
    /// `is_node_fault()` and `is_internal_failure()`. See
    /// [`PreValidationError::classify`] for the rationale.
    ///
    /// SAFETY: every variant MUST appear explicitly in the match below — no
    /// `_` wildcard. Adding a new variant without classifying it here is a
    /// compile error by design: silently defaulting would peer-attribute a
    /// local fault (or vice versa) and corrupt consensus.
    pub fn classify(&self) -> ErrorClass {
        match self {
            // Delegate to PreValidationError's classifier.
            Self::PreValidation(e) => e.classify(),
            // Task panic is always a node fault: a verifier thread crashed.
            Self::TaskPanicked { .. } => ErrorClass::NodeFault,
            // Local reth engine RPC transport failure — the EL is broken
            // on this node, not the peer's block. Abort + supervisor restart.
            Self::ExecutionLayerTransportFailed(_) => ErrorClass::NodeFault,
            // Hard local I/O failure inside shadow-tx generation (block-header
            // DB read, MDBX corruption, etc.) — retry cannot help, the DB is
            // broken on this node.
            Self::ShadowTxNodeFault(_) => ErrorClass::NodeFault,

            // Cancellation classification is sub-variant-dependent; delegate
            // so a future retry-plausible reason doesn't silently become a
            // node fault — that decision should be explicit at the reason
            // site. All current cancellation reasons (`HeightDifference`,
            // `ParentMissing`, `ChannelClosed`, `RepeatedCancellation`,
            // `PoAAborted`, `BlockMissing`) are local-side outcomes and route to
            // `SoftInternal` — the `IS_INTERNAL` const documents the
            // invariant and the compile-time tripwire enforces it. No
            // cancellation reason ever peer-attributes the child block.
            Self::ValidationCancelled { .. } => {
                if ValidationCancelReason::IS_INTERNAL {
                    ErrorClass::SoftInternal
                } else {
                    ErrorClass::Consensus
                }
            }
            // Prevalidation-time parent/snapshot lookups: eviction races, not
            // node faults. Recovery is passive via depth-prune + re-gossip.
            // The cancellation-time `ValidationCancelReason::ParentMissing`
            // routes via `ValidationCancelled` above — see the doc on
            // `Self::ParentBlockMissing` for the distinction.
            Self::ParentCommitmentSnapshotMissing { .. }
            | Self::ParentEpochSnapshotMissing { .. }
            | Self::ParentEmaSnapshotMissing { .. }
            | Self::CommitmentDedupLookupFailed(_)
            | Self::ParentBlockMissing { .. } => ErrorClass::SoftInternal,
            // Local `ExecutionPayloadCache` tore down the wait receiver
            // (LRU eviction under sync load, or explicit cache removal).
            // The node is healthy and the EL is fine — cache is just
            // saturated. Block parks in cache for retry. See the variant
            // doc for the full rationale.
            Self::ExecutionPayloadCacheEvicted { .. } => ErrorClass::SoftInternal,
            // Local VDF state hasn't caught up to the block's step position.
            // Not peer-attributable — the block may be valid once VDF catches
            // up. Block parks in cache for passive retry.
            Self::RecallRangeStepsUnavailable(_) => ErrorClass::SoftInternal,

            // Consensus rejections — peer's block is genuinely bad.
            Self::VdfValidationFailed(_)
            | Self::SeedDataInvalid(_)
            | Self::ExecutionLayerFailed(_)
            | Self::RecallRangeInvalid(_)
            | Self::ShadowTransactionInvalid(_)
            | Self::CommitmentValueInvalid { .. }
            | Self::CommitmentFeeInsufficient { .. }
            | Self::CommitmentVersionInvalid { .. }
            | Self::CommitmentTypeNotAllowed { .. }
            | Self::CommitmentOrderingFailed(_)
            | Self::CommitmentSnapshotRejected { .. }
            | Self::DuplicateCommitmentTransaction { .. }
            | Self::UnpledgePartitionNotOwned { .. }
            | Self::EpochCommitmentMismatch { .. }
            | Self::EpochExtraCommitment { .. }
            | Self::EpochMissingCommitment { .. }
            | Self::CommitmentWrongOrder { .. } => ErrorClass::Consensus,
        }
    }

    pub fn is_node_fault(&self) -> bool {
        self.classify().is_node_fault()
    }

    pub fn is_internal_failure(&self) -> bool {
        self.classify().is_internal_failure()
    }

    /// Most-specific label for per-stage metric recording. Distinguishes
    /// `node_fault` (local-state corruption / EL transport failure → abort
    /// + supervisor restart) from `internal_error` (soft-internal: block
    /// parks in cache for retry) from `invalid` (peer-attributable
    /// consensus rejection), so dashboards can isolate local-fault rates
    /// from peer-fault rates.
    ///
    /// The overall-result `label_for` closure at the dispatch site in
    /// `block_validation_task.rs` collapses `node_fault` and
    /// `internal_error` back to its default (`"invalid"` for
    /// `Invalid` / `"internal_error"` for `InternalFailure`) so the
    /// production-dashboard labels for the overall metric do not change.
    ///
    /// SAFETY: every variant MUST appear explicitly in the match below —
    /// no `_` wildcard. Adding a new variant without labelling it here is
    /// a compile error by design.
    pub fn metric_label(&self) -> &'static str {
        match self {
            Self::ValidationCancelled { .. } => "cancelled",
            Self::TaskPanicked { .. } => "panicked",
            // node-fault variants — distinct from generic "invalid" so
            // dashboards can isolate local-state corruption from
            // peer-attributable rejections.
            Self::ShadowTxNodeFault(_) | Self::ExecutionLayerTransportFailed(_) => "node_fault",
            // soft-internal — block parks for retry, not a peer fault.
            Self::ExecutionPayloadCacheEvicted { .. }
            | Self::ParentBlockMissing { .. }
            | Self::ParentCommitmentSnapshotMissing { .. }
            | Self::ParentEpochSnapshotMissing { .. }
            | Self::ParentEmaSnapshotMissing { .. }
            | Self::CommitmentDedupLookupFailed(_)
            | Self::RecallRangeStepsUnavailable(_) => "internal_error",
            // Per-variant snake_case tag — pre-validation may surface
            // node-fault, soft-internal, or peer-attributable rejections;
            // the generic `"invalid"` would undercount local-state corruption
            // at this stage.
            Self::PreValidation(e) => e.metric_reason(),
            // consensus rejections — all remaining variants.
            Self::VdfValidationFailed(_)
            | Self::SeedDataInvalid(_)
            | Self::ExecutionLayerFailed(_)
            | Self::RecallRangeInvalid(_)
            | Self::ShadowTransactionInvalid(_)
            | Self::CommitmentValueInvalid { .. }
            | Self::CommitmentFeeInsufficient { .. }
            | Self::CommitmentVersionInvalid { .. }
            | Self::CommitmentTypeNotAllowed { .. }
            | Self::CommitmentOrderingFailed(_)
            | Self::CommitmentSnapshotRejected { .. }
            | Self::DuplicateCommitmentTransaction { .. }
            | Self::UnpledgePartitionNotOwned { .. }
            | Self::EpochCommitmentMismatch { .. }
            | Self::EpochExtraCommitment { .. }
            | Self::EpochMissingCommitment { .. }
            | Self::CommitmentWrongOrder { .. } => "invalid",
        }
    }
}

#[cfg(test)]
mod metric_label_tests {
    //! Regression tests for the granular per-stage
    //! [`ValidationError::metric_label`] partitioning. The overall metric
    //! collapses these back to `"invalid"` / `"internal_error"` via the
    //! dispatch-site `label_for` closure, but per-stage call sites surface
    //! the granular labels so dashboards can isolate local-fault rates from
    //! peer-attributable rejections.

    use super::*;
    use crate::shadow_tx_generator::ShadowTxGenError;

    /// Each category of `ValidationError` maps to a distinct per-stage
    /// label. This is the load-bearing test that adding a new variant must
    /// be classified (the match in `metric_label()` has no `_` wildcard).
    #[test]
    fn metric_label_distinguishes_node_fault_from_consensus() {
        // cancelled — `ValidationCancelled` regardless of sub-reason.
        for reason in [
            ValidationCancelReason::HeightDifference,
            ValidationCancelReason::ParentMissing,
            ValidationCancelReason::ChannelClosed,
            ValidationCancelReason::RepeatedCancellation,
            ValidationCancelReason::PoAAborted,
            ValidationCancelReason::BlockMissing,
        ] {
            let err = ValidationError::ValidationCancelled { reason };
            assert_eq!(
                err.metric_label(),
                "cancelled",
                "ValidationCancelled (reason {:?}) must label as 'cancelled'",
                reason,
            );
        }

        // panicked — verifier thread crashed.
        let err = ValidationError::TaskPanicked {
            task: "poa".into(),
            details: "boom".into(),
        };
        assert_eq!(err.metric_label(), "panicked");

        // node_fault — local-state corruption / EL transport failure.
        let err = ValidationError::ShadowTxNodeFault("db corrupted".into());
        assert_eq!(err.metric_label(), "node_fault");
        let err = ValidationError::ExecutionLayerTransportFailed("rpc down".into());
        assert_eq!(err.metric_label(), "node_fault");

        // internal_error — soft-internal: block parks for retry.
        let err = ValidationError::ParentBlockMissing {
            block_hash: H256::zero(),
        };
        assert_eq!(err.metric_label(), "internal_error");
        let err = ValidationError::ParentCommitmentSnapshotMissing {
            block_hash: H256::zero(),
        };
        assert_eq!(err.metric_label(), "internal_error");
        let err = ValidationError::ParentEpochSnapshotMissing {
            block_hash: H256::zero(),
        };
        assert_eq!(err.metric_label(), "internal_error");
        let err = ValidationError::ParentEmaSnapshotMissing {
            block_hash: H256::zero(),
        };
        assert_eq!(err.metric_label(), "internal_error");
        let err = ValidationError::ExecutionPayloadCacheEvicted {
            evm_block_hash: Default::default(),
        };
        assert_eq!(err.metric_label(), "internal_error");
        let err = ValidationError::RecallRangeStepsUnavailable("steps unavailable".into());
        assert_eq!(err.metric_label(), "internal_error");

        // invalid — consensus-rejection variants (peer-attributable).
        let err = ValidationError::ShadowTransactionInvalid("bad treasury".into());
        assert_eq!(err.metric_label(), "invalid");
        let err = ValidationError::ExecutionLayerFailed("state root mismatch".into());
        assert_eq!(err.metric_label(), "invalid");
        let err = ValidationError::VdfValidationFailed("step mismatch".into());
        assert_eq!(err.metric_label(), "invalid");
        let err = ValidationError::SeedDataInvalid("bad seed".into());
        assert_eq!(err.metric_label(), "invalid");
        let err = ValidationError::RecallRangeInvalid("out of range".into());
        assert_eq!(err.metric_label(), "invalid");

        // PreValidation — delegates to the inner variant's `metric_reason()`
        // so dashboards can isolate node-fault / soft-internal / consensus
        // failures at the pre-validation stage.
        // Spot-check one variant from each `ErrorClass`:
        //   * NodeFault — `DatabaseError` (local MDBX I/O failure).
        let err = ValidationError::PreValidation(PreValidationError::DatabaseError {
            error: "mdbx i/o".into(),
        });
        assert_eq!(err.metric_label(), "database_error");
        //   * SoftInternal — `ParentNotInCache` (reorg/prune race; peer innocent).
        let err = ValidationError::PreValidation(PreValidationError::ParentNotInCache {
            parent_hash: H256::zero(),
            expected_height: 0,
        });
        assert_eq!(err.metric_label(), "parent_not_in_cache");
        //   * Consensus — `MerkleProofInvalid` (peer-attributable).
        let err =
            ValidationError::PreValidation(PreValidationError::MerkleProofInvalid("bad".into()));
        assert_eq!(err.metric_label(), "merkle_proof_invalid");
    }

    /// `PreValidationError::metric_reason` returns a distinct snake_case tag
    /// per variant; the match has no `_` wildcard so adding a new variant
    /// without tagging it is a compile error. Spot-check one representative
    /// from each `ErrorClass` (NodeFault / SoftInternal / Consensus) — the
    /// rest is covered by the compile-time exhaustiveness check.
    #[test]
    fn pre_validation_metric_reason_exhaustive_coverage() {
        // NodeFault — local MDBX I/O.
        let err = PreValidationError::DatabaseError {
            error: "mdbx i/o".into(),
        };
        assert_eq!(err.classify(), ErrorClass::NodeFault);
        assert_eq!(err.metric_reason(), "database_error");

        // NodeFault — block-bounds local-index inconsistency.
        let err = PreValidationError::BlockBoundsLookupError("empty index".into());
        assert_eq!(err.classify(), ErrorClass::NodeFault);
        assert_eq!(err.metric_reason(), "block_bounds_lookup");

        // NodeFault — verifier-thread panic captured by spawn_blocking.
        let err = PreValidationError::InternalTaskJoin("panicked".into());
        assert_eq!(err.classify(), ErrorClass::NodeFault);
        assert_eq!(err.metric_reason(), "internal_task_join");

        // SoftInternal — parent missing from in-memory cache due to prune/reorg race.
        let err = PreValidationError::ParentNotInCache {
            parent_hash: H256::zero(),
            expected_height: 0,
        };
        assert_eq!(err.classify(), ErrorClass::SoftInternal);
        assert_eq!(err.metric_reason(), "parent_not_in_cache");

        // Consensus — peer-attributable merkle proof failure.
        let err = PreValidationError::MerkleProofInvalid("bad".into());
        assert_eq!(err.classify(), ErrorClass::Consensus);
        assert_eq!(err.metric_reason(), "merkle_proof_invalid");

        // Consensus — peer-supplied ledger id inactive in the local chain.
        let err = PreValidationError::PoALedgerInactive { ledger_id: 99 };
        assert_eq!(err.classify(), ErrorClass::Consensus);
        assert_eq!(err.metric_reason(), "poa_ledger_inactive");
    }

    /// Regression coverage for the snapshot-treasury-underflow routing:
    /// the `SnapshotTreasuryUnderflow` sub-variant of `ShadowTxGenError`
    /// routes through `ShadowTxNodeFault`, which must produce the
    /// `node_fault` per-stage label so dashboards see local-snapshot
    /// corruption separately from peer-attributable rejections.
    #[test]
    fn metric_label_for_snapshot_treasury_underflow_is_node_fault() {
        // Mirror the routing used inside
        // `shadow_tx_gen_error_dispatch_tests::classify_shadow_err` so the
        // assertion stays in lockstep with the production classifier.
        let err = match ShadowTxGenError::SnapshotTreasuryUnderflow(
            "cannot pay 10 from balance 5".into(),
        ) {
            ShadowTxGenError::SnapshotTreasuryUnderflow(s) => {
                ValidationError::ShadowTxNodeFault(format!("snapshot treasury underflow: {s}"))
            }
            other => panic!("unexpected ShadowTxGenError variant: {other:?}"),
        };
        assert!(matches!(err, ValidationError::ShadowTxNodeFault(_)));
        assert!(err.is_node_fault());
        assert_eq!(
            err.metric_label(),
            "node_fault",
            "SnapshotTreasuryUnderflow must surface as 'node_fault' per-stage label",
        );
    }
}

#[cfg(test)]
mod recall_range_error_tests {
    use super::*;

    #[test]
    fn validation_error_recall_range_steps_unavailable_is_soft_internal() {
        let err = ValidationError::RecallRangeStepsUnavailable("no steps".into());
        assert_eq!(err.classify(), ErrorClass::SoftInternal);
        assert!(err.is_internal_failure());
        assert!(!err.is_node_fault());
        assert_eq!(err.metric_label(), "internal_error");
    }

    #[test]
    fn validation_error_recall_range_invalid_is_consensus() {
        let err = ValidationError::RecallRangeInvalid("mismatch".into());
        assert_eq!(err.classify(), ErrorClass::Consensus);
        assert!(!err.is_internal_failure());
        assert!(!err.is_node_fault());
        assert_eq!(err.metric_label(), "invalid");
    }

    // A transient DB read fault backing the commitment-replay dedup is a
    // LOCAL failure, not peer-attributable. It must park the block for retry
    // (SoftInternal), never discard it as invalid (Consensus) — a false
    // reject would be a liveness/consensus hazard. A genuine duplicate is a
    // separate path and remains `DuplicateCommitmentTransaction` (Consensus).
    #[test]
    fn validation_error_commitment_dedup_lookup_failed_is_soft_internal() {
        let err = ValidationError::CommitmentDedupLookupFailed("mdbx read".into());
        assert_eq!(err.classify(), ErrorClass::SoftInternal);
        assert!(err.is_internal_failure());
        assert!(!err.is_node_fault());
        assert_eq!(err.metric_label(), "internal_error");
        assert_eq!(err.metric_reason(), "commitment_dedup_lookup_failed");
    }

    #[test]
    fn validation_error_duplicate_commitment_is_consensus() {
        let err = ValidationError::DuplicateCommitmentTransaction {
            tx_id: H256::zero(),
        };
        assert_eq!(err.classify(), ErrorClass::Consensus);
        assert!(!err.is_internal_failure());
        assert!(!err.is_node_fault());
        assert_eq!(err.metric_label(), "invalid");
    }
}

impl ValidationError {
    /// Stable, bounded-cardinality label for the
    /// `irys.block.pre_validation_failed_total{reason}` /
    /// `irys.block.validation_failed_total{reason}` counters.  The caller
    /// chooses which counter to increment based on
    /// [`ValidationError::is_pre_validation`]; this method only returns the
    /// tag.  Delegates to [`PreValidationError::metric_reason`] for the
    /// pre-validation variant; other variants get a coarse tag matching the
    /// variant name.
    pub fn metric_reason(&self) -> &'static str {
        match self {
            Self::PreValidation(inner) => inner.metric_reason(),
            Self::ValidationCancelled { .. } => "validation_cancelled",
            Self::TaskPanicked { .. } => "task_panicked",
            Self::VdfValidationFailed(_) => "vdf_validation_failed",
            Self::SeedDataInvalid(_) => "seed_data_invalid",
            Self::ExecutionLayerFailed(_) => "execution_layer_failed",
            Self::RecallRangeInvalid(_) => "recall_range_invalid",
            Self::ShadowTransactionInvalid(_) => "shadow_tx_invalid",
            Self::CommitmentValueInvalid { .. } => "commitment_value_invalid",
            Self::CommitmentFeeInsufficient { .. } => "commitment_fee_insufficient",
            Self::CommitmentVersionInvalid { .. } => "commitment_version_invalid",
            Self::CommitmentTypeNotAllowed { .. } => "commitment_type_not_allowed",
            Self::CommitmentOrderingFailed(_) => "commitment_ordering_failed",
            Self::CommitmentSnapshotRejected { .. } => "commitment_snapshot_rejected",
            Self::DuplicateCommitmentTransaction { .. } => "duplicate_commitment_transaction",
            Self::UnpledgePartitionNotOwned { .. } => "unpledge_partition_not_owned",
            Self::ParentCommitmentSnapshotMissing { .. } => "parent_commitment_snapshot_missing",
            Self::ParentEpochSnapshotMissing { .. } => "parent_epoch_snapshot_missing",
            Self::ParentBlockMissing { .. } => "parent_block_missing",
            Self::EpochCommitmentMismatch { .. } => "epoch_commitment_mismatch",
            Self::EpochExtraCommitment { .. } => "epoch_extra_commitment",
            Self::EpochMissingCommitment { .. } => "epoch_missing_commitment",
            Self::CommitmentWrongOrder { .. } => "commitment_wrong_order",
            Self::ExecutionLayerTransportFailed(_) => "execution_layer_transport_failed",
            Self::RecallRangeStepsUnavailable(_) => "recall_range_steps_unavailable",
            Self::ShadowTxNodeFault(_) => "shadow_tx_node_fault",
            Self::ExecutionPayloadCacheEvicted { .. } => "execution_payload_cache_evicted",
            Self::ParentEmaSnapshotMissing { .. } => "parent_ema_snapshot_missing",
            Self::CommitmentDedupLookupFailed(_) => "commitment_dedup_lookup_failed",
        }
    }

    /// Returns true for the pre-validation variant so callers can route to
    /// `irys.block.pre_validation_failed_total` vs.
    /// `irys.block.validation_failed_total` without re-matching the enum.
    pub fn is_pre_validation(&self) -> bool {
        matches!(self, Self::PreValidation(_))
    }
}

/// Require the canonical form of the header fields.
///
/// The block signature covers the RLP encoding of the header. An absent
/// `Option` field can share its encoding with a zero value, and a field that
/// validation does not read would be unchecked bytes. A header therefore has
/// one canonical form:
/// - the PoA fields are canonical (see [`poa_fields_are_canonical`]);
/// - the Publish ledger has `expires = None` (see `validate_term_ledger_expiry`).
///
/// Cheap and independent of chain state, so it runs first in `prevalidate_block`,
/// before any signature work.
pub fn block_header_fields_are_canonical(
    block: &IrysBlockHeader,
) -> Result<(), PreValidationError> {
    poa_fields_are_canonical(&block.poa)?;
    for dl in &block.data_ledgers {
        if dl.ledger_id == DataLedger::Publish as u32 && dl.expires.is_some() {
            return Err(PreValidationError::TermLedgerExpiryMismatch {
                ledger_id: dl.ledger_id,
                expected: None,
                actual: dl.expires,
            });
        }
    }
    Ok(())
}

/// Require the canonical form of the PoA fields.
///
/// - A PoA with `tx_path` or `data_path` has `ledger_id = Some(_)`. The header
///   signature cannot tell `ledger_id = None` from `Some(0)`: with
///   `#[rlp(trailing)]`, both encode as an empty string when a path follows.
///   The producer takes `ledger_id` from the partition assignment in the parent
///   epoch snapshot, and drops a solution whose partition has no data ledger there.
/// - `tx_path` and `data_path` are both present and non-empty (a data PoA), or
///   both absent (a capacity PoA, with or without `ledger_id`). `poa_is_valid`
///   checks the paths only when it reads a data PoA ([`PoaData::is_data_poa`]),
///   and checks any other PoA against entropy alone. So a path on a capacity
///   PoA would be unchecked bytes in the signed header.
///
/// The producer applies the same rule before it signs.
pub fn poa_fields_are_canonical(poa: &PoaData) -> Result<(), PreValidationError> {
    if (poa.tx_path.is_some() || poa.data_path.is_some()) && poa.ledger_id.is_none() {
        return Err(PreValidationError::PoALedgerIdMissing);
    }
    match (&poa.tx_path, &poa.data_path) {
        (None, None) => Ok(()),
        (Some(tx_path), Some(data_path)) if !tx_path.0.is_empty() && !data_path.0.is_empty() => {
            Ok(())
        }
        _ => Err(PreValidationError::PoAPathsNotCanonical),
    }
}

/// Reject step counts that would underflow [`VDFLimiterInfo::first_step_number`].
fn vdf_step_count_is_consistent(
    global_step_number: u64,
    step_count: u64,
) -> Result<(), PreValidationError> {
    if step_count > global_step_number {
        return Err(PreValidationError::VDFCheckpointsInvalid(format!(
            "VDF step count {step_count} exceeds global step number {global_step_number}"
        )));
    }
    Ok(())
}

/// Expected cumulative `total_chunks` for a ledger at the candidate block:
/// parent frontier + chunks contributed by this block's included txs.
///
/// Must stay byte-for-byte identical to the producer formula
/// (`parent.total_chunks.saturating_add(calculate_chunks_added(...))`) so honest
/// blocks pass and adversarial frontier inflation/deflation is rejected.
fn expected_ledger_total_chunks(
    parent: &IrysBlockHeader,
    ledger: DataLedger,
    txs: &[DataTransactionHeader],
    chunk_size: u64,
) -> u64 {
    parent
        .ledger_total_chunks(ledger)
        .saturating_add(calculate_chunks_added(txs, chunk_size))
}

/// Reject a publish ledger whose flat ingress-proof list length is not
/// `publish_tx_count * N`, or whose peer-supplied `required_proof_count` is
/// not N. N is [`required_ingress_proofs_total`]: the configured total clamped
/// to the parent epoch's active stakes.
///
/// `ShadowTxGenerator` slices the flat proofs list as `[i*N .. i*N+N]` for each
/// publish tx `i`. A short/mis-sized peer-supplied list is a consensus-invalid
/// block; the per-tx `get_ingress_proofs` check keys off the peer-supplied
/// `required_proof_count` and so passes a crafted block (e.g.
/// `required_proof_count = 1`, one proof, N = 3). Running this aggregate check in
/// `prevalidate_block` — ahead of shadow-tx generation — makes the rejection
/// early and uniform. (The generator's checked slice is the total panic-proof
/// backstop; this guard just moves the rejection earlier.)
///
/// N MUST be taken at the block's OWN timestamp so this guard agrees with block
/// production, `data_txs_are_valid` and `ShadowTxGenerator`, which all size
/// proofs by N at the block timestamp. An honestly-produced block therefore
/// always passes this guard, including the first block after a hardfork that
/// changes N.
fn publish_ingress_proof_count_is_valid(
    publish_ledger: &DataTransactionLedger,
    publish_tx_count: usize,
    number_of_ingress_proofs_total: u8,
) -> Result<(), PreValidationError> {
    let Some(proofs) = &publish_ledger.proofs else {
        return Ok(());
    };
    let proof_count = proofs.len();
    let mismatch = || PreValidationError::PublishLedgerProofCountMismatch {
        proof_count,
        tx_count: publish_tx_count,
    };
    // Multiply with checked arithmetic. Overflow is unreachable for a valid block
    // (tx count and N are bounded), so fail closed as a mismatch.
    let n = usize::from(number_of_ingress_proofs_total);
    let Some(expected) = publish_tx_count.checked_mul(n) else {
        return Err(mismatch());
    };
    if proof_count != expected {
        return Err(mismatch());
    }
    // Pin the peer-supplied `required_proof_count` to N. The per-tx signature
    // check in `prevalidate_block` slices proofs via `get_ingress_proofs`, which
    // trusts this field; an understated value would leave later proofs unverified
    // in prevalidation even though the aggregate length matches.
    let required_proof_count = publish_ledger.required_proof_count.map_or(0, usize::from);
    if required_proof_count != n {
        return Err(PreValidationError::IngressProofCountMismatch {
            expected: n,
            actual: required_proof_count,
        });
    }
    Ok(())
}

fn ingress_proof_chain_ids_are_valid(
    publish_ledger: &DataTransactionLedger,
    chain_id: u64,
) -> Result<(), PreValidationError> {
    if publish_ledger.proofs.is_none() {
        return Ok(());
    }

    for tx_id in &publish_ledger.tx_ids.0 {
        let tx_proofs = get_ingress_proofs(publish_ledger, tx_id).map_err(|e| {
            PreValidationError::InvalidIngressProof {
                tx_id: *tx_id,
                reason: e.to_string(),
            }
        })?;
        for ingress_proof in tx_proofs.iter() {
            if ingress_proof.chain_id != chain_id {
                return Err(PreValidationError::InvalidIngressProof {
                    tx_id: *tx_id,
                    reason: format!(
                        "Ingress proof chain ID mismatch: expected {chain_id}, got {}",
                        ingress_proof.chain_id
                    ),
                });
            }
        }
    }

    Ok(())
}

/// Full pre-validation steps for a block
#[tracing::instrument(level = "trace", skip_all, fields(block.hash = %sealed_block.header().block_hash, block.height = sealed_block.header().height))]
pub async fn prevalidate_block(
    sealed_block: &SealedBlock,
    previous_block: &IrysBlockHeader,
    parent_epoch_snapshot: Arc<EpochSnapshot>,
    config: Config,
    pool: Arc<rayon::ThreadPool>,
    reward_curve: Arc<HalvingCurve>,
    parent_ema_snapshot: &EmaSnapshot,
) -> Result<(), PreValidationError> {
    let block = sealed_block.header();
    let transactions = sealed_block.transactions();

    block_header_fields_are_canonical(block)?;

    // Length compare. Reject before PoA, VDF, and ingress-proof signer recovery.
    // `SealedBlock::new` rejects duplicate ledger entries and pairs header ids
    // with body txs, so this is the Publish count.
    let max_publish_txs = config.consensus.mempool.max_publish_txs_per_block;
    let publish_tx_count = transactions.get_ledger_txs(DataLedger::Publish).len();
    if publish_tx_count > max_publish_txs as usize {
        return Err(PreValidationError::TooManyPublishTxs {
            max: max_publish_txs,
            got: publish_tx_count,
        });
    }

    // Pin the proof list to `count × N` before any check slices or recovers
    // proofs. Until then, slicing trusts the peer-supplied `required_proof_count`.
    let publish_ledger = block
        .data_ledgers
        .iter()
        .find(|dl| dl.ledger_id == DataLedger::Publish as u32)
        .ok_or_else(|| PreValidationError::InvalidDataLedgersLength {
            expected: DataLedger::Publish.into(),
            got: block.data_ledgers.len(),
        })?;
    // N is taken at the block's own timestamp to match block production and
    // `data_txs_are_valid`, so an honestly-produced block always passes — see the
    // doc comment on `publish_ingress_proof_count_is_valid`.
    publish_ingress_proof_count_is_valid(
        publish_ledger,
        publish_tx_count,
        required_ingress_proofs_total(
            &config.consensus.hardforks,
            block.timestamp_secs(),
            &parent_epoch_snapshot,
        ),
    )?;
    // Reject a proof signed for another chain before PoA and VDF work.
    ingress_proof_chain_ids_are_valid(publish_ledger, config.consensus.chain_id)?;

    debug!(
        block.hash = ?block.block_hash,
        block.height = ?block.height,
        "Prevalidating block",
    );

    let poa_chunk: &[u8] = match &block.poa.chunk {
        Some(chunk) => chunk.as_ref(),
        None => return Err(PreValidationError::PoAChunkMissing),
    };
    poa_chunk_within_configured_len(poa_chunk, config.consensus.chunk_size)?;

    let block_poa_hash: H256 = irys_types::hash_sha256(poa_chunk).into();
    if block.chunk_hash != block_poa_hash {
        return Err(PreValidationError::PoAChunkHashMismatch {
            expected: block.chunk_hash,
            got: block_poa_hash,
            ledger_id: None,
            ledger_chunk_offset: None,
        });
    }

    // Check prev_output (vdf)
    if irys_vdf::verify::prev_output_is_valid(block, previous_block).is_err() {
        return Err(PreValidationError::VDFPreviousOutputMismatch {
            got: block.vdf_limiter_info.prev_output,
            expected: previous_block.vdf_limiter_info.output,
        });
    }
    debug!(
        block.hash = ?block.block_hash,
        block.height = ?block.height,
        "prev_output_is_valid",
    );

    // Step-number continuity (prev_output only checks the hash value).
    // Guard underflow before first_step_number().
    vdf_step_count_is_consistent(
        block.vdf_limiter_info.global_step_number,
        block.vdf_limiter_info.steps.len() as u64,
    )?;
    let claimed_prev_step = block.vdf_limiter_info.first_step_number().saturating_sub(1);
    let parent_step = previous_block.vdf_limiter_info.global_step_number;
    if claimed_prev_step != parent_step {
        return Err(PreValidationError::VDFCheckpointsInvalid(format!(
            "VDF step discontinuity: block first step {} does not follow parent global step {parent_step}",
            claimed_prev_step + 1
        )));
    }

    // Check block height continuity
    height_is_valid(block, previous_block)?;
    debug!(
        block.hash = ?block.block_hash,
        block.height = ?block.height,
        "height_is_valid",
    );

    // Check block timestamp drift
    timestamp_is_valid(
        block.timestamp.as_millis(),
        previous_block.timestamp.as_millis(),
        config.consensus.max_future_timestamp_drift_millis,
    )?;

    // Check the difficulty
    let consensus_context = parent_epoch_snapshot.consensus_context();
    let (expected_diff, _) =
        consensus_context.child_difficulty(block.height, block.timestamp, previous_block);
    if block.diff != expected_diff {
        return Err(PreValidationError::DifficultyMismatch {
            expected: expected_diff,
            got: block.diff,
        });
    }

    // Validate the last_diff_timestamp field
    let expected_timestamp =
        consensus_context.child_last_diff_timestamp(block.height, block.timestamp, previous_block);
    if block.last_diff_timestamp != expected_timestamp {
        return Err(PreValidationError::LastDiffTimestampMismatch {
            expected: expected_timestamp,
            got: block.last_diff_timestamp,
        });
    }

    debug!(
        block.hash = ?block.block_hash,
        block.height = ?block.height,
        "difficulty_and_last_diff_timestamp_are_valid",
    );

    data_ledgers_empty_while_pending_resize(block, &consensus_context)?;

    // Validate previous_cumulative_diff points to parent's cumulative_diff
    previous_cumulative_difficulty_is_valid(block, previous_block)?;
    debug!(
        block.hash = ?block.block_hash,
        block.height = ?block.height,
        "previous_cumulative_difficulty_is_valid",
    );

    // Check the cumulative difficulty
    cumulative_difficulty_is_valid(block, previous_block, &consensus_context)?;
    debug!(
        block.hash = ?block.block_hash,
        block.height = ?block.height,
        "cumulative_difficulty_is_valid",
    );

    check_poa_data_expiration(&block.poa, parent_epoch_snapshot.clone())?;
    debug!("poa data not expired");

    // Cheap ownership check before the expensive entropy work in `poa_is_valid`.
    // Both ownership checks apply from the Echo hardfork on.
    if config
        .consensus
        .hardforks
        .is_echo_active_at_height(block.height)
    {
        poa_partition_is_owned_by_miner(
            block.poa.partition_hash,
            block.miner_address,
            &parent_epoch_snapshot,
        )?;
        // Here as well as in `poa_is_valid`, which trusted sync skips
        poa_ledger_matches_assignment(&block.poa, &parent_epoch_snapshot)?;
        debug!(
            block.hash = ?block.block_hash,
            block.height = ?block.height,
            "poa_partition_is_owned_by_miner and poa_ledger_matches_assignment",
        );
    }

    // Check the solution_hash
    solution_hash_is_valid(block, previous_block)?;
    debug!(
        block.hash = ?block.block_hash,
        block.height = ?block.height,
        "solution_hash_is_valid",
    );

    // Verify the solution_hash cryptographic link to PoA chunk, partition_chunk_offset and VDF seed
    solution_hash_link_is_valid(block, poa_chunk, &config.consensus.hardforks)?;
    debug!(
        block.hash = ?block.block_hash,
        block.height = ?block.height,
        "solution_hash_link_is_valid",
    );

    // Check the previous solution hash references the parent correctly
    previous_solution_hash_is_valid(block, previous_block)?;
    debug!(
        block.hash = ?block.block_hash,
        block.height = ?block.height,
        "previous_solution_hash_is_valid",
    );

    // Validate VDF seeds/next_seed against parent before any VDF-related processing
    let vdf_reset_frequency: u64 = config.vdf.reset_frequency as u64;
    if irys_vdf::verify::is_seed_data_valid(block, previous_block, vdf_reset_frequency).is_err() {
        return Err(PreValidationError::VDFCheckpointsInvalid(
            "Seed data is invalid".to_string(),
        ));
    }

    // Ensure the last_epoch_hash field correctly references the most recent epoch block
    last_epoch_hash_is_valid(
        block,
        previous_block,
        config.consensus.epoch.num_blocks_in_epoch,
    )?;
    debug!(
        block.hash = ?block.block_hash,
        block.height = ?block.height,
        "last_epoch_hash_is_valid",
    );

    // We only check last_step_checkpoints during pre-validation.
    // A spawn_blocking JoinError is a local panic in the verifier thread, not
    // a consensus failure — it must never be mapped to VDFCheckpointsInvalid.
    let pool_clone = Arc::clone(&pool);
    let vdf_info = block.vdf_limiter_info.clone();
    let vdf_config = config.vdf.clone();
    tokio::task::spawn_blocking(move || {
        last_step_checkpoints_is_valid(&pool_clone, &vdf_info, &vdf_config)
    })
    .await
    .map_err(|e| {
        error!(
            block.hash = ?block.block_hash,
            block.height = ?block.height,
            error = %e,
            "spawn_blocking for last_step_checkpoints_is_valid failed",
        );
        PreValidationError::InternalTaskJoin(format!("last_step_checkpoints_is_valid: {e}"))
    })?
    .map_err(|e| PreValidationError::VDFCheckpointsInvalid(e.to_string()))?;

    // The oracle price bound and the EMA rules change at Delta, resolved at the
    // block's own timestamp.
    let ema_rules = config.consensus.ema_rules_at(block.timestamp_secs());

    // Check that the oracle price does not exceed the EMA pricing parameters
    let oracle_price_valid = EmaSnapshot::oracle_price_is_valid(
        block.oracle_irys_price,
        previous_block.oracle_irys_price,
        &ema_rules,
    );
    if !oracle_price_valid {
        return Err(PreValidationError::OraclePriceInvalid);
    }

    // Check that the EMA has been correctly calculated
    let ema_valid = {
        let res = parent_ema_snapshot
            .calculate_ema_for_new_block(previous_block, block.oracle_irys_price, &ema_rules)
            .ema;
        res == block.ema_irys_price
    };
    if !ema_valid {
        return Err(PreValidationError::EmaMismatch);
    }

    let full_reward = full_block_reward(
        &reward_curve,
        config.consensus.difficulty_adjustment.block_time,
        previous_block.height(),
    )
    .map_err(|e| PreValidationError::RewardCurveError(e.to_string()))?;
    // The declared PoA kind is safe to use: `poa_is_valid` verifies a data PoA
    // against its data path and an entropy PoA against computed entropy.
    // Trusted sync skips `poa_is_valid`, so there the kind is trusted like the
    // rest of the PoA.
    let is_capacity_poa = !block.poa.is_data_poa();
    let reward = split_block_reward(
        full_reward,
        &config.consensus,
        block.timestamp_secs(),
        is_capacity_poa,
    )
    .map_err(|e| PreValidationError::RewardCurveError(e.to_string()))?;

    // Check valid curve price
    if reward.miner.amount != block.reward_amount {
        return Err(PreValidationError::RewardMismatch {
            got: block.reward_amount,
            expected: reward.miner.amount,
        });
    }

    // Declared payout (header) must match the registered payout for the miner
    // (stake entry reward_address on the parent epoch snapshot, or miner if unstaked).
    let registered_reward = parent_epoch_snapshot.resolve_reward_address(block.miner_address);
    if block.reward_address != registered_reward {
        return Err(PreValidationError::RewardAddressMismatch {
            got: block.reward_address,
            expected: registered_reward,
            miner: block.miner_address,
        });
    }

    // Authenticate the block before per-proof signature work.
    if !block.is_signature_valid() {
        return Err(PreValidationError::BlockSignatureInvalid);
    }

    validate_ingress_proof_signers(block, &parent_epoch_snapshot)?;
    debug!(
        block.hash = ?block.block_hash,
        block.height = ?block.height,
        "ingress_proof_signers_valid",
    );

    // ========================================
    // Data Ledger Validation
    // ========================================
    // Ensure only active data ledgers are present in the block
    let cascade_for_epoch = config
        .consensus
        .hardforks
        .cascade_for_epoch(&parent_epoch_snapshot);

    // Validate 'expires' field on term ledgers
    validate_term_ledger_expiry(block, &config.consensus, cascade_for_epoch)?;
    for ledger in &block.data_ledgers {
        match DataLedger::try_from(ledger.ledger_id) {
            Ok(DataLedger::Publish | DataLedger::Submit) => {
                // Always valid
            }
            Ok(DataLedger::OneYear | DataLedger::ThirtyDay) if cascade_for_epoch.is_active() => {
                // Valid when Cascade hardfork is active
            }
            _ => {
                return Err(PreValidationError::InvalidLedgerId {
                    ledger_id: ledger.ledger_id,
                    block_height: block.height,
                });
            }
        }
    }

    // ========================================
    // Transaction validation
    // ========================================

    // Validate all data ledger transactions: count, IDs, and signatures
    let max_data_txs = config
        .node_config
        .consensus_config()
        .mempool
        .max_data_txs_per_block;
    let mut total_term_txs: usize = 0;

    for dl in &block.data_ledgers {
        let ledger = DataLedger::try_from(dl.ledger_id).map_err(|_| {
            PreValidationError::InvalidLedgerId {
                ledger_id: dl.ledger_id,
                block_height: block.height,
            }
        })?;

        let ledger_txs = transactions.get_ledger_txs(ledger);
        validate_transactions(&pool, ledger_txs, &dl.tx_ids.0)?;
        debug!(
            block.hash = ?block.block_hash,
            block.height = ?block.height,
            ledger = ?ledger,
            "{:?}_transactions_valid", ledger,
        );

        // Count term ledger txs for max_data_txs enforcement
        if ledger != DataLedger::Publish {
            total_term_txs += ledger_txs.len();
        }
    }

    // Enforce max_data_txs_per_block across all term ledgers (Submit + OneYear +
    // ThirtyDay) BEFORE the per-ledger tx_root recompute below — the count limit is an
    // O(1) structural check, so reject an over-sized block before doing O(N) merkle work.
    if total_term_txs > max_data_txs as usize {
        return Err(PreValidationError::TooManyDataTxs {
            max: max_data_txs,
            got: total_term_txs,
        });
    }

    // Recompute each ledger's sealed integrity fields from the included txs and compare
    // against the signed header:
    //   * `tx_root` — merkle root of folded `(data_root, prefix_hash)` leaves. Any
    //     tampering with a tx's `data_root`/`prefix_hash` relative to the signed root is
    //     rejected here.
    //   * `total_chunks` — cumulative chunk frontier = parent total + chunks contributed
    //     by this block's txs (same formula the producer writes). Without this check a
    //     peer can inflate/deflate capacity/expiry/PoA bounds while keeping a valid
    //     `tx_root`.
    // `ledger_txs` is in `dl.tx_ids` order (asserted by `validate_transactions` above),
    // matching the order the fold uses. Empty ledgers fold to `H256::zero()` /
    // `parent.total_chunks + 0`. Uses `compute_tx_root` (root-only) to avoid building
    // per-leaf proofs validation discards.
    let chunk_size = config.consensus.chunk_size;
    for dl in &block.data_ledgers {
        let ledger = DataLedger::try_from(dl.ledger_id).map_err(|_| {
            PreValidationError::InvalidLedgerId {
                ledger_id: dl.ledger_id,
                block_height: block.height,
            }
        })?;
        let ledger_txs = transactions.get_ledger_txs(ledger);
        // Reject structurally-invalid data txs (zero data_size, prefix_size > data_size,
        // foreign chain_id, or exceeding config.consensus.mempool.max_data_tx_chunks)
        // BEFORE recomputing the tx_root, using the same shared predicate
        // as mempool ingress (`data_tx_structural_defect`) so the two gates can't drift and a
        // hand-crafted peer block can't smuggle past consensus what ingress rejects. One pass.
        if let Some((tx, defect)) = ledger_txs.iter().find_map(|tx| {
            data_tx_structural_defect(
                tx,
                config.consensus.chain_id,
                chunk_size,
                config.consensus.mempool.max_data_tx_chunks,
            )
            .map(|d| (tx, d))
        }) {
            return Err(match defect {
                DataTxStructuralDefect::ZeroDataSize => PreValidationError::ZeroSizeDataTx {
                    ledger_id: dl.ledger_id,
                    txid: tx.id,
                },
                DataTxStructuralDefect::PrefixSizeExceedsDataSize {
                    prefix_size,
                    data_size,
                } => PreValidationError::PrefixSizeExceedsDataSize {
                    ledger_id: dl.ledger_id,
                    txid: tx.id,
                    prefix_size,
                    data_size,
                },
                DataTxStructuralDefect::ChainIdMismatch { expected, actual } => {
                    PreValidationError::DataTxChainIdMismatch {
                        ledger_id: dl.ledger_id,
                        txid: tx.id,
                        expected,
                        actual,
                    }
                }
                DataTxStructuralDefect::DataSizeExceedsMax { chunks, max_chunks } => {
                    PreValidationError::DataSizeExceedsMax {
                        ledger_id: dl.ledger_id,
                        txid: tx.id,
                        chunks,
                        max_chunks,
                    }
                }
            });
        }
        let recomputed_tx_root = DataTransactionLedger::compute_tx_root(ledger_txs);
        if recomputed_tx_root != dl.tx_root {
            return Err(PreValidationError::TxRootMismatch {
                ledger_id: dl.ledger_id,
                expected: dl.tx_root,
                recomputed: recomputed_tx_root,
            });
        }
        let recomputed_total_chunks =
            expected_ledger_total_chunks(previous_block, ledger, ledger_txs, chunk_size);
        if recomputed_total_chunks != dl.total_chunks {
            return Err(PreValidationError::TotalChunksMismatch {
                ledger_id: dl.ledger_id,
                expected: dl.total_chunks,
                recomputed: recomputed_total_chunks,
            });
        }
    }

    // The proof list was pinned to `count × N` at the top of this function.
    let publish_txs = transactions.get_ledger_txs(DataLedger::Publish);

    // Flatten (proof, data_root) pairs across publish txs so the parallel
    // verify below fans out across every proof rather than per-tx batches.
    let estimated_proofs = publish_ledger
        .required_proof_count
        .map_or(publish_txs.len(), |c| publish_txs.len() * c as usize);
    let mut ingress_pairs: Vec<(IngressProof, H256)> = Vec::with_capacity(estimated_proofs);
    for tx_header in publish_txs.iter() {
        let tx_proofs = get_ingress_proofs(publish_ledger, &tx_header.id)
            .map_err(|_| PreValidationError::IngressProofsMissing)?;
        for proof in tx_proofs.0 {
            ingress_pairs.push((proof, tx_header.data_root));
        }
    }
    pool.install(|| {
        ingress_pairs.par_iter().try_for_each(|(proof, data_root)| {
            proof
                .pre_validate(data_root)
                .map(|_| ())
                .map_err(|e| PreValidationError::IngressProofSignatureInvalid(e.to_string()))
        })
    })?;
    debug!(
        block.hash = ?block.block_hash,
        block.height = ?block.height,
        "ingress_proofs_valid",
    );

    // Validate commitment ledger transactions
    let commitment_ledger = block
        .system_ledgers
        .iter()
        .find(|b| b.ledger_id == SystemLedger::Commitment);

    let commitment_txs = transactions.get_ledger_system_txs(SystemLedger::Commitment);

    if let Some(commitment_ledger) = commitment_ledger {
        // Reject commitment txs carrying a foreign `chain_id` (applies to epoch + non-epoch
        // blocks): `chain_id` is a signed field, so a mismatch means the tx was signed for
        // another chain. Consensus backstop for the matching ingress check.
        if let Some((tx_id, position, actual)) =
            find_commitment_chain_id_mismatch(commitment_txs, config.consensus.chain_id)
        {
            return Err(PreValidationError::CommitmentChainIdMismatch {
                tx_id,
                position,
                expected: config.consensus.chain_id,
                actual,
            });
        }
        // Check commitment tx count limit (skip for epoch blocks which contain rollup of all epoch txs)
        let is_epoch_block = block.height.is_multiple_of(
            config
                .node_config
                .consensus_config()
                .epoch
                .num_blocks_in_epoch,
        );
        if !is_epoch_block {
            let max_commitment_txs = config
                .node_config
                .consensus_config()
                .mempool
                .max_commitment_txs_per_block;
            if commitment_txs.len() > max_commitment_txs as usize {
                return Err(PreValidationError::TooManyCommitmentTxs {
                    max: max_commitment_txs,
                    got: commitment_txs.len(),
                });
            }

            // Validate commitment transaction versions against hardfork rules (cheap check before signatures)
            if let Some((tx_id, position, version, minimum)) = find_invalid_commitment_version(
                &config.consensus,
                commitment_txs,
                block.timestamp_secs(),
            ) {
                return Err(PreValidationError::CommitmentVersionInvalid {
                    tx_id,
                    position,
                    version,
                    minimum,
                });
            }
        }

        // Validate commitment transactions: count, IDs, and signatures
        validate_transactions(&pool, commitment_txs, &commitment_ledger.tx_ids.0)?;
        debug!(
            block.hash = ?block.block_hash,
            block.height = ?block.height,
            "commitment_transactions_valid",
        );
    } else if !commitment_txs.is_empty() {
        // Commitment transactions provided but no commitment ledger in block header
        return Err(PreValidationError::UnexpectedCommitmentTransactions);
    }

    Ok(())
}

/// Finds the first commitment transaction with an invalid version according to hardfork rules.
/// Returns `Some((tx_id, position, version, minimum))` if an invalid tx is found, `None` if all are valid.
fn find_invalid_commitment_version(
    config: &ConsensusConfig,
    commitment_txs: &[CommitmentTransaction],
    timestamp: UnixTimestamp,
) -> Option<(H256, usize, u8, u8)> {
    let min_version = config.hardforks.minimum_commitment_version_at(timestamp)?;
    for (idx, tx) in commitment_txs.iter().enumerate() {
        if tx.version() < min_version {
            return Some((tx.id(), idx, tx.version(), min_version));
        }
    }
    None
}

/// Finds the first commitment transaction whose `chain_id` differs from `expected_chain_id`.
/// Returns `Some((tx_id, position, actual_chain_id))` if a foreign-chain tx is found, else
/// `None`. `chain_id` is a signed field, so a mismatch means the tx was signed for another
/// chain and must not be admitted into a block on this one.
fn find_commitment_chain_id_mismatch(
    commitment_txs: &[CommitmentTransaction],
    expected_chain_id: u64,
) -> Option<(H256, usize, u64)> {
    commitment_txs
        .iter()
        .enumerate()
        .find(|(_, tx)| tx.chain_id() != expected_chain_id)
        .map(|(idx, tx)| (tx.id(), idx, tx.chain_id()))
}

/// Validate transactions against expected IDs from the block header.
/// Checks: count matches, IDs match in order, signatures are valid.
fn validate_transactions<T: IrysTransactionCommon + Sync>(
    pool: &rayon::ThreadPool,
    txs: &[T],
    expected_ids: &[IrysTransactionId],
) -> Result<(), PreValidationError> {
    if txs.len() != expected_ids.len() {
        let provided_ids: std::collections::HashSet<_> =
            txs.iter().map(IrysTransactionCommon::id).collect();
        let missing: Vec<_> = expected_ids
            .iter()
            .filter(|id| !provided_ids.contains(id))
            .copied()
            .collect();
        return Err(PreValidationError::MissingTransactions(missing));
    }

    pool.install(|| {
        txs.par_iter()
            .zip(expected_ids.par_iter())
            .try_for_each(|(tx, expected_id)| {
                let actual_id = tx.id();
                if actual_id != *expected_id {
                    return Err(PreValidationError::TransactionIdMismatch {
                        expected: *expected_id,
                        actual: actual_id,
                    });
                }
                if !tx.is_signature_valid() {
                    return Err(PreValidationError::InvalidTransactionSignature(actual_id));
                }
                Ok(())
            })
    })
}

// compares block timestamp against parent block
// errors if the block has a lower timestamp than the parent block
// compares timestamps of block against current system time
// errors on drift more than MAX_TIMESTAMP_DRIFT_SECS into future
pub fn timestamp_is_valid(
    current: u128,
    parent: u128,
    allowed_drift: u128,
) -> Result<(), PreValidationError> {
    // note: we have to make sure we don't overlap the parent's timestamp (even though it's very unlikely)
    if current <= parent {
        return Err(PreValidationError::TimestampOlderThanParent { current, parent });
    }

    // Read "now" from the process clock (explicitly, not via UnixTimestampMs::now,
    // which is intentionally un-funneled). Block timestamps are produced from this
    // same clock, so under accelerated tests they race ahead together and are not
    // rejected as "too far in the future"; other now() consumers stay on real time
    // so virtual time can't outrun real-time p2p/data-sync work. In production the
    // process clock is the real OS clock (unchanged behavior).
    let now_ms = irys_types::global_clock()
        .now_ms()
        .map_err(|e| PreValidationError::SystemTimeError(e.to_string()))?
        .as_millis();

    let max_future = now_ms + allowed_drift;

    if current > max_future {
        return Err(PreValidationError::TimestampTooFarInFuture {
            current,
            now: now_ms,
        });
    }

    Ok(())
}

/// Checks PoA data chunk data solution partitions has not expired
pub fn check_poa_data_expiration(
    poa: &PoaData,
    epoch_snapshot: Arc<EpochSnapshot>,
) -> Result<(), PreValidationError> {
    let is_data_partition_assigned = epoch_snapshot
        .partition_assignments
        .data_partitions
        .contains_key(&poa.partition_hash);

    // if is a data chunk
    if poa.is_data_poa() && !is_data_partition_assigned {
        return Err(PreValidationError::PoADataPartitionExpired {
            partition_hash: poa.partition_hash,
        });
    };
    Ok(())
}

/// While the Fission activation is pending on this branch the data ledgers
/// must stay empty: E is validated under this same pending context, so
/// `PartitionResizeState::activate` can then never fail `NonEmptyLedgers`.
pub fn data_ledgers_empty_while_pending_resize(
    block: &IrysBlockHeader,
    consensus_context: &EpochConsensusContext,
) -> Result<(), PreValidationError> {
    if consensus_context.pending_activation()
        && let Some(ledger) = block.data_ledgers.iter().find(|l| l.total_chunks != 0)
    {
        return Err(PreValidationError::DataLedgersNotEmptyWhilePendingResize {
            ledger_id: ledger.ledger_id,
            total_chunks: ledger.total_chunks,
        });
    }
    Ok(())
}

/// A PoA proves the block's miner stores the partition it names, so the
/// partition must be assigned (data or capacity) to that miner in the parent
/// epoch snapshot. Entropy is a public function of (miner, partition, offset),
/// so without this check any address could mine any partition hash, pledged or
/// not.
pub fn poa_partition_is_owned_by_miner(
    partition_hash: H256,
    miner_address: IrysAddress,
    epoch_snapshot: &EpochSnapshot,
) -> Result<(), PreValidationError> {
    // `get_assignment` covers data and capacity partitions: honest miners also
    // submit entropy-chunk PoAs from data partitions.
    let owner = epoch_snapshot
        .partition_assignments
        .get_assignment(partition_hash)
        .map(|assignment| assignment.miner_address);
    if owner != Some(miner_address) {
        return Err(PreValidationError::PoAPartitionNotOwned {
            partition_hash,
            miner: miner_address,
            owner,
        });
    }
    Ok(())
}

/// A data PoA's `ledger_id` must be the ledger its partition is assigned to in
/// the parent epoch snapshot: the partition's `slot_index` is only meaningful
/// within that ledger. Entropy PoAs (no `data_path`/`tx_path`) are not bound to
/// a ledger.
pub fn poa_ledger_matches_assignment(
    poa: &PoaData,
    epoch_snapshot: &EpochSnapshot,
) -> Result<(), PreValidationError> {
    let Some(poa_ledger_id) = poa.ledger_id.filter(|_| poa.is_data_poa()) else {
        return Ok(());
    };
    let assigned_ledger_id = epoch_snapshot
        .partition_assignments
        .get_assignment(poa.partition_hash)
        .and_then(|assignment| assignment.ledger_id);
    if assigned_ledger_id != Some(poa_ledger_id) {
        return Err(PreValidationError::PoALedgerMismatch {
            partition_hash: poa.partition_hash,
            poa_ledger_id,
            assigned_ledger_id,
        });
    }
    Ok(())
}

/// Validates if a block's cumulative difficulty equals the previous cumulative difficulty
/// plus the expected hashes from its new difficulty. Returns Ok if valid.
///
/// Note: Requires valid block difficulty - `prevalidate_block` checks it first.
pub fn cumulative_difficulty_is_valid(
    block: &IrysBlockHeader,
    previous_block: &IrysBlockHeader,
    consensus_context: &EpochConsensusContext,
) -> Result<(), PreValidationError> {
    let cumulative_diff = consensus_context.child_cumulative_diff(
        block.height,
        block.timestamp,
        previous_block,
        block.diff,
    );
    if cumulative_diff == block.cumulative_diff {
        Ok(())
    } else {
        Err(PreValidationError::CumulativeDifficultyMismatch {
            expected: cumulative_diff,
            got: block.cumulative_diff,
        })
    }
}

/// Validates that the block's previous_cumulative_diff equals the parent's cumulative_diff
pub fn previous_cumulative_difficulty_is_valid(
    block: &IrysBlockHeader,
    previous_block: &IrysBlockHeader,
) -> Result<(), PreValidationError> {
    if block.previous_cumulative_diff == previous_block.cumulative_diff {
        Ok(())
    } else {
        Err(PreValidationError::PreviousCumulativeDifficultyMismatch {
            expected: previous_block.cumulative_diff,
            got: block.previous_cumulative_diff,
        })
    }
}

/// Checks to see if the `solution_hash` exceeds the difficulty threshold
/// of the previous block
///
/// Note: Requires valid block difficulty - `prevalidate_block` checks it first.
pub fn solution_hash_is_valid(
    block: &IrysBlockHeader,
    previous_block: &IrysBlockHeader,
) -> Result<(), PreValidationError> {
    let solution_hash = block.solution_hash;
    let solution_diff = hash_to_number(&solution_hash.0);

    if solution_diff >= previous_block.diff {
        Ok(())
    } else {
        Err(PreValidationError::SolutionHashBelowDifficulty {
            expected: previous_block.diff,
            got: solution_diff,
        })
    }
}

/// Validates the cryptographic link between solution_hash and its inputs:
/// PoA chunk bytes, partition_chunk_offset (little-endian), and the VDF seed (vdf_limiter_info.output).
/// Delta, resolved at the block's own timestamp, selects the hash order.
pub fn solution_hash_link_is_valid(
    block: &IrysBlockHeader,
    poa_chunk: &[u8],
    hardforks: &IrysHardforkConfig,
) -> Result<(), PreValidationError> {
    let expected = irys_types::compute_solution_hash(
        poa_chunk,
        block.poa.partition_chunk_offset,
        &block.vdf_limiter_info.output,
        hardforks.delta_for_block(block.timestamp_secs()),
    );

    if block.solution_hash == expected {
        Ok(())
    } else {
        Err(PreValidationError::SolutionHashLinkInvalid {
            expected,
            got: block.solution_hash,
        })
    }
}

/// Checks if the `previous_solution_hash` equals the previous block's `solution_hash`
pub fn previous_solution_hash_is_valid(
    block: &IrysBlockHeader,
    previous_block: &IrysBlockHeader,
) -> Result<(), PreValidationError> {
    if block.previous_solution_hash == previous_block.solution_hash {
        Ok(())
    } else {
        Err(PreValidationError::PreviousSolutionHashMismatch {
            expected: previous_block.solution_hash,
            got: block.previous_solution_hash,
        })
    }
}

/// Validates the `last_epoch_hash` field against the previous block and epoch rules.
pub fn last_epoch_hash_is_valid(
    block: &IrysBlockHeader,
    previous_block: &IrysBlockHeader,
    blocks_in_epoch: u64,
) -> Result<(), PreValidationError> {
    // if First block after an epoch boundary
    let expected = if block.height > 0 && block.height % blocks_in_epoch == 1 {
        previous_block.block_hash
    } else {
        previous_block.last_epoch_hash
    };

    if block.last_epoch_hash == expected {
        Ok(())
    } else {
        Err(PreValidationError::LastEpochHashMismatch {
            expected,
            got: block.last_epoch_hash,
        })
    }
}

// Validates block height against previous block height + 1
pub fn height_is_valid(
    block: &IrysBlockHeader,
    previous_block: &IrysBlockHeader,
) -> Result<(), PreValidationError> {
    let expected = previous_block.height + 1;
    if block.height == expected {
        Ok(())
    } else {
        Err(PreValidationError::HeightInvalid {
            expected,
            got: block.height,
        })
    }
}

#[cfg(test)]
mod prevalidation_error_classification_tests {
    use super::*;
    use crate::block_tree_service::ValidationResult;
    use rstest::rstest;

    /// `InternalTaskJoin` is a local runtime failure (verifier panicked); it
    /// must classify as internal so callers route it away from peer-attributed
    /// "block invalid" paths.
    #[test]
    fn internal_task_join_is_internal_failure() {
        let err = PreValidationError::InternalTaskJoin("panic".to_string());
        assert!(err.is_internal_failure());
    }

    /// Consensus-validation variants must NOT classify as internal.
    #[test]
    fn validation_errors_are_not_internal_failures() {
        assert!(!PreValidationError::BlockSignatureInvalid.is_internal_failure());
        assert!(
            !PreValidationError::VDFCheckpointsInvalid("bad".to_string()).is_internal_failure()
        );
        let total_chunks_mismatch = PreValidationError::TotalChunksMismatch {
            ledger_id: DataLedger::Submit as u32,
            expected: 10,
            recomputed: 5,
        };
        assert!(!total_chunks_mismatch.is_internal_failure());
        assert_eq!(
            total_chunks_mismatch.metric_reason(),
            "total_chunks_mismatch"
        );
    }

    /// Pure formula unit tests for the consensus total_chunks check — no full
    /// prevalidate harness required.
    mod expected_ledger_total_chunks_tests {
        use super::*;

        fn parent_with_submit_total(total_chunks: u64) -> IrysBlockHeader {
            let mut header = IrysBlockHeader::new_mock_header();
            header.data_ledgers[DataLedger::Submit as usize].total_chunks = total_chunks;
            header.data_ledgers[DataLedger::Publish as usize].total_chunks = 0;
            header
        }

        fn tx_with_data_size(data_size: u64) -> DataTransactionHeader {
            let mut tx = DataTransactionHeader::default();
            tx.data_size = data_size;
            tx
        }

        #[test]
        fn empty_ledger_preserves_parent_total() {
            let parent = parent_with_submit_total(42);
            let expected = expected_ledger_total_chunks(
                &parent,
                DataLedger::Submit,
                &[],
                /*chunk_size*/ 32,
            );
            assert_eq!(expected, 42);
        }

        #[test]
        fn adds_chunks_from_included_txs() {
            // chunk_size=32: a 64-byte tx → 2 chunks; a 33-byte tx → 2 chunks (ceil).
            let parent = parent_with_submit_total(10);
            let txs = vec![tx_with_data_size(64), tx_with_data_size(33)];
            let expected = expected_ledger_total_chunks(
                &parent,
                DataLedger::Submit,
                &txs,
                /*chunk_size*/ 32,
            );
            assert_eq!(expected, 10 + 2 + 2);
        }

        #[test]
        fn missing_parent_ledger_starts_from_zero() {
            // Pre-Cascade parent has no OneYear entry → ledger_total_chunks = 0.
            let parent = parent_with_submit_total(99);
            assert_eq!(parent.ledger_total_chunks(DataLedger::OneYear), 0);
            let txs = vec![tx_with_data_size(32)];
            let expected = expected_ledger_total_chunks(
                &parent,
                DataLedger::OneYear,
                &txs,
                /*chunk_size*/ 32,
            );
            assert_eq!(expected, 1);
        }

        #[test]
        fn mismatch_is_detectable() {
            let parent = parent_with_submit_total(5);
            let txs = vec![tx_with_data_size(32)];
            let recomputed = expected_ledger_total_chunks(&parent, DataLedger::Submit, &txs, 32);
            // Honest header would claim 6; inflated claim must not equal recomputed.
            assert_ne!(recomputed, 100);
            assert_eq!(recomputed, 6);
        }
    }

    /// Every `ValidationCancelReason` is a local-side outcome and routes
    /// through `InternalFailure`. None are peer-attributable, so
    /// `IS_INTERNAL` is `true` and the wrapping
    /// `ValidationError::ValidationCancelled` is an
    /// `is_internal_failure()`.
    ///
    /// One case per `ValidationCancelReason` variant so per-variant failures
    /// surface as distinct nextest reports (matches the repo convention used
    /// by `is_parent_ready_chain_state_dispatch` /
    /// `block_status_returns_in_tree_pending_validation`).
    #[rstest]
    #[case::height_difference(ValidationCancelReason::HeightDifference)]
    #[case::channel_closed(ValidationCancelReason::ChannelClosed)]
    #[case::parent_missing(ValidationCancelReason::ParentMissing)]
    #[case::repeated_cancellation(ValidationCancelReason::RepeatedCancellation)]
    #[case::poa_aborted(ValidationCancelReason::PoAAborted)]
    #[case::block_missing(ValidationCancelReason::BlockMissing)]
    fn validation_cancel_reason_classifier_dispatch(#[case] reason: ValidationCancelReason) {
        // IS_INTERNAL is a const — verified at compile time by the tripwire below.
        // `ValidationError::is_internal_failure` must route through IS_INTERNAL.
        assert!(
            ValidationError::ValidationCancelled { reason }.is_internal_failure(),
            "ValidationError::ValidationCancelled {{ reason: {:?} }}.is_internal_failure()",
            reason,
        );
    }

    /// Expected `ValidationResult` shape for a given `ValidationCancelReason`
    /// after round-tripping through `From<ValidationError>`.
    ///
    /// Every cancel reason routes to `InternalFailureSoft`. Retained as
    /// an enum (rather than a single assertion) to preserve the
    /// per-variant rstest case structure — adding a new variant that must
    /// land on a different shape stays mechanically expressible without a
    /// churn.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum ExpectedRoundtripShape {
        /// Soft internal failure (not a node fault). The block discards from
        /// cache but is NOT peer-attributed as consensus-rejected.
        InternalFailureSoft,
    }

    /// Round-trip: every `ValidationCancelReason` must land on
    /// `ValidationResult::InternalFailure(_)` via the
    /// `From<ValidationError> for ValidationResult` dispatcher. No cancel
    /// reason peer-attributes the block as `Invalid`.
    ///
    /// One case per `ValidationCancelReason` variant so per-variant failures
    /// surface as distinct nextest reports.
    #[rstest]
    #[case::height_difference(
        ValidationCancelReason::HeightDifference,
        ExpectedRoundtripShape::InternalFailureSoft
    )]
    #[case::channel_closed(
        ValidationCancelReason::ChannelClosed,
        ExpectedRoundtripShape::InternalFailureSoft
    )]
    #[case::parent_missing(
        ValidationCancelReason::ParentMissing,
        ExpectedRoundtripShape::InternalFailureSoft
    )]
    #[case::repeated_cancellation(
        ValidationCancelReason::RepeatedCancellation,
        ExpectedRoundtripShape::InternalFailureSoft
    )]
    #[case::poa_aborted(
        ValidationCancelReason::PoAAborted,
        ExpectedRoundtripShape::InternalFailureSoft
    )]
    #[case::block_missing(
        ValidationCancelReason::BlockMissing,
        ExpectedRoundtripShape::InternalFailureSoft
    )]
    fn validation_cancel_reason_roundtrip_through_dispatcher(
        #[case] reason: ValidationCancelReason,
        #[case] expected: ExpectedRoundtripShape,
    ) {
        use crate::block_tree_service::ValidationResult;

        let result: ValidationResult = ValidationError::ValidationCancelled { reason }.into();
        match (expected, &result) {
            (
                ExpectedRoundtripShape::InternalFailureSoft,
                ValidationResult::InternalFailure(inner),
            ) => {
                assert!(
                    !inner.is_node_fault(),
                    "{:?} is a soft cancel — must NOT be a node fault",
                    reason,
                );
                assert!(
                    matches!(
                        inner.err(),
                        ValidationError::ValidationCancelled { reason: cancel_reason }
                            if *cancel_reason == reason
                    ),
                    "inner ValidationCancelled reason must round-trip identically; got {:?}",
                    inner.err(),
                );
            }
            (expected, actual) => panic!(
                "reason {:?} round-tripped to {:?}, expected shape {:?}",
                reason, actual, expected,
            ),
        }
    }

    /// Local/runtime variants (DB I/O, channel failure, OS clock, internal
    /// arithmetic, cache mutation) must classify as internal so block_pool
    /// does not peer-attribute or record the block as invalid.
    #[test]
    fn local_runtime_variants_are_internal_failures() {
        assert!(
            PreValidationError::DatabaseError {
                error: "mdbx".to_string()
            }
            .is_internal_failure()
        );
        assert!(
            PreValidationError::PreviousTxInclusionsFailed("ch".to_string()).is_internal_failure()
        );
        assert!(
            PreValidationError::AddBlockFailed {
                block_hash: H256::zero(),
                reason: "x".to_string(),
            }
            .is_internal_failure()
        );
        assert!(
            PreValidationError::UpdateCacheForScheduledValidationError(H256::zero())
                .is_internal_failure()
        );
        assert!(PreValidationError::ValidationServiceUnreachable.is_internal_failure());
        assert!(PreValidationError::SystemTimeError("clk".to_string()).is_internal_failure());
        assert!(PreValidationError::RewardCurveError("ovf".to_string()).is_internal_failure());
        assert!(PreValidationError::FeeCalculationFailed("ovf".to_string()).is_internal_failure());
        assert!(PreValidationError::EmaSnapshotError("ema".to_string()).is_internal_failure());
        assert!(
            PreValidationError::BlockBoundsLookupError("db gone".to_string()).is_internal_failure()
        );
        assert!(
            PreValidationError::CachePoisoned { at: "test" }.is_internal_failure(),
            "CachePoisoned is a local corruption, must not be peer-attributed"
        );
        assert!(
            PreValidationError::ParentNotInCache {
                parent_hash: H256::zero(),
                expected_height: 0,
            }
            .is_internal_failure(),
            "ParentNotInCache is a local prune/reorg race, must not be peer-attributed"
        );
    }

    /// Peer-supplied PoA referencing a ledger that the local chain has no
    /// committed chunks for is consensus-invalid, NOT internal. Guards against
    /// the regression where the PoA short-circuit's previous formulation fell
    /// through to BlockBoundsLookupError (now classified internal).
    #[test]
    fn poa_ledger_inactive_is_not_internal_failure() {
        assert!(!PreValidationError::PoALedgerInactive { ledger_id: 99 }.is_internal_failure());
    }

    /// Genuine node faults (panic, DB I/O, local arithmetic, channel dead,
    /// OS clock, local cache mutation, poisoned lock) must classify as
    /// `is_node_fault()` so handlers abort the node instead of leaving the
    /// block in cache for a retry that will hit the same fault.
    #[test]
    fn node_fault_variants_classify_as_node_fault() {
        let cases: &[PreValidationError] = &[
            PreValidationError::InternalTaskJoin("panic".to_string()),
            PreValidationError::DatabaseError {
                error: "mdbx".to_string(),
            },
            PreValidationError::PreviousTxInclusionsFailed("ch".to_string()),
            PreValidationError::AddBlockFailed {
                block_hash: H256::zero(),
                reason: "x".to_string(),
            },
            PreValidationError::UpdateCacheForScheduledValidationError(H256::zero()),
            PreValidationError::ValidationServiceUnreachable,
            PreValidationError::SystemTimeError("clk".to_string()),
            PreValidationError::RewardCurveError("ovf".to_string()),
            PreValidationError::FeeCalculationFailed("ovf".to_string()),
            PreValidationError::EmaSnapshotError("ema".to_string()),
            PreValidationError::BlockBoundsLookupError("db gone".to_string()),
            PreValidationError::CachePoisoned { at: "test" },
        ];
        for err in cases {
            assert!(err.is_node_fault(), "{:?} must classify as node fault", err);
            assert!(
                err.is_internal_failure(),
                "{:?} node-fault must also be internal-failure (strict subset)",
                err
            );
        }
    }

    /// Pruning/eviction races are `is_internal_failure()` but must NOT be
    /// node faults — they're recoverable via passive depth-prune + re-gossip,
    /// and aborting the node on every race would defeat the recovery path.
    #[test]
    fn eviction_race_variants_are_not_node_faults() {
        let cases: &[PreValidationError] = &[PreValidationError::ParentNotInCache {
            parent_hash: H256::zero(),
            expected_height: 0,
        }];
        for err in cases {
            assert!(
                !err.is_node_fault(),
                "{:?} is an eviction race, must not classify as node fault",
                err
            );
            assert!(
                err.is_internal_failure(),
                "{:?} must still be internal-failure (peer is innocent)",
                err
            );
        }
    }

    /// The PoA-anchored `BlockBoundsLookupError` retains `is_node_fault =
    /// true`: caller pre-checks at
    /// `get_data_poa_bounds_with_block_tree_fallback` rule out the
    /// peer-attributable cases (`PoAChunkOffsetOutOfBlockBounds`,
    /// `PoALedgerInactive`, `PoAOffCanonicalAncestor`) before this variant
    /// is constructible, so the remaining failure modes are genuine
    /// local-index breakage.
    #[test]
    fn block_bounds_lookup_error_retains_node_fault_classification() {
        let err = PreValidationError::BlockBoundsLookupError("local index broken".to_string());
        assert!(
            err.is_node_fault(),
            "PoA-anchored BlockBoundsLookupError must remain a node fault — \
             callers pre-filter all peer-attributable cases before it can fire",
        );
        assert!(
            err.is_internal_failure(),
            "BlockBoundsLookupError node-fault must also be internal-failure (strict subset)",
        );
    }

    /// Consensus-validation variants must NOT classify as node faults — they
    /// indicate a bad block, not a node problem. Aborting on these would
    /// hand a DoS vector to any peer who sends a bad block.
    #[test]
    fn consensus_variants_are_not_node_faults() {
        assert!(!PreValidationError::BlockSignatureInvalid.is_node_fault());
        assert!(!PreValidationError::VDFCheckpointsInvalid("bad".to_string()).is_node_fault());
        assert!(!PreValidationError::PoALedgerInactive { ledger_id: 99 }.is_node_fault());
    }

    #[test]
    fn poa_chunk_length_errors_are_consensus() {
        let too_long = PreValidationError::PoAChunkTooLong {
            chunk_size: 32,
            limit: 32,
            got: 33,
        };
        assert_eq!(too_long.classify(), ErrorClass::Consensus);
        assert!(!too_long.is_node_fault());
        assert_eq!(too_long.metric_reason(), "poa_chunk_too_long");

        let too_short = PreValidationError::PoAChunkTooShort {
            expected: 8,
            got: 7,
        };
        assert_eq!(too_short.classify(), ErrorClass::Consensus);
        assert!(!too_short.is_node_fault());
        assert_eq!(too_short.metric_reason(), "poa_chunk_too_short");

        let padding = PreValidationError::PoAChunkPaddingNotZero { span: 8 };
        assert_eq!(padding.classify(), ErrorClass::Consensus);
        assert!(!padding.is_node_fault());
        assert_eq!(padding.metric_reason(), "poa_chunk_padding_not_zero");
    }

    /// `PoAOffCanonicalAncestor` is raised when the PoA-bounds walk falls off
    /// the bottom of `block_tree` to a `prev_hash` that does not match the
    /// canonical block at that height (per `MigratedBlockHashes`). The peer's
    /// parent lineage branched below the migration boundary — peer-
    /// attributable Consensus, never a node fault.
    #[test]
    fn poa_off_canonical_ancestor_is_consensus_not_node_fault() {
        let err = PreValidationError::PoAOffCanonicalAncestor {
            ancestor_hash: H256::zero(),
            height: 7,
        };
        assert_eq!(err.classify(), ErrorClass::Consensus);
        assert!(
            !err.is_node_fault(),
            "PoAOffCanonicalAncestor must not be a node fault — peer's side-fork below \
             migration boundary is a consensus rejection, not local state"
        );
        assert!(
            !err.is_internal_failure(),
            "PoAOffCanonicalAncestor is a peer-attributable Consensus rejection",
        );
        assert_eq!(err.metric_reason(), "poa_off_canonical_ancestor");
    }

    /// `ValidationError::TaskPanicked` is a node fault (verifier thread
    /// crashed); cancellations and parent-missing races are not.
    #[test]
    fn validation_error_node_fault_dispatch() {
        assert!(
            ValidationError::TaskPanicked {
                task: "poa".to_string(),
                details: "x".to_string(),
            }
            .is_node_fault()
        );

        for reason in [
            ValidationCancelReason::HeightDifference,
            ValidationCancelReason::ParentMissing,
            ValidationCancelReason::ChannelClosed,
            ValidationCancelReason::RepeatedCancellation,
            ValidationCancelReason::PoAAborted,
            ValidationCancelReason::BlockMissing,
        ] {
            assert!(
                !ValidationError::ValidationCancelled { reason }.is_node_fault(),
                "cancellation reason {:?} must not be a node fault",
                reason
            );
        }

        assert!(
            !ValidationError::ParentCommitmentSnapshotMissing {
                block_hash: H256::zero(),
            }
            .is_node_fault()
        );
        assert!(
            !ValidationError::ParentEpochSnapshotMissing {
                block_hash: H256::zero(),
            }
            .is_node_fault()
        );
        assert!(
            !ValidationError::ParentEmaSnapshotMissing {
                block_hash: H256::zero(),
            }
            .is_node_fault()
        );
        assert!(
            !ValidationError::ParentBlockMissing {
                block_hash: H256::zero(),
            }
            .is_node_fault()
        );

        // PreValidation delegation.
        assert!(
            ValidationError::PreValidation(PreValidationError::DatabaseError {
                error: "mdbx".to_string(),
            })
            .is_node_fault()
        );
        assert!(
            !ValidationError::PreValidation(PreValidationError::BlockSignatureInvalid)
                .is_node_fault()
        );

        // Local cache evicted the payload-wait receiver under sync load
        // — soft internal failure, NOT a node fault. The earlier
        // `ExecutionPayloadUnavailable` variant misclassified this as a
        // fault and self-DoS'd healthy nodes during catch-up; the
        // replacement variant must route to `InternalFailure` so the
        // block parks in cache for retry instead of panicking the node.
        let cache_evicted = ValidationError::ExecutionPayloadCacheEvicted {
            evm_block_hash: Default::default(),
        };
        assert!(
            !cache_evicted.is_node_fault(),
            "ExecutionPayloadCacheEvicted is local saturation, must NOT be a node fault — \
             panicking here would self-DoS healthy nodes under catch-up sync load",
        );
        assert!(
            cache_evicted.is_internal_failure(),
            "ExecutionPayloadCacheEvicted is a soft local failure, must be internal",
        );
        // Round-trip through the From dispatcher: must land on
        // InternalFailure with the wrapped `is_node_fault() == false`
        // (so `send_validation_result`'s panic-guard does NOT fire).
        let result: ValidationResult = cache_evicted.into();
        match result {
            ValidationResult::InternalFailure(inner) => {
                assert!(
                    !inner.is_node_fault(),
                    "ExecutionPayloadCacheEvicted wrapped in InternalFailure must NOT \
                     report is_node_fault() = true — that would re-introduce the panic loop",
                );
            }
            other => panic!(
                "ExecutionPayloadCacheEvicted must round-trip to InternalFailure, got {:?}",
                other,
            ),
        }

        // Hard local I/O failure inside shadow-tx generation — node
        // fault. Routing as `is_node_fault()` is what makes a corrupt
        // MDBX / failed parent-header DB read abort+restart rather
        // than letting unprovable-but-not-bad blocks accumulate in the
        // validation cache.
        let shadow_node_fault = ValidationError::ShadowTxNodeFault("mdbx I/O".to_string());
        assert!(shadow_node_fault.is_node_fault());
        assert!(
            shadow_node_fault.is_internal_failure(),
            "node-fault must also be internal-failure (strict subset)",
        );
        let result: ValidationResult = shadow_node_fault.into();
        assert!(matches!(result, ValidationResult::InternalFailure(_)));
    }

    /// `ShadowTxNodeFault` routes to `InternalFailure` (validity unknown) and
    /// must preserve `is_node_fault() == true` on the wrapped inner error
    /// so the `InternalFailureError::is_node_fault()` accessor — used by the
    /// validation-result handler to trigger panic+restart — fires for genuine
    /// local DB corruption.
    #[test]
    fn shadow_tx_node_fault_roundtrip_preserves_classification() {
        // Hard local fault: round-trip must land in InternalFailure AND the
        // wrapped error must still classify as a node fault.
        let hard = ValidationError::ShadowTxNodeFault("mdbx".to_string());
        assert!(
            hard.is_node_fault(),
            "ShadowTxNodeFault must be a node fault"
        );
        assert!(
            hard.is_internal_failure(),
            "node-fault must also be internal-failure (strict subset)",
        );
        let hard_result: ValidationResult = hard.into();
        match hard_result {
            ValidationResult::InternalFailure(inner) => {
                assert!(
                    inner.is_node_fault(),
                    "inner InternalFailureError must preserve is_node_fault() = true \
                     so the handler triggers panic+restart on a corrupt MDBX read",
                );
                assert!(
                    matches!(inner.err(), ValidationError::ShadowTxNodeFault(_)),
                    "wrapped variant must remain ShadowTxNodeFault, got {:?}",
                    inner.err(),
                );
            }
            other => panic!(
                "ShadowTxNodeFault must round-trip to InternalFailure, got {:?}",
                other
            ),
        }
    }
}

/// Tests for the typed-error → `ValidationError` dispatch used inside
/// `generate_expected_shadow_transactions`. These tests exercise the
/// production `classify_shadow_tx_gen_err` and `classify_commitment_refund_err`
/// functions directly — they are NOT a copy of the mapping. If the
/// production mapping drifts (e.g. a future variant is added and
/// misclassified), these assertions fail at test time, not in production.
///
/// SAFETY: the mappings are the single point where producer-side typed
/// failures are translated to validator-side `ValidationResult` semantics.
/// Misclassifying e.g. `TreasuryArithmetic` as a node fault would cause a
/// validator to panic+restart on every peer block with bad fees — a DoS
/// vector. Misclassifying `SnapshotInvariant` as consensus would
/// peer-attribute a local corruption.
#[cfg(test)]
mod shadow_tx_gen_error_dispatch_tests {
    use super::*;
    use crate::block_tree_service::ValidationResult;
    use crate::commitment_refunds::CommitmentRefundError;
    use crate::shadow_tx_generator::ShadowTxGenError;

    /// `SnapshotInvariant` → `ShadowTxNodeFault` → `InternalFailure` with
    /// `is_node_fault() == true`. Triggers panic+restart so a corrupted
    /// local snapshot can't silently keep producing/validating bad blocks.
    #[test]
    fn snapshot_invariant_maps_to_node_fault() {
        let err =
            classify_shadow_tx_gen_err(ShadowTxGenError::SnapshotInvariant("bad iter type".into()));
        assert!(matches!(err, ValidationError::ShadowTxNodeFault(_)));
        assert!(err.is_node_fault());
        let result: ValidationResult = err.into();
        match result {
            ValidationResult::InternalFailure(inner) => {
                assert!(
                    inner.is_node_fault(),
                    "must preserve node-fault classification"
                );
            }
            other => panic!("SnapshotInvariant must route to InternalFailure, got {other:?}"),
        }
    }

    /// `SnapshotTreasuryUnderflow` → `ShadowTxNodeFault` → node-fault
    /// `InternalFailure`. The deduction amount in the payout helper is
    /// derived from a local snapshot (expired-ledger payout or
    /// commitment-refund); an underflow means our snapshot disagrees with
    /// the inherited treasury, which two honest nodes cannot reach. Must
    /// route to node fault (loud restart) — never to consensus rejection
    /// (silent canonical-fork).
    #[test]
    fn snapshot_treasury_underflow_maps_to_node_fault() {
        let err = classify_shadow_tx_gen_err(ShadowTxGenError::SnapshotTreasuryUnderflow(
            "cannot pay 10 from balance 5".into(),
        ));
        assert!(matches!(err, ValidationError::ShadowTxNodeFault(_)));
        assert!(err.is_node_fault());
        // The wrapping prefix must be present so logs distinguish
        // snapshot-treasury underflows from other snapshot invariants.
        assert!(
            err.to_string().contains("snapshot treasury underflow"),
            "must carry the snapshot-treasury-underflow prefix for log disambiguation: {err}",
        );
        let result: ValidationResult = err.into();
        match result {
            ValidationResult::InternalFailure(inner) => {
                assert!(
                    inner.is_node_fault(),
                    "must preserve node-fault classification"
                );
            }
            other => panic!(
                "SnapshotTreasuryUnderflow must route to InternalFailure(node-fault), got {other:?}",
            ),
        }
    }

    /// `TreasuryArithmetic` → `ShadowTransactionInvalid` → `Invalid`. The
    /// peer's block carries fees whose arithmetic over/underflows; this is
    /// a structural defect of the peer's block, not a local fault. Routes
    /// as consensus rejection — block gets peer-attributed.
    #[test]
    fn treasury_arithmetic_maps_to_consensus() {
        let err = classify_shadow_tx_gen_err(ShadowTxGenError::TreasuryArithmetic(
            "overflow adding term_fee_treasury".into(),
        ));
        assert!(matches!(err, ValidationError::ShadowTransactionInvalid(_)));
        assert!(
            !err.is_node_fault(),
            "consensus rejection must NOT be a node fault"
        );
        let result: ValidationResult = err.into();
        assert!(
            matches!(result, ValidationResult::Invalid(_)),
            "TreasuryArithmetic must route to Invalid (consensus rejection)",
        );
    }

    /// `Structural` (e.g. publish-ledger tx missing perm_fee, or a fee
    /// constructor rejecting peer-supplied values) → `ShadowTransactionInvalid`
    /// → `Invalid`. Peer-attributable.
    #[test]
    fn structural_maps_to_consensus() {
        let err = classify_shadow_tx_gen_err(ShadowTxGenError::Structural(
            "publish ledger tx missing perm_fee".into(),
        ));
        assert!(matches!(err, ValidationError::ShadowTransactionInvalid(_)));
        assert!(!err.is_node_fault());
        let result: ValidationResult = err.into();
        assert!(matches!(result, ValidationResult::Invalid(_)));
    }

    /// `CommitmentRefundError::SnapshotInvariant` → `ShadowTxNodeFault` →
    /// node-fault `InternalFailure`. A snapshot whose unpledge has
    /// `pledge_count_before_executing == 0` is internally inconsistent;
    /// retry can't heal it.
    #[test]
    fn commitment_refund_snapshot_invariant_maps_to_node_fault() {
        let err = classify_commitment_refund_err(CommitmentRefundError::SnapshotInvariant(
            "pledge_count_before_executing = 0".into(),
        ));
        assert!(matches!(err, ValidationError::ShadowTxNodeFault(_)));
        assert!(err.is_node_fault());
        // The wrapping prefix "commitment refund invariant:" must be present
        // so logs distinguish refund-derived faults from shadow-tx-generator
        // faults.
        assert!(
            err.to_string().contains("commitment refund invariant"),
            "must carry the refund-invariant prefix for log disambiguation: {err}",
        );
        let result: ValidationResult = err.into();
        match result {
            ValidationResult::InternalFailure(inner) => {
                assert!(inner.is_node_fault());
            }
            other => panic!(
                "CommitmentRefundError must route to InternalFailure(node-fault), got {other:?}",
            ),
        }
    }
}

#[cfg(test)]
mod height_tests {
    use super::*;

    #[test]
    fn height_is_valid_ok() {
        let mut prev = IrysBlockHeader::new_mock_header();
        prev.height = 10;
        let mut block = IrysBlockHeader::new_mock_header();
        block.height = 11;
        assert!(height_is_valid(&block, &prev).is_ok());
    }

    #[test]
    fn height_is_invalid_fails() {
        let mut prev = IrysBlockHeader::new_mock_header();
        prev.height = 10;
        let mut block = IrysBlockHeader::new_mock_header();
        block.height = 12;
        assert!(height_is_valid(&block, &prev).is_err());
    }
}

/// C1 REGRESSION TEST MODULE
///
/// Pins the fix for the C1 vulnerability in
/// `get_data_poa_bounds_with_block_tree_fallback`: for a non-canonical
/// lineage whose ancestry descends below `block_tree`'s window, the
/// previous height-only canonical-index fallback either returned wrong-fork
/// bounds or escalated to `BlockBoundsLookupError` → `NodeFault` →
/// remote-triggerable panic. After the fix, the walk gates the canonical-
/// index fallback on `MigratedBlockHashes[prev_height] == prev_hash` and
/// returns `PoAOffCanonicalAncestor` (peer-attributable Consensus) when the
/// predecessor is off-canonical.
#[cfg(test)]
mod c1_side_fork_regression_tests {
    use super::*;
    use irys_database::DatabaseProviderTestExt as _;
    use irys_domain::{
        BlockIndex, BlockMetadata, BlockState, BlockTree, ChainState, EmaSnapshot,
        dummy_epoch_snapshot,
    };
    use irys_testing_utils::IrysBlockHeaderTestExt as _;
    use irys_testing_utils::new_mock_signed_header;
    use irys_testing_utils::utils::TempDirBuilder;
    use irys_types::{
        BlockBody, BlockHash, BlockIndexItem, DataLedger, DataTransactionLedger, H256, H256List,
        IrysBlockHeader, LedgerIndexItem, SealedBlock,
    };
    use std::sync::{Arc, RwLock};
    use std::time::SystemTime;

    /// Build a `DataTransactionLedger` entry with the given `total_chunks`
    /// and a freshly-randomised `tx_root`. The `tx_root` randomisation is
    /// load-bearing: under C1, the buggy fallback returns the *canonical*
    /// block's `tx_root` at the anchor height. If the side-fork's `tx_root`
    /// equalled canonical's, we wouldn't catch the wrong-fork output.
    fn ledger_with_total(ledger: DataLedger, total_chunks: u64) -> DataTransactionLedger {
        DataTransactionLedger {
            ledger_id: ledger.into(),
            tx_root: H256::random(),
            tx_ids: H256List::new(),
            total_chunks,
            expires: None,
            proofs: None,
            required_proof_count: None,
        }
    }

    /// Build a synthetic side-fork header at the given height with the
    /// given `previous_block_hash` and Submit total. The header is signed
    /// so `SealedBlock::new` accepts it.
    fn side_fork_header(
        height: u64,
        previous_block_hash: BlockHash,
        submit_total_chunks: u64,
    ) -> IrysBlockHeader {
        let mut h = IrysBlockHeader::new_mock_header();
        h.height = height;
        h.previous_block_hash = previous_block_hash;
        // Replace the default ledgers with explicit Submit/Publish totals so
        // the side fork's data ledger is distinguishable from canonical.
        h.data_ledgers = vec![
            ledger_with_total(DataLedger::Publish, 0),
            ledger_with_total(DataLedger::Submit, submit_total_chunks),
        ];
        h.test_sign(); // re-signs after mutation
        h
    }

    /// Directly inject `header` into `block_tree.blocks` (the field is
    /// `pub`), bypassing `add_common`'s parent-presence check. This is the
    /// only way to construct the C1 scenario in a unit test: a side-fork
    /// block whose `previous_block_hash` points outside `block_tree`'s
    /// window. In production this state arises when migration prunes the
    /// side fork's ancestors out of `block_tree`.
    fn inject_block(tree: &mut BlockTree, header: IrysBlockHeader) {
        let block_hash = header.block_hash;
        let body = BlockBody {
            block_hash,
            ..Default::default()
        };
        let sealed = Arc::new(
            SealedBlock::new(header.clone(), body)
                .expect("synthetic side-fork block must seal successfully"),
        );
        let entry = BlockMetadata {
            block: sealed,
            chain_state: ChainState::NotOnchain(BlockState::ValidBlock),
            timestamp: SystemTime::now(),
            children: std::collections::HashSet::new(),
            epoch_snapshot: dummy_epoch_snapshot(),
            commitment_snapshot: Arc::new(CommitmentSnapshot::default()),
            ema_snapshot: EmaSnapshot::genesis(&header),
            insertion_sequence: 0,
        };
        tree.blocks.insert(block_hash, entry);
    }

    /// C1 REGRESSION TEST
    ///
    /// The side-fork PoA must NEVER produce `BlockBoundsLookupError`
    /// (NodeFault) and must NEVER produce a successful return rooted on
    /// canonical-chain bounds at the anchor height. After the fix, the
    /// expected outcome is `PoAOffCanonicalAncestor` (peer-attributable
    /// Consensus) because `MigratedBlockHashes[prev_height]` does not
    /// match the side fork's `phantom_parent_hash`.
    ///
    /// Pre-fix failure mode (for reference): returned
    /// `Ok(BlockBounds { start_chunk_offset: 20, end_chunk_offset: 30,
    /// tx_root: <side_fork's> })` — the height-only fallback at
    /// `curr_height - 1 = 1` sourced `prev_total = 20` from the canonical
    /// chain, then combined that canonical-derived start with the side
    /// fork's own `(curr_total, tx_root)` to produce silently wrong-fork
    /// bounds. The other failure shape (when the chosen offset exceeded
    /// the canonical anchor's `anchor_max`) was `BlockBoundsLookupError`
    /// → NodeFault → remote-triggerable panic.
    #[test]
    fn c1_side_fork_below_block_tree_window_must_not_node_fault() {
        // --- Build a 2-block canonical chain in block_index ----------------
        // Heights 0, 1. Genesis Submit total = 10. Canonical height 1
        // Submit total = 20. The canonical block at height 1 has a hash
        // DIFFERENT from any side-fork block.
        let tmp_dir = TempDirBuilder::new()
            .prefix("c1_side_fork_regression")
            .build();
        let db = irys_database::DatabaseProvider::for_testing(
            tmp_dir.path(),
            &tmp_dir.path().join("cache"),
        )
        .expect("open db");
        let block_index = BlockIndex::new_for_testing(db.clone());

        let canonical_genesis_hash = BlockHash::random();
        let canonical_h1_hash = BlockHash::random();
        block_index
            .push_item(
                &BlockIndexItem {
                    block_hash: canonical_genesis_hash,
                    num_ledgers: 2,
                    ledgers: vec![
                        LedgerIndexItem {
                            total_chunks: 0,
                            tx_root: H256::random(),
                            ledger: DataLedger::Publish,
                        },
                        LedgerIndexItem {
                            total_chunks: 10,
                            tx_root: H256::random(),
                            ledger: DataLedger::Submit,
                        },
                    ],
                },
                0,
            )
            .expect("push genesis index item");
        block_index
            .push_item(
                &BlockIndexItem {
                    block_hash: canonical_h1_hash,
                    num_ledgers: 2,
                    ledgers: vec![
                        LedgerIndexItem {
                            total_chunks: 0,
                            tx_root: H256::random(),
                            ledger: DataLedger::Publish,
                        },
                        LedgerIndexItem {
                            total_chunks: 20,
                            tx_root: H256::random(),
                            ledger: DataLedger::Submit,
                        },
                    ],
                },
                1,
            )
            .expect("push canonical h1 index item");

        // --- Build a block_tree containing the side-fork block S -----------
        // S is at height 2, its `previous_block_hash` is a phantom hash
        // (NOT in block_tree, NOT in block_index) — simulating an ancestor
        // that has been pruned out of block_tree's window. S claims a
        // Submit total_chunks = 30 (the side fork's actual chain has more
        // submit chunks than canonical at height 1).
        let consensus_config = ConsensusConfig::testing();
        let genesis_for_tree = new_mock_signed_header();
        let mut tree = BlockTree::new(&genesis_for_tree, consensus_config);

        let phantom_parent_hash = BlockHash::random();
        let side_fork_block = side_fork_header(2, phantom_parent_hash, 30);
        let side_fork_hash = side_fork_block.block_hash;
        let side_fork_submit_tx_root =
            side_fork_block.data_ledgers[DataLedger::Submit as usize].tx_root;
        inject_block(&mut tree, side_fork_block);

        // --- Call the helper with the side-fork's parent identity ----------
        let block_index_guard = BlockIndexReadGuard::new(block_index);
        let block_tree_guard = BlockTreeReadGuard::new(Arc::new(RwLock::new(tree)));

        // Pick an offset in the gap between canonical height-1's Submit
        // total (20) and the side fork's claimed total (30). The walk-back
        // from S → phantom_parent_hash is None, so the fallback fires at
        // `curr_height - 1 = 1`. With MigratedBlockHashes empty (no canonical
        // entry written), the canonicality gate observes
        // `MigratedBlockHashes[1] = None != Some(phantom_parent_hash)` and
        // returns `PoAOffCanonicalAncestor` (peer-attributable Consensus).
        // Pre-fix code returned `BlockBoundsLookupError` (NodeFault → panic)
        // because canonical height 1's Submit total was 20 < 25.
        let ledger_chunk_offset: u64 = 25;
        let result = get_data_poa_bounds_with_block_tree_fallback(
            &block_index_guard,
            &block_tree_guard,
            &db,
            side_fork_hash,
            2,
            DataLedger::Submit,
            ledger_chunk_offset,
        );

        // --- Assertions ----------------------------------------------------
        // After C1 fix: result must be EITHER (a) a clean consensus-class
        // rejection (`PoAChunkOffsetOutOfBlockBounds` / similar peer-
        // attributable variant), OR (b) an explicit "off canonical lineage"
        // outcome. It must NEVER be `BlockBoundsLookupError` (NodeFault),
        // and it must NEVER be `Ok(_)` with bounds rooted on canonical
        // (silent wrong-fork validation).
        match result {
            Err(PreValidationError::BlockBoundsLookupError(msg)) => {
                panic!(
                    "C1: side-fork PoA escalated to BlockBoundsLookupError (NodeFault → panic). \
                     A peer can remote-trigger node restart by gossiping a side-fork with \
                     out-of-range PoA offset. Error message: {msg}",
                );
            }
            Ok((bb, _owning_hash)) => {
                // The side-fork's predecessor at `curr_height - 1 = 1` is
                // `phantom_parent_hash` — NOT `canonical_h1_hash`. Any
                // `Ok(_)` here is wrong-fork: the production walk sourced
                // `prev_total` from canonical block_index at height 1
                // (whose hash is `canonical_h1_hash`), then combined that
                // canonical-derived start with the side fork's own
                // `curr_total` / `tx_root` from S. Two honest peers with
                // different local views would disagree about whether
                // `ledger_chunk_offset` is in-range, breaking fork
                // determinism. The side-fork's tx_root in the result
                // confirms the Frankenstein nature of the bounds —
                // canonical start + side-fork end + side-fork tx_root.
                let _ = side_fork_submit_tx_root;
                let _ = canonical_h1_hash;
                panic!(
                    "C1: side-fork PoA silently produced wrong-fork bounds. The walk-back from \
                     S → phantom_parent_hash hit the C1 fallback at curr_height - 1 = 1 and \
                     sourced prev_total from the CANONICAL block_index entry at height 1 — \
                     even though the side fork's ancestor at that height is phantom_parent_hash, \
                     not canonical_h1_hash. Returned BlockBounds \
                     {{ height: {}, start: {}, end: {}, tx_root: {} }}. After the C1 fix this \
                     must return an `Err` (off-lineage or out-of-bounds), never Ok.",
                    bb.height, bb.start_chunk_offset, bb.end_chunk_offset, bb.tx_root,
                );
            }
            Err(other) => {
                // Expected outcome after the C1 fix: `PoAOffCanonicalAncestor`
                // carrying the phantom parent hash + its height. Any other
                // non-NodeFault variant is also acceptable in principle (e.g.
                // `PoAChunkOffsetOutOfBlockBounds`), but the canonicality-gate
                // path returns `PoAOffCanonicalAncestor` deterministically.
                assert!(
                    !other.is_node_fault(),
                    "C1: side-fork PoA produced a node-fault error {other:?}. \
                     After the fix this must be a non-node-fault outcome.",
                );
                match &other {
                    PreValidationError::PoAOffCanonicalAncestor {
                        ancestor_hash,
                        height,
                    } => {
                        assert_eq!(
                            *ancestor_hash, phantom_parent_hash,
                            "PoAOffCanonicalAncestor must carry the side fork's \
                             phantom parent hash (the off-canonical ancestor)",
                        );
                        assert_eq!(
                            *height, 1,
                            "PoAOffCanonicalAncestor must carry prev_height = 1 \
                             (the height at which the canonical gate failed)",
                        );
                    }
                    _ => {
                        panic!("C1: expected PoAOffCanonicalAncestor after the fix, got {other:?}",)
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod poa_bounds_snapshot_tests {
    use super::*;
    use irys_database::DatabaseProviderTestExt as _;
    use irys_domain::{BlockIndex, BlockTree};
    use irys_testing_utils::new_mock_signed_header;
    use irys_testing_utils::utils::TempDirBuilder;
    use irys_types::{BlockHash, BlockIndexItem, DataLedger, H256, LedgerIndexItem};
    use std::sync::{Arc, RwLock};

    #[test]
    fn indexed_bounds_return_snapshot_hash_without_migrated_hash_reread() {
        let tmp_dir = TempDirBuilder::new()
            .prefix("poa_bounds_snapshot_hash")
            .build();
        let db = irys_database::DatabaseProvider::for_testing(
            tmp_dir.path(),
            &tmp_dir.path().join("cache"),
        )
        .expect("open db");
        let block_index = BlockIndex::new_for_testing(db.clone());

        let genesis_hash = BlockHash::random();
        let parent_hash = BlockHash::random();
        let genesis_submit_root = H256::random();

        block_index
            .push_item(
                &BlockIndexItem {
                    block_hash: genesis_hash,
                    num_ledgers: 2,
                    ledgers: vec![
                        LedgerIndexItem {
                            total_chunks: 0,
                            tx_root: H256::random(),
                            ledger: DataLedger::Publish,
                        },
                        LedgerIndexItem {
                            total_chunks: 10,
                            tx_root: genesis_submit_root,
                            ledger: DataLedger::Submit,
                        },
                    ],
                },
                0,
            )
            .expect("push genesis index item");
        block_index
            .push_item(
                &BlockIndexItem {
                    block_hash: parent_hash,
                    num_ledgers: 2,
                    ledgers: vec![
                        LedgerIndexItem {
                            total_chunks: 0,
                            tx_root: H256::random(),
                            ledger: DataLedger::Publish,
                        },
                        LedgerIndexItem {
                            total_chunks: 20,
                            tx_root: H256::random(),
                            ledger: DataLedger::Submit,
                        },
                    ],
                },
                1,
            )
            .expect("push parent index item");

        let genesis_for_tree = new_mock_signed_header();
        let tree = BlockTree::new(&genesis_for_tree, ConsensusConfig::testing());
        let block_index_guard = BlockIndexReadGuard::new(block_index);
        let block_tree_guard = BlockTreeReadGuard::new(Arc::new(RwLock::new(tree)));

        let (bounds, owning_hash) = get_data_poa_bounds_with_block_tree_fallback(
            &block_index_guard,
            &block_tree_guard,
            &db,
            parent_hash,
            1,
            DataLedger::Submit,
            5,
        )
        .expect("indexed bounds should not require a second canonical hash lookup");

        assert_eq!(bounds.height, 0);
        assert_eq!(bounds.block_hash, genesis_hash);
        assert_eq!(bounds.tx_root, genesis_submit_root);
        assert_eq!(owning_hash, genesis_hash);
    }
}

#[cfg(test)]
mod poa_assignment_packing_tests {
    use super::*;
    use irys_database::DatabaseProviderTestExt as _;
    use irys_domain::BlockTree;
    use irys_testing_utils::new_mock_signed_header;
    use irys_testing_utils::utils::TempDirBuilder;
    use irys_types::Base64;
    use irys_types::hardfork_config::{Echo, Fission};
    use irys_types::partition::PartitionAssignment;
    use irys_types::partition_packing::PartitionPacking;
    use irys_types::partition_resize::PartitionResizeState;
    use std::sync::{Arc, RwLock};

    fn guards(
        config: &ConsensusConfig,
    ) -> (
        irys_testing_utils::tempfile::TempDir,
        DatabaseProvider,
        BlockIndexReadGuard,
        BlockTreeReadGuard,
    ) {
        let tmp = TempDirBuilder::new()
            .prefix("poa-assignment-packing")
            .build();
        let db =
            DatabaseProvider::for_testing(tmp.path(), &tmp.path().join("cache")).expect("open db");
        let block_index_guard = BlockIndexReadGuard::new(BlockIndex::new_for_testing(db.clone()));
        let block_tree_guard = BlockTreeReadGuard::new(Arc::new(RwLock::new(BlockTree::new(
            &new_mock_signed_header(),
            config.clone(),
        ))));
        (tmp, db, block_index_guard, block_tree_guard)
    }

    fn entropy_at(
        config: &ConsensusConfig,
        miner: IrysAddress,
        partition_hash: H256,
        iterations: u32,
    ) -> Vec<u8> {
        let mut chunk = Vec::new();
        compute_entropy_chunk(
            miner,
            0,
            partition_hash.into(),
            iterations,
            config.chunk_size as usize,
            &mut chunk,
            config.chain_id,
        );
        chunk
    }

    fn capacity_poa(partition_hash: H256, chunk: Vec<u8>) -> PoaData {
        PoaData {
            partition_chunk_offset: 0,
            partition_hash,
            chunk: Some(Base64(chunk)),
            ledger_id: None,
            tx_path: None,
            data_path: None,
        }
    }

    fn validate_capacity(
        config: &ConsensusConfig,
        epoch_snapshot: &EpochSnapshot,
        miner: IrysAddress,
        poa: &PoaData,
        block_height: u64,
    ) -> Result<(), PreValidationError> {
        let (_tmp, db, block_index_guard, block_tree_guard) = guards(config);
        poa_is_valid(
            poa,
            &block_index_guard,
            &block_tree_guard,
            &db,
            H256::zero(),
            0,
            epoch_snapshot,
            config,
            &miner,
            block_height,
        )
    }

    /// A capacity PoA is valid only for the packing stamped on its assignment.
    /// The active Fission count and the global legacy count are different
    /// values. A chunk packed at either of them must not validate.
    #[test]
    fn capacity_poa_uses_assignment_packing() {
        // Three counts in one snapshot. The stamp is the only one that validates.
        const STAMP: u32 = 3;
        const ACTIVE: u32 = 5;
        const GLOBAL: u32 = 2;

        let mut config = ConsensusConfig::testing();
        config.entropy_packing_iterations = GLOBAL;
        let miner = IrysAddress::random();
        let partition_hash = H256::repeat_byte(0x11);
        let mut epoch_snapshot = EpochSnapshot::default();
        let peer_id = epoch_snapshot.config.peer_id();
        let mut node_config = epoch_snapshot.config.node_config.clone();
        node_config.consensus.get_mut().entropy_packing_iterations = GLOBAL;
        epoch_snapshot.config = Config::new(node_config, peer_id);
        let partition_chunks = epoch_snapshot.partition_chunks();
        // `partition_resize` is set, so `active_partition_packing` returns ACTIVE,
        // not the global legacy count.
        epoch_snapshot.partition_resize = Some(PartitionResizeState {
            params: Fission {
                activation_timestamp: UnixTimestamp::from_secs(0),
                partition_chunks,
                recall_chunks: 2,
                target_ingress_bytes_per_second: 32,
                minimum_partition_ids: 0,
                entropy_packing_iterations: ACTIVE,
                activation_difficulty: None,
            },
            activation_height: 4,
            activation_hash: H256::repeat_byte(0xA1),
            sampling_origin: 0,
            preserved_id_floor: 0,
            reference_partition_chunks: partition_chunks,
        });
        let stamp = PartitionPacking::Sha256Matrix { iterations: STAMP };
        epoch_snapshot
            .partition_assignments
            .capacity_partitions
            .insert(
                partition_hash,
                PartitionAssignment {
                    partition_hash,
                    miner_address: miner,
                    ledger_id: None,
                    slot_index: None,
                    packing: stamp,
                },
            );

        let active = epoch_snapshot.active_partition_packing();
        let global = PartitionPacking::legacy(&config);
        assert_eq!(
            active,
            PartitionPacking::Sha256Matrix { iterations: ACTIVE }
        );
        assert_eq!(
            PartitionPacking::legacy(&epoch_snapshot.config.consensus),
            global
        );
        assert_ne!(stamp, active);
        assert_ne!(stamp, global);
        assert_ne!(active, global);

        let with_stamp = validate_capacity(
            &config,
            &epoch_snapshot,
            miner,
            &capacity_poa(
                partition_hash,
                entropy_at(&config, miner, partition_hash, STAMP),
            ),
            0,
        );
        let with_active = validate_capacity(
            &config,
            &epoch_snapshot,
            miner,
            &capacity_poa(
                partition_hash,
                entropy_at(&config, miner, partition_hash, ACTIVE),
            ),
            0,
        );
        let with_global = validate_capacity(
            &config,
            &epoch_snapshot,
            miner,
            &capacity_poa(
                partition_hash,
                entropy_at(&config, miner, partition_hash, GLOBAL),
            ),
            0,
        );

        assert!(
            with_stamp.is_ok(),
            "assignment stamp must validate: stamp {with_stamp:?}; active {with_active:?}; global {with_global:?}"
        );
        assert!(
            matches!(
                with_active,
                Err(PreValidationError::PoACapacityChunkMismatch { .. })
            ),
            "active Fission packing must not validate: {with_active:?}"
        );
        assert!(
            matches!(
                with_global,
                Err(PreValidationError::PoACapacityChunkMismatch { .. })
            ),
            "global legacy packing must not validate: {with_global:?}"
        );
    }

    /// Before Echo, a capacity PoA may name a partition with no assignment.
    /// That PoA stays valid when its entropy uses the legacy packing.
    #[test]
    fn pre_echo_unassigned_capacity_poa_uses_legacy_packing() {
        let mut config = ConsensusConfig::testing();
        config.entropy_packing_iterations = 2;
        config.hardforks.echo = Some(Echo {
            activation_height: 10,
        });
        let miner = IrysAddress::random();
        let partition_hash = H256::repeat_byte(0x22);
        let epoch_snapshot = EpochSnapshot::default();

        let legacy = validate_capacity(
            &config,
            &epoch_snapshot,
            miner,
            &capacity_poa(
                partition_hash,
                entropy_at(
                    &config,
                    miner,
                    partition_hash,
                    config.entropy_packing_iterations,
                ),
            ),
            0,
        );
        let other = validate_capacity(
            &config,
            &epoch_snapshot,
            miner,
            &capacity_poa(
                partition_hash,
                entropy_at(&config, miner, partition_hash, 3),
            ),
            0,
        );

        assert!(
            legacy.is_ok()
                && matches!(
                    other,
                    Err(PreValidationError::PoACapacityChunkMismatch { .. })
                ),
            "legacy: {legacy:?}; other iterations: {other:?}"
        );
    }

    /// After Echo, a capacity PoA with no assignment is rejected. Ownership
    /// rejects it first. The packing fallback also refuses that partition.
    #[test]
    fn echo_unassigned_capacity_poa_is_rejected() {
        let mut config = ConsensusConfig::testing();
        config.entropy_packing_iterations = 2;
        config.hardforks.echo = Some(Echo {
            activation_height: 10,
        });
        let miner = IrysAddress::random();
        let partition_hash = H256::repeat_byte(0x22);
        let epoch_snapshot = EpochSnapshot::default();
        let poa = capacity_poa(
            partition_hash,
            entropy_at(
                &config,
                miner,
                partition_hash,
                config.entropy_packing_iterations,
            ),
        );

        let result = validate_capacity(&config, &epoch_snapshot, miner, &poa, 10);

        assert!(
            matches!(
                result,
                Err(PreValidationError::PoAPartitionNotOwned { owner: None, .. })
            ),
            "after Echo an unassigned capacity PoA must be rejected: {result:?}"
        );
    }
}

#[cfg(test)]
mod perm_fee_threshold_tests {
    use super::*;
    use irys_types::U256;
    use rstest::rstest;

    fn tx_id() -> H256 {
        H256::from_slice(&[0xab; 32])
    }

    /// `perm_fee` well above the expected threshold is accepted.
    #[test]
    fn above_threshold_is_ok() {
        let expected = U256::from(1_000_u64);
        let actual = Some(BoundedFee::new(U256::from(2_000_u64)));
        assert!(check_perm_fee_sufficient(tx_id(), actual, expected).is_ok());
    }

    /// Boundary: `actual == expected` is accepted. The comparison uses strict
    /// less-than, mirroring the original inlined check in `validate_publish_price`.
    #[test]
    fn at_threshold_is_ok() {
        let expected = U256::from(1_000_u64);
        let actual = Some(BoundedFee::new(U256::from(1_000_u64)));
        assert!(check_perm_fee_sufficient(tx_id(), actual, expected).is_ok());
    }

    /// `actual = expected - 1` is rejected and carries the expected/actual
    /// values verbatim.
    #[test]
    fn just_below_threshold_is_err_with_fields() {
        let expected = U256::from(1_000_u64);
        let actual_amount = U256::from(999_u64);
        let actual = Some(BoundedFee::new(actual_amount));
        let id = tx_id();
        let err = check_perm_fee_sufficient(id, actual, expected)
            .expect_err("below-threshold perm_fee must be rejected");
        match err {
            PreValidationError::InsufficientPermFee {
                tx_id: got_id,
                expected: got_expected,
                actual: got_actual,
            } => {
                assert_eq!(got_id, id);
                assert_eq!(got_expected, expected);
                assert_eq!(got_actual, actual_amount);
            }
            other => panic!("expected InsufficientPermFee, got {other:?}"),
        }
    }

    /// `perm_fee == 0` (explicit) against a non-zero expected is rejected.
    #[test]
    fn zero_perm_fee_is_err() {
        let expected = U256::from(1_u64);
        let actual = Some(BoundedFee::zero());
        let err = check_perm_fee_sufficient(tx_id(), actual, expected)
            .expect_err("zero perm_fee must be rejected against non-zero expected");
        assert!(matches!(
            err,
            PreValidationError::InsufficientPermFee { .. }
        ));
    }

    /// Missing `perm_fee` (`None`) is treated as zero — rejected against a
    /// non-zero expected. Preserves the `unwrap_or(BoundedFee::zero())`
    /// behaviour of the inlined check.
    #[test]
    fn missing_perm_fee_is_err() {
        let expected = U256::from(1_u64);
        let err = check_perm_fee_sufficient(tx_id(), None, expected)
            .expect_err("missing perm_fee must be rejected against non-zero expected");
        match err {
            PreValidationError::InsufficientPermFee { actual, .. } => {
                assert_eq!(actual, U256::zero());
            }
            other => panic!("expected InsufficientPermFee, got {other:?}"),
        }
    }

    /// Expected threshold of zero accepts anything, including missing perm_fee.
    #[rstest]
    #[case::missing(None)]
    #[case::zero(Some(BoundedFee::zero()))]
    #[case::large(Some(BoundedFee::new(U256::MAX)))]
    fn zero_expected_accepts_anything(#[case] actual: Option<BoundedFee>) {
        assert!(check_perm_fee_sufficient(tx_id(), actual, U256::zero()).is_ok());
    }

    /// Extreme low (1) against a high expected is rejected.
    #[test]
    fn extreme_low_perm_fee_is_err() {
        let expected = U256::from(u128::MAX);
        let actual = Some(BoundedFee::new(U256::from(1_u64)));
        assert!(check_perm_fee_sufficient(tx_id(), actual, expected).is_err());
    }
}

/// Inner error type for [`recall_recall_range_is_valid`], distinguishing a
/// missing block-ancestry lookup, a blocking-worker join failure, and a genuine
/// consensus mismatch.
#[derive(Debug, Error)]
pub enum RecallRangeError {
    /// Block ancestry or DB header lookup did not yield the required step window.
    /// Local-state / ancestry-availability issue — soft internal retry.
    #[error("recall-range ancestry window unavailable: {0}")]
    StepsUnavailable(eyre::Report),
    /// Blocking worker panicked or was cancelled while reconstructing the window.
    /// Preserves the panic (`NodeFault`) vs cancellation (`SoftInternal`) split.
    #[error("recall-range blocking task failed: {0}")]
    TaskJoin(#[from] tokio::task::JoinError),
    /// Recall range in the block does not match the computed range.
    /// Consensus mismatch — peer-attributable.
    #[error("recall range mismatch: {0}")]
    Mismatch(eyre::Report),
}

/// Hash-keyed bounded cache `(block_hash, want_start) -> (tip_step, steps)`
/// so competing forks at the same height never alias (`#1808`).
#[derive(Debug)]
pub struct RecallWindowCache {
    entries: std::sync::Mutex<lru::LruCache<(BlockHash, u64), (u64, Arc<H256List>)>>,
}

impl Default for RecallWindowCache {
    fn default() -> Self {
        Self::new()
    }
}

impl RecallWindowCache {
    pub fn new() -> Self {
        Self {
            entries: std::sync::Mutex::new(lru::LruCache::new(
                std::num::NonZeroUsize::new(4).expect("non-zero cache size"),
            )),
        }
    }

    fn get(&self, block_hash: &BlockHash, want_start: u64, tip_step: u64) -> Option<Arc<H256List>> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&(*block_hash, want_start))
            .filter(|(t, _)| *t == tip_step)
            .map(|(_, steps)| Arc::clone(steps))
    }

    fn insert(&self, block_hash: BlockHash, want_start: u64, tip_step: u64, steps: Arc<H256List>) {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .put((block_hash, want_start), (tip_step, steps));
    }
}

/// Validate `block`'s PoA recall range from its own ancestry (never the local
/// mutable VDF buffer). `geometry` is the parent epoch snapshot's geometry.
pub async fn recall_recall_range_is_valid(
    block: &IrysBlockHeader,
    geometry: PartitionGeometry,
    block_tree_guard: &BlockTreeReadGuard,
    db: &DatabaseProvider,
) -> Result<(), RecallRangeError> {
    recall_recall_range_is_valid_with_cache(block, geometry, block_tree_guard, db, None).await
}

/// Same as [`recall_recall_range_is_valid`] with an optional [`RecallWindowCache`],
/// offloading the ancestry walk onto `spawn_blocking` so MDBX reads never block Tokio.
pub(crate) async fn recall_recall_range_is_valid_with_cache(
    block: &IrysBlockHeader,
    geometry: PartitionGeometry,
    block_tree_guard: &BlockTreeReadGuard,
    db: &DatabaseProvider,
    cache: Option<Arc<RecallWindowCache>>,
) -> Result<(), RecallRangeError> {
    let global_step_number = block.vdf_limiter_info.global_step_number;
    if u64::from(block.poa.partition_chunk_offset) >= geometry.partition_chunks {
        return Err(RecallRangeError::Mismatch(eyre::eyre!(
            "partition offset exceeds active geometry"
        )));
    }
    let reset_step_number = irys_efficient_sampling::reset_step_from_origin(
        global_step_number,
        geometry.recall_ranges(),
        geometry.sampling_origin,
    )
    .map_err(RecallRangeError::Mismatch)?;
    info!("Validating recall ranges steps from: {reset_step_number} to: {global_step_number}");

    let recall_offset =
        usize::try_from(u64::from(block.poa.partition_chunk_offset) / geometry.recall_chunks)
            .map_err(|_| {
                RecallRangeError::StepsUnavailable(eyre::eyre!("recall offset too large"))
            })?;
    let num_ranges = usize::try_from(geometry.recall_ranges()).map_err(|_| {
        RecallRangeError::StepsUnavailable(eyre::eyre!("recall range count too large"))
    })?;

    let (block_owned, tree_guard, db) = (block.clone(), block_tree_guard.clone(), db.clone());
    tokio::task::spawn_blocking(move || {
        let Some(fork_steps) = build_fork_local_step_window_arc(
            &block_owned,
            reset_step_number,
            &tree_guard,
            &db,
            cache.as_deref(),
        ) else {
            return Err(RecallRangeError::StepsUnavailable(eyre::eyre!(
                "fork-local step window unavailable for steps {reset_step_number}..={global_step_number}"
            )));
        };
        irys_efficient_sampling::recall_range_is_valid(
            recall_offset,
            num_ranges,
            &fork_steps,
            &block_owned.poa.partition_hash,
        )
        .map_err(RecallRangeError::Mismatch)
    })
    .await
    .map_err(RecallRangeError::TaskJoin)?
}

/// Rebuild VDF steps `[want_start, block.global_step_number]` from `block`'s
/// ancestry (one `BlockTree` read lock, then at most one shared MDBX read tx).
pub(crate) fn build_fork_local_step_window_arc(
    block: &IrysBlockHeader,
    want_start: u64,
    block_tree_guard: &BlockTreeReadGuard,
    db: &DatabaseProvider,
    cache: Option<&RecallWindowCache>,
) -> Option<Arc<H256List>> {
    let want_end = block.vdf_limiter_info.global_step_number;
    if want_start > want_end {
        return None;
    }
    if let Some(cached) = cache.and_then(|c| c.get(&block.block_hash, want_start, want_end)) {
        return Some(cached);
    }

    let copy_seg = |h: &IrysBlockHeader, out: &mut [H256]| -> Option<()> {
        let info = &h.vdf_limiter_info;
        let h_first = info.first_step_number();
        let (s, e) = (
            want_start.max(h_first),
            want_end.min(info.global_step_number),
        );
        if s <= e {
            let src = info
                .steps
                .0
                .get(usize::try_from(s - h_first).ok()?..=usize::try_from(e - h_first).ok()?)?;
            out[usize::try_from(s - want_start).ok()?..=usize::try_from(e - want_start).ok()?]
                .copy_from_slice(src);
        }
        Some(())
    };
    let mut result = vec![H256::zero(); usize::try_from(want_end - want_start + 1).ok()?];
    copy_seg(block, &mut result)?;
    let finish = |result: Vec<H256>| -> Arc<H256List> {
        let shared = Arc::new(H256List(result));
        if let Some(c) = cache {
            c.insert(block.block_hash, want_start, want_end, Arc::clone(&shared));
        }
        shared
    };

    let block_first = block.vdf_limiter_info.first_step_number();
    if block_first <= want_start {
        return Some(finish(result));
    }
    if block.height == 0 {
        return None;
    }

    let (mut next_hash, mut expected_last) = (block.previous_block_hash, block_first - 1);
    let apply = |a: &IrysBlockHeader,
                 nh: &mut BlockHash,
                 exp: &mut u64,
                 out: &mut [H256]|
     -> Option<bool> {
        if a.vdf_limiter_info.global_step_number != *exp {
            tracing::warn!(block.hash = %a.block_hash, "fork-local VDF window: non-contiguous ancestry");
            return None;
        }
        copy_seg(a, out)?;
        let h_first = a.vdf_limiter_info.first_step_number();
        if h_first <= want_start {
            return Some(true);
        }
        if a.height == 0 {
            return None;
        }
        *nh = a.previous_block_hash;
        *exp = h_first - 1;
        Some(false)
    };
    let try_cache = |h: &BlockHash, tip: u64, out: &mut [H256]| -> bool {
        if let Some(c) = cache.and_then(|c| c.get(h, want_start, tip))
            && c.0.len() <= out.len()
        {
            out[..c.0.len()].copy_from_slice(&c.0);
            return true;
        }
        false
    };

    if try_cache(&next_hash, expected_last, &mut result) {
        return Some(finish(result));
    }
    let need_db = {
        let tree = block_tree_guard.read();
        loop {
            let Some(ancestor) = tree.get_block(&next_hash) else {
                break true;
            };
            if apply(ancestor, &mut next_hash, &mut expected_last, &mut result)?
                || try_cache(&next_hash, expected_last, &mut result)
            {
                break false;
            }
        }
    };
    if !need_db {
        return Some(finish(result));
    }
    let db_ok = db.view_eyre(|tx| {
        loop {
            let Some(ancestor) = block_header_by_hash(tx, &next_hash, false)? else {
                return Ok(false);
            };
            match apply(&ancestor, &mut next_hash, &mut expected_last, &mut result) {
                Some(true) => return Ok(true),
                Some(false) if try_cache(&next_hash, expected_last, &mut result) => {
                    return Ok(true);
                }
                Some(false) => {}
                None => return Ok(false),
            }
        }
    });
    match db_ok {
        Ok(true) => Some(finish(result)),
        Ok(false) => None,
        Err(e) => {
            tracing::warn!(block.hash = %next_hash, error = ?e, "VDF ancestry DB read failed");
            None
        }
    }
}

#[cfg(test)]
mod fork_local_recall_window_tests {
    use super::*;
    use irys_database::{DatabaseProviderTestExt as _, tables::IrysBlockHeaders};
    use irys_domain::{
        BlockState, BlockTree, ChainState, CommitmentSnapshot, EmaSnapshot, EpochSnapshot,
    };
    use irys_testing_utils::{IrysBlockHeaderTestExt as _, utils::TempDirBuilder};
    use irys_types::{BlockBody, SealedBlock};
    use reth_db::transaction::DbTxMut as _;

    fn vdf_header(height: u64, prev: H256, first_step: u64, values: &[H256]) -> IrysBlockHeader {
        let mut h = IrysBlockHeader::new_mock_header();
        h.height = height;
        h.previous_block_hash = prev;
        h.vdf_limiter_info.global_step_number = first_step + values.len() as u64 - 1;
        h.vdf_limiter_info.steps = H256List(values.to_vec());
        h.test_sign();
        h
    }

    fn steps_u64(vals: &[u64]) -> Vec<H256> {
        vals.iter().map(|v| H256::from_low_u64_be(*v)).collect()
    }

    fn genesis_header() -> IrysBlockHeader {
        let mut g = IrysBlockHeader::new_mock_header();
        g.height = 0;
        g.test_sign();
        g
    }

    fn make_tree_and_db(
        config: &ConsensusConfig,
        tree_root: &IrysBlockHeader,
        tree_children: &[(&IrysBlockHeader, ChainState)],
        db_blocks: &[IrysBlockHeader],
    ) -> (BlockTreeReadGuard, DatabaseProvider, impl Drop + use<>) {
        let tmp = TempDirBuilder::new().prefix("fork-local-window-").build();
        let db = DatabaseProvider::for_testing(tmp.path(), &tmp.path().join("cache"))
            .expect("open test db");
        let mut tree = BlockTree::new(tree_root, config.clone());
        for &(hdr, state) in tree_children {
            let sealed = Arc::new(
                SealedBlock::new(
                    hdr.clone(),
                    BlockBody {
                        block_hash: hdr.block_hash,
                        ..Default::default()
                    },
                )
                .unwrap(),
            );
            tree.add_common(
                hdr.block_hash,
                &sealed,
                Arc::new(CommitmentSnapshot::default()),
                Arc::new(EpochSnapshot::default()),
                EmaSnapshot::genesis(tree_root),
                state,
            )
            .unwrap();
        }
        if !db_blocks.is_empty() {
            db.update_eyre(|tx| {
                for hdr in db_blocks {
                    tx.put::<IrysBlockHeaders>(hdr.block_hash, hdr.clone().into())?;
                }
                Ok(())
            })
            .expect("insert db headers");
        }
        (
            BlockTreeReadGuard::new(Arc::new(std::sync::RwLock::new(tree))),
            db,
            tmp,
        )
    }

    #[test]
    fn fork_local_step_window_scenarios() {
        let cfg = ConsensusConfig::testing();
        let genesis = genesis_header();
        let b1 = vdf_header(1, genesis.block_hash, 1, &steps_u64(&[1, 2, 3, 4]));
        let b2 = vdf_header(2, b1.block_hash, 5, &steps_u64(&[5, 6, 7, 8]));
        let b3 = vdf_header(3, b2.block_hash, 9, &steps_u64(&[9, 10, 11, 12]));
        let (empty_tree, empty_db, _tmp0) = make_tree_and_db(&cfg, &genesis, &[], &[]);

        // 1. Window within single block needs no tree/DB walk.
        assert_eq!(
            build_fork_local_step_window_arc(&b3, 9, &empty_tree, &empty_db, None)
                .unwrap()
                .0,
            steps_u64(&[9, 10, 11, 12])
        );

        // 2. Missing ancestor yields None (soft StepsUnavailable), never a partial window.
        assert!(build_fork_local_step_window_arc(&b3, 3, &empty_tree, &empty_db, None).is_none());

        // 3. Reconstructs cleanly across BlockTree root (b2) and MDBX (b1).
        let (tree_db, db_b1, _tmp1) = make_tree_and_db(&cfg, &b2, &[], std::slice::from_ref(&b1));
        assert_eq!(
            build_fork_local_step_window_arc(&b3, 3, &tree_db, &db_b1, None)
                .unwrap()
                .0,
            (3..=12).map(H256::from_low_u64_be).collect::<Vec<_>>()
        );

        // 4. Non-contiguous (gapped) ancestry yields None in both BlockTree and MDBX.
        let b2_gap = vdf_header(2, b1.block_hash, 7, &steps_u64(&[7, 8]));
        let b3_gap = vdf_header(3, b2_gap.block_hash, 9, &steps_u64(&[9, 10, 11, 12]));
        let (tree_gap, db_empty, _tmp2) = make_tree_and_db(
            &cfg,
            &genesis,
            &[(&b1, ChainState::Onchain), (&b2_gap, ChainState::Onchain)],
            &[],
        );
        assert!(build_fork_local_step_window_arc(&b3_gap, 3, &tree_gap, &db_empty, None).is_none());
        let (tree_b2_gap, db_b1_gap, _tmp3) =
            make_tree_and_db(&cfg, &b2_gap, &[], std::slice::from_ref(&b1));
        assert!(
            build_fork_local_step_window_arc(&b3_gap, 3, &tree_b2_gap, &db_b1_gap, None).is_none()
        );

        // 5. Repeated request for the same block hits RecallWindowCache directly (same Arc).
        let (tree_full, db_full, _tmp4) = make_tree_and_db(
            &cfg,
            &genesis,
            &[(&b1, ChainState::Onchain), (&b2, ChainState::Onchain)],
            &[],
        );
        let cache = RecallWindowCache::new();
        let first = build_fork_local_step_window_arc(&b2, 3, &tree_full, &db_full, Some(&cache))
            .expect("cold build must succeed");
        assert_eq!(
            first.0,
            (3..=8).map(H256::from_low_u64_be).collect::<Vec<_>>()
        );
        let second = build_fork_local_step_window_arc(&b2, 3, &empty_tree, &empty_db, Some(&cache))
            .expect("second lookup must hit RecallWindowCache directly");
        assert!(Arc::ptr_eq(&first, &second));
    }

    #[tokio::test]
    async fn recall_range_ancestry_authority_scenarios() {
        let mut cfg = ConsensusConfig::testing();
        cfg.num_chunks_in_partition = 10;
        cfg.num_chunks_in_recall_range = 2;
        let cpr = cfg.num_chunks_in_recall_range;
        let num_ranges = irys_efficient_sampling::num_recall_ranges_in_partition(&cfg) as usize;
        let to_chunks = |off: usize| u32::try_from(off as u64 * cpr).unwrap();
        let geom = PartitionGeometry::legacy(&cfg);

        // 1. Self-contained block at step 3: rejects wrong-chain offset (Mismatch),
        //    accepts own-ancestry offset, and returns soft StepsUnavailable when ancestry missing.
        let part = H256::repeat_byte(0x77);
        let fork_vals = steps_u64(&[1, 2, 3]);
        let fork_off = irys_efficient_sampling::get_recall_range(
            num_ranges,
            &H256List(fork_vals.clone()),
            &part,
        )
        .unwrap();
        let mut blk = IrysBlockHeader::new_mock_header();
        blk.vdf_limiter_info.global_step_number = 3;
        blk.vdf_limiter_info.steps = H256List(fork_vals);
        blk.poa.partition_hash = part;
        let genesis = genesis_header();
        let (empty_tree, empty_db, _tmp0) = make_tree_and_db(&cfg, &genesis, &[], &[]);

        blk.poa.partition_chunk_offset = to_chunks((fork_off + 1) % num_ranges);
        assert!(matches!(
            recall_recall_range_is_valid(&blk, geom, &empty_tree, &empty_db).await,
            Err(RecallRangeError::Mismatch(_))
        ));

        blk.poa.partition_chunk_offset = to_chunks(fork_off);
        recall_recall_range_is_valid(&blk, geom, &empty_tree, &empty_db)
            .await
            .expect("fork-window-valid block must pass");

        blk.vdf_limiter_info.steps = H256List(vec![blk.vdf_limiter_info.steps.0[2]]);
        assert!(matches!(
            recall_recall_range_is_valid(&blk, geom, &empty_tree, &empty_db).await,
            Err(RecallRangeError::StepsUnavailable(_))
        ));

        // 2. Two resolvable same-height parent branches with cache priming & isolation:
        //    side-fork child must validate against its own parent's window even when
        //    `canon_parent` is cached at step 2; `canon_child` hits cache on empty tree/DB.
        let part2 = H256::repeat_byte(0x42);
        let (step_1, step_3, canon_step_2) = (
            H256::repeat_byte(0x01),
            H256::repeat_byte(0x33),
            H256::repeat_byte(0xC2),
        );
        let mut g2 = genesis_header();
        g2.vdf_limiter_info.global_step_number = 1;
        g2.vdf_limiter_info.steps = H256List(vec![step_1]);
        g2.test_sign();

        let canon_off = irys_efficient_sampling::get_recall_range(
            num_ranges,
            &H256List(vec![step_1, canon_step_2, step_3]),
            &part2,
        )
        .unwrap();
        let (fork_step_2, fork_off) = (0x10_u8..=0xFF)
            .find_map(|b| {
                let cand = H256::repeat_byte(b);
                let off = irys_efficient_sampling::get_recall_range(
                    num_ranges,
                    &H256List(vec![step_1, cand, step_3]),
                    &part2,
                )
                .unwrap();
                (off != canon_off).then_some((cand, off))
            })
            .expect("distinct fork offset");

        let mut canon_parent = vdf_header(1, g2.block_hash, 2, &[canon_step_2]);
        canon_parent.cumulative_diff = 2.into();
        canon_parent.test_sign();
        let mut fork_parent = vdf_header(1, g2.block_hash, 2, &[fork_step_2]);
        fork_parent.cumulative_diff = 1.into();
        fork_parent.test_sign();

        let (tree, db, _tmp1) = make_tree_and_db(
            &cfg,
            &g2,
            &[
                (&canon_parent, ChainState::Onchain),
                (&fork_parent, ChainState::NotOnchain(BlockState::ValidBlock)),
            ],
            &[],
        );
        let cache = Arc::new(RecallWindowCache::new());
        assert_eq!(
            build_fork_local_step_window_arc(&canon_parent, 1, &tree, &db, Some(&cache))
                .unwrap()
                .0,
            vec![step_1, canon_step_2]
        );

        let make_child = |parent: H256, off: usize| {
            let mut c = vdf_header(2, parent, 3, &[step_3]);
            c.poa.partition_hash = part2;
            c.poa.partition_chunk_offset = to_chunks(off);
            c.test_sign();
            c
        };
        let canon_child = make_child(canon_parent.block_hash, canon_off);
        recall_recall_range_is_valid_with_cache(
            &canon_child,
            geom,
            &tree,
            &db,
            Some(cache.clone()),
        )
        .await
        .expect("canonical child must pass against cached canonical parent");

        let mut fork_child = make_child(fork_parent.block_hash, canon_off);
        assert!(matches!(
            recall_recall_range_is_valid_with_cache(
                &fork_child,
                geom,
                &tree,
                &db,
                Some(cache.clone()),
            )
            .await,
            Err(RecallRangeError::Mismatch(_))
        ));

        // Positive cache hit against empty tree/DB proves cache serves canon_child directly.
        let empty_g2 = BlockTreeReadGuard::new(Arc::new(std::sync::RwLock::new(BlockTree::new(
            &g2,
            cfg.clone(),
        ))));
        recall_recall_range_is_valid_with_cache(
            &canon_child,
            geom,
            &empty_g2,
            &db,
            Some(cache.clone()),
        )
        .await
        .expect("cached canon_parent must serve canon_child without hitting tree or DB");

        fork_child.poa.partition_chunk_offset = to_chunks(fork_off);
        recall_recall_range_is_valid_with_cache(&fork_child, geom, &tree, &db, Some(cache))
            .await
            .expect("side-fork child using its own parent's recall offset must pass");
    }
}

pub fn get_recall_range(
    step_num: u64,
    config: &ConsensusConfig,
    steps_guard: &VdfStateReadonly,
    partition_hash: &H256,
) -> eyre::Result<usize> {
    let num_recall_ranges_in_partition =
        irys_efficient_sampling::num_recall_ranges_in_partition(config);
    let reset_step_number = irys_efficient_sampling::reset_step_number(step_num, config);
    let steps = steps_guard
        .read()
        .get_steps(ii(reset_step_number, step_num))?;
    irys_efficient_sampling::get_recall_range(
        num_recall_ranges_in_partition as usize,
        &steps,
        partition_hash,
    )
}

/// Resolve PoA chunk bounds for a data-PoA at `parent_height`, falling back
/// to `block_tree` when `block_index` doesn't yet have the parent (the
/// un-migrated window between canonical tip and `tip - block_migration_depth`).
///
/// Returns `BlockBounds` for the block that introduced the chunk at
/// `ledger_chunk_offset`: `start_chunk_offset` is the predecessor's total
/// chunks at this ledger, `end_chunk_offset` is the introducing block's total,
/// and `tx_root` is the introducing block's tx_root for the ledger.
///
/// ## Lock ordering
/// Acquires `block_tree.read()` before `block_index.read()` when both are
/// needed mid-fallback. Mirrors the writer order in
/// `block_tree_service::on_block_validation_finished` and the reader order in
/// `p2p::block_pool::fcu_markers`, so this helper cannot deadlock against either.
///
/// ## Invariants the fallback relies on
/// - `block_tree_depth > block_migration_depth` (config-enforced in
///   `Config::validate`). Walking backwards from `parent_block_hash`, we
///   are guaranteed to reach the migrated portion before running out of
///   block_tree entries.
fn ledger_entry_in(header: &IrysBlockHeader, ledger: DataLedger) -> Option<(u64, H256)> {
    header
        .data_ledgers
        .iter()
        .find(|l| l.ledger_id == ledger as u32)
        .map(|l| (l.total_chunks, l.tx_root))
}

/// The ordered `tx_ids` a block applied to `ledger` (the same order the ledger's
/// `tx_root` was folded over), or `None` if the ledger is absent from this block.
fn ledger_tx_ids_in(header: &IrysBlockHeader, ledger: DataLedger) -> Option<Vec<H256>> {
    header
        .data_ledgers
        .iter()
        .find(|l| l.ledger_id == ledger as u32)
        .map(|l| l.tx_ids.0.clone())
}

/// Walk the owning block's ledger txs in `tx_ids` order.
///
/// Recent blocks live in `block_tree` (not yet migrated). Older blocks are read
/// from the consensus DB, one header at a time, so a `Break` ends the walk
/// without reading the next header. A missing ledger or tx header on the DB path is a local index inconsistency
/// (`BlockBoundsLookupError`), not a consensus reject. When the block is in the
/// tree, a missing ledger is an empty walk — the same as the historical scan.
fn visit_owning_ledger_txs<T>(
    block_tree_guard: &BlockTreeReadGuard,
    db: &DatabaseProvider,
    owning_block_hash: BlockHash,
    ledger: DataLedger,
    mut visit: impl FnMut(&DataTransactionHeader) -> ControlFlow<T>,
) -> Result<Option<T>, PreValidationError> {
    {
        let tree = block_tree_guard.read();
        if let Some(sealed) = tree.get_sealed_block(&owning_block_hash) {
            for header in sealed.transactions().get_ledger_txs(ledger) {
                if let ControlFlow::Break(found) = visit(header) {
                    return Ok(Some(found));
                }
            }
            return Ok(None);
        }
    }

    db.view_eyre(|tx| {
        let header = irys_database::block_header_by_hash(tx, &owning_block_hash, false)?
            .ok_or_else(|| eyre::eyre!("missing owning block header {owning_block_hash:?}"))?;
        // Bounds resolution already matched this ledger at this block, so the
        // owning header must contain it. A missing ledger is a local index/header
        // inconsistency, not a bad block — surface it as a node fault (this closure's
        // error maps to `BlockBoundsLookupError`) rather than letting an empty tx
        // list fall through to the consensus-reject `PoAChunkOffsetOutOfTxBounds`.
        let tx_ids = ledger_tx_ids_in(&header, ledger).ok_or_else(|| {
            eyre::eyre!(
                "owning block {owning_block_hash:?} header missing ledger {} that \
                 bounds resolution already matched — local index/header inconsistency",
                ledger as u32
            )
        })?;
        for txid in &tx_ids {
            let header = irys_database::tx_header_by_txid(tx, txid)?
                .ok_or_else(|| eyre::eyre!("missing data tx header {txid:?} for PoA owning-tx"))?;
            if let ControlFlow::Break(found) = visit(&header) {
                return Ok(Some(found));
            }
        }
        Ok(None)
    })
    .map_err(|e| PreValidationError::BlockBoundsLookupError(e.to_string()))
}

/// Transaction selected by the whole-chunk layout, plus the byte positions that
/// layout assigns inside the tx_root tree.
struct ChunkLayoutPoaTx {
    tx: DataTransactionHeader,
    /// Sum of `data_size` of every preceding tx. Start of this tx in the tx_root tree.
    raw_start: u128,
    /// Byte offset of the recall chunk within this tx's raw data. A multiple of
    /// `chunk_size`, and always strictly less than `data_size`.
    tx_chunk_offset: u128,
}

/// Select the tx that owns `block_chunk_offset` under the block-index layout:
/// tx `i` spans `ceil(data_size_i / chunk_size)` chunks. A zero-size tx spans
/// no chunks and no bytes, so the walk skips it. An offset no tx covers is
/// `PoAChunkOffsetOutOfTxBounds`.
fn select_poa_tx_by_chunk_layout(
    block_tree_guard: &BlockTreeReadGuard,
    db: &DatabaseProvider,
    owning_block_hash: BlockHash,
    ledger: DataLedger,
    block_chunk_offset: u128,
    chunk_size: u64,
) -> Result<ChunkLayoutPoaTx, PreValidationError> {
    let chunk_size = u128::from(chunk_size);
    // Each tx adds at most `u64::MAX` bytes, so the u128 cursors cannot overflow.
    let mut chunk_start = 0_u128;
    let mut raw_start = 0_u128;
    visit_owning_ledger_txs(block_tree_guard, db, owning_block_hash, ledger, |header| {
        let data_size = u128::from(header.data_size);
        let chunk_end = chunk_start + data_size.div_ceil(chunk_size);
        if (chunk_start..chunk_end).contains(&block_chunk_offset) {
            return ControlFlow::Break(ChunkLayoutPoaTx {
                tx: header.clone(),
                raw_start,
                tx_chunk_offset: (block_chunk_offset - chunk_start) * chunk_size,
            });
        }
        chunk_start = chunk_end;
        raw_start += data_size;
        ControlFlow::Continue(())
    })?
    .ok_or(PreValidationError::PoAChunkOffsetOutOfTxBounds)
}

/// Gate a `block_index` lookup on `prev_hash` being the canonical block at
/// `prev_height` according to `MigratedBlockHashes`.  Returns `Ok(())` when
/// the hash matches; `Err(PoAOffCanonicalAncestor)` on mismatch;
/// `Err(BlockBoundsLookupError)` on any MDBX failure.
fn assert_canonical_via_migrated_hashes(
    db: &DatabaseProvider,
    prev_hash: BlockHash,
    prev_height: u64,
) -> Result<(), PreValidationError> {
    let canonical_at_height = db
        .view(|tx| tx.get::<MigratedBlockHashes>(prev_height))
        .map_err(|e| {
            PreValidationError::BlockBoundsLookupError(format!(
                "MigratedBlockHashes view failed at height {prev_height}: {e}"
            ))
        })?
        .map_err(|e| {
            PreValidationError::BlockBoundsLookupError(format!(
                "MigratedBlockHashes read failed at height {prev_height}: {e}"
            ))
        })?;
    if canonical_at_height != Some(prev_hash) {
        return Err(PreValidationError::PoAOffCanonicalAncestor {
            ancestor_hash: prev_hash,
            height: prev_height,
        });
    }
    Ok(())
}

fn get_data_poa_bounds_with_block_tree_fallback(
    block_index_guard: &BlockIndexReadGuard,
    block_tree_guard: &BlockTreeReadGuard,
    db: &DatabaseProvider,
    parent_block_hash: BlockHash,
    parent_height: u64,
    ledger: DataLedger,
    ledger_chunk_offset: u64,
) -> Result<(BlockBounds, H256), PreValidationError> {
    // Returns the resolved bounds AND the owning block's hash. The data-ledger
    // PoA branch fetches that block's tx headers with the hash. The caller
    // rejects a proof buffer that cannot be parsed before that fetch, so an
    // empty path is `MerkleProofInvalid` and not a missing-header node fault.
    // The full path check still needs the tx: the byte target comes from the
    // chunk layout. The tree-walk path has the owning header in hand; the
    // index paths use the hash carried by `BlockBounds` so the returned hash
    // and bounds come from the same index snapshot.
    //
    // Fast path: parent is migrated. Identical disambiguation to the prior
    // implementation — offsets past chain-max and ledger-not-active are
    // consensus-invalid, lookup failures past those checks are local.
    //
    // The hash-mismatch fall-through below is load-bearing in release builds:
    // `block_index.get_item(parent_height)` returns the *canonical* indexed
    // item, which may not be the peer's claimed parent. A peer-submitted block
    // whose `parent_block_hash` is a non-canonical sibling at a migrated
    // `parent_height` would otherwise have its PoA bounds computed against
    // the canonical anchor — wrong fork. `block_tree`'s reorg-abort backstop
    // fires later, but the PoA verdict would already have been derived from
    // a fork-mismatched view. Fall through to the block_tree walk on
    // mismatch so the bounds are anchored on the supplied parent.
    {
        let index = block_index_guard.read();
        if let Some(parent_item) = index.get_item(parent_height)
            && parent_item.block_hash == parent_block_hash
        {
            let bounds = index
                .get_block_bounds_at_height(
                    ledger,
                    LedgerChunkOffset::from(ledger_chunk_offset),
                    parent_height,
                )
                .map_err(|e| match e {
                    BlockBoundsError::OffsetBeyondFrontier { .. } => {
                        PreValidationError::PoAChunkOffsetOutOfBlockBounds
                    }
                    BlockBoundsError::LedgerInactive { .. } => {
                        PreValidationError::PoALedgerInactive {
                            ledger_id: ledger.get_id(),
                        }
                    }
                    other @ (BlockBoundsError::IndexEmpty | BlockBoundsError::Internal(_)) => {
                        PreValidationError::BlockBoundsLookupError(other.to_string())
                    }
                })?;
            let owning_hash = bounds.block_hash;
            return Ok((bounds, owning_hash));
        }
        // Either the index doesn't have parent_height yet (un-migrated window)
        // or the indexed canonical at parent_height differs from the supplied
        // parent (non-canonical fork crossing the migration boundary). Either
        // way, fall through to the block_tree walk which anchors on the
        // supplied `parent_block_hash`. Drop the index lock first to keep
        // the tree-then-index ordering when we re-enter for older history.
    }

    // Fallback path: walk the parent chain in block_tree until we find the
    // block whose [prev_total, curr_total) range contains ledger_chunk_offset.
    // If the walk falls off the bottom of block_tree before finding the
    // chunk, delegate the remainder to block_index's binary search (older
    // history is always indexed).
    let tree = block_tree_guard.read();

    // Anchor: parent's data_ledgers[ledger].total_chunks defines the upper
    // bound on which offsets are in-range for the chain ending at this parent.
    let parent_header =
        tree.get_block(&parent_block_hash)
            .ok_or(PreValidationError::ParentNotInCache {
                parent_hash: parent_block_hash,
                expected_height: parent_height,
            })?;
    let (parent_total, parent_tx_root) =
        ledger_entry_in(parent_header, ledger).ok_or(PreValidationError::PoALedgerInactive {
            ledger_id: ledger as u32,
        })?;
    if ledger_chunk_offset >= parent_total {
        return Err(PreValidationError::PoAChunkOffsetOutOfBlockBounds);
    }

    // Walk backwards: at each step `curr` is the candidate introducing block.
    // We accept it when `prev_total <= offset < curr_total`.
    let mut curr: &IrysBlockHeader = parent_header;
    let mut curr_total: u64 = parent_total;
    let mut curr_tx_root: H256 = parent_tx_root;

    loop {
        let prev_hash = curr.previous_block_hash;
        let curr_height = curr.height;

        // prev_total for the predecessor of `curr`:
        //  - genesis (curr_height == 0): no predecessor, prev_total = 0
        //  - predecessor in block_tree: read its data_ledgers entry
        //    (missing entry ⇒ ledger introduced at `curr`, prev_total = 0)
        //  - predecessor not in block_tree: read from block_index
        //    (block_tree_depth > block_migration_depth guarantees this is
        //    always indexed; missing entry for this ledger ⇒ ledger not yet
        //    introduced at that height, prev_total = 0)
        let prev_total: u64 = if curr_height == 0 {
            0
        } else if let Some(prev_header) = tree.get_block(&prev_hash) {
            ledger_entry_in(prev_header, ledger)
                .map(|(total, _)| total)
                .unwrap_or(0)
        } else {
            // Predecessor is below block_tree's window. The height-keyed
            // `block_index` is canonical-only, so consulting it for `prev_hash`'s
            // ledger totals is safe ONLY when `prev_hash` is the canonical block
            // at this height; otherwise the walk has descended onto a side-fork
            // ancestor and the canonical totals would attribute the WRONG
            // block's chunks (the original C1 vulnerability). Gate the lookup
            // via `MigratedBlockHashes[prev_height]`.
            let prev_height = curr_height - 1;
            assert_canonical_via_migrated_hashes(db, prev_hash, prev_height)?;
            // `prev_hash` is canonical at `prev_height`. Inline `Result` block
            // so `None` from `get_item` propagates as `BlockBoundsLookupError`
            // (node fault) rather than silently collapsing to `prev_total = 0`
            // like a missing ledger entry.
            let lookup: Result<u64, PreValidationError> = {
                let index = block_index_guard.read();
                match index.get_item(prev_height) {
                    // `None` here violates the invariant documented above:
                    // `block_tree_depth > block_migration_depth` guarantees
                    // predecessors below `block_tree`'s window are always
                    // indexed. Surface as a node fault instead of producing
                    // a consensus-valid `BlockBounds` rooted at offset 0 on
                    // a corrupted node.
                    None => Err(PreValidationError::BlockBoundsLookupError(format!(
                        "block_index missing item at height {prev_height} (invariant violated: \
                         block_tree_depth > block_migration_depth guarantees this is \
                         always indexed; predecessor of block at height {curr_height} unreachable)",
                    ))),
                    // `Some(item)` but no matching ledger entry is legitimate:
                    // the ledger had not yet been introduced at that height.
                    Some(item) => Ok(item
                        .ledgers
                        .iter()
                        .find(|l| l.ledger == ledger)
                        .map(|l| l.total_chunks)
                        .unwrap_or(0)),
                }
            };
            lookup?
        };

        if ledger_chunk_offset >= prev_total {
            // Found: chunk falls in [prev_total, curr_total) for `curr`.
            // `curr_tx_root` was set when we descended into `curr` (or
            // initially from the parent header) — it always reflects the
            // tx_root of the block we're returning. `curr` is the owning block,
            // so its hash is available directly (no DB fetch).
            return Ok((
                BlockBounds {
                    height: curr_height,
                    block_hash: curr.block_hash,
                    ledger,
                    start_chunk_offset: prev_total,
                    end_chunk_offset: curr_total,
                    tx_root: curr_tx_root,
                },
                curr.block_hash,
            ));
        }

        // Descend to predecessor. We already proved `ledger_chunk_offset <
        // parent_total` above, so genesis is unreachable here in well-formed
        // data — but guard against logic errors anyway.
        if curr_height == 0 {
            return Err(PreValidationError::BlockBoundsLookupError(format!(
                "chunk offset {} not located in chain ending at parent {} (height {})",
                ledger_chunk_offset, parent_block_hash, parent_height
            )));
        }

        match tree.get_block(&prev_hash) {
            Some(prev_header) => {
                // We only reach here when `prev_total > 0`. Since `prev_total`
                // was sourced from `ledger_entry_in(prev_header, ledger)` in
                // the same loop iteration, the entry must exist with a real
                // tx_root. Re-look it up and trust it — no defensive defaults
                // that could silently surface H256::zero() as
                // `MerkleProofInvalid` (peer attribution) for a local-state
                // inconsistency.
                let (prev_total_check, prev_tx_root) = ledger_entry_in(prev_header, ledger).expect(
                    "predecessor must have ledger entry: prev_total > 0 was sourced from it",
                );
                debug_assert_eq!(
                    prev_total, prev_total_check,
                    "ledger_entry_in must be stable across re-lookups within a single loop iteration"
                );
                curr_total = prev_total_check;
                curr_tx_root = prev_tx_root;
                curr = prev_header;
            }
            None => {
                // Predecessor is below block_tree's window — delegate the
                // remainder of the search to block_index's binary search,
                // anchored at (curr_height - 1). The binary search is HEIGHT-
                // keyed and resolves through the canonical chain, so it is
                // only safe to trust when `prev_hash` is the canonical block
                // at that height. Otherwise the walk has descended onto an
                // abandoned side-fork ancestor and the canonical bounds would
                // be for the WRONG block (the C1 vulnerability prior to this
                // fix). Gate via `MigratedBlockHashes[prev_height]`.
                let prev_height = curr_height - 1;
                assert_canonical_via_migrated_hashes(db, prev_hash, prev_height)?;
                drop(tree);
                let index = block_index_guard.read();
                let bounds = index
                    .get_block_bounds_at_height(
                        ledger,
                        LedgerChunkOffset::from(ledger_chunk_offset),
                        prev_height,
                    )
                    .map_err(|e| PreValidationError::BlockBoundsLookupError(e.to_string()))?;
                let owning_hash = bounds.block_hash;
                return Ok((bounds, owning_hash));
            }
        }
    }
}

fn reject_poa_chunk_longer_than(
    chunk: &[u8],
    chunk_size: u64,
    limit: usize,
) -> Result<(), PreValidationError> {
    if chunk.len() > limit {
        return Err(PreValidationError::PoAChunkTooLong {
            chunk_size,
            limit,
            got: chunk.len(),
        });
    }
    Ok(())
}

fn poa_chunk_within_configured_len(
    chunk: &[u8],
    chunk_size: u64,
) -> Result<(), PreValidationError> {
    let Ok(limit) = usize::try_from(chunk_size) else {
        return Err(PreValidationError::PoAChunkTooLong {
            chunk_size,
            limit: 0,
            got: chunk.len(),
        });
    };
    reject_poa_chunk_longer_than(chunk, chunk_size, limit)
}

/// Returns Ok if the provided `PoA` is valid, Err otherwise
#[tracing::instrument(level = "trace", skip_all, fields(
    block.miner_address = ?miner_address,
    poa.chunk_offset = ?poa.partition_chunk_offset,
    poa.partition_hash = ?poa.partition_hash,
    packing = tracing::field::Empty,
    config.chunk_size = ?config.chunk_size
), err)]
pub fn poa_is_valid(
    poa: &PoaData,
    block_index_guard: &BlockIndexReadGuard,
    block_tree_guard: &BlockTreeReadGuard,
    db: &DatabaseProvider,
    parent_block_hash: BlockHash,
    parent_height: u64,
    epoch_snapshot: &EpochSnapshot,
    config: &ConsensusConfig,
    miner_address: &IrysAddress,
    block_height: u64,
) -> Result<(), PreValidationError> {
    let geometry = epoch_snapshot.geometry();
    if u64::from(poa.partition_chunk_offset) >= geometry.partition_chunks {
        return Err(PreValidationError::PoAChunkOffsetOutOfBlockBounds);
    }
    debug!("PoA validating");
    let poa_chunk_bytes: &[u8] = match &poa.chunk {
        Some(chunk) => chunk.as_ref(),
        None => return Err(PreValidationError::PoAChunkMissing),
    };
    poa_chunk_within_configured_len(poa_chunk_bytes, config.chunk_size)?;
    // Both ownership checks apply from the Echo hardfork on.
    if config.hardforks.is_echo_active_at_height(block_height) {
        poa_partition_is_owned_by_miner(poa.partition_hash, *miner_address, epoch_snapshot)?;
        poa_ledger_matches_assignment(poa, epoch_snapshot)?;
    }
    let mut poa_chunk: Vec<u8> = poa_chunk_bytes.to_vec();
    // data chunk
    if let (Some(data_path), Some(tx_path), Some(ledger_id)) =
        (poa.data_path.clone(), poa.tx_path.clone(), poa.ledger_id)
    {
        // The solution hash covers every packed byte, so a short data chunk is
        // invalid for every target. Reject it before the owning-header lookup,
        // or a missing local header would turn a peer fault into a node fault.
        let chunk_len = config.chunk_size as usize;
        if poa_chunk.len() < chunk_len {
            return Err(PreValidationError::PoAChunkTooShort {
                expected: chunk_len,
                got: poa_chunk.len(),
            });
        }

        // partition data -> ledger data
        let partition_assignment = epoch_snapshot
            .get_data_partition_assignment(poa.partition_hash)
            .ok_or(PreValidationError::PartitionAssignmentMissing {
                partition_hash: poa.partition_hash,
            })?;

        let slot_index = partition_assignment.slot_index.ok_or(
            PreValidationError::PartitionAssignmentSlotIndexMissing {
                partition_hash: poa.partition_hash,
            },
        )?;
        let slot_index_u64 = u64::try_from(slot_index).map_err(|_| {
            PreValidationError::PartitionAssignmentSlotIndexTooLarge {
                partition_hash: poa.partition_hash,
                slot_index,
            }
        })?;
        let ledger_chunk_offset =
            slot_index_u64 * geometry.partition_chunks + u64::from(poa.partition_chunk_offset);

        // ledger data -> block
        let ledger = DataLedger::try_from(ledger_id)
            .map_err(|_| PreValidationError::LedgerIdInvalid { ledger_id })?;

        // Disambiguate at source so the BlockBoundsLookupError variant below
        // only carries genuine local failures (empty index, DB I/O):
        //  - offset past chain-max for this ledger at parent's height
        //                                                  → consensus-invalid
        //  - ledger absent from the parent's indexed item → consensus-invalid
        //    (the chain has no committed data for it yet, or the peer is on
        //    a different fork)
        //
        // Anchored on the parent (`parent_height` / `parent_block_hash`)
        // rather than the local tip so that two honest peers on the same
        // fork produce identical pre-validation outcomes regardless of how
        // far their local indices have advanced past `parent_height`. The
        // bounds lookup is likewise anchored on the parent so the search
        // never consults blocks beyond the parent — if we instead fell
        // through to a latest-tip lookup, the local-tip dependency would
        // re-enter through the back door.
        //
        // When the parent is too recent to be in the block_index yet (the
        // un-migrated window between canonical tip and
        // tip - block_migration_depth), we fall back to walking the parent
        // chain in `block_tree`. The config invariant
        // `block_tree_depth > block_migration_depth` guarantees that the
        // un-migrated window always lives in `block_tree`; older history
        // is always in `block_index`.
        let (bb, owning_block_hash) = get_data_poa_bounds_with_block_tree_fallback(
            block_index_guard,
            block_tree_guard,
            db,
            parent_block_hash,
            parent_height,
            ledger,
            ledger_chunk_offset,
        )?;
        if !(bb.start_chunk_offset..bb.end_chunk_offset).contains(&ledger_chunk_offset) {
            return Err(PreValidationError::PoAChunkOffsetOutOfBlockBounds);
        };

        let block_chunk_offset = (ledger_chunk_offset - bb.start_chunk_offset) as u128;

        // The byte target depends on the owning tx, so the full path check
        // follows that lookup. A buffer that cannot be a proof is invalid for
        // every target. Reject it first, or a missing header turns an empty
        // path into a node fault.
        ensure_proof_layout(&tx_path.0)
            .map_err(|e| PreValidationError::MerkleProofInvalid(e.to_string()))?;
        ensure_proof_layout(&data_path.0)
            .map_err(|e| PreValidationError::MerkleProofInvalid(e.to_string()))?;

        // The block index places each tx on whole chunks, while the tx_root tree
        // sizes each tx by raw `data_size`. Select the tx by the chunk prefix,
        // then check its tx_path at `raw_start + chunk_byte_within_tx`.
        let hit = select_poa_tx_by_chunk_layout(
            block_tree_guard,
            db,
            owning_block_hash,
            ledger,
            block_chunk_offset,
            config.chunk_size,
        )?;
        let raw_end = hit.raw_start + u128::from(hit.tx.data_size);
        let target = hit.raw_start + hit.tx_chunk_offset;
        let tx_path_result = validate_path(bb.tx_root.0, &tx_path, target)
            .map_err(|e| PreValidationError::MerkleProofInvalid(e.to_string()))?;
        if tx_path_result.min_byte_range != hit.raw_start
            || tx_path_result.max_byte_range != raw_end
        {
            return Err(PreValidationError::PoAChunkOffsetOutOfTxBounds);
        }
        let owning_tx = hit.tx;
        let tx_chunk_offset = hit.tx_chunk_offset;

        // Bind the tx_path leaf to the signed tx_root tree: it must equal the folded
        // `(data_root, prefix_hash)` value of the owning tx. This is what authenticates
        // `prefix_hash` through PoA — a tampered `prefix_hash` (or `data_root`) no longer
        // reproduces the leaf that the (block-signature-sealed) `tx_root` commits to.
        let expected_leaf = DataTransactionLedger::tx_root_leaf_value(&owning_tx);
        if H256(tx_path_result.leaf_hash) != expected_leaf {
            return Err(PreValidationError::PoaTxRootLeafMismatch {
                expected: expected_leaf,
                got: H256(tx_path_result.leaf_hash),
            });
        }

        // data_path validation — against the owning tx's real `data_root` (the root of its
        // data-chunk tree), recovered above.
        let data_path_result = validate_path(owning_tx.data_root.0, &data_path, tx_chunk_offset)
            .map_err(|e| PreValidationError::MerkleProofInvalid(e.to_string()))?;

        // The tx author builds the data tree, and PoA is the only check of its
        // shape for a tx without ingress proofs. Require the leaf to cover
        // exactly this chunk, as chunk ingress does. A wider, shifted, or empty
        // leaf would let the PoA leave chunk bytes unchecked.
        fn out_of_chunk<E>(_: E) -> PreValidationError {
            PreValidationError::PoAChunkOffsetOutOfDataChunksBounds
        }
        let chunk_index =
            u32::try_from(tx_chunk_offset / u128::from(config.chunk_size)).map_err(out_of_chunk)?;
        let (chunk_start, chunk_end) = expected_chunk_byte_range(
            TxChunkOffset(chunk_index),
            owning_tx.data_size,
            config.chunk_size,
        )
        .map_err(out_of_chunk)?;
        validate_path_byte_range(&data_path_result, (chunk_start, chunk_end))
            .map_err(out_of_chunk)?;

        let mut entropy_chunk = Vec::<u8>::with_capacity(config.chunk_size as usize);
        let packing = partition_assignment.packing;
        tracing::Span::current().record("packing", tracing::field::debug(&packing));
        compute_entropy(
            packing,
            *miner_address,
            poa.partition_chunk_offset as u64,
            poa.partition_hash,
            config.chunk_size as usize,
            &mut entropy_chunk,
            config.chain_id,
        );

        // The solution hash covers every packed byte, so every byte must be
        // fixed: the chunk is exactly `chunk_size`, and the unpacked bytes after
        // a short last chunk's data are the zeros honest packing leaves.
        reject_poa_chunk_longer_than(&poa_chunk, config.chunk_size, entropy_chunk.len())?;
        xor_vec_u8_arrays_in_place(&mut poa_chunk, &entropy_chunk);

        let span = usize::try_from(chunk_end - chunk_start).map_err(out_of_chunk)?;
        let (chunk_data, padding) = poa_chunk.split_at(span);
        if padding.iter().any(|byte| *byte != 0) {
            return Err(PreValidationError::PoAChunkPaddingNotZero { span });
        }

        let poa_chunk_hash = irys_types::hash_sha256(chunk_data);

        if poa_chunk_hash != data_path_result.leaf_hash {
            return Err(PreValidationError::PoAChunkHashMismatch {
                expected: data_path_result.leaf_hash.into(),
                got: poa_chunk_hash.into(),
                ledger_id: Some(ledger_id),
                ledger_chunk_offset: Some(ledger_chunk_offset),
            });
        }
    } else {
        let mut entropy_chunk = Vec::<u8>::with_capacity(config.chunk_size as usize);
        // Historical pre-Echo blocks stay valid with the legacy packing.
        // After Echo a capacity PoA must name an assigned partition.
        let packing = match epoch_snapshot
            .partition_assignments
            .get_assignment(poa.partition_hash)
        {
            Some(assignment) => assignment.packing,
            None if !config.hardforks.is_echo_active_at_height(block_height) => {
                PartitionPacking::legacy(config)
            }
            None => {
                return Err(PreValidationError::PartitionAssignmentMissing {
                    partition_hash: poa.partition_hash,
                });
            }
        };
        tracing::Span::current().record("packing", tracing::field::debug(&packing));
        compute_entropy(
            packing,
            *miner_address,
            poa.partition_chunk_offset as u64,
            poa.partition_hash,
            config.chunk_size as usize,
            &mut entropy_chunk,
            config.chain_id,
        );
        if entropy_chunk != poa_chunk {
            if poa_chunk.len() <= 32 {
                debug!("Chunk PoA:{:?}", poa_chunk);
                debug!("Entropy  :{:?}", entropy_chunk);
            }
            return Err(PreValidationError::PoACapacityChunkMismatch {
                entropy_first: entropy_chunk.first().copied(),
                poa_first: poa_chunk.first().copied(),
            });
        }
    }
    Ok(())
}

/// Validates that the shadow transactions in the EVM block match the expected shadow transactions
/// generated from the Irys block data. This is a pure validation function with no side effects.
///
/// The caller is responsible for fetching `execution_data` (via
/// `ExecutionPayloadCache::wait_for_payload`) so that a local cache
/// disruption can be surfaced as the typed soft variant
/// (`ValidationError::ExecutionPayloadCacheEvicted`) instead of being
/// stringified into `ShadowTransactionInvalid`.
///
/// Returns a typed [`ValidationError`] on failure so the caller can
/// dispatch local/runtime failures to `InternalFailure` and genuine
/// consensus mismatches (`ShadowTransactionInvalid`) to `Invalid`.
/// Payload-structure rejections and the actual-vs-expected match are
/// consensus; downstream lookups inside
/// [`generate_expected_shadow_transactions`] surface their own typed
/// errors (eviction races, local DB/mempool failures) for accurate
/// classification.
#[tracing::instrument(level = "trace", skip_all, fields(block.hash = ?block.block_hash))]
pub async fn shadow_transactions_are_valid(
    config: &Config,
    block_tree_guard: &BlockTreeReadGuard,
    mempool_guard: &MempoolReadGuard,
    block: &IrysBlockHeader,
    db: &DatabaseProvider,
    execution_data: &ExecutionData,
    parent_epoch_snapshot: Arc<EpochSnapshot>,
    parent_commitment_snapshot: Arc<CommitmentSnapshot>,
    block_index: BlockIndex,
    transactions: &BlockTransactions,
    reward_curve: &HalvingCurve,
) -> Result<(), ValidationError> {
    // Helper: payload-structure rejections are always consensus.
    fn reject(msg: impl Into<String>) -> ValidationError {
        ValidationError::ShadowTransactionInvalid(msg.into())
    }

    let ExecutionData { payload, sidecar } = execution_data.clone();

    let ExecutionPayload::V3(payload_v3) = payload else {
        return Err(reject("irys-reth expects that all payloads are of v3 type"));
    };
    if !payload_v3.withdrawals().is_empty() {
        return Err(reject("withdrawals must always be empty"));
    }

    // Reject any blob gas usage in the payload
    if payload_v3.blob_gas_used != 0 {
        tracing::debug!(
            block.hash = %block.block_hash,
            block.evm_block_hash = %block.evm_block_hash,
            payload.blob_gas_used = payload_v3.blob_gas_used,
            "Rejecting block: blob_gas_used must be zero",
        );
        return Err(reject("block has non-zero blob_gas_used which is disabled"));
    }
    if payload_v3.excess_blob_gas != 0 {
        tracing::debug!(
            block.block_hash = %block.block_hash,
            block.evm_block_hash = %block.evm_block_hash,
            payload.excess_blob_gas = payload_v3.excess_blob_gas,
            "Rejecting block: excess_blob_gas must be zero",
        );
        return Err(reject(
            "block has non-zero excess_blob_gas which is disabled",
        ));
    }

    // Reject any block that carries blob sidecars (EIP-4844).
    // We keep Cancun active but disable blobs/sidecars entirely.
    if let Some(versioned_hashes) = sidecar.versioned_hashes()
        && !versioned_hashes.is_empty()
    {
        tracing::debug!(
            block.block_hash = %block.block_hash,
            block.evm_block_hash = %block.evm_block_hash,
            block.versioned_hashes_len = versioned_hashes.len(),
            "Rejecting block: EIP-4844 blobs/sidecars are not supported",
        );
        return Err(reject(
            "block contains EIP-4844 blobs/sidecars which are disabled",
        ));
    }
    // ensure the execution payload timestamp matches the block timestamp
    // truncated to full seconds
    let payload_timestamp: u128 = payload_v3.timestamp().into();
    let block_timestamp_sec: u128 = block.timestamp_secs().as_secs().into();
    if payload_timestamp != block_timestamp_sec {
        return Err(reject(format!(
            "EVM payload timestamp {payload_timestamp} does not match block timestamp {block_timestamp_sec}"
        )));
    }

    // The EVM block must build on the parent block's EVM block. Reth checks the
    // EVM block number and state only against the EVM parent that the payload
    // names, which can be any EVM block that Reth has, also one from another fork.
    let parent = crate::block_tree_service::get_block_header(
        block_tree_guard,
        db,
        block.previous_block_hash,
        false,
    )
    .map_err(|e| ValidationError::ShadowTxNodeFault(e.to_string()))?
    .ok_or(ValidationError::ParentBlockMissing {
        block_hash: block.previous_block_hash,
    })?;
    let payload_parent_hash = payload_v3.payload_inner.payload_inner.parent_hash;
    if payload_parent_hash != parent.evm_block_hash {
        return Err(reject(format!(
            "EVM payload parent {payload_parent_hash} is not the parent block's EVM block {}",
            parent.evm_block_hash
        )));
    }

    // The EVM block number follows the block height. Reth checks only that it is
    // the EVM parent's number plus one.
    let payload_block_number = payload_v3.payload_inner.payload_inner.block_number;
    if payload_block_number != block.height {
        return Err(reject(format!(
            "EVM payload number {payload_block_number} is not the block height {}",
            block.height
        )));
    }

    // The payload must be the EVM block that the header names. Reth checks that
    // the payload's block hash matches its contents.
    let payload_block_hash = payload_v3.payload_inner.payload_inner.block_hash;
    if payload_block_hash != block.evm_block_hash {
        return Err(reject(format!(
            "EVM payload hash {payload_block_hash} is not the block's EVM block hash {}",
            block.evm_block_hash
        )));
    }

    // The producer sets the parent beacon block root to the parent block hash.
    // Every mainnet block since genesis does, so this needs no activation height.
    let expected_root: EvmBlockHash = block.previous_block_hash.into();
    let payload_root = sidecar.parent_beacon_block_root();
    if payload_root != Some(expected_root) {
        return Err(reject(format!(
            "EVM payload parent beacon block root {payload_root:?} is not the parent block hash {expected_root}"
        )));
    }

    // The sidecar carries the header fields that are not in the payload (parent beacon block
    // root, requests hash).
    let evm_block: Block = ExecutionPayload::V3(payload_v3)
        .try_into_block_with_sidecar(&sidecar)
        .map_err(|e| reject(format!("payload conversion failed: {e}")))?;

    // Paid payout (EVM coinbase / beneficiary) must match the declared header
    // reward_address. Prevalidation already requires header == registered
    // stake payout, so this completes the three-way bind:
    // registered == header.reward_address == evm.beneficiary.
    let coinbase = IrysAddress::from(evm_block.header.beneficiary);
    if coinbase != block.reward_address {
        return Err(reject(format!(
            "EVM coinbase {coinbase} does not match block reward_address {}",
            block.reward_address
        )));
    }

    // Irys has no EIP-7685 requests: every block's requests hash is the hash of an empty request
    // list.
    if evm_block.header.requests_hash != Some(EMPTY_REQUESTS_HASH) {
        tracing::debug!(
            block.block_hash = %block.block_hash,
            block.evm_block_hash = %block.evm_block_hash,
            evm_block.requests_hash = ?evm_block.header.requests_hash,
            "Rejecting block: EIP-7685 requests hash is not the empty requests hash",
        );
        return Err(reject(format!(
            "EVM block EIP-7685 requests hash {:?} is not the empty requests hash",
            evm_block.header.requests_hash
        )));
    }

    // 2. Enforce that no EIP-4844 (blob) transactions are present in the block
    for tx in evm_block.body.transactions.iter() {
        if tx.is_eip4844() {
            tracing::debug!(
                block.block_hash = %block.block_hash,
                block.evm_block_hash = %block.evm_block_hash,
                "Rejecting block: contains EIP-4844 transaction which is disabled",
            );
            return Err(reject(
                "block contains EIP-4844 transaction which is disabled",
            ));
        }
    }

    // 3. Extract shadow transactions from the beginning of the block lazily.
    // Per-item errors here (signer recovery, miner mismatch, malformed
    // shadow tx) are payload-level → consensus. Also capture the EIP-1559
    // envelope tip (`max_priority_fee_per_gas`) — EL skims that raw wei value
    // from the packet fee-payer to the miner, so consensus must pin it.
    let txs_slice = &evm_block.body.transactions;
    let block_miner_address: Address = block.miner_address.into();
    let actual_shadow_txs = extract_leading_shadow_txs(txs_slice).map(|res| {
        let (stx, tx_ref) = res?;
        let tx_signer = tx_ref.recover_signer()?;
        ensure!(
            block_miner_address == tx_signer,
            "Shadow tx signer is not the miner"
        );
        // Shadow txs are composed as EIP-1559; non-dynamic-fee envelopes have
        // no priority tip → treat as 0 (must match expected fee 0).
        let priority_fee = tx_ref.max_priority_fee_per_gas().unwrap_or(0);
        Ok((stx, priority_fee))
    });

    // 4. Generate expected shadow transactions (packet + consensus tip fee).
    // Typed `ValidationError`; local/runtime failures (eviction races, DB I/O)
    // surface as `is_internal_failure` variants; peer-attributable structural
    // failures surface as `ShadowTransactionInvalid`.
    let expected_txs = generate_expected_shadow_transactions(
        config,
        block_tree_guard,
        mempool_guard,
        block,
        db,
        parent_epoch_snapshot,
        parent_commitment_snapshot,
        block_index,
        transactions,
        reward_curve,
    )
    .await?;

    // 5. Validate packets AND priority fees match — any error is consensus.
    validate_shadow_transactions_match(actual_shadow_txs, expected_txs.into_iter(), block)
        .map_err(|e| reject(e.to_string()))?;

    Ok(())
}

/// Lazily extract all leading shadow transactions from a block's transactions using a streaming iterator.
///
/// - Yields shadow transactions at the front of the list.
/// - If any shadow transaction appears after the first non-shadow, yields a single error and ends.
fn extract_leading_shadow_txs(
    txs: &[reth_ethereum_primitives::TransactionSigned],
) -> impl Iterator<
    Item = eyre::Result<(
        ShadowTransaction,
        &reth_ethereum_primitives::TransactionSigned,
    )>,
> + '_ {
    let mut it = txs.iter();
    let mut seen_non_shadow = false;
    let mut reported_error = false;
    std::iter::from_fn(move || {
        if reported_error {
            return None;
        }
        for tx in it.by_ref() {
            match detect_and_decode(tx) {
                Ok(Some(stx)) => {
                    if seen_non_shadow {
                        reported_error = true;
                        return Some(Err(ShadowTxError::ShadowTxAfterNonShadow.into()));
                    }
                    return Some(Ok((stx, tx)));
                }
                Ok(None) => {
                    seen_non_shadow = true;
                    continue;
                }
                Err(e) => {
                    reported_error = true;
                    return Some(Err(e.into()));
                }
            }
        }
        None
    })
}

/// Typed error from [`submit_payload_to_reth`]. Distinguishes local EL
/// transport failures (node fault) from genuine consensus rejections of
/// the payload, so the caller can dispatch the correct
/// `ValidationResult` variant instead of bucketing every failure as
/// `Invalid`.
#[derive(Debug, thiserror::Error)]
pub enum SubmitPayloadError {
    /// Local engine-RPC transport failure (HTTP client unreachable, request
    /// failed mid-flight, etc.). The local EL is broken, not the peer's
    /// block — classify as node fault.
    #[error("local reth engine transport failure: {0}")]
    LocalTransport(String),
    /// Payload structure rejected before submission (non-V3 payload,
    /// missing versioned hashes). Consensus rejection.
    #[error("payload structure invalid: {0}")]
    PayloadStructure(String),
    /// Reth's engine returned `PayloadStatusEnum::Invalid` for the payload.
    /// Consensus rejection — the block is genuinely bad.
    #[error("reth rejected payload: {0}")]
    PayloadRejected(String),
}

/// Maps an engine-client error to a validation outcome. A request that exceeds
/// the client's size limit fails locally before any byte is sent; its size is
/// fixed by the block's payload, so the block is rejected. Every other client
/// error (connection, IO, timeout, server-side failure) is a local fault.
fn classify_engine_client_error(error: &jsonrpsee_core::client::Error) -> SubmitPayloadError {
    use jsonrpsee_http_client::transport::Error as HttpTransportError;
    if let jsonrpsee_core::client::Error::Transport(source) = error
        && matches!(
            source.downcast_ref::<HttpTransportError>(),
            Some(HttpTransportError::RequestTooLarge)
        )
    {
        return SubmitPayloadError::PayloadRejected(
            "engine request exceeded the engine client's size limit".to_string(),
        );
    }
    SubmitPayloadError::LocalTransport(error.to_string())
}

/// Submits the EVM payload to reth for execution layer validation.
/// This should only be called after all consensus layer validations have passed.
#[tracing::instrument(level = "trace", skip_all, err, fields(
    block.hash = %block.block_hash,
    block.height = %block.height,
    block.evm_block_hash = %block.evm_block_hash
))]
pub async fn submit_payload_to_reth(
    block: &IrysBlockHeader,
    reth_adapter: &IrysRethNodeAdapter,
    execution_data: ExecutionData,
) -> Result<(), SubmitPayloadError> {
    let ExecutionData { payload, sidecar } = execution_data;

    let ExecutionPayload::V3(payload_v3) = payload else {
        return Err(SubmitPayloadError::PayloadStructure(
            "irys-reth expects that all payloads are of v3 type".to_string(),
        ));
    };

    let versioned_hashes = sidecar
        .versioned_hashes()
        .ok_or_else(|| {
            SubmitPayloadError::PayloadStructure("version hashes must be present".to_string())
        })?
        .clone();

    // Submit to reth execution layer
    let engine_api_client = reth_adapter.engine_http_client();
    // Observability for stuck `Syncing`: log a `warn` at the first minute and
    // again every five minutes thereafter. `Syncing` from `new_payload_v4`
    // means reth's EL is missing predecessors — distinct from "reth currently
    // validating", which blocks the single call instead of cycling through
    // `Syncing`. No timeout is applied here because we can't cleanly bound
    // "expected catch-up under load" without false positives; if this fires
    // in practice we'll revisit (option B/C in REVIEW.md).
    const SYNCING_WARN_FIRST_AT: u32 = 60;
    const SYNCING_WARN_REPEAT_EVERY: u32 = 300;
    let mut syncing_iters: u32 = 0;
    loop {
        let payload_status = engine_api_client
            .new_payload_v4(
                payload_v3.clone(),
                versioned_hashes.clone(),
                block.previous_block_hash.into(),
                RequestsOrHash::Requests(Requests::new(vec![])),
            )
            .await
            .map_err(|e| classify_engine_client_error(&e))?;
        match payload_status.status {
            alloy_rpc_types_engine::PayloadStatusEnum::Invalid { validation_error } => {
                return Err(SubmitPayloadError::PayloadRejected(validation_error));
            }
            alloy_rpc_types_engine::PayloadStatusEnum::Syncing => {
                syncing_iters = syncing_iters.saturating_add(1);
                if syncing_iters == SYNCING_WARN_FIRST_AT
                    || (syncing_iters > SYNCING_WARN_FIRST_AT
                        && (syncing_iters - SYNCING_WARN_FIRST_AT)
                            .is_multiple_of(SYNCING_WARN_REPEAT_EVERY))
                {
                    tracing::warn!(
                        block.hash = %block.block_hash,
                        block.height = block.height,
                        syncing_iters,
                        "submit_payload_to_reth: reth has been Syncing for {}s — pinning this validation slot",
                        syncing_iters
                    );
                } else {
                    tracing::debug!(
                        "syncing extra blocks to validate payload {:?}",
                        payload_v3.payload_inner.payload_inner.block_num_hash()
                    );
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
            alloy_rpc_types_engine::PayloadStatusEnum::Valid => {
                tracing::info!("reth payload already known & is valid");
                break;
            }
            alloy_rpc_types_engine::PayloadStatusEnum::Accepted => {
                // Irys CL drives canonicality via `update_forkchoice_full`
                // separately. `Accepted` here means reth deemed the payload
                // structurally valid but on a side chain from reth's POV —
                // that is fine at this stage; fork-choice is updated later.
                tracing::info!("accepted a side-chain (fork) payload");
                break;
            }
        }
    }

    Ok(())
}

/// Classify a [`ShadowTxGenError`] into the appropriate
/// [`ValidationError`] variant.
///
/// `ShadowTxGenerator::new` and its iteration operate on already-loaded
/// local data (parent block, snapshots, mempool-resolved txs). The typed
/// `ShadowTxGenError` distinguishes failure classes so each lands on the
/// correct `ValidationResult`. The audited invariant (see
/// `ShadowTxGenError` doc) is:
///   - `SnapshotInvariant` / `SnapshotTreasuryUnderflow` → node fault.
///     Snapshot invariant: local state is internally inconsistent.
///     Snapshot treasury underflow: a snapshot-derived deduction amount
///     itself underflows the inherited treasury — two honest nodes
///     cannot reach this, so loud restart over silent canonical-fork.
///   - `TreasuryArithmetic` / `Structural` → consensus rejection.
///     Treasury arithmetic: a peer-supplied operand (fee, reward,
///     ingress-proof reward) over/underflows the running balance. Even
///     when prior snapshot-derived deductions ran first, those inputs
///     are deterministic from canonical, so every honest validator with
///     the same parent reaches the same running balance — the block is
///     peer-attributably bad. Misclassifying this as node fault would
///     let one crafted epoch block crash every validator simultaneously.
///   - `Soft` → soft internal (existing retry-plausible fallback).
///
/// SAFETY: this mapping is the single point where producer-side typed
/// failures are translated to validator-side `ValidationResult` semantics.
/// Misclassifying e.g. `TreasuryArithmetic` as a node fault would cause a
/// validator to panic+restart on every peer block with bad fees — a DoS
/// vector. Misclassifying `SnapshotInvariant` as consensus would
/// peer-attribute a local corruption.
pub(crate) fn classify_shadow_tx_gen_err(
    e: crate::shadow_tx_generator::ShadowTxGenError,
) -> ValidationError {
    use crate::shadow_tx_generator::ShadowTxGenError;
    match e {
        ShadowTxGenError::SnapshotInvariant(s) => ValidationError::ShadowTxNodeFault(s),
        ShadowTxGenError::SnapshotTreasuryUnderflow(s) => {
            ValidationError::ShadowTxNodeFault(format!("snapshot treasury underflow: {s}"))
        }
        ShadowTxGenError::TreasuryArithmetic(s) => {
            ValidationError::ShadowTransactionInvalid(format!("treasury arithmetic: {s}"))
        }
        ShadowTxGenError::Structural(s) => ValidationError::ShadowTransactionInvalid(s),
    }
}

/// Classify a [`CommitmentRefundError`] into the appropriate
/// [`ValidationError`] variant.
///
/// Commitment-refund derivation operates on the parent's commitment
/// snapshot — purely local state. Any failure here is a snapshot-invariant
/// violation: the local state is internally inconsistent and retry cannot
/// heal it. Routes to node fault (loud abort+restart) rather than
/// peer-attributing to consensus.
///
/// The `commitment refund invariant:` prefix is load-bearing for log
/// disambiguation between refund-derived faults and shadow-tx-generator
/// faults.
pub(crate) fn classify_commitment_refund_err(
    e: crate::commitment_refunds::CommitmentRefundError,
) -> ValidationError {
    use crate::commitment_refunds::CommitmentRefundError;
    match e {
        CommitmentRefundError::SnapshotInvariant(s) => {
            ValidationError::ShadowTxNodeFault(format!("commitment refund invariant: {s}"))
        }
    }
}

/// Generates expected shadow transactions.
///
/// Returns a typed [`ValidationError`] on failure:
/// - parent/snapshot lookup races surface as `ParentBlockMissing`
///   (internal, retry-plausible);
/// - peer-supplied structural failures (e.g. missing publish ledger)
///   surface as `ShadowTransactionInvalid` (consensus rejection);
/// - hard local I/O failures (DB reads, MDBX corruption) surface as
///   `ShadowTxNodeFault` (internal + node-fault → abort+restart);
/// - other local computation / mempool / snapshot-arithmetic failures
///   surface as `ShadowTxNodeFault` (hard fault, abort+restart).
///
/// The caller's existing `.into()` dispatch handles routing each variant
/// to the correct `ValidationResult`.
#[tracing::instrument(level = "trace", skip_all, err)]
async fn generate_expected_shadow_transactions(
    config: &Config,
    block_tree_guard: &BlockTreeReadGuard,
    mempool_guard: &MempoolReadGuard,
    block: &IrysBlockHeader,
    db: &DatabaseProvider,
    parent_epoch_snapshot: Arc<EpochSnapshot>,
    parent_commitment_snapshot: Arc<CommitmentSnapshot>,
    block_index: BlockIndex,
    transactions: &BlockTransactions,
    reward_curve: &HalvingCurve,
) -> Result<Vec<ShadowMetadata>, ValidationError> {
    // Helpers: classify common failure shapes.
    let parent_hash = block.previous_block_hash;
    let parent_missing = || ValidationError::ParentBlockMissing {
        block_hash: parent_hash,
    };
    // Hard local I/O failures (DB reads, MDBX corruption) where retry
    // cannot help — DB is broken on this node. Triggers node-fault
    // abort+restart rather than accumulating in cache.
    fn node_fault(err: impl std::fmt::Display) -> ValidationError {
        ValidationError::ShadowTxNodeFault(err.to_string())
    }
    fn consensus(err: impl std::fmt::Display) -> ValidationError {
        ValidationError::ShadowTransactionInvalid(err.to_string())
    }

    // Look up previous block to get EVM hash. The two failure shapes
    // are distinct: a DB I/O error from the in-memory-miss fallback
    // (`db.view_eyre`) is a hard node-local fault — retry cannot heal
    // a broken MDBX — so route through `node_fault` to trigger
    // abort+restart. A `None` result is the eviction race against the
    // in-memory window and surfaces as `ParentBlockMissing` (internal,
    // retry-plausible via depth-prune + re-gossip). Either way this
    // is not a consensus statement about the block.
    let prev_block = crate::block_tree_service::get_block_header(
        block_tree_guard,
        db,
        block.previous_block_hash,
        false,
    )
    .map_err(node_fault)?
    .ok_or_else(parent_missing)?;

    // Calculate is_epoch_block early since it's needed for multiple checks
    let is_epoch_block = block
        .height
        .is_multiple_of(config.consensus.epoch.num_blocks_in_epoch);

    // IMPORTANT: on epoch blocks we don't generate shadow txs for commitment txs
    let commitment_txs: &[CommitmentTransaction] = if is_epoch_block {
        &[]
    } else {
        transactions.get_ledger_system_txs(SystemLedger::Commitment)
    };

    // Use pre-fetched data ledger transactions
    let data_txs = transactions.get_ledger_txs(DataLedger::Submit).to_vec();
    let one_year_txs = transactions.get_ledger_txs(DataLedger::OneYear).to_vec();
    let thirty_day_txs = transactions.get_ledger_txs(DataLedger::ThirtyDay).to_vec();

    // Use pre-fetched publish ledger transactions with proofs from block header.
    // `extract_data_ledgers` validates peer-supplied structure → consensus.
    let cascade_for_epoch = config
        .consensus
        .hardforks
        .cascade_for_epoch(&parent_epoch_snapshot);
    let (publish_ledger, _submit_ledger) =
        extract_data_ledgers(block, cascade_for_epoch).map_err(consensus)?;
    let publish_ledger_with_txs = PublishLedgerWithTxs {
        txs: transactions.get_ledger_txs(DataLedger::Publish).to_vec(),
        proofs: publish_ledger.proofs.clone(),
    };

    // Get treasury balance from previous block
    let initial_treasury_balance = prev_block.treasury;

    // Calculate expired ledger fees for epoch blocks. Most inputs are locally
    // derived (parent epoch snapshot, validator-computed block height, local
    // block index, local mempool, local DB); the only candidate-header values
    // that flow in are the block's own timestamp (the Cascade gate) and each
    // ledger's `total_chunks` (the write-window bound). `total_chunks` is
    // prevalidated against parent + included txs, so here it merely SELECTs
    // which slots the fee calc settles — it cannot make the calc itself fail.
    // The function produces what the validator EXPECTS the peer's shadow txs
    // to look like; the peer-vs-expected comparison (where a divergence is
    // attributed to the peer) happens downstream in
    // `generate_expected_shadow_transactions`.
    //
    // Consequence: every failure path here is a node-side fault.
    //   - MDBX I/O failure (block-header / data-tx reads) → NodeFault.
    //   - Local snapshot / index inconsistency (e.g. expired partition
    //     hash with no matching assignment in `parent_epoch_snapshot`)
    //     → still NodeFault: two honest nodes cannot disagree on local
    //     snapshot state, and retry cannot heal it. Same rationale as
    //     `ShadowTxGenError::SnapshotInvariant`.
    //   - Internal arithmetic in `aggregate_balance_deltas` over local
    //     data → NodeFault (a bug in our own code, not the peer's block).
    //
    // There is no peer-attributable failure mode here, so the blanket
    // `node_fault` mapping is the correct classification.
    let expired_ledger_fees = if is_epoch_block {
        // `block.ledger_total_chunks(..)` is each ledger's cumulative total_chunks
        // at this block, read from the header after prevalidation confirmed it
        // equals parent + chunks_added. Lets the fee calc exclude slots written
        // this epoch — rescued by the last_height touch — so the settled set
        // matches what actually recycles.
        //
        // Gate for the write-window exclusion: THIS block's own Cascade status —
        // the same value `perform_epoch_tasks` reads to gate the
        // `touch_active_ledger_slots` that rescues these slots. Must match the
        // producer (which uses the produced block's timestamp), and must NOT be
        // the parent-snapshot helper (`cascade_for_epoch`), which lags
        // by an epoch at the activation boundary.
        let cascade_for_block = config
            .consensus
            .hardforks
            .cascade_for_block(block.timestamp_secs());
        // Each ledger's cumulative `total_chunks` is read from the prevalidated
        // header so producer and validator settle the identical expiring set.
        ledger_expiry::calculate_all_expired_ledger_fees(
            &parent_epoch_snapshot,
            &prev_block,
            block.height,
            config,
            &block_index,
            block_tree_guard,
            mempool_guard,
            db,
            cascade_for_block,
            cascade_for_epoch,
            |ledger| block.ledger_total_chunks(ledger),
        )
        .in_current_span()
        .await
        .map_err(node_fault)?
    } else {
        ledger_expiry::LedgerExpiryBalanceDelta::default()
    };

    // Compute commitment refund events for epoch blocks from parent's commitment snapshot.
    // Failures here are snapshot-invariant violations — local state is
    // internally inconsistent and retry can't heal it → node fault.
    let commitment_refund_events: Vec<crate::block_producer::UnpledgeRefundEvent> =
        if is_epoch_block {
            crate::commitment_refunds::derive_unpledge_refunds_from_snapshot(
                &parent_commitment_snapshot,
                &config.consensus,
            )
            .map_err(classify_commitment_refund_err)?
        } else {
            Vec::new()
        };
    let unstake_refund_events: Vec<crate::block_producer::UnstakeRefundEvent> = if is_epoch_block {
        crate::commitment_refunds::derive_unstake_refunds_from_snapshot(
            &parent_commitment_snapshot,
            &config.consensus,
        )
        .map_err(classify_commitment_refund_err)?
    } else {
        Vec::new()
    };

    // NC-0042: peer-attributable consensus rule — no Publish-ledger tx may have
    // its Submit-ledger storage already expired as of this block.
    //   == block.height  →  same-block epoch collision
    //   <  block.height  →  cross-block silent double-pay
    //
    // Producer-side: `tx_selector::get_publish_txs_and_proofs` already filters
    // out expired candidates (using this same set) so an honest producer never
    // emits such a block. This check is the peer-attributable rejection when a
    // malicious or buggy peer's block does.
    //
    // Defence-in-depth: `ShadowTxGenerator::new` (shadow_tx_generator.rs:258)
    // still guards the same-block case for any non-validation construction path
    // (tests, future callers). The rule here is canonical; the constructor guard
    // is defence-in-depth only.
    //
    // `submit_tx_expired` keys off `get_all_expired_term_slot_indexes` — the
    // *inclusive* all-expired Submit slot set. That is a strict SUPERSET of the set
    // the refund pipeline settles (`get_expiring_partition_info`, which additionally
    // drops slots `written_this_epoch`). The containment is the load-bearing
    // property: a refunded tx is always in this blocked set, so "refunded" ⇒ "not
    // promotable" and the double-pay this fix forbids (refund + permanent storage)
    // cannot occur. The converse is intentionally NOT exact — a slot rescued from
    // refund by the write-window exclusion (it received Submit data this epoch) is
    // still treated as expired here, because the promotion path reads the *parent*
    // epoch snapshot (pre-`touch_active_ledger_slots`) and cannot see the current
    // epoch's write. That is conservative (never a double-pay) and self-healing:
    // once the epoch `touch` bumps the slot's `last_height` it leaves the blocked
    // set for the rest of the epoch. The delay this imposes is bounded but not
    // always a single block: this set is recomputed every block from the *parent's*
    // advancing Submit total, so a slot whose fully-written boundary is crossed by
    // mid-epoch appends re-enters the blocked set as soon as the parent total passes
    // it, while its `last_height` is not refreshed until the next epoch `touch`. A tx
    // appended into a slot that completes mid-epoch can therefore be held
    // non-promotable until that next epoch block — up to ~one epoch, not one block.
    // The delay is still deterministic (a pure function of the parent header/snapshot,
    // so every node agrees), cannot refund within the window (settlement is
    // epoch-gated), and self-heals at the next epoch. Replaces the earlier cycle-math
    // approximation — see NC-0042 §4b.
    //
    // This is a strict superset of the old same-block guard: a tx whose Submit
    // slot expires *at* this block (same-block epoch collision) and a tx whose
    // slot expired at an *earlier* epoch (cross-block double-pay)
    // are both in the set. A tx whose Submit inclusion is in this very block
    // (same-block Submit→Publish) is not — its slot can't have expired yet.
    //
    // CLEAN-CUTOVER DECISION (NC-0042 P1, deliberate — confirmed off-chain): this
    // rejection — and the refund/fee-algorithm changes it interlocks with (the
    // per-slot miner attribution, sole-block dual-trim, and dropped +1 chunk-advance
    // in `ledger_expiry`) — are NOT Cascade-gated. Only the *slot-set selection*
    // (the write-window exclusion in `get_expiring_partition_info`) is. So a node
    // replaying history from genesis applies these rules to PRE-Cascade blocks too
    // (`expired_submit_range` still returns allocation-anchored expired slots when
    // Cascade is inactive for the block). We accept this because no persistent (mainnet /
    // non-resettable-testnet) pre-softfork data-tx history exists that could trip it
    // — the only blocks it would newly reject are exactly the buggy
    // already-expired-promotion blocks this fix exists to forbid, which must not
    // exist on any chain we replay. If that assumption is ever falsified, gate this
    // block and the refund-algorithm changes behind
    // `cascade_for_block(block.timestamp_secs())` so pre-activation replay
    // reproduces old behavior bit-for-bit. Pinned by the mixed-mode test
    // `slow_heavy_cascade_midchain_submit_expiry_refunds_across_activation`.
    {
        // The expired-Submit range is the same for every publish tx in this block,
        // so resolve it once and reuse it per-candidate. Locally derived (parent
        // epoch snapshot, our block_index/mempool/DB); a failure here is a hard
        // node-local fault, not a peer statement. `None` → nothing expired.
        let cascade_for_block = config
            .consensus
            .hardforks
            .cascade_for_block(block.timestamp_secs());
        let expired_range = ledger_expiry::expired_submit_range(
            block.height,
            &parent_epoch_snapshot,
            &prev_block,
            cascade_for_block,
        )
        .map_err(|e| node_fault(format!("NC-0042 expiry check: {e}")))?;
        if let Some(range) = &expired_range {
            for tx in &publish_ledger_with_txs.txs {
                // Per-candidate form of the inclusive all-expired Submit set (a
                // superset of the refund set; see the §4b/§4c note above).
                let expired = ledger_expiry::submit_tx_expired(
                    tx.id,
                    range,
                    config,
                    &block_index,
                    block_tree_guard,
                    mempool_guard,
                    db,
                )
                .await
                .map_err(|e| node_fault(format!("NC-0042 expiry check: {e}")))?;
                if expired {
                    return Err(consensus(format!(
                        "Transaction {} is in the publish ledger but its Submit-ledger \
                         storage has already expired as of block {} (it is/was perm_fee \
                         refunded; promoted txs must not be refunded). See NC-0042.",
                        tx.id, block.height,
                    )));
                }
            }
        }
    }

    // Recompute the treasury share here rather than derive it from
    // `block.reward_amount`, so this path does not depend on prevalidation
    // having checked that field. A curve failure is local arithmetic, the
    // same class as in prevalidation.
    let block_reward = full_block_reward(
        reward_curve,
        config.consensus.difficulty_adjustment.block_time,
        prev_block.height,
    )
    .and_then(|full_reward| {
        split_block_reward(
            full_reward,
            &config.consensus,
            block.timestamp_secs(),
            !block.poa.is_data_poa(),
        )
    })
    .map_err(|e| PreValidationError::RewardCurveError(e.to_string()))?;

    // Classification rationale: see `classify_shadow_tx_gen_err` doc.
    let mut shadow_tx_generator = ShadowTxGenerator::new(
        &block.height,
        &block.reward_address,
        &block.reward_amount,
        block_reward.treasury.amount,
        block.timestamp_secs(),
        &block.solution_hash,
        &config.consensus,
        commitment_txs,
        &data_txs,
        &one_year_txs,
        &thirty_day_txs,
        &publish_ledger_with_txs,
        initial_treasury_balance,
        &expired_ledger_fees,
        &commitment_refund_events,
        &unstake_refund_events,
        &parent_epoch_snapshot,
    )
    .map_err(classify_shadow_tx_gen_err)?;

    let mut shadow_txs_vec = Vec::new();
    for result in shadow_tx_generator.by_ref() {
        let metadata = result.map_err(classify_shadow_tx_gen_err)?;
        // Keep full metadata: `transaction_fee` is the consensus tip the
        // producer must place on the EIP-1559 envelope (see match step).
        shadow_txs_vec.push(metadata);
    }

    // Get final treasury balance after processing all transactions
    let expected_treasury = shadow_tx_generator.treasury_balance();

    // Treasury mismatch is a peer-attributable consensus rejection — the
    // peer's block claims a treasury value we can prove wrong.
    if block.treasury != expected_treasury {
        return Err(consensus(format!(
            "Treasury mismatch: expected {} but found {} at block height {}",
            expected_treasury, block.treasury, block.height
        )));
    }

    Ok(shadow_txs_vec)
}

/// Actual shadow tx as observed in the EVM payload: borsh packet plus the
/// EIP-1559 envelope tip EL will transfer from the fee-payer to the miner.
type ActualShadowTx = (ShadowTransaction, u128);

/// Validates that actual shadow transactions match the expected ones.
///
/// Compares:
/// 1. Borsh packet equality (existing) — amount, target, refs, solution hash
/// 2. **EIP-1559 `max_priority_fee_per_gas`** against
///    [`ShadowMetadata::transaction_fee`] — closes the priority-fee skim where a
///    producer keeps a valid packet but inflates the envelope tip to drain the
///    fee-payer. EL charges that tip as raw wei before packet execution; without
///    this check the tip was producer-controlled and not consensus-pinned.
///
/// # Hardfork follow-up (do not drop this check lightly)
///
/// This is an **interim soft-fork** pin of a dual-channel fee model: the tip
/// still lives on the EIP-1559 envelope, not in the borsh packet. Removing or
/// bypassing the tip equality re-opens funds theft. The structural fix is a
/// future hardfork that embeds the fee in the packet (e.g. shadow V2) so CL
/// packet equality alone is SSOT — see
/// `design/docs/shadow-tx-priority-fee-in-packet-hardfork.md`.
#[tracing::instrument(level = "trace", skip_all, err)]
fn validate_shadow_transactions_match(
    actual: impl Iterator<Item = eyre::Result<ActualShadowTx>>,
    expected: impl Iterator<Item = ShadowMetadata>,
    block_header: &IrysBlockHeader,
) -> eyre::Result<()> {
    // Verify solution hash matches the block
    let expected_hash: FixedBytes<32> = block_header.solution_hash.into();

    // Validate each expected shadow transaction
    for (idx, data) in actual.zip_longest(expected).enumerate() {
        let EitherOrBoth::Both(actual, expected) = data else {
            // If either of the shadow txs is not present, it means it was not generated as `expected`
            // or it was not included in the block. either way - an error
            tracing::warn!(?data, "shadow tx len mismatch");
            eyre::bail!("actual and expected shadow txs lens differ");
        };
        let (actual_packet, actual_priority_fee) = actual?;

        // Validate solution hash for all V1 transactions
        if let ShadowTransaction::V1 {
            packet: _,
            solution_hash,
        } = &actual_packet
            && *solution_hash != expected_hash
        {
            eyre::bail!(
                "Invalid solution hash reference in shadow transaction at idx {}. Expected {:?}, got {:?}",
                idx,
                H256::from(*expected_hash),
                H256::from(**solution_hash)
            );
        }

        ensure!(
            actual_packet == expected.shadow_tx,
            "Shadow transaction mismatch at idx {}. expected {:?}, got {:?}",
            idx,
            expected.shadow_tx,
            actual_packet
        );

        // Consensus tip: must equal the generator's `transaction_fee` (honest
        // producer path sets compose(..., metadata.transaction_fee)).
        // INTERIM: dual channel (envelope tip). Do not remove without the
        // hardfork in design/docs/shadow-tx-priority-fee-in-packet-hardfork.md.
        ensure!(
            actual_priority_fee == expected.transaction_fee,
            "Shadow transaction priority fee mismatch at idx {}. expected {}, got {}",
            idx,
            expected.transaction_fee,
            actual_priority_fee
        );
    }

    Ok(())
}

#[cfg(test)]
mod shadow_tx_priority_fee_match_tests {
    use super::*;
    use irys_reth::shadow_tx::{BalanceDecrement, TransactionPacket};
    use reth::revm::primitives::U256 as AlloyU256;

    fn solution_hash() -> H256 {
        H256::repeat_byte(0xAB)
    }

    fn stake_packet(amount: u64) -> ShadowTransaction {
        ShadowTransaction::new_v1(
            TransactionPacket::Stake(BalanceDecrement {
                amount: AlloyU256::from(amount),
                target: Address::repeat_byte(0x11),
                irys_ref: FixedBytes::repeat_byte(0x22),
            }),
            solution_hash().into(),
        )
    }

    fn header_with_solution(solution: H256) -> IrysBlockHeader {
        let mut h = IrysBlockHeader::new_mock_header();
        h.solution_hash = solution;
        h
    }

    #[test]
    fn accepts_matching_packet_and_priority_fee() {
        let packet = stake_packet(100);
        let expected = ShadowMetadata {
            shadow_tx: packet.clone(),
            transaction_fee: 1_000_000_000,
        };
        let actual = std::iter::once(Ok((packet, 1_000_000_000_u128)));
        let header = header_with_solution(solution_hash());
        assert!(
            validate_shadow_transactions_match(actual, std::iter::once(expected), &header).is_ok()
        );
    }

    #[test]
    fn rejects_inflated_priority_fee_with_valid_packet() {
        // The skim attack: packet is exactly what consensus expects, but the
        // EIP-1559 envelope tip is inflated to drain the fee-payer.
        let packet = stake_packet(100);
        let expected = ShadowMetadata {
            shadow_tx: packet.clone(),
            transaction_fee: 1_000_000_000,
        };
        let actual = std::iter::once(Ok((packet, 50_000_000_000_u128))); // inflated
        let header = header_with_solution(solution_hash());
        let err = validate_shadow_transactions_match(actual, std::iter::once(expected), &header)
            .expect_err("inflated tip must be rejected");
        assert!(
            err.to_string().contains("priority fee mismatch"),
            "error should name the fee mismatch, got: {err}"
        );
    }

    #[test]
    fn rejects_nonzero_fee_when_expected_is_zero() {
        // Refunds / block-adjacent rewards expect tip 0; a nonzero tip is theft.
        let packet = stake_packet(0);
        let expected = ShadowMetadata {
            shadow_tx: packet.clone(),
            transaction_fee: 0,
        };
        let actual = std::iter::once(Ok((packet, 1_u128)));
        let header = header_with_solution(solution_hash());
        let err = validate_shadow_transactions_match(actual, std::iter::once(expected), &header)
            .expect_err("nonzero tip when expected 0 must be rejected");
        assert!(err.to_string().contains("priority fee mismatch"));
    }

    #[test]
    fn still_rejects_packet_mismatch() {
        let expected = ShadowMetadata {
            shadow_tx: stake_packet(100),
            transaction_fee: 1,
        };
        let actual = std::iter::once(Ok((stake_packet(999), 1_u128)));
        let header = header_with_solution(solution_hash());
        let err = validate_shadow_transactions_match(actual, std::iter::once(expected), &header)
            .expect_err("wrong packet must be rejected");
        assert!(err.to_string().contains("Shadow transaction mismatch"));
    }

    /// Legacy / non-dynamic-fee envelopes expose `max_priority_fee_per_gas() == None`.
    /// The extraction path in `shadow_transactions_are_valid` must normalize that to
    /// tip `0` via `unwrap_or(0)` so fee-less expected txs (refunds, block reward)
    /// still match, while nonzero expected fees reject.
    #[test]
    fn legacy_envelope_none_priority_fee_normalizes_to_zero() {
        use alloy_consensus::{
            EthereumTxEnvelope, SignableTransaction as _, TxEip4844, TxLegacy, TxType,
        };
        use irys_reth::shadow_tx::{
            SHADOW_TX_DESTINATION_ADDR, detect_and_decode, encode_prefixed_input,
        };
        use reth::primitives::transaction::signature::Signature;
        use reth::revm::primitives::TxKind;
        use reth_ethereum_primitives::TransactionSigned;

        let packet = stake_packet(0);
        let legacy = TxLegacy {
            chain_id: Some(1),
            nonce: 0,
            gas_price: 1,
            gas_limit: 21_000,
            to: TxKind::Call(*SHADOW_TX_DESTINATION_ADDR),
            value: AlloyU256::ZERO,
            input: encode_prefixed_input(&packet),
        };
        // Signature is not recovered in this unit path; we only exercise fee + decode.
        let signed: TransactionSigned = EthereumTxEnvelope::<TxEip4844>::Legacy(
            legacy.into_signed(Signature::test_signature()),
        );

        assert_eq!(
            signed.tx_type(),
            TxType::Legacy,
            "fixture must be a legacy envelope"
        );
        assert!(
            signed.max_priority_fee_per_gas().is_none(),
            "legacy envelopes have no max_priority_fee_per_gas field"
        );

        // Same normalization as the extraction closure in shadow_transactions_are_valid.
        let priority_fee = signed.max_priority_fee_per_gas().unwrap_or(0);
        assert_eq!(priority_fee, 0, "None tip must normalize to 0");

        // Envelope still carries a decodable shadow packet (not rejected as non-shadow).
        let decoded = detect_and_decode(&signed)
            .expect("decode must succeed")
            .expect("legacy shadow destination+prefix must be detected as shadow");
        assert_eq!(decoded, packet);

        let header = header_with_solution(solution_hash());

        // Expected tip 0 → accept after normalization.
        let expected_zero = ShadowMetadata {
            shadow_tx: packet.clone(),
            transaction_fee: 0,
        };
        assert!(
            validate_shadow_transactions_match(
                std::iter::once(Ok((decoded.clone(), priority_fee))),
                std::iter::once(expected_zero),
                &header,
            )
            .is_ok(),
            "legacy None tip normalizing to 0 must match expected transaction_fee 0"
        );

        // Expected nonzero tip → reject (cannot skim by smuggling a legacy envelope).
        let expected_nonzero = ShadowMetadata {
            shadow_tx: packet,
            transaction_fee: 1_000_000_000,
        };
        let err = validate_shadow_transactions_match(
            std::iter::once(Ok((decoded, priority_fee))),
            std::iter::once(expected_nonzero),
            &header,
        )
        .expect_err("legacy tip 0 must not satisfy a nonzero expected fee");
        assert!(
            err.to_string().contains("priority fee mismatch"),
            "error should name the fee mismatch, got: {err}"
        );
    }

    /// Signer recovery on a shadow tx envelope requires the canonical low-s form
    /// (EIP-2): a high-s signature `(r, n - s, !v)` of the same tx is rejected.
    #[test]
    fn shadow_tx_high_s_signature_is_rejected() -> eyre::Result<()> {
        use alloy_consensus::{EthereumTxEnvelope, SignableTransaction as _, TxEip4844, TxLegacy};
        use alloy_network::TxSignerSync as _;
        use alloy_signer_local::PrivateKeySigner;
        use irys_reth::shadow_tx::{SHADOW_TX_DESTINATION_ADDR, encode_prefixed_input};
        use reth::primitives::transaction::signature::Signature;
        use reth::revm::primitives::TxKind;

        let secp256k1n = AlloyU256::from_str_radix(
            "FFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFEBAAEDCE6AF48A03BBFD25E8CD0364141",
            16,
        )?;

        let miner = PrivateKeySigner::random();
        let mut tx = TxLegacy {
            chain_id: Some(1),
            nonce: 0,
            gas_price: 1,
            gas_limit: 21_000,
            to: TxKind::Call(*SHADOW_TX_DESTINATION_ADDR),
            value: AlloyU256::ZERO,
            input: encode_prefixed_input(&stake_packet(0)),
        };
        let low_s = miner.sign_transaction_sync(&mut tx)?;
        let normal = EthereumTxEnvelope::<TxEip4844>::Legacy(tx.clone().into_signed(low_s));
        assert_eq!(normal.recover_signer()?, miner.address());

        let high_s = Signature::new(low_s.r(), secp256k1n - low_s.s(), !low_s.v());
        let malleated = EthereumTxEnvelope::<TxEip4844>::Legacy(tx.into_signed(high_s));
        assert!(malleated.recover_signer().is_err());
        Ok(())
    }

    /// Validators compare decoded packets, so extraction must reject a shadow tx
    /// whose input has bytes after the encoded payload.
    #[test]
    fn extraction_rejects_trailing_bytes_after_shadow_payload() {
        use alloy_consensus::{EthereumTxEnvelope, SignableTransaction as _, TxEip4844};
        use reth::primitives::transaction::signature::Signature;
        use reth_ethereum_primitives::TransactionSigned;

        let packet = stake_packet(0);
        let sign = |tx: alloy_consensus::TxEip1559| -> TransactionSigned {
            EthereumTxEnvelope::<TxEip4844>::Eip1559(tx.into_signed(Signature::test_signature()))
        };

        let canonical = sign(packet.compose(1, 0));
        let (decoded, _) = extract_leading_shadow_txs(std::slice::from_ref(&canonical))
            .next()
            .expect("one item")
            .expect("canonical input must decode");
        assert_eq!(decoded, packet);

        let mut with_trailing_byte = packet.compose(1, 0);
        let mut input = with_trailing_byte.input.to_vec();
        input.push(0x00);
        with_trailing_byte.input = input.into();
        let with_trailing_byte = sign(with_trailing_byte);

        let mut extracted = extract_leading_shadow_txs(std::slice::from_ref(&with_trailing_byte));
        assert!(
            extracted.next().expect("one item").is_err(),
            "trailing byte must be rejected"
        );
        assert!(extracted.next().is_none());
    }
}

/// Validates that commitment transactions in a block are ordered correctly
/// according to the same priority rules used by the mempool:
/// 1. Stakes first (sorted by fee, highest first)
/// 2. Then pledges (sorted by pledge_count_before_executing ascending, then by fee descending)
#[tracing::instrument(level = "trace", skip_all, err, fields(block.hash = %block.block_hash, block.height = %block.height))]
pub async fn commitment_txs_are_valid(
    config: &Config,
    block: &IrysBlockHeader,
    block_tree_guard: &BlockTreeReadGuard,
    db: &DatabaseProvider,
    commitment_txs: &[CommitmentTransaction],
) -> Result<(), ValidationError> {
    // Validate commitment transaction versions against hardfork rules
    let block_timestamp = block.timestamp_secs();

    let is_epoch_block = block
        .height
        .is_multiple_of(config.consensus.epoch.num_blocks_in_epoch);

    if !is_epoch_block {
        // only filter txs for non-epoch blocks
        if let Some((tx_id, position, version, minimum)) =
            find_invalid_commitment_version(&config.consensus, commitment_txs, block_timestamp)
        {
            error!(
                "Commitment transaction {} at position {} has version {}, minimum is {}",
                tx_id, position, version, minimum
            );
            return Err(ValidationError::CommitmentVersionInvalid {
                tx_id,
                position,
                version,
                minimum,
            });
        }
    }

    // Get parent snapshots for Borealis activation check
    let (parent_commitment_snapshot, parent_epoch_snapshot) = {
        let read = block_tree_guard.read();
        let commitment_snapshot = read
            .get_commitment_snapshot(&block.previous_block_hash)
            .map_err(|_| ValidationError::ParentCommitmentSnapshotMissing {
                block_hash: block.previous_block_hash,
            })?;
        let epoch_snapshot = read
            .get_epoch_snapshot(&block.previous_block_hash)
            .ok_or_else(|| ValidationError::ParentEpochSnapshotMissing {
                block_hash: block.previous_block_hash,
            })?;
        (commitment_snapshot, epoch_snapshot)
    };

    // Validate Borealis: reject UpdateRewardAddress if not activated
    if !config
        .consensus
        .hardforks
        .is_update_reward_address_allowed_for_epoch(&parent_epoch_snapshot)
    {
        for (idx, tx) in commitment_txs.iter().enumerate() {
            if matches!(
                tx.commitment_type(),
                CommitmentTypeV2::UpdateRewardAddress { .. }
            ) {
                error!(
                    "Commitment transaction {} at position {} uses UpdateRewardAddress before Borealis activation",
                    tx.id(),
                    idx
                );
                return Err(ValidationError::CommitmentTypeNotAllowed {
                    tx_id: tx.id(),
                    position: idx,
                    commitment_type: "UpdateRewardAddress".to_string(),
                });
            }
        }
    }

    // Validate that all commitment transactions have correct values and fees
    for (idx, tx) in commitment_txs.iter().enumerate() {
        tx.validate_value(&config.consensus).map_err(|e| {
            error!(
                "Commitment transaction {} at position {} has invalid value: {}",
                tx.id(),
                idx,
                e
            );
            ValidationError::CommitmentValueInvalid {
                tx_id: tx.id(),
                position: idx,
                reason: e.to_string(),
            }
        })?;

        // Same rule as mempool ingress, so a block cannot carry what the mempool rejects.
        tx.validate_fee(&config.consensus).map_err(|e| {
            error!(
                "Commitment transaction {} at position {} has insufficient fee: {}",
                tx.id(),
                idx,
                e
            );
            ValidationError::CommitmentFeeInsufficient {
                tx_id: tx.id(),
                position: idx,
                reason: e.to_string(),
            }
        })?;
    }

    if is_epoch_block {
        debug!(
            "Validating commitment order for epoch block at height {}",
            block.height
        );

        let expected_commitments = parent_commitment_snapshot.get_epoch_commitments();

        // Use zip_longest to compare actual vs expected directly
        for (idx, pair) in commitment_txs
            .iter()
            .zip_longest(expected_commitments.iter())
            .enumerate()
        {
            match pair {
                EitherOrBoth::Both(actual, expected) => {
                    if actual != expected {
                        error!(
                            "Epoch block commitment mismatch at position {}. Expected: {:?}, Got: {:?}",
                            idx, expected, actual
                        );
                        return Err(ValidationError::EpochCommitmentMismatch { position: idx });
                    }
                }
                EitherOrBoth::Left(actual) => {
                    error!(
                        "Extra commitment in epoch block at position {}: {:?}",
                        idx, actual
                    );
                    return Err(ValidationError::EpochExtraCommitment { position: idx });
                }
                EitherOrBoth::Right(expected) => {
                    error!(
                        "Missing commitment in epoch block at position {}: {:?}",
                        idx, expected
                    );
                    return Err(ValidationError::EpochMissingCommitment { position: idx });
                }
            }
        }

        debug!("Epoch block commitment transaction validation successful");
        return Ok(());
    }

    // Nothing to dedup, order, or snapshot-simulate for a commitment-free block:
    // the dedup walk + DB read and the snapshot loop below are all no-ops on an
    // empty set (and the tail already returns Ok here). Skip the ancestor walk
    // and the read txn so the overwhelmingly common commitment-free block never
    // pays for them.
    if commitment_txs.is_empty() {
        return Ok(());
    }

    // Durable commitment replay protection — see
    // `commitment_dedup::find_replayed_commitment` for why the snapshot check
    // below is insufficient and how the two ranges meet at the floor.
    //
    // Full validation is the authoritative consensus stage where every other
    // commitment rule lives; the prevalidation copy in block_discovery exists
    // only for early peer-attributable rejection and gossip hygiene (every block
    // path — producer and p2p sync — runs prevalidation first). Both invoke this
    // same shared mechanism, so the two checks cannot drift.
    if let Some(tx_id) = crate::commitment_dedup::find_replayed_commitment(
        block_tree_guard,
        db,
        block,
        commitment_txs,
        config.consensus.block_tree_depth,
    )
    .map_err(|e| ValidationError::CommitmentDedupLookupFailed(e.to_string()))?
    {
        return Err(ValidationError::DuplicateCommitmentTransaction { tx_id });
    }

    // Regular block validation: ensure commitments align with snapshot state
    let mut simulated_snapshot = CommitmentSnapshot {
        commitments: parent_commitment_snapshot.commitments.clone(),
    };

    for tx in commitment_txs {
        if let CommitmentTypeV2::Unpledge { partition_hash, .. } = tx.commitment_type() {
            let owner = parent_epoch_snapshot
                .partition_assignments
                .get_assignment(partition_hash)
                .map(|assignment| assignment.miner_address);
            if owner != Some(tx.signer()) {
                return Err(ValidationError::UnpledgePartitionNotOwned {
                    tx_id: tx.id(),
                    partition_hash,
                    signer: tx.signer(),
                });
            }
        }

        let status = simulated_snapshot.add_commitment(tx, &parent_epoch_snapshot);
        if status != CommitmentSnapshotStatus::Accepted {
            return Err(ValidationError::CommitmentSnapshotRejected {
                tx_id: tx.id(),
                status,
            });
        }
    }

    // Sort to get expected order
    let mut expected_order = commitment_txs.to_vec();
    expected_order.sort();

    // Compare actual order vs expected order
    for (idx, pair) in commitment_txs
        .iter()
        .zip_longest(expected_order.iter())
        .enumerate()
    {
        match pair {
            EitherOrBoth::Both(actual, expected) => {
                if actual.id() != expected.id() {
                    error!(
                        "Commitment transaction at position {} in wrong order. Expected: {}, Got: {}",
                        idx,
                        expected.id(),
                        actual.id()
                    );
                    return Err(ValidationError::CommitmentWrongOrder { position: idx });
                }
            }
            _ => {
                // This should never happen since we're comparing the same set
                error!(
                    "Internal error: commitment ordering validation mismatch for block {} (height {})",
                    block.block_hash, block.height
                );
                return Err(ValidationError::CommitmentOrderingFailed(format!(
                    "Internal error: commitment ordering validation mismatch for block {} (height {})",
                    block.block_hash, block.height
                )));
            }
        }
    }

    debug!("Commitment transaction ordering is valid");
    Ok(())
}

/// Test oracle: Publish perm fee priced on an explicit reward term fee. Production code
/// uses `Config::required_publish_perm_fee_at`.
#[cfg(test)]
fn calculate_perm_storage_total_fee(
    bytes_to_store: u64,
    term_fee: U256,
    ema_snapshot: &EmaSnapshot,
    config: &Config,
    timestamp_secs: UnixTimestamp,
) -> eyre::Result<Amount<(NetworkFee, Irys)>> {
    calculate_perm_fee_from_config(
        bytes_to_store,
        &config.consensus,
        config.publish_replica_count_at(timestamp_secs),
        config.ingress_proof_reward_pool_at(timestamp_secs, term_fee)?,
        ema_snapshot.ema_for_public_pricing(),
        timestamp_secs,
    )
}

/// Test oracle: term fee with explicit epochs and replica count, so tests can vary the inputs
/// that production code picks in `Config::required_term_fee_at`.
#[cfg(test)]
fn calculate_term_storage_base_network_fee(
    bytes_to_store: u64,
    epochs_for_storage: u64,
    ema_snapshot: &EmaSnapshot,
    config: &Config,
    replica_count: ReplicaCount,
    timestamp_secs: UnixTimestamp,
) -> eyre::Result<U256> {
    irys_types::storage_pricing::calculate_term_fee(
        bytes_to_store,
        epochs_for_storage,
        &config.consensus,
        replica_count,
        ema_snapshot.ema_for_public_pricing(),
        timestamp_secs,
    )
}

/// Validates that a transaction's `perm_fee` meets the minimum expected amount.
///
/// Extracted from `validate_publish_price` so the threshold comparison can be
/// unit-tested directly. Behaviour is byte-identical to the inlined check:
/// a missing `perm_fee` is treated as zero, and the comparison is strict
/// less-than (so `actual == expected` is accepted as sufficient).
pub(crate) fn check_perm_fee_sufficient(
    tx_id: H256,
    actual_perm_fee: Option<BoundedFee>,
    expected: U256,
) -> Result<(), PreValidationError> {
    let actual = actual_perm_fee.unwrap_or(BoundedFee::zero());
    if actual < expected {
        return Err(PreValidationError::InsufficientPermFee {
            tx_id,
            expected,
            actual: actual.get(),
        });
    }
    Ok(())
}

/// Validates pricing for a transaction targeting the Publish ledger (Submit→Publish promotion path).
/// Checks both term_fee and perm_fee meet minimums, and that fee distribution structures are valid.
fn validate_publish_price(
    tx: &DataTransactionHeader,
    block_height: u64,
    timestamp_secs: UnixTimestamp,
    block_ema: &EmaSnapshot,
    config: &Config,
) -> Result<(), PreValidationError> {
    let expected_term_fee = config
        .required_term_fee_at(
            DataLedger::Publish,
            timestamp_secs,
            block_height,
            tx.data_size,
            block_ema.ema_for_public_pricing(),
        )
        .map_err(|e| PreValidationError::FeeCalculationFailed(e.to_string()))?;
    // From Delta the proof reward pool is priced on the tx's own term fee. This bound keeps that
    // arithmetic in range for any pool percent <= 1, so the perm fee errors have local inputs only.
    if matches!(
        config.consensus.hardforks.delta_for_block(timestamp_secs),
        Activation::Active(_)
    ) && tx.term_fee.get() > U256::MAX / PRECISION_SCALE
    {
        return Err(PreValidationError::InvalidTermFeeStructure {
            tx_id: tx.id,
            reason: "term_fee is too large to price the ingress proof reward pool".to_string(),
        });
    }
    let expected_perm_fee = config
        .required_publish_perm_fee_at(
            timestamp_secs,
            tx.data_size,
            block_ema.ema_for_public_pricing(),
            tx.term_fee.get(),
            expected_term_fee,
        )
        .map_err(|e| PreValidationError::FeeCalculationFailed(e.to_string()))?;

    // Validate perm_fee is at least the expected amount
    check_perm_fee_sufficient(tx.id, tx.perm_fee, expected_perm_fee.amount)?;
    let actual_perm_fee = tx.perm_fee.unwrap_or(BoundedFee::zero());

    // Validate term_fee is at least the expected amount
    let actual_term_fee = tx.term_fee;
    if actual_term_fee < expected_term_fee {
        return Err(PreValidationError::InsufficientTermFee {
            tx_id: tx.id,
            expected: expected_term_fee,
            actual: actual_term_fee.get(),
        });
    }

    // Validate fee distribution structures can be created successfully
    TermFeeCharges::new(actual_term_fee, &config.consensus).map_err(|e| {
        PreValidationError::InvalidTermFeeStructure {
            tx_id: tx.id,
            reason: e.to_string(),
        }
    })?;

    config
        .ingress_proof_reward_pool_at(timestamp_secs, actual_term_fee.get())
        .and_then(|pool| PublishFeeCharges::new(actual_perm_fee, pool))
        .map_err(|e| PreValidationError::InvalidPermFeeStructure {
            tx_id: tx.id,
            reason: e.to_string(),
        })?;
    Ok(())
}

/// Validates pricing for a term-only ledger transaction (OneYear/ThirtyDay).
/// Term-only txs must not carry a perm_fee and must meet the minimum term_fee.
fn validate_term_only_price(
    tx: &DataTransactionHeader,
    ledger: DataLedger,
    block_height: u64,
    timestamp_secs: UnixTimestamp,
    block_ema: &EmaSnapshot,
    config: &Config,
) -> Result<(), PreValidationError> {
    if tx.perm_fee.is_some() {
        return Err(PreValidationError::TermLedgerTxHasPermFee { tx_id: tx.id });
    }

    // The helper fails on a missing Cascade config too; check first to keep the typed error.
    if config.consensus.hardforks.cascade.is_none() {
        return Err(PreValidationError::CascadeNotConfigured { tx_id: tx.id });
    }

    let expected_term_fee = config
        .required_term_fee_at(
            ledger,
            timestamp_secs,
            block_height,
            tx.data_size,
            block_ema.ema_for_public_pricing(),
        )
        .map_err(|e| PreValidationError::FeeCalculationFailed(e.to_string()))?;

    let actual_term_fee = tx.term_fee;
    if actual_term_fee < expected_term_fee {
        return Err(PreValidationError::InsufficientTermFee {
            tx_id: tx.id,
            expected: expected_term_fee,
            actual: actual_term_fee.get(),
        });
    }

    TermFeeCharges::new(actual_term_fee, &config.consensus).map_err(|e| {
        PreValidationError::InvalidTermFeeStructure {
            tx_id: tx.id,
            reason: e.to_string(),
        }
    })?;
    Ok(())
}

/// Validates the `expires` field on each data ledger in the block.
/// - Publish: must have `expires == None`
/// - Submit: must have `expires == Some(submit_ledger_epoch_length)`
/// - OneYear/ThirtyDay (when Cascade is active): must match the configured epoch length
fn validate_term_ledger_expiry(
    block: &IrysBlockHeader,
    consensus: &ConsensusConfig,
    cascade_for_epoch: ForEpoch<Cascade>,
) -> Result<(), PreValidationError> {
    let cascade = consensus.hardforks.cascade.as_ref();

    for dl in &block.data_ledgers {
        let ledger = DataLedger::try_from(dl.ledger_id).map_err(|_| {
            PreValidationError::LedgerIdInvalid {
                ledger_id: dl.ledger_id,
            }
        })?;
        let cascade_config = || {
            cascade.ok_or(PreValidationError::TermLedgerExpiryMismatch {
                ledger_id: dl.ledger_id,
                expected: None,
                actual: dl.expires,
            })
        };
        let expected_expires = match ledger {
            DataLedger::Publish => None,
            DataLedger::Submit => Some(consensus.epoch.submit_ledger_epoch_length),
            DataLedger::OneYear => {
                if !cascade_for_epoch.is_active() {
                    continue; // non-active cascade ledgers handled by presence check
                }
                Some(cascade_config()?.one_year_epoch_length)
            }
            DataLedger::ThirtyDay => {
                if !cascade_for_epoch.is_active() {
                    continue; // non-active cascade ledgers handled by presence check
                }
                Some(cascade_config()?.thirty_day_epoch_length)
            }
        };
        if dl.expires != expected_expires {
            return Err(PreValidationError::TermLedgerExpiryMismatch {
                ledger_id: dl.ledger_id,
                expected: expected_expires,
                actual: dl.expires,
            });
        }
    }
    Ok(())
}

/// Why an off-loop unpack did not return a body.
#[derive(Debug)]
enum PackedUnpackError {
    /// The blocking task panicked or was cancelled. A node fault.
    Task(String),
    /// The body is longer than the entropy buffer. Bad bytes, not a node fault.
    BadBody(String),
}

/// Entropy unpack is sequential hashing. It runs off the async worker.
/// A body longer than the entropy buffer is [`PackedUnpackError::BadBody`].
async fn unpack_packed_chunk(
    packed: irys_types::PackedChunk,
    chunk_size: usize,
    chain_id: u64,
) -> Result<irys_types::UnpackedChunk, PackedUnpackError> {
    match tokio::task::spawn_blocking(move || irys_packing::unpack(&packed, chunk_size, chain_id))
        .await
    {
        Ok(Ok(unpacked)) => Ok(unpacked),
        Ok(Err(error)) => Err(PackedUnpackError::BadBody(error.to_string())),
        Err(error) => Err(PackedUnpackError::Task(format!("unpack: {error}"))),
    }
}

fn chunk_body_len(chunk: &irys_types::ChunkFormat) -> usize {
    match chunk {
        irys_types::ChunkFormat::Unpacked(unpacked) => unpacked.bytes.0.len(),
        irys_types::ChunkFormat::Packed(packed) => packed.bytes.0.len(),
    }
}

/// A peer body longer than `chunk_size` is that peer's data. Skip it.
fn peer_chunk_fits(chunk: &irys_types::ChunkFormat, chunk_size: usize) -> bool {
    chunk_body_len(chunk) <= chunk_size
}

#[cfg(test)]
mod peer_chunk_length_tests {
    use super::{PackedUnpackError, peer_chunk_fits, unpack_packed_chunk};

    /// A packed body one byte past `chunk_size` is bad bytes. It must not
    /// surface as a task-join fault, which aborts the node.
    #[tokio::test]
    async fn oversized_packed_chunk_is_not_an_internal_task_join() {
        let chunk_size = 32_usize;
        let packed = irys_types::PackedChunk {
            data_size: chunk_size as u64,
            bytes: irys_types::Base64(vec![1_u8; chunk_size + 1]),
            ..irys_types::PackedChunk::for_test(
                irys_types::partition_packing::PartitionPacking::Sha256Matrix { iterations: 0 },
            )
        };
        let format = irys_types::ChunkFormat::Packed(packed.clone());
        assert!(!peer_chunk_fits(&format, chunk_size));
        let error = unpack_packed_chunk(packed, chunk_size, 1)
            .await
            .expect_err("oversized packed body");
        assert!(matches!(error, PackedUnpackError::BadBody(_)), "{error:?}");
    }

    #[test]
    fn unpacked_body_one_byte_past_chunk_size_does_not_fit() {
        let chunk_size = 32_usize;
        let format = irys_types::ChunkFormat::Unpacked(irys_types::UnpackedChunk {
            bytes: irys_types::Base64(vec![1_u8; chunk_size + 1]),
            ..Default::default()
        });
        assert!(!peer_chunk_fits(&format, chunk_size));
        let fitting = irys_types::ChunkFormat::Unpacked(irys_types::UnpackedChunk {
            bytes: irys_types::Base64(vec![1_u8; chunk_size]),
            ..Default::default()
        });
        assert!(peer_chunk_fits(&fitting, chunk_size));
    }
}

/// Bytes for one ingress-proof chunk from the local cache or a storage module.
///
/// A cache row with `chunk: None` is a miss. A storage-module body must name
/// this data root and tx offset, and it must pass the same content checks as
/// a body copied out of the cache (path, byte range, length, leaf hash).
/// A mismatch is a miss. `Ok(None)` from a module read is a miss too: the
/// index can name a chunk before its body is stored.
///
/// The bool is set when a placement lookup or chunk read returned an error.
/// No bytes still means the caller tries peers. A node fault is reported only
/// when every source missed and this bool is set.
async fn ingress_proof_chunk_bytes_from_local(
    db: &DatabaseProvider,
    storage_modules: &StorageModulesReadGuard,
    config: &Config,
    data_root: H256,
    data_size: u64,
    tx_offset: irys_types::TxChunkOffset,
) -> Result<(Option<Vec<u8>>, bool), PreValidationError> {
    let cached = db
        .view_cache_eyre(|tx| irys_database::cached_chunk_by_chunk_offset(tx, data_root, tx_offset))
        .map_err(|error| PreValidationError::DatabaseError {
            error: error.to_string(),
        })?;
    if let Some((_meta, cached_chunk)) = cached
        && let Some(bytes) = cached_chunk.chunk
    {
        return Ok((Some(bytes.0), false));
    }

    // Copy the module list so the read guard is not held across unpack.
    let modules = storage_modules.read().clone();
    // Remember a failed read. Another module may still hold the bytes, and a
    // miss must stay a miss so the caller can try peers.
    let mut read_failed = false;
    for module in &modules {
        let offsets = match module.partition_offsets_for_data_root_chunk(data_root, tx_offset) {
            Ok(Some(offsets)) => offsets,
            Ok(None) => continue,
            Err(error) => {
                debug!(
                    error = %error,
                    %data_root,
                    %tx_offset,
                    "storage module placement lookup failed; trying the next module"
                );
                read_failed = true;
                continue;
            }
        };
        for offset in offsets {
            let packed = match module.generate_full_chunk(offset) {
                Ok(Some(packed)) => packed,
                Ok(None) => continue,
                // A data-path row with no body is a hole, the same miss as `Ok(None)`.
                Err(error) if irys_domain::missing_on_disk(&error) => continue,
                Err(error) => {
                    debug!(
                        error = %error,
                        partition.offset = offset.0,
                        "storage module chunk read failed; trying the next offset"
                    );
                    read_failed = true;
                    continue;
                }
            };
            let unpacked = match unpack_packed_chunk(
                packed,
                config.consensus.chunk_size as usize,
                config.consensus.chain_id,
            )
            .await
            {
                Ok(unpacked) => unpacked,
                Err(PackedUnpackError::Task(error)) => {
                    return Err(PreValidationError::InternalTaskJoin(error));
                }
                Err(PackedUnpackError::BadBody(error)) => {
                    debug!(
                        error = %error,
                        partition.offset = offset.0,
                        "storage module body does not fit the chunk; trying the next offset"
                    );
                    continue;
                }
            };
            if unpacked.data_root != data_root || unpacked.tx_offset != tx_offset {
                continue;
            }
            match crate::chunk_migration_service::validate_chunk_parts_for_migration(
                unpacked.data_path,
                unpacked.bytes,
                data_root,
                data_size,
                tx_offset,
                config.consensus.chunk_size as usize,
            ) {
                Ok(checked) => return Ok((Some(checked.bytes.0), read_failed)),
                Err(error) => {
                    debug!(
                        error = %error,
                        partition.offset = offset.0,
                        "storage module body failed content checks; trying the next offset"
                    );
                }
            }
        }
    }
    Ok((None, read_failed))
}

/// Validates that data transactions in a block are correctly placed and have valid properties
/// based on their ledger placement (Submit or Publish) and ingress proof availability.
/// - Transactions in Publish ledger must have prior inclusion in Submit ledger
/// - Transactions should not appear in multiple blocks (duplicate inclusions)
/// - Submit ledger transactions must not have ingress proofs
/// - Publish ledger transactions must have valid ingress proofs
/// - All transactions must meet minimum fee requirements
/// - Fee structures must be valid for proper reward distribution
/// - Term ledger (OneYear/ThirtyDay) transactions must have valid term fees
#[tracing::instrument(level = "trace", skip_all, err)]
pub async fn data_txs_are_valid(
    config: &Config,
    service_senders: &ServiceSenders,
    block: &IrysBlockHeader,
    db: &DatabaseProvider,
    block_tree_guard: &BlockTreeReadGuard,
    transactions: &BlockTransactions,
    parent_epoch_snapshot: Arc<EpochSnapshot>,
    parent_ema_snapshot: Arc<EmaSnapshot>,
    storage_modules: &StorageModulesReadGuard,
) -> Result<(), PreValidationError> {
    // Extract transaction slices from BlockTransactions
    let submit_txs = transactions.get_ledger_txs(DataLedger::Submit);
    let publish_txs = transactions.get_ledger_txs(DataLedger::Publish);
    let one_year_txs = transactions.get_ledger_txs(DataLedger::OneYear);
    let thirty_day_txs = transactions.get_ledger_txs(DataLedger::ThirtyDay);

    // Structural pre-pass: validate all Submit txs unconditionally
    for tx in submit_txs {
        if tx.ledger_id != DataLedger::Publish as u32 {
            return Err(PreValidationError::InvalidLedgerIdForTx {
                tx_id: tx.id,
                expected: DataLedger::Publish as u32,
                actual: tx.ledger_id,
            });
        }
        if tx.promoted_height().is_some() {
            return Err(PreValidationError::SubmitTxHasPromotedHeight { tx_id: tx.id });
        }
    }

    // Structural pre-pass: validate Publish txs have correct ledger_id
    for tx in publish_txs {
        if tx.ledger_id != DataLedger::Publish as u32 {
            return Err(PreValidationError::InvalidLedgerIdForTx {
                tx_id: tx.id,
                expected: DataLedger::Publish as u32,
                actual: tx.ledger_id,
            });
        }
    }

    // Structural pre-pass: validate term-only ledger txs have correct ledger_id and no perm_fee
    for tx in one_year_txs {
        if tx.ledger_id != DataLedger::OneYear as u32 {
            return Err(PreValidationError::InvalidLedgerIdForTx {
                tx_id: tx.id,
                expected: DataLedger::OneYear as u32,
                actual: tx.ledger_id,
            });
        }
        if tx.perm_fee.is_some() {
            return Err(PreValidationError::TermLedgerTxHasPermFee { tx_id: tx.id });
        }
    }
    for tx in thirty_day_txs {
        if tx.ledger_id != DataLedger::ThirtyDay as u32 {
            return Err(PreValidationError::InvalidLedgerIdForTx {
                tx_id: tx.id,
                expected: DataLedger::ThirtyDay as u32,
                actual: tx.ledger_id,
            });
        }
        if tx.perm_fee.is_some() {
            return Err(PreValidationError::TermLedgerTxHasPermFee { tx_id: tx.id });
        }
    }

    // Activation comes from the parent epoch snapshot the caller already fetched.
    let cascade_for_epoch = config
        .consensus
        .hardforks
        .cascade_for_epoch(&parent_epoch_snapshot);

    // Extract publish ledger for ingress proofs validation
    let (publish_ledger, _submit_ledger) = extract_data_ledgers(block, cascade_for_epoch)
        .map_err(|e| PreValidationError::DataLedgerExtractionFailed(e.to_string()))?;

    // Step 1: Identify same-block promotions (txs appearing in both ledgers of current block)
    let submit_ids: HashSet<H256> = submit_txs.iter().map(|tx| tx.id).collect();
    let publish_ids: HashSet<H256> = publish_txs.iter().map(|tx| tx.id).collect();
    let same_block_promotions = submit_ids
        .intersection(&publish_ids)
        .copied()
        .collect::<HashSet<_>>();

    // Log same-block promotions for debugging
    for tx_id in &same_block_promotions {
        debug!(
            "Transaction {} promoted from Submit to Publish in same block",
            tx_id
        );
    }
    // Collect all tx_ids we need to check for previous inclusions
    let mut txs_to_check: HashMap<H256, (&DataTransactionHeader, TxInclusionState)> =
        HashMap::new();

    // Insert publish + submit txs (with same-block promotion handling)
    for (tx, ledger) in publish_txs
        .iter()
        .map(|x| (x, DataLedger::Publish))
        .chain(submit_txs.iter().map(|x| (x, DataLedger::Submit)))
    {
        let state = if same_block_promotions.contains(&tx.id) {
            TxInclusionState::Found {
                // Same block promotion: both ledgers are in the current block
                ledger_current: (DataLedger::Publish, block.block_hash),
                ledger_historical: (DataLedger::Submit, block.block_hash),
            }
        } else {
            TxInclusionState::Searching {
                ledger_current: ledger,
            }
        };
        txs_to_check.insert(tx.id, (tx, state));
    }

    // Insert term txs with collision detection.
    // A signed tx cannot appear in a term ledger AND Submit/Publish in the same block
    // (ledger_id is part of the signed payload), but we check as defense-in-depth.
    // Note: Submit→Publish same-block promotions are valid and handled above.
    for (tx, ledger) in one_year_txs
        .iter()
        .map(|x| (x, DataLedger::OneYear))
        .chain(thirty_day_txs.iter().map(|x| (x, DataLedger::ThirtyDay)))
    {
        if txs_to_check.contains_key(&tx.id) {
            return Err(PreValidationError::TxInMultipleLedgers { tx_id: tx.id });
        }
        txs_to_check.insert(
            tx.id,
            (
                tx,
                TxInclusionState::Searching {
                    ledger_current: ledger,
                },
            ),
        );
    }

    // Step 3: Check past inclusions only for non-promoted txs. The walk must cover
    // both the duplicate-anchor window and the reorg window — see
    // `prior_inclusion_walk_depth` and the `get_previous_tx_inclusions` docblock.
    get_previous_tx_inclusions(
        &mut txs_to_check,
        block,
        prior_inclusion_walk_depth(config),
        service_senders,
        db,
    )
    .await
    .map_err(|e| PreValidationError::PreviousTxInclusionsFailed(e.to_string()))?;

    let ro_tx = db.tx().map_err(|e| PreValidationError::DatabaseError {
        error: e.to_string(),
    })?;

    let timestamp_secs = block.timestamp_secs();

    // Validate based on ledger rules and past inclusions
    for (tx, past_inclusion) in txs_to_check.values() {
        match past_inclusion {
            // no past inclusions
            TxInclusionState::Searching { ledger_current } => {
                match ledger_current {
                    DataLedger::Publish => {
                        // The by-hash inclusion walk above covers the full reorg
                        // window (max(tx_anchor_expiry_depth, block_tree_depth))
                        // on THIS candidate's own branch. Any prior Submit or
                        // promotion on the candidate's branch is therefore already
                        // resolved by the walk; a tx reaching this fallback has no
                        // such inclusion within the reorg window of its branch.
                        //
                        // The canonical-height getters answer from node-LOCAL
                        // state (metadata hint + `MigratedBlockHashes`), which is
                        // only branch-invariant BELOW the reorg floor. In the
                        // reorg-mutable band `(tip - block_tree_depth, tip -
                        // block_migration_depth]` a node-local row describes this
                        // node's own chain, not the candidate's branch — trusting
                        // it there lets nodes that saw a sibling-branch inclusion
                        // decide validity differently from nodes that did not,
                        // which forks the network. So we cap the fallback strictly
                        // BELOW the by-hash walk window (`block.height -
                        // prior_inclusion_walk_depth(config) - 1`): the fallback
                        // never consults a height the walk already owns, and since
                        // this arm is reached only in `Searching` state — the walk
                        // found no inclusion on the candidate's branch anywhere in
                        // the window — every row the fallback can still see sits
                        // outside the window and is therefore finalized and
                        // branch-invariant. This is what makes "any row consulted
                        // here is finalized" true; it does not follow from the
                        // walk width alone.
                        //
                        // `canonical_submit_height` is sufficient evidence of
                        // prior Submit: the structural pre-pass guarantees
                        // `tx.ledger_id == Publish`, and term ledgers reject
                        // `ledger_id == Publish`, so the only ledger that could
                        // have produced an `included_height` is Submit. The
                        // lookup's content check further requires the finalized
                        // block to actually carry the tx in Submit, so a stranded
                        // row reads as "no prior Submit" (Ok(None)) rather than a
                        // false accept. An MDBX I/O failure or a missing header for a
                        // canonical MBH row is a local fault surfaced as
                        // `BlockBoundsLookupError` (classified `NodeFault`, so the
                        // caller aborts rather than peer-attributing the DB error).
                        //
                        // The `canonical_promoted_height` rejection below is
                        // defense-in-depth: a prior promotion within the reorg
                        // window is already surfaced as `Found` by the walk, so
                        // only a finalized, content-verified prior promotion
                        // reaches here.
                        //
                        // Sibling: `ledger_expiry::resolve_promoted_on_branch` caps
                        // its finalized fallback the same way — strictly below its
                        // own by-hash walk window. Keep the two cap forms in sync
                        // if the walk depth or reorg ceiling changes.
                        let fallback_cap = block
                            .height
                            .saturating_sub(prior_inclusion_walk_depth(config))
                            .saturating_sub(1);

                        let submit_lookup =
                            canonical_submit_height(&ro_tx, &tx.id, fallback_cap).map_err(|e| {
                                error!(
                                    "canonical_submit_height DB error for tx {}: {}",
                                    &tx.id, &e
                                );
                                PreValidationError::BlockBoundsLookupError(format!(
                                    "canonical_submit_height failed for tx {} during prior-Submit check: {}",
                                    tx.id, e
                                ))
                            })?;
                        if submit_lookup.is_none() {
                            // Publish tx with no canonical prior Submit - INVALID
                            return Err(PreValidationError::PublishTxMissingPriorSubmit {
                                tx_id: tx.id,
                            });
                        }

                        let promoted_lookup =
                            canonical_promoted_height(&ro_tx, &tx.id, fallback_cap).map_err(
                                |e| {
                                    error!(
                                        "canonical_promoted_height DB error for tx {}: {}",
                                        &tx.id, &e
                                    );
                                    PreValidationError::BlockBoundsLookupError(format!(
                                        "canonical_promoted_height failed for tx {} during prior-Publish check: {}",
                                        tx.id, e
                                    ))
                                },
                            )?;
                        if let Some(promoted_height) = promoted_lookup {
                            // `canonical_promoted_height` already loaded the header
                            // MBH names at `promoted_height` and content-verified
                            // the Publish inclusion inside this snapshot; re-read
                            // MBH only to name the offending block in the reject.
                            // A missing row on re-read would mean MDBX returned a
                            // different value for the same key within one read tx —
                            // cross-table corruption, surfaced as NodeFault.
                            let promoted_block_hash = ro_tx
                                .get::<MigratedBlockHashes>(promoted_height)
                                .map_err(|e| {
                                    PreValidationError::BlockBoundsLookupError(format!(
                                        "MigratedBlockHashes read failed for promoted_height {} of tx {}: {}",
                                        promoted_height, tx.id, e
                                    ))
                                })?
                                .ok_or_else(|| {
                                    PreValidationError::BlockBoundsLookupError(format!(
                                        "snapshot-inconsistent MigratedBlockHashes: \
                                         canonical_promoted_height attested MBH[{}] = Some, \
                                         but a re-read returned None (tx {})",
                                        promoted_height, tx.id
                                    ))
                                })?;
                            return Err(PreValidationError::PublishTxAlreadyIncluded {
                                tx_id: tx.id,
                                block_hash: promoted_block_hash,
                            });
                        }

                        warn!(
                            tx.id = %tx.id,
                            fallback_cap,
                            "submit inclusion outside inclusion-history walk window; resolved via canonical DB index below the inclusion-history walk window"
                        );
                    }
                    DataLedger::Submit => {
                        // Submit tx with no past inclusion - VALID (new transaction)
                        validate_publish_price(
                            tx,
                            block.height,
                            timestamp_secs,
                            &parent_ema_snapshot,
                            config,
                        )?;
                        debug!("Transaction {} is new in Submit ledger", tx.id);
                    }
                    DataLedger::OneYear | DataLedger::ThirtyDay => {
                        // Term-only ledger: validate term fee, no promotion
                        validate_term_only_price(
                            tx,
                            *ledger_current,
                            block.height,
                            timestamp_secs,
                            &parent_ema_snapshot,
                            config,
                        )?;
                        debug!(
                            "Transaction {} is new in {:?} ledger",
                            tx.id, ledger_current
                        );
                    }
                }
            }
            TxInclusionState::Found {
                ledger_current: (ledger_current, current_block_hash),
                ledger_historical: (ledger_historical, historical_block_hash),
            } => {
                match ledger_current {
                    DataLedger::Publish => {
                        match ledger_historical {
                            DataLedger::Submit => {
                                if current_block_hash == historical_block_hash
                                    && current_block_hash == &block.block_hash
                                {
                                    // tx was included & promoted within the same block
                                    validate_publish_price(
                                        tx,
                                        block.height,
                                        timestamp_secs,
                                        &parent_ema_snapshot,
                                        config,
                                    )?;
                                }

                                // OK: Transaction promoted from past Submit to current Publish
                                debug!(
                                    "Transaction {} promoted from past Submit to current Publish ledger",
                                    tx.id
                                );
                            }
                            DataLedger::Publish => {
                                return Err(PreValidationError::PublishTxAlreadyIncluded {
                                    tx_id: tx.id,
                                    block_hash: *historical_block_hash,
                                });
                            }
                            DataLedger::OneYear | DataLedger::ThirtyDay => {
                                // Unexpected historical ledger for Publish
                                return Err(PreValidationError::InvalidPromotionPath {
                                    tx_id: tx.id,
                                    from: *ledger_historical,
                                    to: DataLedger::Publish,
                                });
                            }
                        }
                    }
                    DataLedger::Submit => {
                        // Submit tx should not have any past inclusion
                        return Err(PreValidationError::SubmitTxAlreadyIncluded {
                            tx_id: tx.id,
                            ledger: *ledger_historical,
                            block_hash: *historical_block_hash,
                        });
                    }
                    DataLedger::OneYear | DataLedger::ThirtyDay => {
                        // Term-only ledger tx should not have any past inclusion
                        return Err(PreValidationError::SubmitTxAlreadyIncluded {
                            tx_id: tx.id,
                            ledger: *ledger_historical,
                            block_hash: *historical_block_hash,
                        });
                    }
                }
            }
            TxInclusionState::Duplicate { ledger_historical } => {
                // Transaction found in multiple past blocks - this is always invalid
                return Err(PreValidationError::TxFoundInMultipleBlocks {
                    tx_id: tx.id,
                    ledger: ledger_historical.0,
                    block_hash: ledger_historical.1,
                });
            }
        }
    }

    if publish_txs.is_empty()
        && let Some(proofs) = &publish_ledger.proofs
    {
        return Err(PreValidationError::PublishLedgerProofCountMismatch {
            proof_count: proofs.len(),
            tx_count: publish_txs.len(),
        });
    }

    if let Some(proofs_list) = &publish_ledger.proofs {
        // Proofs per publish tx (N): one value for the aggregate count below
        // and each tx's own count in the loop. The inputs do not change per tx.
        let number_of_ingress_proofs_total = required_ingress_proofs_total(
            &config.consensus.hardforks,
            block.timestamp_secs(),
            &parent_epoch_snapshot,
        );
        let expected_proof_count = publish_txs.len() * usize::from(number_of_ingress_proofs_total);

        if proofs_list.len() != expected_proof_count {
            return Err(PreValidationError::PublishLedgerProofCountMismatch {
                proof_count: proofs_list.len(),
                tx_count: publish_txs.len(),
            });
        }

        // Validate each proof corresponds to the correct transaction
        for tx_header in publish_txs {
            let tx_proofs = get_ingress_proofs(publish_ledger, &tx_header.id).map_err(|e| {
                PreValidationError::InvalidIngressProof {
                    tx_id: tx_header.id,
                    reason: e.to_string(),
                }
            })?;

            // Validate assigned ingress proofs and get counts
            let (assigned_proofs, assigned_miners) = get_assigned_ingress_proofs(
                &tx_proofs,
                tx_header,
                block.height.saturating_sub(1),
                block_tree_guard,
                db,
                config,
                &parent_epoch_snapshot,
            )?;

            // Clamp the protocol requirement to the number of eligible
            // assignees, then verify enough assigned proofs were submitted.
            // Extracted into a pure helper so unit tests exercise the exact
            // production logic byte-for-byte — see `check_assigned_proof_count`.
            check_assigned_proof_count(
                usize::from(
                    config.number_of_ingress_proofs_from_assignees_at(block.timestamp_secs()),
                ),
                assigned_miners,
                assigned_proofs.len(),
            )?;

            // Enforce data availability by verifying ingress proofs with the actual chunks
            // possible future improvements: refresh peer list on failure of all 5, try peers concurrently
            if config.consensus.enable_full_ingress_proof_validation {
                // Collect all chunks for this transaction from the DB (by tx-relative offset)
                let expected_chunk_count =
                    tx_header.data_size.div_ceil(config.consensus.chunk_size);

                let mut chunks: Vec<irys_types::ChunkBytes> =
                    Vec::with_capacity(expected_chunk_count as usize);

                let client = reqwest::Client::new();

                // Fetch active peers once outside the chunk loop (take up to 5)
                let api_addrs: Vec<_> = {
                    let (peers_tx, peers_rx) = tokio::sync::oneshot::channel();
                    let _ = service_senders
                        .data_sync
                        .send_traced(crate::DataSyncServiceMessage::GetActivePeersList(peers_tx));

                    match tokio::time::timeout(Duration::from_millis(1000), peers_rx).await {
                        Ok(Ok(active_peers)) => {
                            let guard = active_peers.read().unwrap();
                            guard
                                .iter()
                                .take(5)
                                .map(|(_addr, pbm)| pbm.peer_address.api)
                                .collect()
                        }
                        _ => Vec::new(),
                    }
                };

                for i in 0..expected_chunk_count {
                    let tx_offset_u32 =
                        u32::try_from(i).map_err(|_| PreValidationError::InvalidIngressProof {
                            tx_id: tx_header.id,
                            reason: format!("Tx chunk offset index {} exceeds u32::MAX", i),
                        })?;
                    let tx_chunk_offset = irys_types::TxChunkOffset::from(tx_offset_u32);

                    // Cache body, then a local storage module. An index row with
                    // no body is a miss. A local read error stays a miss too, so
                    // peers still run. The fault is reported only when every
                    // source missed.
                    let (mut chunk_bytes, mut local_read_failed) =
                        ingress_proof_chunk_bytes_from_local(
                            db,
                            storage_modules,
                            config,
                            tx_header.data_root,
                            tx_header.data_size,
                            tx_chunk_offset,
                        )
                        .await?;

                    if chunk_bytes.is_none() {
                        for api_addr in api_addrs.iter() {
                            // Build data_root/offset fetch URL using peer API address
                            let url = format!(
                                "http://{}/v1/chunk/data-root/{}/{}/{}",
                                api_addr,
                                publish_ledger.ledger_id,
                                tx_header.data_root,
                                tx_offset_u32
                            );

                            // Fetch with short timeout
                            let resp = tokio::time::timeout(
                                Duration::from_millis(500),
                                client.get(&url).send(),
                            )
                            .await;

                            let Ok(Ok(resp)) = resp else {
                                continue;
                            };
                            if !resp.status().is_success() {
                                continue;
                            }

                            // Cap the body, then reject a chunk longer than chunk_size.
                            // That length is the peer's bad data: try the next peer.
                            // A task panic is still a node fault.
                            let Ok(body) = crate::chunk_fetcher::read_capped_bytes(
                                resp,
                                config.node_config.max_peer_response_bytes,
                            )
                            .await
                            else {
                                continue;
                            };
                            let Ok(chunk_format) =
                                serde_json::from_slice::<irys_types::ChunkFormat>(&body)
                            else {
                                continue;
                            };
                            if !peer_chunk_fits(&chunk_format, config.consensus.chunk_size as usize)
                            {
                                continue;
                            }

                            let unpacked = match chunk_format {
                                irys_types::ChunkFormat::Unpacked(u) => u,
                                irys_types::ChunkFormat::Packed(p) => {
                                    // Check against the block's parent: validation must not
                                    // depend on the canonical tip, which can be another fork.
                                    if check_peer_chunk_packing(&p, &parent_epoch_snapshot).is_err()
                                    {
                                        continue;
                                    }
                                    match unpack_packed_chunk(
                                        p,
                                        config.consensus.chunk_size as usize,
                                        config.consensus.chain_id,
                                    )
                                    .await
                                    {
                                        Ok(unpacked) => unpacked,
                                        Err(PackedUnpackError::BadBody(_)) => continue,
                                        Err(PackedUnpackError::Task(error)) => {
                                            return Err(PreValidationError::InternalTaskJoin(
                                                error,
                                            ));
                                        }
                                    }
                                }
                            };

                            // Basic sanity checks before ingest
                            if unpacked.data_root != tx_header.data_root
                                || *unpacked.tx_offset != tx_offset_u32
                            {
                                continue;
                            }

                            // Ingest via chunk ingress service to persist and validate
                            let (ing_tx, ing_rx) = tokio::sync::oneshot::channel();
                            if service_senders
                                .chunk_ingress
                                .send_traced(
                                    crate::chunk_ingress_service::ChunkIngressMessage::IngestChunk(
                                        unpacked,
                                        Some(ing_tx),
                                        None,
                                    ),
                                )
                                .is_err()
                            {
                                return Err(PreValidationError::ValidationServiceUnreachable);
                            }

                            // Wait briefly for ingest to complete and log outcome
                            let recv_res =
                                tokio::time::timeout(std::time::Duration::from_millis(500), ing_rx)
                                    .await;
                            match recv_res {
                                Err(_elapsed) => {
                                    tracing::warn!(
                                        "Timed out waiting for chunk ingest completion for data_root {:?}, tx_offset {}",
                                        tx_header.data_root,
                                        tx_offset_u32
                                    );
                                }
                                Ok(Err(recv_err)) => {
                                    tracing::warn!(
                                        "IngestChunk oneshot channel error for data_root {:?}, tx_offset {}: {:?}",
                                        tx_header.data_root,
                                        tx_offset_u32,
                                        recv_err
                                    );
                                }
                                Ok(Ok(ingest_res)) => match ingest_res {
                                    Ok(()) => {
                                        tracing::debug!(
                                            "Chunk ingested successfully for data_root {:?}, tx_offset {}",
                                            tx_header.data_root,
                                            tx_offset_u32
                                        );
                                    }
                                    Err(e) => {
                                        tracing::warn!(
                                            "IngestChunk returned error for data_root {:?}, tx_offset {}: {:?}",
                                            tx_header.data_root,
                                            tx_offset_u32,
                                            e
                                        );
                                    }
                                },
                            }

                            // Ingest writes the body into the cache. An index-only
                            // row is still a miss, so try the next peer.
                            let (fetched, read_failed) = ingress_proof_chunk_bytes_from_local(
                                db,
                                storage_modules,
                                config,
                                tx_header.data_root,
                                tx_header.data_size,
                                tx_chunk_offset,
                            )
                            .await?;
                            local_read_failed |= read_failed;
                            chunk_bytes = fetched;
                            if chunk_bytes.is_some() {
                                break;
                            }
                        }
                    }

                    let chunk_bytes = match chunk_bytes {
                        Some(bytes) => bytes,
                        None if local_read_failed => {
                            return Err(PreValidationError::DatabaseError {
                                error: format!(
                                    "local storage read failed for data_root {:?} at tx offset {i}",
                                    tx_header.data_root
                                ),
                            });
                        }
                        None => {
                            return Err(PreValidationError::InvalidIngressProof {
                                tx_id: tx_header.id,
                                reason: format!(
                                    "Data unavailable: missing chunk at offset {} for data_root {:?}",
                                    i, tx_header.data_root
                                ),
                            });
                        }
                    };
                    chunks.push(chunk_bytes);
                }

                // Verify each ingress proof against the actual chunks
                for proof in tx_proofs.iter() {
                    let ok = irys_types::ingress::verify_ingress_proof(
                        proof,
                        &chunks,
                        config.consensus.chain_id,
                    )
                    .map_err(|e| PreValidationError::InvalidIngressProof {
                        tx_id: tx_header.id,
                        reason: e.to_string(),
                    })?;

                    if !ok {
                        return Err(PreValidationError::IngressProofMismatch {
                            tx_id: tx_header.id,
                        });
                    }
                }
            }

            if tx_proofs.len() != usize::from(number_of_ingress_proofs_total) {
                return Err(PreValidationError::IngressProofCountMismatch {
                    expected: usize::from(number_of_ingress_proofs_total),
                    actual: tx_proofs.len(),
                });
            }
        }
    }

    debug!("Data transaction validation successful");
    Ok(())
}

fn extract_data_ledgers(
    block: &IrysBlockHeader,
    cascade_for_epoch: ForEpoch<Cascade>,
) -> eyre::Result<(&DataTransactionLedger, &DataTransactionLedger)> {
    let (publish_ledger, submit_ledger) = match &block.data_ledgers[..] {
        [publish_ledger, submit_ledger] => {
            ensure!(
                !cascade_for_epoch.is_active(),
                "Post-Cascade blocks must have 4 data ledgers, got 2"
            );
            ensure!(
                publish_ledger.ledger_id == DataLedger::Publish,
                "Publish ledger must be the first ledger in the data ledgers"
            );
            ensure!(
                submit_ledger.ledger_id == DataLedger::Submit,
                "Submit ledger must be the second ledger in the data ledgers"
            );
            (publish_ledger, submit_ledger)
        }
        [
            publish_ledger,
            submit_ledger,
            one_year_ledger,
            thirty_day_ledger,
        ] => {
            ensure!(
                cascade_for_epoch.is_active(),
                "Pre-Cascade blocks must have 2 data ledgers, got 4"
            );
            ensure!(
                publish_ledger.ledger_id == DataLedger::Publish,
                "Publish ledger must be the first ledger in the data ledgers"
            );
            ensure!(
                submit_ledger.ledger_id == DataLedger::Submit,
                "Submit ledger must be the second ledger in the data ledgers"
            );
            ensure!(
                one_year_ledger.ledger_id == DataLedger::OneYear,
                "OneYear ledger must be the third ledger in the data ledgers"
            );
            ensure!(
                thirty_day_ledger.ledger_id == DataLedger::ThirtyDay,
                "ThirtyDay ledger must be the fourth ledger in the data ledgers"
            );
            // Validate term-only ledger properties
            ensure!(
                one_year_ledger.proofs.is_none(),
                "OneYear ledger must not have ingress proofs"
            );
            ensure!(
                one_year_ledger.required_proof_count.is_none(),
                "OneYear ledger must not have required_proof_count"
            );
            ensure!(
                thirty_day_ledger.proofs.is_none(),
                "ThirtyDay ledger must not have ingress proofs"
            );
            ensure!(
                thirty_day_ledger.required_proof_count.is_none(),
                "ThirtyDay ledger must not have required_proof_count"
            );
            (publish_ledger, submit_ledger)
        }
        [..] => eyre::bail!(
            "Expected {} data ledgers on the block, got {}",
            if cascade_for_epoch.is_active() { 4 } else { 2 },
            block.data_ledgers.len()
        ),
    };
    Ok((publish_ledger, submit_ledger))
}

/// Validates that all ingress proof signers are unique and staked for each
/// transaction in the Publish ledger.
fn validate_ingress_proof_signers(
    block: &IrysBlockHeader,
    parent_epoch_snapshot: &EpochSnapshot,
) -> Result<(), PreValidationError> {
    // Extract publish ledger
    let publish_ledger = block
        .data_ledgers
        .iter()
        .find(|ledger| ledger.ledger_id == DataLedger::Publish as u32)
        .ok_or_else(|| {
            PreValidationError::DataLedgerExtractionFailed("Publish ledger not found".to_string())
        })?;

    // Early return if no proofs
    let Some(proofs_list) = &publish_ledger.proofs else {
        return Ok(());
    };

    // If we have proofs but no transactions, that's an error
    if publish_ledger.tx_ids.is_empty() && !proofs_list.is_empty() {
        return Err(PreValidationError::PublishLedgerProofCountMismatch {
            proof_count: proofs_list.len(),
            tx_count: 0,
        });
    }

    // For each transaction in the publish ledger, validate signers are unique and staked
    for tx_id in &publish_ledger.tx_ids.0 {
        let tx_proofs = get_ingress_proofs(publish_ledger, tx_id).map_err(|e| {
            PreValidationError::InvalidIngressProof {
                tx_id: *tx_id,
                reason: e.to_string(),
            }
        })?;

        // Track signer counts for this transaction to ensure each appears exactly once
        let mut signer_counts = std::collections::HashMap::new();

        for ingress_proof in tx_proofs.iter() {
            // Recover the signer address
            let signer = ingress_proof.recover_signer().map_err(|e| {
                PreValidationError::InvalidIngressProof {
                    tx_id: *tx_id,
                    reason: e.to_string(),
                }
            })?;

            // Validate that the signer is staked in the parent epoch snapshot
            if !parent_epoch_snapshot.is_staked(signer) {
                return Err(PreValidationError::UnstakedIngressProofSigner {
                    tx_id: *tx_id,
                    signer,
                });
            }

            // Increment the count for this signer
            *signer_counts.entry(signer).or_insert(0) += 1;
        }

        // Check that each signer appears exactly once
        for (signer, count) in signer_counts.iter() {
            if *count != 1 {
                return Err(PreValidationError::DuplicateIngressProofSigner {
                    tx_id: *tx_id,
                    signer: *signer,
                });
            }
        }
    }

    Ok(())
}

/// State for tracking transaction inclusion search
#[derive(Clone, Copy, Debug)]
enum TxInclusionState {
    Searching {
        ledger_current: DataLedger,
    },
    // Track block hashes for both current and historical ledgers
    // so we can emit precise errors and diagnostics.
    // ledger_current.1 is the hash of the block under validation.
    // ledger_historical.1 is the hash of the block where the prior inclusion was found.
    Found {
        ledger_current: (DataLedger, BlockHash),
        ledger_historical: (DataLedger, BlockHash),
    },
    Duplicate {
        ledger_historical: (DataLedger, BlockHash),
    },
}

/// Walk depth for the prevalidation prior-inclusion scan
/// ([`get_previous_tx_inclusions`]). It must cover BOTH:
///   - the **duplicate-anchor window** (`tx_anchor_expiry_depth`): a re-inclusion
///     of the same tx_id reuses the same anchor, which expires within this window;
///   - the **reorg window** (`block_tree_depth`): a promotion's prior Submit is
///     bounded by `ingress_proof_anchor_expiry_depth` (NOT the tx anchor), so an
///     inclusion inside the reorg window must be resolved branch-correctly by-hash
///     here rather than via the by-height index/MBH fallback, which is only
///     branch-invariant below the reorg floor.
///
/// `Config::validate` enforces `tx_anchor_expiry_depth <= block_tree_depth` in
/// production (so the reorg window is the binding term there); `max` keeps this
/// correct for test configs that set a tiny `block_tree_depth` without lowering
/// `tx_anchor_expiry_depth`. See the [`get_previous_tx_inclusions`] docblock.
pub(crate) fn prior_inclusion_walk_depth(config: &Config) -> u64 {
    u64::from(config.consensus.mempool.tx_anchor_expiry_depth)
        .max(config.consensus.block_tree_depth)
}

/// Walks `block_under_validation`'s ancestors via the block tree (DB fallback
/// for tree-evicted headers), updating each entry in `tx_ids` with the
/// inclusion state found on this chain.
///
/// **Fork-awareness contract.**  This walk is the validator's fork-aware
/// (by-hash) source for prior inclusions of `block_under_validation`'s txs.
/// `walk_depth` must be `max(tx_anchor_expiry_depth, block_tree_depth)`,
/// covering two distinct requirements:
///
/// 1. **Duplicate detection — needs `tx_anchor_expiry_depth`.**  For any tx in
///    `block_under_validation` with signed anchor `A`: a re-inclusion `I` has the
///    *same* `A` (the tx_id is derived from the signed payload incl. the anchor —
///    re-anchoring yields a different tx_id) so `I ≤ A + tx_anchor_expiry_depth`,
///    while `block_under_validation.height ≤ A + tx_anchor_expiry_depth`. Hence any
///    duplicate lies within `tx_anchor_expiry_depth` of `block_under_validation`.
///    (`I ≥ 1` is implicit: `build_unsigned_irys_genesis_block` gives height 0
///    empty `tx_ids` for every data ledger, so the loop short-circuits at
///    `block.1 == 0` without inspecting genesis.)
///
/// 2. **Branch-correctness — needs `block_tree_depth` (the reorg window).**  A
///    *promotion*'s prior Submit is NOT bounded by `tx_anchor_expiry_depth`: a
///    promoted (Publish) tx re-validates only its ingress-proof anchors
///    (`ingress_proof_anchor_expiry_depth`, typically far larger), NOT its data-tx
///    anchor (see `block_discovery`'s anchor checks). So the prior Submit can lie
///    up to `ingress_proof_anchor_expiry_depth` back. Any such inclusion that falls
///    inside the reorg window MUST be resolved here by-hash on
///    `block_under_validation`'s own ancestry; resolving it via the by-height
///    index/MBH shortcut (the `Searching { ledger_current: Publish }` arm in
///    `data_txs_are_valid`) is only branch-invariant BELOW the reorg floor, which
///    deep reorgs moved from `block_migration_depth` to `block_tree_depth`.
///    Walking the full reorg window resolves every in-window inclusion on the
///    candidate's own branch by-hash; the fallback then caps its by-height
///    lookups strictly below the walk window (`block.height - walk_depth -
///    1`), so the two paths cover `[0, block.height)` with no gap and no
///    shared height: finalized heights by-height, the walk window by-hash.
///
/// (Config invariant `tx_anchor_expiry_depth ≤ block_tree_depth` makes #2 the
/// binding term in production; `max(...)` keeps the walk correct for test configs
/// that set a tiny `block_tree_depth` without lowering `tx_anchor_expiry_depth`.)
#[tracing::instrument(level = "trace", skip_all, fields(block.hash = ?block_under_validation.block_hash))]
async fn get_previous_tx_inclusions(
    tx_ids: &mut HashMap<H256, (&DataTransactionHeader, TxInclusionState)>,
    block_under_validation: &IrysBlockHeader,
    walk_depth: u64,
    service_senders: &ServiceSenders,
    db: &DatabaseProvider,
) -> eyre::Result<()> {
    // Early return for empty input
    if tx_ids.is_empty() {
        return Ok(());
    }

    // Get mempool data and release lock quickly
    let (tx, rx) = tokio::sync::oneshot::channel();
    service_senders
        .block_tree
        .send_traced(BlockTreeServiceMessage::GetBlockTreeReadGuard { response: tx })?;
    let block_tree_guard = rx.await?;

    let walk_min_height = block_under_validation.height.saturating_sub(walk_depth);

    walk_ancestors_tree_then_db(
        &block_tree_guard,
        db,
        block_under_validation.block_hash,
        walk_min_height,
        |header| {
            if header.block_hash != block_under_validation.block_hash {
                process_block_ledgers_with_states(
                    &header.data_ledgers,
                    header.block_hash,
                    block_under_validation.block_hash,
                    tx_ids,
                )?;
            }
            Ok(ControlFlow::Continue(()))
        },
    )
    .map_err(|e| {
        PreValidationError::BlockBoundsLookupError(format!(
            "ancestor walk failed for block {}: {e}",
            block_under_validation.block_hash
        ))
    })?;

    Ok(())
}

/// Process ledgers and update transaction states
/// Returns true if all transactions have been found
fn process_block_ledgers_with_states(
    ledgers: &[DataTransactionLedger],
    historical_block_hash: BlockHash,
    current_block_hash: BlockHash,
    tx_states: &mut HashMap<H256, (&DataTransactionHeader, TxInclusionState)>,
) -> eyre::Result<()> {
    for ledger in ledgers {
        let ledger_type = DataLedger::try_from(ledger.ledger_id)?;

        // Check each transaction in this ledger
        for tx_id in &ledger.tx_ids.0 {
            if let Some((_, state)) = tx_states.get_mut(tx_id) {
                match state {
                    TxInclusionState::Searching { ledger_current } => {
                        // First time finding this transaction
                        *state = TxInclusionState::Found {
                            ledger_current: (*ledger_current, current_block_hash),
                            ledger_historical: (ledger_type, historical_block_hash),
                        };
                    }
                    TxInclusionState::Found {
                        ledger_current,
                        ledger_historical,
                    } => {
                        if ledger_historical.1 == historical_block_hash
                            && let Some(merged_historical_ledger) =
                                merge_same_block_historical_ledgers(
                                    ledger_historical.0,
                                    ledger_type,
                                )
                        {
                            *state = TxInclusionState::Found {
                                ledger_current: *ledger_current,
                                ledger_historical: (
                                    merged_historical_ledger,
                                    historical_block_hash,
                                ),
                            };
                        } else {
                            // Transaction already found in a different historical block, or in an
                            // invalid same-block combination, so this is a real duplicate.
                            *state = TxInclusionState::Duplicate {
                                ledger_historical: (ledger_type, historical_block_hash),
                            };
                        }
                    }
                    TxInclusionState::Duplicate { .. } => {
                        // Already marked as duplicate, no need to update
                    }
                }
            }
        }
    }
    Ok(())
}

/// Block layout is fixed-order (Publish then Submit) per chainspec, so
/// in practice only (Publish, Submit) is reachable. The symmetric arm
/// is defensive against deserialized or future block orderings.
fn merge_same_block_historical_ledgers(
    existing: DataLedger,
    incoming: DataLedger,
) -> Option<DataLedger> {
    match (existing, incoming) {
        (DataLedger::Submit, DataLedger::Publish) | (DataLedger::Publish, DataLedger::Submit) => {
            Some(DataLedger::Publish)
        }
        _ => None,
    }
}

/// Unique miner addresses assigned to any Submit-ledger slot whose chunk range
/// intersects `block_range`.
///
/// This is the assignee population for one tx: a proof counts as assigned when
/// its signer is in the set, and the set's size clamps the configured assignee
/// requirement. It depends only on `(block_range, epoch_snapshot)`, never on
/// which proofs a block carries or their order. Validation, the tx selector and
/// the ingress-status route all classify proofs through this one function.
pub(crate) fn submit_assignees_for_range(
    block_range: &LedgerChunkRange,
    epoch_snapshot: &EpochSnapshot,
) -> HashSet<IrysAddress> {
    let num_chunks_in_partition = epoch_snapshot.partition_chunks();
    epoch_snapshot
        .partition_assignments
        .data_partitions
        .values()
        .filter(|pa| pa.ledger_id == Some(DataLedger::Submit.into()))
        .filter(|pa| {
            pa.slot_index.is_some_and(|slot| {
                let start = slot as u64 * num_chunks_in_partition;
                let slot_range = LedgerChunkRange(ie(
                    LedgerChunkOffset::from(start),
                    LedgerChunkOffset::from(start + num_chunks_in_partition),
                ));
                block_range.intersection(&slot_range).is_some()
            })
        })
        .map(|pa| pa.miner_address)
        .collect()
}

/// Assigned proofs a tx needs: the configured requirement, clamped to the
/// number of miners assigned to the Submit slots its range intersects. The
/// protocol can require X assigned proofs, but with fewer than X assignees it
/// still has to promote. Validation, the tx selector and the ingress-status
/// route all take the requirement from here.
/// Ingress proofs each promoted tx carries in a block at `timestamp`: the
/// configured total clamped to the number of `Active` stakes in
/// `epoch_snapshot`, and never below 1. Proof signers are deduplicated and must
/// be staked, so a network with fewer stakes than the configured total could
/// never promote. Same idea as [`clamped_assigned_requirement`] for assignees.
///
/// Block production, the tx selector, prevalidation, `data_txs_are_valid`,
/// the shadow-tx generator, and the ingress-status route all size proofs with
/// this, each from the parent block's epoch snapshot and the block's own
/// timestamp, so they agree on every block.
pub(crate) fn required_ingress_proofs_total(
    hardforks: &irys_types::hardfork_config::IrysHardforkConfig,
    timestamp: UnixTimestamp,
    epoch_snapshot: &EpochSnapshot,
) -> u8 {
    let configured = hardforks.number_of_ingress_proofs_total_at(timestamp);
    let stakes = u8::try_from(epoch_snapshot.active_stake_count()).unwrap_or(u8::MAX);
    configured.min(stakes.max(1))
}

pub(crate) fn clamped_assigned_requirement(expected: usize, assigned_miners: usize) -> usize {
    expected.min(assigned_miners)
}

/// Clamp-and-check used by the per-tx Publish proof loop in
/// [`data_txs_are_valid`].  Extracted as a pure helper so unit tests can
/// exercise the exact production logic byte-for-byte instead of modelling it
/// (caller currently invoked once, inside the publish-tx validation loop).
///
/// - `expected_initial` is `number_of_ingress_proofs_from_assignees_at(ts)`.
/// - If fewer miners are eligible than the protocol demands, the requirement
///   is clamped down to what's actually achievable (the protocol can require
///   X assigned proofs, but if fewer than X miners are assigned to the
///   intersecting slots it still needs to function).
/// - The final check compares the submitted assigned-proof count against the
///   (possibly clamped) requirement.
pub(crate) fn check_assigned_proof_count(
    expected_initial: usize,
    assigned_miners: usize,
    assigned_proofs_len: usize,
) -> Result<(), PreValidationError> {
    let expected = clamped_assigned_requirement(expected_initial, assigned_miners);
    if expected < expected_initial {
        warn!(
            "Clamping expected_assigned_proofs from {} to {} to match number of assigned miners ",
            expected_initial, expected
        );
    }
    if assigned_proofs_len < expected {
        return Err(PreValidationError::AssignedProofCountMismatch {
            expected,
            actual: assigned_proofs_len,
        });
    }
    Ok(())
}

/// Resolves the canonical Submit-ledger range a tx contributed to at or
/// before `parent_height` via `tx_inclusion::find_canonical_ledger_range`
/// (parent-anchored + `ChainState::Onchain`-filtered), then intersects it
/// against each ingress proof author's Submit-ledger slot assignments.
/// Parent-deterministic: two honest peers on the same fork produce
/// identical `(assigned_proofs, assigned_miners)` regardless of which
/// other forks they've witnessed.
pub fn get_assigned_ingress_proofs(
    tx_proofs: &[IngressProof],
    tx_header: &DataTransactionHeader,
    parent_height: u64,
    block_tree: &BlockTreeReadGuard,
    db: &DatabaseProvider,
    config: &Config,
    epoch_snapshot: &EpochSnapshot,
) -> Result<(Vec<IngressProof>, usize), PreValidationError> {
    // Returns (assigned_proofs, assigned_miners)
    let mut assigned_proofs = Vec::new();

    //  a) Get the canonical Submit-ledger range this tx contributed to at or
    //     before `parent_height`. Replaces the historical
    //     `CachedDataRoots.block_set` lookup, which retained reorg'd-out
    //     hashes and could produce stale `BlockBoundsLookupError`.
    //     Peer-attributable PoA cases are pre-filtered at source;
    //     `BlockBoundsLookupError` is routed as `NodeFault`, so a local
    //     canonical-metadata `Err` here panics + restarts rather than
    //     peer-attributing.
    let block_range = crate::tx_inclusion::find_canonical_ledger_range(
        &tx_header.id,
        parent_height,
        config.consensus.block_migration_depth,
        config.consensus.chunk_size,
        block_tree,
        db,
    )
    .map_err(|e| {
        PreValidationError::BlockBoundsLookupError(format!(
            "find_canonical_ledger_range failed for tx {} (data_root {}): {}",
            tx_header.id, tx_header.data_root, e
        ))
    })?;

    // No canonical confirmation at or before parent_height (single-block
    // promotion or unconfirmed).  Preserve historical semantics: no proofs are
    // classified as "assigned" and assigned_miners stays 0, so the caller's
    // clamp leaves only the total-proof-count gate applicable.
    let Some(block_range) = block_range else {
        return Ok((vec![], 0));
    };

    // CONSENSUS RULE CHANGE (vs. the code this replaces):
    //
    // Old semantics: `assigned_miners` was set inside the per-proof loop from
    // the first intersecting Submit slot of *that proof's* signer, and each
    // later assigned proof overwrote it ("last write wins").  When
    // `block_range` intersects more than one Submit slot, the result depended
    // on the order of the proofs in the block, which the producer chooses.
    //
    // New semantics: `assigned_miners` is the count of **unique miner
    // addresses** assigned to *any* Submit-ledger slot whose chunk range
    // intersects `block_range`.  It is a pure function of `(block_range,
    // epoch_snapshot)` and is computed once, before the per-proof loop.
    //
    // Why the new semantics is correct:
    //   1. Deterministic: the result does not depend on slot iteration order
    //      or on the order of the proofs in the block.
    //   2. Matches the variable name and the intent of the caller (the
    //      `expected_assigned_proofs` clamp at the call site): "how many
    //      distinct miners are eligible to contribute an assigned proof for
    //      this tx?"  That is a property of the epoch, not of which proofs
    //      were actually submitted.
    //   3. Robust: if the "same miner never assigned to the same slot twice"
    //      invariant is ever violated we still get a correct unique-address
    //      count rather than double-counting.
    //
    // When `block_range` spans multiple slots whose miner sets overlap, the
    // new value will be >= the old value (strictly larger if any miner covers
    // more than one intersecting slot).  This is a consensus rule change and
    // must be coordinated with a network upgrade.

    let assignees = submit_assignees_for_range(&block_range, epoch_snapshot);
    let assigned_miners = assignees.len();

    // 3. Per-proof: classify each proof as assigned-or-not.  Never mutates
    //    `assigned_miners` — that value is now fixed above.
    for ingress_proof in tx_proofs.iter() {
        // Validate ingress proof signature and data_root match the transaction
        let proof_address = ingress_proof
            .pre_validate(&tx_header.data_root)
            .map_err(|e| PreValidationError::InvalidIngressProof {
                tx_id: tx_header.id,
                reason: e.to_string(),
            })?;

        // Is the proof from a miner assigned to store the data in the submit ledger?
        if assignees.contains(&proof_address) {
            assigned_proofs.push(ingress_proof.clone());
        }
    }

    Ok((assigned_proofs, assigned_miners))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot_with_stakes(statuses: &[irys_types::CommitmentStatus]) -> EpochSnapshot {
        let mut snapshot = EpochSnapshot::default();
        for status in statuses {
            let address = IrysAddress::random();
            snapshot.commitment_state.stake_commitments.insert(
                address,
                irys_domain::StakeEntry {
                    id: H256::random(),
                    commitment_status: *status,
                    signer: address,
                    amount: U256::from(1),
                    reward_address: address,
                },
            );
        }
        snapshot
    }

    /// The configured total is clamped to the `Active` stakes, never below 1
    /// and never above the configured total.
    #[test]
    fn required_ingress_proofs_total_clamps_to_active_stakes() {
        use irys_types::CommitmentStatus::{Active, Inactive, Pending};
        let mut consensus = ConsensusConfig::testing();
        consensus.hardforks.frontier.number_of_ingress_proofs_total = 10;
        let hardforks = &consensus.hardforks;
        let at = UnixTimestamp::from_secs(1_000);

        let four = snapshot_with_stakes(&[Active, Active, Active, Active, Pending, Inactive]);
        assert_eq!(
            required_ingress_proofs_total(hardforks, at, &four),
            4,
            "only Active stakes count"
        );
        assert_eq!(
            required_ingress_proofs_total(hardforks, at, &snapshot_with_stakes(&[])),
            1,
            "never below one proof"
        );
        assert_eq!(
            required_ingress_proofs_total(hardforks, at, &snapshot_with_stakes(&[Active; 12])),
            10,
            "never above the configured total"
        );
    }

    use irys_database::DatabaseProviderTestExt as _;
    use irys_database::add_genesis_commitments;
    use irys_domain::{
        BlockIndex, BlockTree, EpochSnapshot, block_index_guard::BlockIndexReadGuard,
    };
    use irys_testing_utils::new_mock_signed_header;
    use irys_testing_utils::tempfile::TempDir;
    use irys_testing_utils::utils::TempDirBuilder;
    use irys_types::{
        Base64, BlockHash, DataTransaction, DataTransactionHeader, DataTransactionLedger, H256,
        H256List, IrysAddress, IrysBlockHeaderV1, NodeConfig, Signature, U256, hash_sha256,
        irys::IrysSigner, partition::PartitionAssignment,
    };
    use std::sync::{Arc, RwLock};
    use std::time::{SystemTime, UNIX_EPOCH};
    use tracing::{debug, info};

    /// Term ledgers (OneYear/ThirtyDay) store `num_partitions_per_slot` replicas, so
    /// their term fee must cover that many replicas.
    #[rstest::rstest]
    #[case::one_year(DataLedger::OneYear)]
    #[case::thirty_day(DataLedger::ThirtyDay)]
    fn term_only_price_requires_fee_for_slot_replica_count(#[case] ledger: DataLedger) {
        let mut node_config = NodeConfig::testing();
        node_config.consensus.get_mut().num_partitions_per_slot = ReplicaCount::new(2);
        let config = Config::new_with_random_peer_id(node_config);
        let header = IrysBlockHeader::new_mock_header();
        let ema = EmaSnapshot::genesis(&header);
        let timestamp = header.timestamp_secs();
        let cascade = config.consensus.hardforks.cascade.as_ref().unwrap();
        let epoch_length = match ledger {
            DataLedger::OneYear => cascade.one_year_epoch_length,
            _ => cascade.thirty_day_epoch_length,
        };
        let epochs = irys_types::ledger_expiry::calculate_submit_ledger_expiry(
            header.height,
            config.consensus.epoch.num_blocks_in_epoch,
            epoch_length,
        );
        // Large enough that the fee is above the minimum term fee and scales with replicas.
        let data_size = 1 << 50;
        let fee_for_replicas = |replicas| {
            calculate_term_storage_base_network_fee(
                data_size,
                epochs,
                &ema,
                &config,
                ReplicaCount::new(replicas),
                timestamp,
            )
            .unwrap()
        };

        assert!(fee_for_replicas(2) > fee_for_replicas(1));

        let mut tx = DataTransactionHeader::new(&config.consensus);
        tx.ledger_id = ledger as u32;
        tx.data_size = data_size;
        tx.perm_fee = None;

        tx.term_fee = BoundedFee::new(fee_for_replicas(1));
        assert!(matches!(
            validate_term_only_price(&tx, ledger, header.height, timestamp, &ema, &config),
            Err(PreValidationError::InsufficientTermFee { .. })
        ));

        tx.term_fee = BoundedFee::new(fee_for_replicas(2));
        validate_term_only_price(&tx, ledger, header.height, timestamp, &ema, &config)
            .expect("fee for num_partitions_per_slot replicas is sufficient");
    }

    /// A term fee priced on the epochs left in the height cycle is enough before Delta.
    /// From Delta it must cover the full `epoch_length`, which is how long a slot is kept.
    #[rstest::rstest]
    #[case::one_year(DataLedger::OneYear)]
    #[case::thirty_day(DataLedger::ThirtyDay)]
    fn term_only_price_requires_full_term_from_delta(#[case] ledger: DataLedger) {
        use irys_types::hardfork_config::Delta;

        let mut header = IrysBlockHeader::new_mock_header();
        let activation = header.timestamp_secs();
        let before_delta = UnixTimestamp::from_secs(activation.as_secs() - 1);
        let mut node_config = NodeConfig::testing();
        let consensus = node_config.consensus.get_mut();
        consensus.hardforks.delta = Some(Delta {
            activation_timestamp: activation,
            initial_slots_per_new_ledger: Delta::default_initial_slots_per_new_ledger(),
            capacity_chunk_reward_percent: Delta::default_capacity_chunk_reward_percent(),
            ingress_proof_reward_pool_percent: Delta::default_ingress_proof_reward_pool_percent(),
            token_price_safe_range: Delta::default_token_price_safe_range(),
            ema_price_adjustment_interval: Delta::default_ema_price_adjustment_interval(),
        });
        let config = Config::new_with_random_peer_id(node_config);
        let cascade = config.consensus.hardforks.cascade.as_ref().unwrap();
        let epoch_length = match ledger {
            DataLedger::OneYear => cascade.one_year_epoch_length,
            _ => cascade.thirty_day_epoch_length,
        };
        // Last block of a cycle: the cycle remainder is one epoch.
        let blocks_in_epoch = config.consensus.epoch.num_blocks_in_epoch;
        header.height = blocks_in_epoch * epoch_length - 1;
        let cycle_epochs = irys_types::ledger_expiry::calculate_submit_ledger_expiry(
            header.height,
            blocks_in_epoch,
            epoch_length,
        );
        assert_eq!(cycle_epochs, 1);
        assert!(epoch_length > cycle_epochs);
        let ema = EmaSnapshot::genesis(&header);
        let data_size = 1 << 50;
        let fee_for_epochs = |epochs, timestamp| {
            calculate_term_storage_base_network_fee(
                data_size,
                epochs,
                &ema,
                &config,
                config.consensus.num_partitions_per_slot,
                timestamp,
            )
            .unwrap()
        };
        let mut tx = DataTransactionHeader::new(&config.consensus);
        tx.ledger_id = ledger as u32;
        tx.data_size = data_size;
        tx.perm_fee = None;
        let validate = |tx: &DataTransactionHeader, timestamp| {
            validate_term_only_price(tx, ledger, header.height, timestamp, &ema, &config)
        };

        tx.term_fee = BoundedFee::new(fee_for_epochs(cycle_epochs, before_delta));
        validate(&tx, before_delta).expect("before Delta, the cycle remainder is sufficient");

        tx.term_fee = BoundedFee::new(fee_for_epochs(cycle_epochs, activation));
        assert!(matches!(
            validate(&tx, activation),
            Err(PreValidationError::InsufficientTermFee { .. })
        ));

        tx.term_fee = BoundedFee::new(fee_for_epochs(epoch_length, activation));
        validate(&tx, activation).expect("from Delta, the full term is sufficient");
    }

    /// Publish fees pay for the ingress proof total before Delta and for
    /// `num_partitions_per_slot` replicas from Delta.
    #[test]
    fn publish_price_requires_fee_for_slot_replica_count_from_delta() {
        use irys_types::hardfork_config::Delta;

        let header = IrysBlockHeader::new_mock_header();
        let activation = header.timestamp_secs();
        let before_delta = UnixTimestamp::from_secs(activation.as_secs() - 1);
        let mut node_config = NodeConfig::testing();
        let consensus = node_config.consensus.get_mut();
        consensus.num_partitions_per_slot = ReplicaCount::new(2);
        consensus.hardforks.frontier.number_of_ingress_proofs_total = 1;
        consensus.hardforks.delta = Some(Delta {
            activation_timestamp: activation,
            initial_slots_per_new_ledger: Delta::default_initial_slots_per_new_ledger(),
            capacity_chunk_reward_percent: Delta::default_capacity_chunk_reward_percent(),
            ingress_proof_reward_pool_percent: Delta::default_ingress_proof_reward_pool_percent(),
            token_price_safe_range: Delta::default_token_price_safe_range(),
            ema_price_adjustment_interval: Delta::default_ema_price_adjustment_interval(),
        });
        let config = Config::new_with_random_peer_id(node_config);
        let ema = EmaSnapshot::genesis(&header);
        // Large enough that both fees are above the minimum term fee and scale with replicas.
        let data_size = 1 << 50;
        let tx_priced_for = |replicas, timestamp| {
            let epochs = config.term_storage_epochs_at(
                timestamp,
                header.height,
                config.consensus.epoch.submit_ledger_epoch_length,
            );
            let term_fee = calculate_term_storage_base_network_fee(
                data_size,
                epochs,
                &ema,
                &config,
                ReplicaCount::new(replicas),
                timestamp,
            )
            .unwrap();
            let perm_fee = calculate_perm_fee_from_config(
                data_size,
                &config.consensus,
                ReplicaCount::new(replicas),
                config
                    .ingress_proof_reward_pool_at(timestamp, term_fee)
                    .unwrap(),
                ema.ema_for_public_pricing(),
                timestamp,
            )
            .unwrap();
            let mut tx = DataTransactionHeader::new(&config.consensus);
            tx.ledger_id = DataLedger::Publish as u32;
            tx.data_size = data_size;
            tx.term_fee = BoundedFee::new(term_fee);
            tx.perm_fee = Some(BoundedFee::new(perm_fee.amount));
            tx
        };
        let validate = |tx: &DataTransactionHeader, timestamp| {
            validate_publish_price(tx, header.height, timestamp, &ema, &config)
        };

        validate(&tx_priced_for(1, before_delta), before_delta)
            .expect("before Delta, a fee for the ingress proof total is sufficient");
        assert!(matches!(
            validate(&tx_priced_for(1, activation), activation),
            Err(PreValidationError::InsufficientPermFee { .. })
        ));
        validate(&tx_priced_for(2, activation), activation)
            .expect("from Delta, a fee for num_partitions_per_slot replicas is sufficient");

        // Perm fee for slot replicas, term fee for the ingress proof total: the term check rejects it.
        let mut tx = tx_priced_for(2, activation);
        tx.term_fee = tx_priced_for(1, activation).term_fee;
        assert!(matches!(
            validate(&tx, activation),
            Err(PreValidationError::InsufficientTermFee { .. })
        ));
    }

    /// The fee split takes the proof rewards from the tx's own `term_fee`. Before Delta the
    /// perm fee only covers rewards on the expected term fee. From Delta it must cover
    /// rewards on the tx's own term fee.
    #[test]
    fn publish_price_requires_rewards_on_actual_term_fee_from_delta() {
        use irys_types::hardfork_config::Delta;

        let header = IrysBlockHeader::new_mock_header();
        let activation = header.timestamp_secs();
        let before_delta = UnixTimestamp::from_secs(activation.as_secs() - 1);
        let mut node_config = NodeConfig::testing();
        let consensus = node_config.consensus.get_mut();
        consensus.hardforks.delta = Some(Delta {
            activation_timestamp: activation,
            initial_slots_per_new_ledger: Delta::default_initial_slots_per_new_ledger(),
            capacity_chunk_reward_percent: Delta::default_capacity_chunk_reward_percent(),
            ingress_proof_reward_pool_percent: Delta::default_ingress_proof_reward_pool_percent(),
            token_price_safe_range: Delta::default_token_price_safe_range(),
            ema_price_adjustment_interval: Delta::default_ema_price_adjustment_interval(),
        });
        let config = Config::new_with_random_peer_id(node_config);
        let ema = EmaSnapshot::genesis(&header);
        let data_size = 1 << 50;
        let perm_fee_for_term_fee = |term_fee, timestamp| {
            calculate_perm_storage_total_fee(data_size, term_fee, &ema, &config, timestamp)
                .unwrap()
                .amount
        };
        let tx_overpaying_term_fee = |timestamp| {
            let epochs = config.term_storage_epochs_at(
                timestamp,
                header.height,
                config.consensus.epoch.submit_ledger_epoch_length,
            );
            let expected_term_fee = calculate_term_storage_base_network_fee(
                data_size,
                epochs,
                &ema,
                &config,
                config.publish_replica_count_at(timestamp),
                timestamp,
            )
            .unwrap();
            let mut tx = DataTransactionHeader::new(&config.consensus);
            tx.ledger_id = DataLedger::Publish as u32;
            tx.data_size = data_size;
            tx.term_fee = BoundedFee::new(expected_term_fee.saturating_mul(U256::from(3)));
            (tx, expected_term_fee)
        };
        let validate = |tx: &DataTransactionHeader, timestamp| {
            validate_publish_price(tx, header.height, timestamp, &ema, &config)
        };

        let (mut tx, expected_term_fee) = tx_overpaying_term_fee(before_delta);
        tx.perm_fee = Some(BoundedFee::new(perm_fee_for_term_fee(
            expected_term_fee,
            before_delta,
        )));
        validate(&tx, before_delta)
            .expect("before Delta, a perm fee priced on the expected term fee is sufficient");

        let (mut tx, expected_term_fee) = tx_overpaying_term_fee(activation);
        tx.perm_fee = Some(BoundedFee::new(perm_fee_for_term_fee(
            expected_term_fee,
            activation,
        )));
        assert!(matches!(
            validate(&tx, activation),
            Err(PreValidationError::InsufficientPermFee { .. })
        ));

        tx.perm_fee = Some(BoundedFee::new(perm_fee_for_term_fee(
            tx.term_fee.get(),
            activation,
        )));
        validate(&tx, activation)
            .expect("from Delta, a perm fee priced on the actual term fee is sufficient");
    }

    /// From Delta the ingress proofs share one inclusion reward pool, so a perm fee of the
    /// base storage cost plus one inclusion reward is sufficient. Before Delta the perm fee
    /// must add one inclusion reward for each required ingress proof.
    #[test]
    fn publish_price_requires_one_proof_reward_pool_from_delta() {
        use irys_types::hardfork_config::Delta;

        let header = IrysBlockHeader::new_mock_header();
        let activation = header.timestamp_secs();
        let before_delta = UnixTimestamp::from_secs(activation.as_secs() - 1);
        let replicas = ReplicaCount::new(3);
        let mut node_config = NodeConfig::testing();
        let consensus = node_config.consensus.get_mut();
        // Same replica count on both sides of Delta, so only the proof reward pool changes.
        consensus.num_partitions_per_slot = replicas;
        consensus.hardforks.frontier.number_of_ingress_proofs_total = 3;
        consensus.hardforks.delta = Some(Delta {
            activation_timestamp: activation,
            initial_slots_per_new_ledger: Delta::default_initial_slots_per_new_ledger(),
            capacity_chunk_reward_percent: Delta::default_capacity_chunk_reward_percent(),
            ingress_proof_reward_pool_percent: Delta::default_ingress_proof_reward_pool_percent(),
            token_price_safe_range: Delta::default_token_price_safe_range(),
            ema_price_adjustment_interval: Delta::default_ema_price_adjustment_interval(),
        });
        let config = Config::new_with_random_peer_id(node_config);
        let ema = EmaSnapshot::genesis(&header);
        let data_size = 1 << 50;
        // Perm fee = base storage cost + one inclusion reward on the tx's term fee.
        let tx_with_one_reward_share = |timestamp| {
            let epochs = config.term_storage_epochs_at(
                timestamp,
                header.height,
                config.consensus.epoch.submit_ledger_epoch_length,
            );
            let term_fee = calculate_term_storage_base_network_fee(
                data_size, epochs, &ema, &config, replicas, timestamp,
            )
            .unwrap();
            let inclusion_reward =
                TermFeeCharges::new(BoundedFee::new(term_fee), &config.consensus)
                    .unwrap()
                    .block_producer_reward;
            let perm_fee = calculate_perm_fee_from_config(
                data_size,
                &config.consensus,
                replicas,
                inclusion_reward,
                ema.ema_for_public_pricing(),
                timestamp,
            )
            .unwrap();
            let mut tx = DataTransactionHeader::new(&config.consensus);
            tx.ledger_id = DataLedger::Publish as u32;
            tx.data_size = data_size;
            tx.term_fee = BoundedFee::new(term_fee);
            tx.perm_fee = Some(BoundedFee::new(perm_fee.amount));
            tx
        };
        let validate = |tx: &DataTransactionHeader, timestamp| {
            validate_publish_price(tx, header.height, timestamp, &ema, &config)
        };

        assert!(matches!(
            validate(&tx_with_one_reward_share(before_delta), before_delta),
            Err(PreValidationError::InsufficientPermFee { .. })
        ));
        validate(&tx_with_one_reward_share(activation), activation)
            .expect("from Delta, one inclusion reward for all proofs is sufficient");
    }

    /// From Delta the perm fee is priced on the tx's own term fee. A term fee too large for
    /// that arithmetic is a peer fault, never a node fault.
    #[test]
    fn publish_price_rejects_unpriceable_term_fee_as_peer_fault() {
        use irys_types::hardfork_config::Delta;

        let header = IrysBlockHeader::new_mock_header();
        let activation = header.timestamp_secs();
        let before_delta = UnixTimestamp::from_secs(activation.as_secs() - 1);
        let mut node_config = NodeConfig::testing();
        node_config.consensus.get_mut().hardforks.delta = Some(Delta {
            activation_timestamp: activation,
            initial_slots_per_new_ledger: Delta::default_initial_slots_per_new_ledger(),
            capacity_chunk_reward_percent: Delta::default_capacity_chunk_reward_percent(),
            ingress_proof_reward_pool_percent: Delta::default_ingress_proof_reward_pool_percent(),
            token_price_safe_range: Delta::default_token_price_safe_range(),
            ema_price_adjustment_interval: Delta::default_ema_price_adjustment_interval(),
        });
        let config = Config::new_with_random_peer_id(node_config);
        let ema = EmaSnapshot::genesis(&header);
        let tx_with_term_fee = |term_fee| {
            let mut tx = DataTransactionHeader::new(&config.consensus);
            tx.ledger_id = DataLedger::Publish as u32;
            tx.data_size = 1024;
            tx.term_fee = BoundedFee::new(term_fee);
            tx.perm_fee = Some(BoundedFee::new(U256::MAX));
            tx
        };
        let validate = |tx: &DataTransactionHeader, timestamp| {
            validate_publish_price(tx, header.height, timestamp, &ema, &config)
        };

        for term_fee in [U256::MAX, U256::MAX / PRECISION_SCALE + U256::one()] {
            let tx = tx_with_term_fee(term_fee);
            let err = validate(&tx, activation).unwrap_err();
            assert!(
                matches!(err, PreValidationError::InvalidTermFeeStructure { .. }),
                "from Delta, term_fee {term_fee} must be rejected as a bad term fee, got {err:?}"
            );
            assert!(!err.is_node_fault());

            if let Err(err) = validate(&tx, before_delta) {
                assert!(
                    !err.is_node_fault(),
                    "before Delta, term_fee {term_fee} must not be a node fault, got {err:?}"
                );
            }
        }

        // The largest term fee that still prices is not the bad-term-fee variant.
        let boundary = tx_with_term_fee(U256::MAX / PRECISION_SCALE);
        if let Err(err) = validate(&boundary, activation) {
            assert!(
                !matches!(err, PreValidationError::InvalidTermFeeStructure { .. }),
                "term_fee at the pricing bound must not be rejected as a bad term fee, got {err:?}"
            );
            assert!(!err.is_node_fault(), "got {err:?}");
        }
    }

    /// Build a minimal `BlockTreeReadGuard` for tests that exercise the
    /// `block_index` fast path of `poa_is_valid` — the helper's fallback is
    /// unreachable when `parent_height` is present in the index, so the
    /// tree's contents don't matter, only that the guard is constructible.
    /// (`BlockTree::new` validates the genesis signature, so we need a signed
    /// mock header rather than the unsigned `new_mock_header`.)
    fn dummy_block_tree_guard(consensus_config: &ConsensusConfig) -> BlockTreeReadGuard {
        let genesis = new_mock_signed_header();
        BlockTreeReadGuard::new(Arc::new(RwLock::new(BlockTree::new(
            &genesis,
            consensus_config.clone(),
        ))))
    }

    fn ledger_with_tx(ledger_id: DataLedger, tx_id: H256) -> DataTransactionLedger {
        DataTransactionLedger {
            ledger_id: ledger_id.into(),
            tx_root: H256::zero(),
            tx_ids: H256List(vec![tx_id]),
            total_chunks: 0,
            expires: None,
            proofs: None,
            required_proof_count: None,
        }
    }

    /// Regression (remote DoS): a crafted gossip block declaring more VDF steps
    /// than its `global_step_number` must be rejected by `prevalidate_block`'s
    /// guard — `first_step_number()` saturates such counts to the nonsense step
    /// number 0, which must never reach continuity or seed maths.
    #[test]
    fn vdf_step_count_guard_rejects_underflowing_block() {
        // Attacker's block: global_step_number 5 but 100 declared steps — its
        // first step would sit far below genesis.
        assert!(vdf_step_count_is_consistent(5, 100).is_err());
        // Honest blocks: fewer steps than the global step number.
        assert!(vdf_step_count_is_consistent(100, 10).is_ok());
        // Largest valid count: steps.len() == global_step_number gives
        // first_step_number 1 (steps are 1-based; genesis step 0 is the seed).
        assert!(vdf_step_count_is_consistent(10, 10).is_ok());
        // Boundary: steps.len() == global_step_number + 1 puts the first step
        // at 0, which is not a real step, so it must be rejected.
        assert!(matches!(
            vdf_step_count_is_consistent(9, 10),
            Err(PreValidationError::VDFCheckpointsInvalid(_))
        ));
        // Two past the boundary must also be rejected.
        assert!(vdf_step_count_is_consistent(9, 11).is_err());
        // Degenerate global step 0 with a single step also claims first step 0;
        // a real block never carries global step 0, so it must be rejected.
        assert!(matches!(
            vdf_step_count_is_consistent(0, 1),
            Err(PreValidationError::VDFCheckpointsInvalid(_))
        ));
    }

    fn publish_ledger_with_proofs(
        tx_ids: Vec<H256>,
        proof_count: usize,
        required_proof_count: Option<u8>,
    ) -> DataTransactionLedger {
        DataTransactionLedger {
            ledger_id: DataLedger::Publish.into(),
            tx_root: H256::zero(),
            tx_ids: H256List(tx_ids),
            total_chunks: 0,
            expires: None,
            proofs: Some(irys_types::IngressProofsList(vec![
                irys_types::ingress::IngressProof::default();
                proof_count
            ])),
            required_proof_count,
        }
    }

    /// Remote-panic DoS regression: `prevalidate_block`'s proof-count guard must
    /// reject a publish ledger whose flat proof list is shorter than
    /// `publish_txs.len() * N` (N = `number_of_ingress_proofs_total`) BEFORE
    /// shadow-tx generation slices that list by N. The confirmed attack sets
    /// `required_proof_count = Some(1)` with a single valid proof while N = 3:
    /// the per-tx `get_ingress_proofs` check passes, but the generator would
    /// slice `[0..3]` on a length-1 list and panic. A mis-sized list is
    /// peer-controlled input, so it must be a consensus rejection, uniform
    /// across all validators — never a node-crashing panic.
    #[test]
    fn ingress_proof_count_guard_rejects_short_proof_list() {
        let tx_id = H256::from([1_u8; 32]);
        // The attack: 1 tx, N = 3, but only 1 proof supplied.
        let short = publish_ledger_with_proofs(vec![tx_id], 1, Some(1));
        assert!(matches!(
            publish_ingress_proof_count_is_valid(&short, 1, 3),
            Err(PreValidationError::PublishLedgerProofCountMismatch { .. })
        ));

        // Empty publish txs but proofs present is also a mismatch (0 * N == 0).
        let orphan_proofs = publish_ledger_with_proofs(vec![], 1, Some(3));
        assert!(matches!(
            publish_ingress_proof_count_is_valid(&orphan_proofs, 0, 3),
            Err(PreValidationError::PublishLedgerProofCountMismatch { .. })
        ));

        // Aggregate length matches (1 tx * N=3 = 3 proofs) but the peer
        // understated `required_proof_count`, which would make the per-tx
        // signature check verify only a subset. Must be rejected.
        let understated = publish_ledger_with_proofs(vec![tx_id], 3, Some(1));
        assert!(matches!(
            publish_ingress_proof_count_is_valid(&understated, 1, 3),
            Err(PreValidationError::IngressProofCountMismatch {
                expected: 3,
                actual: 1
            })
        ));

        // Well-formed: exactly publish_txs.len() * N proofs validates.
        let ok = publish_ledger_with_proofs(vec![tx_id], 3, Some(3));
        assert!(publish_ingress_proof_count_is_valid(&ok, 1, 3).is_ok());

        // No proofs at all is not this guard's concern (handled downstream);
        // the generator short-circuits on an empty list, so it cannot panic.
        let none = ledger_with_tx(DataLedger::Publish, tx_id);
        assert!(publish_ingress_proof_count_is_valid(&none, 1, 3).is_ok());
    }

    fn foreign_chain_ingress_proof_block(
        fission_configured: bool,
    ) -> (IrysBlockHeader, EpochSnapshot) {
        use irys_types::{
            CommitmentStatus,
            hardfork_config::Fission,
            ingress::{IngressProof, IngressProofV1},
        };

        let fission = Fission::proposed(UnixTimestamp::from_secs(0));
        let mut node_config = NodeConfig::testing();
        let consensus = node_config.consensus.get_mut();
        consensus.hardforks.fission = fission_configured.then_some(fission);
        let expected_chain_id = consensus.chain_id;
        assert!(!consensus.enable_full_ingress_proof_validation);
        let mut snapshot = EpochSnapshot {
            config: Config::new_with_random_peer_id(node_config),
            ..Default::default()
        };

        let signer = IrysSigner::random_signer(&snapshot.config.consensus);
        snapshot.commitment_state.stake_commitments.insert(
            signer.address(),
            irys_domain::StakeEntry {
                id: H256::random(),
                commitment_status: CommitmentStatus::Active,
                signer: signer.address(),
                amount: U256::from(1),
                reward_address: signer.address(),
            },
        );

        let tx_id = H256::repeat_byte(4);
        let mut proof = IngressProof::V1(IngressProofV1 {
            signature: Default::default(),
            data_root: H256::repeat_byte(5),
            proof: H256::repeat_byte(6),
            chain_id: expected_chain_id + 1,
            anchor: H256::repeat_byte(7),
        });
        signer.sign_ingress_proof(&mut proof).unwrap();

        let mut block = IrysBlockHeader::new_mock_header();
        block.data_ledgers[DataLedger::Publish].tx_ids = H256List(vec![tx_id]);
        block.data_ledgers[DataLedger::Publish].proofs =
            Some(irys_types::IngressProofsList(vec![proof]));
        block.data_ledgers[DataLedger::Publish].required_proof_count = Some(1);
        (block, snapshot)
    }

    #[rstest::rstest]
    #[case::without_fission(false)]
    #[case::with_fission(true)]
    fn ingress_proof_chain_id_is_always_checked(#[case] fission_configured: bool) {
        let (block, snapshot) = foreign_chain_ingress_proof_block(fission_configured);
        let publish_ledger = &block.data_ledgers[DataLedger::Publish];

        let error =
            ingress_proof_chain_ids_are_valid(publish_ledger, snapshot.config.consensus.chain_id)
                .expect_err("foreign-chain ingress proofs must always be rejected");

        assert!(matches!(
            error,
            PreValidationError::InvalidIngressProof { .. }
        ));
        assert!(!error.is_node_fault());
    }

    #[rstest::rstest]
    #[case::without_fission(false)]
    #[case::with_fission(true)]
    #[tokio::test]
    async fn prevalidation_checks_ingress_proof_chain_before_poa(#[case] fission_configured: bool) {
        let (mut block, snapshot) = foreign_chain_ingress_proof_block(fission_configured);
        block.poa.chunk = None;
        let transactions = BlockTransactions {
            data_txs: std::collections::HashMap::from([(
                DataLedger::Publish,
                vec![DataTransactionHeader::default()],
            )]),
            ..Default::default()
        };
        let sealed_block = SealedBlock::new_unchecked(Arc::new(block), transactions);
        let previous_block = IrysBlockHeader::new_mock_header();
        let parent_ema_snapshot = EmaSnapshot::genesis(&previous_block);
        let config = snapshot.config.clone();
        let pool = Arc::new(irys_vdf::build_verification_pool(&config.vdf));
        let reward_curve = Arc::new(crate::block_reward::reward_curve_from_config(
            &config.consensus,
        ));
        let result = prevalidate_block(
            &sealed_block,
            &previous_block,
            Arc::new(snapshot),
            config,
            pool,
            reward_curve,
            &parent_ema_snapshot,
        )
        .await;

        let error = result.expect_err("foreign-chain ingress proofs must always be rejected");
        assert!(matches!(
            error,
            PreValidationError::InvalidIngressProof { .. }
        ));
        assert!(!error.is_node_fault());
    }

    #[tokio::test]
    async fn prevalidation_checks_block_signature_before_ingress_proof_signers() {
        use irys_types::ingress::{IngressProof, IngressProofV1};

        let mut node_config = NodeConfig::testing();
        let consensus = node_config.consensus.get_mut();
        consensus.hardforks.aurora = None;
        consensus.hardforks.borealis = None;
        consensus.hardforks.cascade = None;
        consensus.hardforks.delta = None;
        consensus.hardforks.echo = None;
        consensus.vdf.num_checkpoints_in_vdf_step = 1;
        consensus.vdf.sha_1s_difficulty = 1;
        let config = Config::new_with_random_peer_id(node_config);
        let snapshot = EpochSnapshot {
            config: config.clone(),
            ..Default::default()
        };

        let tx_id = H256::repeat_byte(81);
        let proof_signer = IrysSigner::random_signer(&config.consensus);
        let mut proof = IngressProof::V1(IngressProofV1 {
            signature: Default::default(),
            data_root: H256::repeat_byte(82),
            proof: H256::repeat_byte(83),
            chain_id: config.consensus.chain_id,
            anchor: H256::repeat_byte(84),
        });
        proof_signer.sign_ingress_proof(&mut proof).unwrap();

        let previous_block = IrysBlockHeader::new_mock_header();
        let mut block = IrysBlockHeader::new_mock_header();
        block.height = previous_block.height + 1;
        block.timestamp = UnixTimestampMs::from_millis(previous_block.timestamp.as_millis() + 1);
        block.previous_cumulative_diff = previous_block.cumulative_diff;
        let consensus_context = snapshot.consensus_context();
        block.diff = consensus_context
            .child_difficulty(block.height, block.timestamp, &previous_block)
            .0;
        block.last_diff_timestamp = consensus_context.child_last_diff_timestamp(
            block.height,
            block.timestamp,
            &previous_block,
        );
        block.cumulative_diff = consensus_context.child_cumulative_diff(
            block.height,
            block.timestamp,
            &previous_block,
            block.diff,
        );
        block.previous_solution_hash = previous_block.solution_hash;
        block.last_epoch_hash = previous_block.last_epoch_hash;

        let (vdf_output, checkpoints) = irys_vdf::compute_step_checkpoints(
            &config.vdf,
            1,
            previous_block.vdf_limiter_info.output,
            H256::zero(),
        );
        block.vdf_limiter_info.output = vdf_output;
        block.vdf_limiter_info.global_step_number = 1;
        block.vdf_limiter_info.prev_output = previous_block.vdf_limiter_info.output;
        block.vdf_limiter_info.last_step_checkpoints = H256List(checkpoints);
        block.vdf_limiter_info.steps = H256List(vec![vdf_output]);
        block.solution_hash = irys_types::compute_solution_hash(
            block.poa.chunk.as_ref().unwrap().as_ref(),
            block.poa.partition_chunk_offset,
            &vdf_output,
            Activation::Inactive,
        );

        let reward_curve = Arc::new(crate::block_reward::reward_curve_from_config(
            &config.consensus,
        ));
        let full_reward = full_block_reward(
            &reward_curve,
            config.consensus.difficulty_adjustment.block_time,
            previous_block.height(),
        )
        .unwrap();
        block.reward_amount =
            split_block_reward(full_reward, &config.consensus, block.timestamp_secs(), true)
                .unwrap()
                .miner
                .amount;
        block.data_ledgers[DataLedger::Publish].tx_ids = H256List(vec![tx_id]);
        block.data_ledgers[DataLedger::Publish].proofs =
            Some(irys_types::IngressProofsList(vec![proof]));
        block.data_ledgers[DataLedger::Publish].required_proof_count = Some(1);

        assert!(!block.is_signature_valid());
        assert!(matches!(
            validate_ingress_proof_signers(&block, &snapshot),
            Err(PreValidationError::UnstakedIngressProofSigner { signer, .. })
                if signer == proof_signer.address()
        ));

        let sealed_block = SealedBlock::new_unchecked(
            Arc::new(block),
            BlockTransactions {
                data_txs: HashMap::from([(
                    DataLedger::Publish,
                    vec![DataTransactionHeader::default()],
                )]),
                ..Default::default()
            },
        );
        let parent_ema_snapshot = EmaSnapshot::genesis(&previous_block);
        let pool = Arc::new(irys_vdf::build_verification_pool(&config.vdf));
        let error = prevalidate_block(
            &sealed_block,
            &previous_block,
            Arc::new(snapshot),
            config,
            pool,
            reward_curve,
            &parent_ema_snapshot,
        )
        .await
        .expect_err("an invalid block signature must be rejected before proof recovery");

        assert_eq!(error, PreValidationError::BlockSignatureInvalid);
        assert!(!error.is_node_fault());
    }

    /// A commitment tx carrying a foreign `chain_id` is rejected by prevalidation:
    /// `find_commitment_chain_id_mismatch` reports the offending tx (with its position) so the
    /// commitment-ledger validation fails the block with `CommitmentChainIdMismatch`.
    #[test]
    fn find_commitment_chain_id_mismatch_flags_foreign_chain() {
        let consensus = ConsensusConfig::testing();
        // `new_stake` stamps the node's chain_id, so `ok` already matches.
        let ok = CommitmentTransaction::new_stake(&consensus, H256::from_low_u64_be(1));
        let mut foreign = CommitmentTransaction::new_stake(&consensus, H256::from_low_u64_be(2));
        foreign.set_chain_id(consensus.chain_id + 1);

        assert_eq!(
            find_commitment_chain_id_mismatch(&[], consensus.chain_id),
            None
        );
        assert_eq!(
            find_commitment_chain_id_mismatch(std::slice::from_ref(&ok), consensus.chain_id),
            None,
            "a commitment carrying the node's chain_id must not be flagged",
        );
        assert_eq!(
            find_commitment_chain_id_mismatch(&[ok, foreign.clone()], consensus.chain_id),
            Some((foreign.id(), 1, consensus.chain_id + 1)),
            "the foreign-chain commitment must be flagged so prevalidation can reject the block",
        );
    }

    #[test]
    fn same_block_submit_then_publish_is_not_marked_duplicate() -> eyre::Result<()> {
        let tx_id = H256::from_slice(&[7; 32]);
        let historical_block_hash = BlockHash::from_slice(&[3; 32]);
        let current_block_hash = BlockHash::from_slice(&[9; 32]);
        let tx = DataTransactionHeader::default();
        let mut tx_states = HashMap::from([(
            tx_id,
            (
                &tx,
                TxInclusionState::Searching {
                    ledger_current: DataLedger::Submit,
                },
            ),
        )]);

        let ledgers = vec![
            ledger_with_tx(DataLedger::Submit, tx_id),
            ledger_with_tx(DataLedger::Publish, tx_id),
        ];

        process_block_ledgers_with_states(
            &ledgers,
            historical_block_hash,
            current_block_hash,
            &mut tx_states,
        )?;

        assert!(matches!(
            tx_states.get(&tx_id).map(|(_, state)| state),
            Some(TxInclusionState::Found {
                ledger_current: (DataLedger::Submit, hash_a),
                ledger_historical: (DataLedger::Publish, hash_b),
            }) if *hash_a == current_block_hash && *hash_b == historical_block_hash
        ));

        Ok(())
    }

    /// REGRESSION (deep-reorg walk depth): `get_previous_tx_inclusions`
    /// must resolve a promotion's prior Submit branch-correctly by-hash for the whole
    /// reorg window — not just `tx_anchor_expiry_depth`. A Publish candidate C at
    /// height 5 promotes tx T whose prior Submit sits at height 1 (depth 4) — inside
    /// the band (tx_anchor_expiry_depth=2, block_tree_depth=8]. With the new walk depth
    /// (`max` = 8) the by-hash walk reaches the Submit and marks it `Found`; with the
    /// old depth (2) the walk misses it and T stays `Searching`, which in
    /// `data_txs_are_valid` would fall to the by-height MBH fallback — branch-incorrect
    /// during a deep reorg (a node off C's branch would wrongly reject C). The
    /// ancestors live only in the DB (resolved via the by-hash DB fallback, since the
    /// tree guard is empty); T's `included_height` is intentionally NOT recorded, so
    /// the by-height fallback could not save the old shallow walk.
    #[tokio::test]
    async fn get_previous_tx_inclusions_finds_prior_submit_in_reorg_window_band() -> eyre::Result<()>
    {
        use irys_database::tables::IrysBlockHeaders;
        use irys_testing_utils::IrysBlockHeaderTestExt as _;
        use reth_db::transaction::DbTxMut as _;

        let tmp = TempDirBuilder::new().build();
        let db = DatabaseProvider::for_testing(tmp.path(), &tmp.path().join("cache"))?;

        let tx_id = H256::random();

        // genesis(0) -> b1(1, Submit=[T]) -> b2(2) -> b3(3) -> b4(4) -> C(5, Publish=[T])
        let mk = |height: u64, prev: H256, cdiff: u64| -> IrysBlockHeader {
            let mut h = IrysBlockHeader::new_mock_header();
            h.height = height;
            h.previous_block_hash = prev;
            h.cumulative_diff = U256::from(cdiff);
            h
        };

        let mut genesis = mk(0, H256::zero(), 0);
        genesis.test_sign();
        let mut b1 = mk(1, genesis.block_hash, 1);
        b1.data_ledgers[DataLedger::Submit as usize].tx_ids = H256List(vec![tx_id]);
        b1.test_sign();
        let mut b2 = mk(2, b1.block_hash, 2);
        b2.test_sign();
        let mut b3 = mk(3, b2.block_hash, 3);
        b3.test_sign();
        let mut b4 = mk(4, b3.block_hash, 4);
        b4.test_sign();
        let mut c = mk(5, b4.block_hash, 5);
        c.data_ledgers[DataLedger::Publish as usize].tx_ids = H256List(vec![tx_id]);
        c.test_sign();

        db.update(|tx| -> eyre::Result<()> {
            for h in [&genesis, &b1, &b2, &b3, &b4, &c] {
                tx.put::<IrysBlockHeaders>(h.block_hash, h.clone().into())?;
            }
            Ok(())
        })??;

        // Empty tree guard: the walk falls through to the by-hash DB lookup.
        let consensus = ConsensusConfig::testing();
        let block_tree_guard = dummy_block_tree_guard(&consensus);
        let (service_senders, mut receivers) = crate::test_helpers::build_test_service_senders();
        let guard_for_responder = block_tree_guard.clone();
        tokio::spawn(async move {
            while let Some(msg) = receivers.block_tree.recv().await {
                if let BlockTreeServiceMessage::GetBlockTreeReadGuard { response } = msg.inner {
                    let _ = response.send(guard_for_responder.clone());
                }
            }
        });

        let tx_header = DataTransactionHeader::default();
        let searching = || {
            HashMap::from([(
                tx_id,
                (
                    &tx_header,
                    TxInclusionState::Searching {
                        ledger_current: DataLedger::Publish,
                    },
                ),
            )])
        };

        // New walk depth (max(tx_anchor=2, block_tree=8) = 8): finds the prior Submit.
        let mut states = searching();
        get_previous_tx_inclusions(&mut states, &c, 8, &service_senders, &db).await?;
        assert!(
            matches!(
                states.get(&tx_id).map(|(_, s)| s),
                Some(TxInclusionState::Found {
                    ledger_current: (DataLedger::Publish, cur),
                    ledger_historical: (DataLedger::Submit, hist),
                }) if *cur == c.block_hash && *hist == b1.block_hash
            ),
            "new walk depth must find the prior Submit by-hash, got {:?}",
            states.get(&tx_id).map(|(_, s)| s),
        );

        // Old walk depth (tx_anchor_expiry_depth = 2 < depth 4): misses it.
        let mut states_old = searching();
        get_previous_tx_inclusions(&mut states_old, &c, 2, &service_senders, &db).await?;
        assert!(
            matches!(
                states_old.get(&tx_id).map(|(_, s)| s),
                Some(TxInclusionState::Searching {
                    ledger_current: DataLedger::Publish,
                })
            ),
            "old shallow walk must miss the prior Submit (regression marker), got {:?}",
            states_old.get(&tx_id).map(|(_, s)| s),
        );

        Ok(())
    }

    #[test]
    fn same_ledger_in_two_historical_blocks_is_marked_duplicate() -> eyre::Result<()> {
        let tx_id = H256::from_slice(&[8; 32]);
        let first_block_hash = BlockHash::from_slice(&[4; 32]);
        let second_block_hash = BlockHash::from_slice(&[5; 32]);
        let current_block_hash = BlockHash::from_slice(&[9; 32]);
        let tx = DataTransactionHeader::default();
        let mut tx_states = HashMap::from([(
            tx_id,
            (
                &tx,
                TxInclusionState::Searching {
                    ledger_current: DataLedger::Submit,
                },
            ),
        )]);

        process_block_ledgers_with_states(
            &[ledger_with_tx(DataLedger::Submit, tx_id)],
            first_block_hash,
            current_block_hash,
            &mut tx_states,
        )?;
        process_block_ledgers_with_states(
            &[ledger_with_tx(DataLedger::Submit, tx_id)],
            second_block_hash,
            current_block_hash,
            &mut tx_states,
        )?;

        assert!(matches!(
            tx_states.get(&tx_id).map(|(_, state)| state),
            Some(TxInclusionState::Duplicate {
                ledger_historical: (DataLedger::Submit, hash),
            }) if *hash == second_block_hash
        ));

        Ok(())
    }

    /// Pins the walk-depth derivation: the prevalidation prior-inclusion
    /// walk must cover `max(tx_anchor_expiry_depth, block_tree_depth)` so a
    /// promotion's prior Submit inside the reorg window is resolved by-hash (not
    /// via the branch-incorrect by-height fallback). A revert to just
    /// `tx_anchor_expiry_depth` (or to `min`) fails this test.
    #[test]
    fn prior_inclusion_walk_depth_covers_both_windows() {
        // Test-mode config, so the production `tx_anchor_expiry_depth <=
        // block_tree_depth` validator guard does not constrain the
        // tx_anchor > block_tree case below.
        fn config_with_depths(tx_anchor: u8, block_tree: u64) -> Config {
            let mut node_config = NodeConfig::testing();
            {
                let c = node_config.consensus.get_mut();
                c.mempool.tx_anchor_expiry_depth = tx_anchor;
                c.block_tree_depth = block_tree;
            }
            Config::new_with_random_peer_id(node_config)
        }

        // Production-shaped: the reorg window (block_tree_depth) is the binding term.
        assert_eq!(prior_inclusion_walk_depth(&config_with_depths(20, 50)), 50);
        // Degenerate (tx_anchor > tree): the duplicate-anchor window binds — `max`
        // (not `min`/just-tree) is required so every reachable duplicate is walked.
        assert_eq!(prior_inclusion_walk_depth(&config_with_depths(60, 50)), 60);
        // Equal: either reading is correct.
        assert_eq!(prior_inclusion_walk_depth(&config_with_depths(50, 50)), 50);
    }

    pub(super) struct TestContext {
        pub block_index: BlockIndex,
        pub miner_address: IrysAddress,
        pub epoch_snapshot: EpochSnapshot,
        pub partition_hash: H256,
        pub partition_assignment: PartitionAssignment,
        pub consensus_config: ConsensusConfig,
    }

    async fn init() -> (TempDir, TempDir, TestContext) {
        let data_dir = TempDirBuilder::new()
            .prefix("block_validation_tests")
            .build();
        let node_config = NodeConfig {
            consensus: irys_types::ConsensusOptions::Custom(ConsensusConfig {
                chunk_size: 32,
                num_chunks_in_partition: 100,
                ..ConsensusConfig::testing()
            }),
            base_directory: data_dir.path().to_path_buf(),
            ..NodeConfig::testing()
        };
        let config = Config::new_with_random_peer_id(node_config);

        let mut genesis_block = IrysBlockHeader::new_mock_header();
        genesis_block.height = 0;
        let chunk_size = 32;
        let node_config = NodeConfig::testing();
        let consensus_config = ConsensusConfig {
            chunk_size,
            num_chunks_in_partition: 10,
            num_chunks_in_recall_range: 2,
            num_partitions_per_slot: irys_types::ReplicaCount::new(1),
            entropy_packing_iterations: 1_000,
            block_migration_depth: 1,
            ..node_config.consensus_config()
        };

        let (commitments, initial_treasury) = add_genesis_commitments(&mut genesis_block, &config)
            .await
            .unwrap();
        genesis_block.treasury = initial_treasury;

        let arc_genesis = Arc::new(genesis_block.clone());
        let signer = config.irys_signer();
        let miner_address = signer.address();

        // Create epoch service with random miner address
        let _cache_dir = TempDirBuilder::new().build();
        let db = irys_database::DatabaseProvider::for_testing(data_dir.path(), _cache_dir.path())
            .expect("test db setup");
        let block_index = BlockIndex::new_for_testing(db);

        // Create an epoch snapshot for the genesis block
        let epoch_snapshot = EpochSnapshot::new(genesis_block, commitments, &config);
        info!("Genesis Epoch tasks complete.");

        let partition_hash = epoch_snapshot.ledgers.get_slots(DataLedger::Submit)[0].partitions[0];

        let genesis_sealed =
            SealedBlock::new_unchecked(Arc::clone(&arc_genesis), BlockTransactions::default());
        block_index
            .db()
            .update_eyre(|tx| BlockIndex::push_block(tx, &genesis_sealed, chunk_size))
            .expect("Failed to index genesis block");

        let partition_assignment = epoch_snapshot
            .get_data_partition_assignment(partition_hash)
            .expect("Expected to get partition assignment");

        debug!("Partition assignment {:?}", partition_assignment);

        (
            data_dir,
            _cache_dir,
            TestContext {
                block_index,
                miner_address,
                epoch_snapshot,
                partition_hash,
                partition_assignment,
                consensus_config,
            },
        )
    }

    #[tokio::test]
    async fn poa_test_3_complete_txs() {
        let (_tmp, _cache_tmp, mut context) = init().await;
        // Create a bunch of TX chunks
        let data_chunks = vec![
            vec![[0; 32], [1; 32], [2; 32]], // tx0
            vec![[3; 32], [4; 32], [5; 32]], // tx1
            vec![[6; 32], [7; 32], [8; 32]], // tx2
        ];

        // Create a bunch of signed TX from the chunks
        // Loop though all the data_chunks and create wrapper tx for them
        let signer = IrysSigner::random_signer(&context.consensus_config);
        let mut txs: Vec<DataTransaction> = Vec::new();

        for chunks in &data_chunks {
            let mut data: Vec<u8> = Vec::new();
            for chunk in chunks {
                data.extend_from_slice(chunk);
            }
            let tx = signer
                .create_transaction(data, H256::zero())
                .expect("Expected to create a transaction");
            let tx = signer
                .sign_transaction(tx)
                .expect("Expected to sign the transaction");
            txs.push(tx);
        }

        let chunk_size = context.consensus_config.chunk_size as usize;
        for poa_tx_num in 0..3 {
            for poa_chunk_num in 0..3 {
                let mut poa_chunk: Vec<u8> = data_chunks[poa_tx_num][poa_chunk_num].into();
                let poa_valid = poa_test(
                    &mut context,
                    &txs,
                    &mut poa_chunk,
                    poa_tx_num,
                    poa_chunk_num,
                    poa_tx_num * 3 + poa_chunk_num,
                    9,
                    chunk_size,
                );
                assert!(poa_valid.is_ok(), "PoA should be valid: {poa_valid:?}");
            }
        }
    }

    #[tokio::test]
    async fn poa_not_complete_last_chunk_test() {
        let (_tmp, _cache_tmp, mut context) = init().await;

        // Create a signed TX from the chunks
        let signer = IrysSigner::random_signer(&context.consensus_config);
        let mut txs: Vec<DataTransaction> = Vec::new();

        let data = vec![3; 40]; //32 + 8 last incomplete chunk
        let tx = signer
            .create_transaction(data.clone(), H256::zero())
            .expect("Expected to create a transaction");
        let tx = signer
            .sign_transaction(tx)
            .expect("Expected to sign the transaction");
        txs.push(tx);

        let poa_tx_num = 0;
        let chunk_size = context.consensus_config.chunk_size as usize;
        for poa_chunk_num in 0..2 {
            let mut poa_chunk: Vec<u8> = data[poa_chunk_num * (chunk_size)
                ..std::cmp::min((poa_chunk_num + 1) * chunk_size, data.len())]
                .to_vec();
            // Honest packing zero-pads the 8-byte tail to a whole chunk.
            poa_chunk.resize(chunk_size, 0);
            let poa_valid = poa_test(
                &mut context,
                &txs,
                &mut poa_chunk,
                poa_tx_num,
                poa_chunk_num,
                poa_chunk_num,
                2,
                chunk_size,
            );
            assert!(poa_valid.is_ok(), "PoA should be valid: {poa_valid:?}");
        }
    }

    /// The honest PoA for a 40-byte tx's 8-byte tail, at ledger offset 1.
    async fn tail_chunk_poa() -> (
        TempDir,
        TempDir,
        TestContext,
        IndexedSubmit,
        IndexedChunkPoa,
    ) {
        let (tmp, cache_tmp, mut context) = init().await;
        let built = index_submit_poas(&mut context, &[vec![3_u8; 40]]);
        let tail = built.poas[1].clone();
        assert_eq!(tail.block_offset, 1);
        assert!(validate_indexed_poa(&context, &built, &tail).is_ok());
        (tmp, cache_tmp, context, built, tail)
    }

    #[tokio::test]
    async fn poa_shorter_than_chunk_size_is_too_short() {
        let (_tmp, _cache_tmp, context, built, mut tail) = tail_chunk_poa().await;
        let chunk = tail.poa.chunk.as_mut().expect("packed chunk");
        // Keep the 8 data bytes. Only the zero padding is dropped.
        chunk.0.truncate(8);

        match validate_indexed_poa(&context, &built, &tail) {
            Err(PreValidationError::PoAChunkTooShort { expected, got }) => {
                assert_eq!(expected, 32);
                assert_eq!(got, 8);
            }
            other => panic!("expected PoAChunkTooShort, got {other:?}"),
        }
    }

    /// A short data chunk is invalid for every target. It is rejected before
    /// the owning header is read, so a missing header cannot make it a node
    /// fault.
    #[tokio::test]
    async fn poa_rejects_a_short_chunk_before_the_header_fetch() {
        use irys_database::tables::IrysBlockHeaders;
        use reth_db::transaction::DbTxMut as _;

        let (_tmp, _cache_tmp, context, built, mut tail) = tail_chunk_poa().await;
        context
            .block_index
            .db()
            .update_eyre(|tx| {
                tx.delete::<IrysBlockHeaders>(H256::zero(), None)?;
                Ok(())
            })
            .expect("delete the owning header");
        let chunk = tail.poa.chunk.as_mut().expect("packed chunk");
        chunk.0.truncate(8);

        match validate_indexed_poa(&context, &built, &tail) {
            Err(err @ PreValidationError::PoAChunkTooShort { expected, got }) => {
                assert_eq!((expected, got), (32, 8));
                assert!(!err.is_node_fault());
            }
            other => panic!("expected PoAChunkTooShort, got {other:?}"),
        }
    }

    /// Entropy is built from whole 32-byte hashes, so a chunk size that is not
    /// a multiple of 32 yields a shorter entropy chunk. Validation must reject
    /// the PoA, not panic on a data span longer than the chunk.
    #[tokio::test]
    async fn poa_with_entropy_shorter_than_the_chunk_is_rejected() {
        let (_tmp, _cache_tmp, mut context) = init().await;
        context.consensus_config.chunk_size = 48;
        let data = vec![0x33_u8; 48];
        let tx = sign_data_tx(
            &IrysSigner::random_signer(&context.consensus_config),
            data.clone(),
        );
        let headers = vec![tx.header.clone()];
        let (tx_root, tx_paths) = DataTransactionLedger::merklize_tx_root(&headers);
        let mut entropy = Vec::new();
        compute_entropy_chunk(
            context.miner_address,
            0,
            context.partition_hash.into(),
            context.consensus_config.entropy_packing_iterations,
            48,
            &mut entropy,
            context.consensus_config.chain_id,
        );
        assert_eq!(entropy.len(), 32);
        // A chunk as long as the entropy passes the length check.
        let mut packed = data[..32].to_vec();
        xor_vec_u8_arrays_in_place(&mut packed, &entropy);
        let poa = IndexedChunkPoa {
            tx_index: 0,
            chunk_index: 0,
            block_offset: 0,
            poa: PoaData {
                tx_path: Some(Base64(tx_paths[0].proof.clone())),
                data_path: Some(Base64(tx.proofs[0].proof.clone())),
                chunk: Some(Base64(packed)),
                ledger_id: Some(DataLedger::Submit.into()),
                partition_chunk_offset: 0,
                partition_hash: context.partition_hash,
            },
        };
        let built = index_headers_and_poas(&mut context, tx_root, &headers, vec![poa], 1);
        let poa = &built.poas[0];

        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            validate_indexed_poa(&context, &built, poa)
        }));
        match outcome {
            Ok(Err(PreValidationError::PoAChunkTooShort { expected, got })) => {
                assert_eq!((expected, got), (48, 32));
            }
            Ok(other) => panic!("expected PoAChunkTooShort, got {other:?}"),
            Err(_) => panic!("poa_is_valid panicked"),
        }
    }

    #[tokio::test]
    async fn poa_tail_padding_must_unpack_to_zero() {
        let (_tmp, _cache_tmp, context, built, mut tail) = tail_chunk_poa().await;
        let chunk = tail.poa.chunk.as_mut().expect("packed chunk");
        chunk.0[20] ^= 1;

        match validate_indexed_poa(&context, &built, &tail) {
            Err(PreValidationError::PoAChunkPaddingNotZero { span }) => assert_eq!(span, 8),
            other => panic!("expected PoAChunkPaddingNotZero, got {other:?}"),
        }
    }

    fn data_leaf_id(data_hash: &[u8; 32], max_byte: usize) -> [u8; 32] {
        use irys_types::Helpers as _;
        irys_types::hash_all_sha256(vec![data_hash, &max_byte.to_note_vec()])
    }

    fn data_leaf_proof(data_hash: &[u8; 32], max_byte: usize) -> Vec<u8> {
        use irys_types::Helpers as _;
        let mut proof = data_hash.to_vec();
        proof.extend(max_byte.to_note_vec());
        proof
    }

    /// Index one Submit tx whose author built its own data tree, `data_root`,
    /// with one PoA per chunk slot. Every PoA carries `data_path`.
    fn index_authored_data_tree(
        context: &mut TestContext,
        data_size: u64,
        data_root: [u8; 32],
        chunks: &[&[u8]],
        data_path: &[u8],
    ) -> IndexedSubmit {
        let mut header = DataTransactionHeader::new(&context.consensus_config);
        header.id = H256([0xA1; 32]);
        header.ledger_id = DataLedger::Submit as u32;
        header.data_size = data_size;
        header.data_root = H256(data_root);
        let (tx_root, tx_paths) =
            DataTransactionLedger::merklize_tx_root(std::slice::from_ref(&header));
        let poas = chunks
            .iter()
            .enumerate()
            .map(|(offset, chunk)| {
                let mut poa =
                    pack_chunk_poa(context, chunk, &tx_paths[0].proof, data_path, offset as u64);
                poa.chunk_index = offset;
                poa
            })
            .collect();
        index_headers_and_poas(
            context,
            tx_root,
            std::slice::from_ref(&header),
            poas,
            chunks.len() as u64,
        )
    }

    fn assert_data_leaf_rejected(result: Result<(), PreValidationError>, what: &str) {
        assert!(
            matches!(
                result,
                Err(PreValidationError::PoAChunkOffsetOutOfDataChunksBounds)
            ),
            "{what}: expected PoAChunkOffsetOutOfDataChunksBounds, got {result:?}"
        );
    }

    /// One data leaf spans the whole two-chunk tx, hashed over the first chunk.
    #[tokio::test]
    async fn poa_rejects_a_data_leaf_wider_than_its_chunk() {
        let (_tmp, _cache_tmp, mut context) = init().await;
        let chunk_len = context.consensus_config.chunk_size as usize;
        let first = vec![0xAB_u8; chunk_len];
        let data_size = chunk_len * 2;
        let leaf_hash = hash_sha256(&first);
        let built = index_authored_data_tree(
            &mut context,
            data_size as u64,
            data_leaf_id(&leaf_hash, data_size),
            &[&first, &first],
            &data_leaf_proof(&leaf_hash, data_size),
        );
        for poa in &built.poas {
            assert_data_leaf_rejected(
                validate_indexed_poa(&context, &built, poa),
                &format!("wide leaf at offset {}", poa.block_offset),
            );
        }
    }

    /// The branch pivot sits one byte past the left leaf's max, so the second
    /// chunk's first byte still resolves to the left leaf.
    #[tokio::test]
    async fn poa_rejects_a_data_leaf_behind_a_shifted_pivot() {
        use irys_types::Helpers as _;

        let (_tmp, _cache_tmp, mut context) = init().await;
        let chunk_len = context.consensus_config.chunk_size as usize;
        let first = vec![0x11_u8; chunk_len];
        let left_hash = hash_sha256(&first);
        let right_hash = hash_sha256(&vec![0x22_u8; chunk_len]);
        let pivot = chunk_len + 1;
        let left = data_leaf_id(&left_hash, chunk_len);
        let right = data_leaf_id(&right_hash, chunk_len * 2);
        let root = irys_types::hash_all_sha256(vec![&left, &right, &pivot.to_note_vec()]);
        let mut proof = left.to_vec();
        proof.extend(right);
        proof.extend(pivot.to_note_vec());
        proof.extend(data_leaf_proof(&left_hash, chunk_len));

        let built = index_authored_data_tree(
            &mut context,
            (chunk_len * 2) as u64,
            root,
            &[&first, &first],
            &proof,
        );
        assert_data_leaf_rejected(
            validate_indexed_poa(&context, &built, &built.poas[1]),
            "first chunk's leaf at the second chunk's offset",
        );
    }

    /// A zero-width leaf would check no chunk bytes at all.
    #[tokio::test]
    async fn poa_rejects_a_zero_width_data_leaf() {
        let (_tmp, _cache_tmp, mut context) = init().await;
        let chunk_len = context.consensus_config.chunk_size as usize;
        let empty_hash = hash_sha256(&[]);
        let built = index_authored_data_tree(
            &mut context,
            chunk_len as u64,
            data_leaf_id(&empty_hash, 0),
            &[&vec![0xFF_u8; chunk_len]],
            &data_leaf_proof(&empty_hash, 0),
        );
        assert_data_leaf_rejected(
            validate_indexed_poa(&context, &built, &built.poas[0]),
            "zero-width leaf",
        );
    }

    #[test]
    fn poa_chunk_longer_than_entropy_is_too_long() {
        let chunk = vec![0_u8; 33];
        let err = super::reject_poa_chunk_longer_than(&chunk, 33, 32).unwrap_err();
        assert!(matches!(
            err,
            PreValidationError::PoAChunkTooLong {
                chunk_size: 33,
                limit: 32,
                got: 33,
            }
        ));
    }

    /// The block index places every tx on a whole-chunk boundary
    /// (`BlockIndex::push_block` rounds each `data_size` up to a chunk), but
    /// the tx_root tree gives each tx a byte range of its raw `data_size`.
    /// Validation selects the tx by whole chunks and checks the tx_path at
    /// that tx's raw start plus the chunk's byte offset inside it. Here tx0
    /// is 40 bytes (chunks 0-1, 24 bytes of padding) and tx1 is 40 bytes
    /// (chunks 2-3, tree bytes 40..80). Every chunk validates, including
    /// offset 3, which a `block_chunk_offset * chunk_size` lookup places
    /// past the end of the tree.
    #[tokio::test]
    async fn poa_validates_every_chunk_after_an_unaligned_tx() {
        let (_tmp, _cache_tmp, mut context) = init().await;
        let data = [vec![3_u8; 40], vec![5_u8; 40]];
        let built = index_submit_poas(&mut context, &data);
        for poa in &built.poas {
            let result = validate_indexed_poa(&context, &built, poa);
            assert!(
                result.is_ok(),
                "PoA for tx {} chunk {} at offset {} should be valid: {result:?}",
                poa.tx_index,
                poa.chunk_index,
                poa.block_offset
            );
        }
    }

    /// Same 40-byte then 40-byte layout as
    /// [`poa_validates_every_chunk_after_an_unaligned_tx`], but the owning
    /// block is not migrated. It sits in the block tree only: the block index
    /// has no item at its height, and the consensus DB has no header for it.
    /// Bounds resolution therefore takes the block-tree fallback, and the
    /// chunk walk reads the sealed block's Submit transactions. Offset 3 is
    /// the chunk after the unaligned transaction.
    #[tokio::test]
    async fn poa_validates_unaligned_chunk_from_unmigrated_block() {
        let (_tmp, _cache_tmp, context) = init().await;
        let data = [vec![3_u8; 40], vec![5_u8; 40]];
        let seeded = seed_unmigrated_submit_block(&context, &data);

        assert_eq!(
            context.block_index.num_blocks(),
            1,
            "genesis stays the only indexed block"
        );
        assert!(
            context.block_index.get_item(seeded.height).is_none(),
            "owning block at height {} must not be in the block index",
            seeded.height
        );
        let stored_header = context
            .block_index
            .db()
            .view_eyre(|tx| irys_database::block_header_by_hash(tx, &seeded.parent_hash, false))
            .expect("to read the consensus DB");
        assert!(
            stored_header.is_none(),
            "owning block header must not be in the consensus DB"
        );
        assert_eq!(
            seeded
                .block_tree
                .read()
                .get_sealed_block(&seeded.parent_hash)
                .expect("owning block is sealed in the tree")
                .transactions()
                .get_ledger_txs(DataLedger::Submit)
                .len(),
            2,
            "the sealed block must carry both Submit transactions"
        );

        let shifted = seeded
            .poas
            .iter()
            .find(|poa| poa.block_offset == 3)
            .expect("offset 3 is the chunk after the unaligned tx");
        assert_eq!(shifted.tx_index, 1);
        assert_eq!(shifted.chunk_index, 1);

        let accepted = validate_tree_poa(&context, &seeded, shifted);
        assert!(
            accepted.is_ok(),
            "the chunk after the unaligned tx validates from the block tree: {accepted:?}"
        );
    }

    /// Two 1-byte txs put the next tx's chunk at ledger offset 2, while its
    /// tx_root leaf starts at byte 2. Every chunk validates. (The old byte
    /// lookup landed inside a different tx's leaf here, not past the tree's
    /// end as in the 40/40 layout.) A proof whose tx_path and data_path belong
    /// to a different tx than the chunk layout is rejected.
    #[tokio::test]
    async fn poa_accepts_one_byte_txs_and_rejects_a_foreign_proof() {
        let (_tmp, _cache_tmp, mut context) = init().await;
        let one_byte = [vec![3_u8; 1], vec![4_u8; 1], vec![5_u8; 32]];
        let built = index_submit_poas(&mut context, &one_byte);
        for poa in &built.poas {
            let result = validate_indexed_poa(&context, &built, poa);
            assert!(
                result.is_ok(),
                "tx {} chunk {} offset {} must validate: {result:?}",
                poa.tx_index,
                poa.chunk_index,
                poa.block_offset
            );
        }

        let (_tmp, _cache_tmp, mut context) = init().await;
        let data = [vec![1_u8; 40], vec![2_u8; 80]];
        let built = index_submit_poas(&mut context, &data);
        let tx0_chunk0 = built.poas.iter().find(|poa| poa.tx_index == 0).unwrap();
        let tx1_chunk0 = built.poas.iter().find(|poa| poa.tx_index == 1).unwrap();
        for (label, host, foreign) in [
            ("tx1 offset carrying tx0 proof", tx1_chunk0, tx0_chunk0),
            ("tx0 offset carrying tx1 proof", tx0_chunk0, tx1_chunk0),
        ] {
            let mut swapped = host.poa.clone();
            swapped.tx_path = foreign.poa.tx_path.clone();
            swapped.data_path = foreign.poa.data_path.clone();
            let result = validate_indexed_poa(
                &context,
                &built,
                &IndexedChunkPoa {
                    tx_index: host.tx_index,
                    chunk_index: host.chunk_index,
                    block_offset: host.block_offset,
                    poa: swapped,
                },
            );
            assert!(
                matches!(result, Err(PreValidationError::MerkleProofInvalid(_))),
                "{label} must be rejected, got {result:?}"
            );
        }
    }

    /// A proof buffer with no room for a leaf is invalid for every target. It
    /// is rejected before the owning tx headers are read, so a missing owning
    /// header cannot turn it into a node fault.
    #[tokio::test]
    async fn poa_rejects_an_empty_proof_before_the_header_fetch() {
        use irys_database::tables::IrysBlockHeaders;
        use reth_db::transaction::DbTxMut as _;

        let (_tmp, _cache_tmp, mut context) = init().await;
        let built = index_submit_poas(&mut context, &[vec![3_u8; 32]]);
        context
            .block_index
            .db()
            .update_eyre(|tx| {
                tx.delete::<IrysBlockHeaders>(H256::zero(), None)?;
                Ok(())
            })
            .expect("delete the owning header");

        let mut empty = built.poas[0].clone();
        empty.poa.tx_path = Some(Base64(Vec::new()));
        match validate_indexed_poa(&context, &built, &empty) {
            Err(err @ PreValidationError::MerkleProofInvalid(_)) => {
                assert!(err.to_string().contains("too short"), "{err}");
                assert!(!err.is_node_fault());
            }
            other => panic!("expected MerkleProofInvalid, got {other:?}"),
        }
    }

    /// A zero-size tx contributes no chunks and no bytes. The following tx
    /// keeps the chunk offset and the raw byte offset it would have had
    /// without the empty tx, and its PoA validates.
    #[tokio::test]
    async fn poa_skips_zero_size_tx() {
        let (_tmp, _cache_tmp, mut context) = init().await;
        let chunk_size = context.consensus_config.chunk_size as usize;
        let signer = IrysSigner::random_signer(&context.consensus_config);
        let left_bytes = vec![3_u8; chunk_size];
        let right_bytes = vec![5_u8; chunk_size];
        let left = sign_data_tx(&signer, left_bytes.clone());
        let right = sign_data_tx(&signer, right_bytes.clone());
        let mut zero = DataTransactionHeader::new(&context.consensus_config);
        zero.data_size = 0;
        zero.ledger_id = DataLedger::Submit as u32;
        let zero = zero.sign(&signer).expect("a zero-size header still signs");

        let headers = vec![left.header.clone(), zero, right.header.clone()];
        let (tx_root, tx_paths) = DataTransactionLedger::merklize_tx_root(&headers);
        let poas = vec![
            pack_chunk_poa(
                &context,
                &left_bytes,
                &tx_paths[0].proof,
                &left.proofs[0].proof,
                0,
            ),
            pack_chunk_poa(
                &context,
                &right_bytes,
                &tx_paths[2].proof,
                &right.proofs[0].proof,
                1,
            ),
        ];
        let built = index_headers_and_poas(&mut context, tx_root, &headers, poas, 2);
        for poa in &built.poas {
            let result = validate_indexed_poa(&context, &built, poa);
            assert!(
                result.is_ok(),
                "zero-size tx must not shift tx {} chunk {} (offset {}): {result:?}",
                poa.tx_index,
                poa.chunk_index,
                poa.block_offset
            );
        }
    }

    /// One entropy-packed chunk PoA, addressed by its place in the indexed block.
    #[derive(Clone)]
    struct IndexedChunkPoa {
        tx_index: usize,
        chunk_index: usize,
        /// Chunk offset of this PoA within the block (and, in slot 0, the ledger).
        block_offset: u64,
        poa: PoaData,
    }

    /// A single Submit block and the PoAs of every chunk it lays out.
    struct IndexedSubmit {
        /// Height of the indexed block. Bounds lookup is anchored here, the
        /// same way `poa_test` anchors on the block it just pushed.
        height: u64,
        poas: Vec<IndexedChunkPoa>,
    }

    fn sign_data_tx(signer: &IrysSigner, bytes: Vec<u8>) -> DataTransaction {
        let tx = signer
            .create_transaction(bytes, H256::zero())
            .expect("to create a data transaction");
        signer
            .sign_transaction(tx)
            .expect("to sign the data transaction")
    }

    /// Entropy-pack `chunk` at `block_offset` and wrap it as a Submit PoA.
    /// `chunk` is one chunk of raw tx bytes (shorter than `chunk_size` for a
    /// partial last chunk). The returned indices are placeholders; callers
    /// that care overwrite them.
    fn pack_chunk_poa(
        context: &TestContext,
        chunk: &[u8],
        tx_path: &[u8],
        data_path: &[u8],
        block_offset: u64,
    ) -> IndexedChunkPoa {
        let chunk_size = context.consensus_config.chunk_size as usize;
        // Honest packing zero-pads a short last chunk to `chunk_size`.
        let mut packed = chunk.to_vec();
        packed.resize(chunk_size, 0);
        let mut entropy_chunk = Vec::<u8>::with_capacity(chunk_size);
        compute_entropy_chunk(
            context.miner_address,
            block_offset,
            context.partition_hash.into(),
            context.consensus_config.entropy_packing_iterations,
            chunk_size,
            &mut entropy_chunk,
            context.consensus_config.chain_id,
        );
        xor_vec_u8_arrays_in_place(&mut packed, &entropy_chunk);
        IndexedChunkPoa {
            tx_index: 0,
            chunk_index: 0,
            block_offset,
            poa: PoaData {
                tx_path: Some(Base64(tx_path.to_vec())),
                data_path: Some(Base64(data_path.to_vec())),
                chunk: Some(Base64(packed)),
                ledger_id: Some(DataLedger::Submit.into()),
                partition_chunk_offset: u32::try_from(block_offset).expect("offset fits u32"),
                partition_hash: context.partition_hash,
            },
        }
    }

    /// Signed Submit transactions and one entropy-packed PoA per chunk.
    struct BuiltSubmitPoas {
        tx_root: H256,
        headers: Vec<DataTransactionHeader>,
        poas: Vec<IndexedChunkPoa>,
        /// Whole-chunk span of `headers`. One past the last `block_offset`.
        total_chunks: u64,
    }

    /// Sign each buffer and build a PoA for every chunk. Does not index the
    /// block or write it to the DB.
    fn build_submit_chunk_poas(context: &TestContext, data: &[Vec<u8>]) -> BuiltSubmitPoas {
        let signer = IrysSigner::random_signer(&context.consensus_config);
        let chunk_size = context.consensus_config.chunk_size as usize;
        let txs: Vec<DataTransaction> = data
            .iter()
            .cloned()
            .map(|bytes| sign_data_tx(&signer, bytes))
            .collect();
        let headers: Vec<DataTransactionHeader> = txs.iter().map(|tx| tx.header.clone()).collect();
        let (tx_root, tx_paths) = DataTransactionLedger::merklize_tx_root(&headers);

        let mut poas = Vec::new();
        let mut block_offset = 0_u64;
        for (tx_index, tx) in txs.iter().enumerate() {
            let tx_bytes = &data[tx_index];
            for chunk_index in 0..tx.proofs.len() {
                let start = chunk_index * chunk_size;
                let end = (start + chunk_size).min(tx_bytes.len());
                let mut built = pack_chunk_poa(
                    context,
                    &tx_bytes[start..end],
                    &tx_paths[tx_index].proof,
                    &tx.proofs[chunk_index].proof,
                    block_offset,
                );
                built.tx_index = tx_index;
                built.chunk_index = chunk_index;
                poas.push(built);
                block_offset += 1;
            }
        }
        BuiltSubmitPoas {
            tx_root,
            headers,
            poas,
            total_chunks: block_offset,
        }
    }

    /// Sign each buffer, lay the txs out as one Submit block, and build a PoA
    /// for every chunk of every tx.
    fn index_submit_poas(context: &mut TestContext, data: &[Vec<u8>]) -> IndexedSubmit {
        let built = build_submit_chunk_poas(context, data);
        index_headers_and_poas(
            context,
            built.tx_root,
            &built.headers,
            built.poas,
            built.total_chunks,
        )
    }

    /// Index one Submit block from headers that are already signed and from
    /// PoAs that are already packed. `total_chunks` is the whole-chunk span
    /// of `headers` (zero-size txs add nothing).
    fn index_headers_and_poas(
        context: &mut TestContext,
        tx_root: H256,
        headers: &[DataTransactionHeader],
        poas: Vec<IndexedChunkPoa>,
        total_chunks: u64,
    ) -> IndexedSubmit {
        let height = context.block_index.num_blocks();
        let data_tx_ids = headers
            .iter()
            .map(|header| header.id)
            .collect::<Vec<H256>>();
        let block_poa = poas
            .first()
            .map(|built| built.poa.clone())
            .unwrap_or_default();

        let irys_block = IrysBlockHeader::V1(IrysBlockHeaderV1 {
            height,
            reward_address: context.miner_address,
            poa: block_poa,
            block_hash: H256::zero(),
            previous_block_hash: H256::zero(),
            previous_cumulative_diff: U256::from(4000),
            miner_address: context.miner_address,
            signature: Signature::test_signature().into(),
            timestamp: UnixTimestampMs::from_millis(1000),
            data_ledgers: vec![
                DataTransactionLedger {
                    ledger_id: DataLedger::Publish.into(),
                    tx_root: H256::zero(),
                    tx_ids: H256List(Vec::new()),
                    total_chunks: 0,
                    expires: None,
                    proofs: None,
                    required_proof_count: Some(1),
                },
                DataTransactionLedger {
                    ledger_id: DataLedger::Submit.into(),
                    tx_root,
                    tx_ids: H256List(data_tx_ids),
                    total_chunks,
                    expires: Some(1622543200),
                    proofs: None,
                    required_proof_count: None,
                },
            ],
            ..IrysBlockHeaderV1::default()
        });

        let block_txs = BlockTransactions {
            data_txs: HashMap::from([(DataLedger::Submit, headers.to_vec())]),
            ..Default::default()
        };
        let sealed = SealedBlock::new_unchecked(Arc::new(irys_block.clone()), block_txs);
        context
            .block_index
            .db()
            .update_eyre(|tx| {
                BlockIndex::push_block(tx, &sealed, context.consensus_config.chunk_size)
            })
            .expect("to index the data block");

        // `push_block` writes the index only. The data-ledger PoA path reads
        // the owning header and its tx headers from the DB.
        context
            .block_index
            .db()
            .update_eyre(|tx| {
                irys_database::insert_block_header(tx, &irys_block)?;
                for header in headers {
                    irys_database::insert_tx_header(tx, header)?;
                }
                Ok(())
            })
            .expect("to persist the owning block header and tx headers");

        let block_index_guard = BlockIndexReadGuard::new(context.block_index.clone());
        let bounds = block_index_guard
            .read()
            .get_block_bounds(DataLedger::Submit, LedgerChunkOffset::from(0))
            .expect("indexed block bounds");
        assert_eq!(bounds.start_chunk_offset, 0);
        assert_eq!(bounds.end_chunk_offset, total_chunks);

        IndexedSubmit { height, poas }
    }

    fn validate_indexed_poa(
        context: &TestContext,
        built: &IndexedSubmit,
        poa: &IndexedChunkPoa,
    ) -> Result<(), PreValidationError> {
        let block_index_guard = BlockIndexReadGuard::new(context.block_index.clone());
        let block_tree_guard = dummy_block_tree_guard(&context.consensus_config);
        // Slot 0: the ledger offset equals the offset inside the block.
        let ledger_chunk_offset = context.partition_assignment.slot_index.expect("slot index")
            as u64
            * context.consensus_config.num_chunks_in_partition
            + poa.block_offset;
        assert_eq!(ledger_chunk_offset, poa.block_offset);
        poa_is_valid(
            &poa.poa,
            &block_index_guard,
            &block_tree_guard,
            context.block_index.db(),
            H256::zero(),
            built.height,
            &context.epoch_snapshot,
            &context.consensus_config,
            &context.miner_address,
            built.height + 1,
        )
    }

    /// Repack `template` at `iterations`. Paths and offset stay. The caller's
    /// consensus iteration count is restored, so validation still sees it.
    fn poa_packed_at(
        context: &mut TestContext,
        template: &IndexedChunkPoa,
        raw: &[u8],
        iterations: u32,
    ) -> IndexedChunkPoa {
        let saved = context.consensus_config.entropy_packing_iterations;
        context.consensus_config.entropy_packing_iterations = iterations;
        let tx_path = template.poa.tx_path.as_ref().expect("tx path").0.clone();
        let data_path = template
            .poa
            .data_path
            .as_ref()
            .expect("data path")
            .0
            .clone();
        let built = pack_chunk_poa(context, raw, &tx_path, &data_path, template.block_offset);
        context.consensus_config.entropy_packing_iterations = saved;
        built
    }

    /// A data PoA is valid only for the packing stamped on its assignment.
    /// The active Fission count and the global legacy count are different
    /// values. A chunk packed at either of them must not validate.
    #[tokio::test]
    async fn data_poa_uses_assignment_packing() {
        use irys_types::hardfork_config::Fission;
        use irys_types::partition_packing::PartitionPacking;
        use irys_types::partition_resize::PartitionResizeState;

        // Three counts in one snapshot. The stamp is the only one that validates.
        const STAMP: u32 = 3;
        const ACTIVE: u32 = 5;
        const GLOBAL: u32 = 2;

        let (_tmp, _cache_tmp, mut context) = init().await;
        let partition_hash = context.partition_hash;
        let stamp = PartitionPacking::Sha256Matrix { iterations: STAMP };
        let assignment = context
            .epoch_snapshot
            .partition_assignments
            .data_partitions
            .get_mut(&partition_hash)
            .expect("submit partition is a data assignment");
        assignment.packing = stamp;
        context.partition_assignment.packing = stamp;

        let peer_id = context.epoch_snapshot.config.peer_id();
        let mut node_config = context.epoch_snapshot.config.node_config.clone();
        node_config.consensus.get_mut().entropy_packing_iterations = GLOBAL;
        context.epoch_snapshot.config = Config::new(node_config, peer_id);
        let partition_chunks = context.epoch_snapshot.partition_chunks();
        // `partition_resize` is set, so `active_partition_packing` returns ACTIVE,
        // not the global legacy count.
        context.epoch_snapshot.partition_resize = Some(PartitionResizeState {
            params: Fission {
                activation_timestamp: UnixTimestamp::from_secs(0),
                partition_chunks,
                recall_chunks: 2,
                target_ingress_bytes_per_second: 32,
                minimum_partition_ids: 0,
                entropy_packing_iterations: ACTIVE,
                activation_difficulty: None,
            },
            activation_height: 4,
            activation_hash: H256::repeat_byte(0xA1),
            sampling_origin: 0,
            preserved_id_floor: 0,
            reference_partition_chunks: partition_chunks,
        });
        let active = context.epoch_snapshot.active_partition_packing();
        assert_eq!(
            active,
            PartitionPacking::Sha256Matrix { iterations: ACTIVE }
        );
        assert_ne!(stamp, active);

        let raw = vec![0x11_u8; context.consensus_config.chunk_size as usize];
        context.consensus_config.entropy_packing_iterations = STAMP;
        let built = index_submit_poas(&mut context, std::slice::from_ref(&raw));
        context.consensus_config.entropy_packing_iterations = GLOBAL;
        let global = PartitionPacking::legacy(&context.consensus_config);
        assert_eq!(
            PartitionPacking::legacy(&context.epoch_snapshot.config.consensus),
            global
        );
        assert_ne!(stamp, global);
        assert_ne!(active, global);

        let packed_active = poa_packed_at(&mut context, &built.poas[0], &raw, ACTIVE);
        let packed_global = poa_packed_at(&mut context, &built.poas[0], &raw, GLOBAL);
        let with_stamp = validate_indexed_poa(&context, &built, &built.poas[0]);
        let with_active = validate_indexed_poa(&context, &built, &packed_active);
        let with_global = validate_indexed_poa(&context, &built, &packed_global);

        assert!(
            with_stamp.is_ok(),
            "assignment stamp must validate: stamp {with_stamp:?}; active {with_active:?}; global {with_global:?}"
        );
        assert!(
            matches!(
                with_active,
                Err(PreValidationError::PoAChunkHashMismatch { .. })
            ),
            "active Fission packing must not validate: {with_active:?}"
        );
        assert!(
            matches!(
                with_global,
                Err(PreValidationError::PoAChunkHashMismatch { .. })
            ),
            "global legacy packing must not validate: {with_global:?}"
        );
    }

    /// Submit block that lives only in the block tree. `height` is absent from
    /// the block index. `parent_hash` is the sealed block `poa_is_valid` anchors
    /// on, so the bounds walk and the owning-tx walk both read this block.
    struct TreeSubmit {
        height: u64,
        parent_hash: BlockHash,
        block_tree: BlockTreeReadGuard,
        poas: Vec<IndexedChunkPoa>,
    }

    /// Put one Submit block in a block tree and leave it out of the block index
    /// and the consensus DB. The tree's genesis is a signed empty block. The
    /// data block's previous hash points at that genesis, and its Submit ledger
    /// carries `data` in order.
    fn seed_unmigrated_submit_block(context: &TestContext, data: &[Vec<u8>]) -> TreeSubmit {
        use irys_testing_utils::IrysBlockHeaderTestExt as _;

        let built = build_submit_chunk_poas(context, data);
        // The next height after the indexed genesis. This test never pushes it.
        let height = context.block_index.num_blocks();

        let mut genesis = IrysBlockHeader::new_mock_header();
        genesis.height = 0;
        genesis.test_sign();
        let genesis_hash = genesis.block_hash;

        let mut tree = BlockTree::new(&genesis, context.consensus_config.clone());
        let commitment_snapshot = tree
            .get_commitment_snapshot(&genesis_hash)
            .expect("genesis commitment snapshot");
        let epoch_snapshot = tree
            .get_epoch_snapshot(&genesis_hash)
            .expect("genesis epoch snapshot");
        let ema_snapshot = tree
            .get_ema_snapshot(&genesis_hash)
            .expect("genesis ema snapshot");

        // Distinct from the indexed genesis, whose hash is zero.
        let block_hash = H256::from([0xB1; 32]);
        let data_tx_ids = built
            .headers
            .iter()
            .map(|header| header.id)
            .collect::<Vec<H256>>();
        let header = IrysBlockHeader::V1(IrysBlockHeaderV1 {
            height,
            block_hash,
            previous_block_hash: genesis_hash,
            reward_address: context.miner_address,
            miner_address: context.miner_address,
            signature: Signature::test_signature().into(),
            timestamp: UnixTimestampMs::from_millis(1000),
            data_ledgers: vec![
                DataTransactionLedger {
                    ledger_id: DataLedger::Publish.into(),
                    tx_root: H256::zero(),
                    tx_ids: H256List(Vec::new()),
                    total_chunks: 0,
                    expires: None,
                    proofs: None,
                    required_proof_count: Some(1),
                },
                DataTransactionLedger {
                    ledger_id: DataLedger::Submit.into(),
                    tx_root: built.tx_root,
                    tx_ids: H256List(data_tx_ids),
                    total_chunks: built.total_chunks,
                    expires: Some(1622543200),
                    proofs: None,
                    required_proof_count: None,
                },
            ],
            ..IrysBlockHeaderV1::default()
        });
        let block_txs = BlockTransactions {
            data_txs: HashMap::from([(DataLedger::Submit, built.headers)]),
            ..Default::default()
        };
        let sealed = Arc::new(SealedBlock::new_unchecked(Arc::new(header), block_txs));
        tree.add_block(&sealed, commitment_snapshot, epoch_snapshot, ema_snapshot)
            .expect("unmigrated submit block enters the block tree");

        TreeSubmit {
            height,
            parent_hash: block_hash,
            block_tree: BlockTreeReadGuard::new(Arc::new(RwLock::new(tree))),
            poas: built.poas,
        }
    }

    fn validate_tree_poa(
        context: &TestContext,
        seeded: &TreeSubmit,
        poa: &IndexedChunkPoa,
    ) -> Result<(), PreValidationError> {
        let block_index_guard = BlockIndexReadGuard::new(context.block_index.clone());
        // Slot 0: the ledger offset equals the offset inside the block.
        let ledger_chunk_offset = context.partition_assignment.slot_index.expect("slot index")
            as u64
            * context.consensus_config.num_chunks_in_partition
            + poa.block_offset;
        assert_eq!(ledger_chunk_offset, poa.block_offset);
        poa_is_valid(
            &poa.poa,
            &block_index_guard,
            &seeded.block_tree,
            context.block_index.db(),
            seeded.parent_hash,
            seeded.height,
            &context.epoch_snapshot,
            &context.consensus_config,
            &context.miner_address,
            seeded.height + 1,
        )
    }

    fn poa_test(
        context: &mut TestContext,
        txs: &[DataTransaction],
        #[expect(
            clippy::ptr_arg,
            reason = "we need to clone this so it needs to be a Vec"
        )]
        poa_chunk: &mut Vec<u8>,
        poa_tx_num: usize,
        poa_chunk_num: usize,
        poa_offset: usize,
        total_chunks_in_tx: usize,
        chunk_size: usize,
    ) -> Result<(), PreValidationError> {
        // Initialize genesis block at height 0
        let height = context.block_index.num_blocks();

        let mut entropy_chunk = Vec::<u8>::with_capacity(chunk_size);
        compute_entropy_chunk(
            context.miner_address,
            poa_offset as u64,
            context.partition_hash.into(),
            context.consensus_config.entropy_packing_iterations,
            chunk_size,
            &mut entropy_chunk,
            context.consensus_config.chain_id,
        );

        xor_vec_u8_arrays_in_place(poa_chunk, &entropy_chunk);

        // Create vectors of tx headers and txids
        let tx_headers: Vec<DataTransactionHeader> =
            txs.iter().map(|tx| tx.header.clone()).collect();

        let data_tx_ids = tx_headers.iter().map(|h| h.id).collect::<Vec<H256>>();

        let (tx_root, tx_path) = DataTransactionLedger::merklize_tx_root(&tx_headers);

        let poa = PoaData {
            tx_path: Some(Base64(tx_path[poa_tx_num].proof.clone())),
            data_path: Some(Base64(txs[poa_tx_num].proofs[poa_chunk_num].proof.clone())),
            chunk: Some(Base64(poa_chunk.clone())),
            ledger_id: Some(DataLedger::Submit.into()),
            partition_chunk_offset: poa_offset.try_into().expect("Value exceeds u32::MAX"),

            partition_hash: context.partition_hash,
        };

        // Create a block from the tx
        let irys_block = IrysBlockHeader::V1(IrysBlockHeaderV1 {
            height,
            reward_address: context.miner_address,
            poa: poa.clone(),
            block_hash: H256::zero(),
            previous_block_hash: H256::zero(),
            previous_cumulative_diff: U256::from(4000),
            miner_address: context.miner_address,
            signature: Signature::test_signature().into(),
            timestamp: UnixTimestampMs::from_millis(1000),
            data_ledgers: vec![
                // Permanent Publish Ledger
                DataTransactionLedger {
                    ledger_id: DataLedger::Publish.into(),
                    tx_root: H256::zero(),
                    tx_ids: H256List(Vec::new()),
                    total_chunks: 0,
                    expires: None,
                    proofs: None,
                    required_proof_count: Some(1),
                },
                // Term Submit Ledger
                DataTransactionLedger {
                    ledger_id: DataLedger::Submit.into(),
                    tx_root,
                    tx_ids: H256List(data_tx_ids),
                    total_chunks: total_chunks_in_tx as u64,
                    expires: Some(1622543200),
                    proofs: None,
                    required_proof_count: None,
                },
            ],
            ..IrysBlockHeaderV1::default()
        });

        // Migrate block into the block index
        let block_txs = BlockTransactions {
            data_txs: HashMap::from([(DataLedger::Submit, tx_headers)]),
            ..Default::default()
        };
        let sealed = SealedBlock::new_unchecked(Arc::new(irys_block.clone()), block_txs);
        context
            .block_index
            .db()
            .update_eyre(|tx| {
                BlockIndex::push_block(tx, &sealed, context.consensus_config.chunk_size)
            })
            .expect("Failed to index second block");

        // The data-ledger PoA branch recovers the recall chunk's owning tx (and its
        // data_root) by fetching the owning block header + tx headers from the DB.
        // `push_block` only writes the block index, so persist the header and tx
        // headers here too.
        context
            .block_index
            .db()
            .update_eyre(|tx| {
                irys_database::insert_block_header(tx, &irys_block)?;
                for th in txs.iter().map(|t| &t.header) {
                    irys_database::insert_tx_header(tx, th)?;
                }
                Ok(())
            })
            .expect("Failed to persist owning block header + tx headers for PoA lookup");

        let block_index_guard = BlockIndexReadGuard::new(context.block_index.clone());

        let ledger_chunk_offset = context
            .partition_assignment
            .slot_index
            .expect("Expected to have a slot index in the assignment")
            as u64
            * context.consensus_config.num_chunks_in_partition
            + poa_offset as u64;

        assert_eq!(
            ledger_chunk_offset, poa_offset as u64,
            "ledger_chunk_offset mismatch"
        );

        // ledger data -> block
        let bb = block_index_guard
            .read()
            .get_block_bounds(
                DataLedger::Submit,
                LedgerChunkOffset::from(ledger_chunk_offset),
            )
            .expect("expected valid block bounds");
        info!("block bounds: {:?}", bb);

        assert_eq!(bb.start_chunk_offset, 0, "start_chunk_offset should be 0");
        assert_eq!(
            bb.end_chunk_offset, total_chunks_in_tx as u64,
            "end_chunk_offset should be 9, tx has 9 chunks"
        );

        // Parent-anchored pre-check: the indexed block sits at `height`
        // (just pushed above), so anchoring on its height lets the
        // pre-check use the same view of total_chunks the rest of the
        // test exercises (the chunks the PoA references were committed
        // by this block). The block_tree fallback in `poa_is_valid` is
        // unreachable here because `height` is in `block_index`; the dummy
        // guard exists only to satisfy the signature.
        let block_tree_guard = dummy_block_tree_guard(&context.consensus_config);
        poa_is_valid(
            &poa,
            &block_index_guard,
            &block_tree_guard,
            context.block_index.db(),
            H256::zero(),
            height,
            &context.epoch_snapshot,
            &context.consensus_config,
            &context.miner_address,
            0,
        )
    }

    #[tokio::test]
    async fn poa_does_not_allow_modified_leaves() {
        let (_tmp, _cache_tmp, mut context) = init().await;
        // Create a bunch of TX chunks
        let data_chunks = vec![
            vec![[0; 32], [1; 32], [2; 32]], // tx0
            vec![[3; 32], [4; 32], [5; 32]], // tx1
            vec![[6; 32], [7; 32], [8; 32]], // tx2
        ];

        // Create a bunch of signed TX from the chunks
        // Loop though all the data_chunks and create wrapper tx for them
        let signer = IrysSigner::random_signer(&context.consensus_config);
        let mut txs: Vec<DataTransaction> = Vec::new();

        for chunks in &data_chunks {
            let mut data: Vec<u8> = Vec::new();
            for chunk in chunks {
                data.extend_from_slice(chunk);
            }
            let tx = signer
                .create_transaction(data, H256::zero())
                .expect("Expected to create a transaction");
            let tx = signer
                .sign_transaction(tx)
                .expect("Expected to sign the transaction");
            txs.push(tx);
        }

        let chunk_size = context.consensus_config.chunk_size as usize;
        for poa_tx_num in 0..3 {
            for poa_chunk_num in 0..3 {
                let mut poa_chunk: Vec<u8> = data_chunks[poa_tx_num][poa_chunk_num].into();
                test_poa_with_malicious_merkle_data(
                    &mut context,
                    &txs,
                    &mut poa_chunk,
                    poa_tx_num,
                    poa_chunk_num,
                    9,
                    chunk_size,
                );
            }
        }
    }

    fn test_poa_with_malicious_merkle_data(
        context: &mut TestContext,
        txs: &[DataTransaction],
        #[expect(
            clippy::ptr_arg,
            reason = "we need to clone this so it needs to be a Vec"
        )]
        poa_chunk: &mut Vec<u8>,
        poa_tx_num: usize,
        poa_chunk_num: usize,
        total_chunks_in_tx: usize,
        chunk_size: usize,
    ) {
        // Initialize genesis block at height 0
        let height = context.block_index.num_blocks();

        let mut entropy_chunk = Vec::<u8>::with_capacity(chunk_size);
        compute_entropy_chunk(
            context.miner_address,
            (poa_tx_num * 3 /* tx's size in chunks */  + poa_chunk_num) as u64,
            context.partition_hash.into(),
            context.consensus_config.entropy_packing_iterations,
            chunk_size,
            &mut entropy_chunk,
            context.consensus_config.chain_id,
        );

        xor_vec_u8_arrays_in_place(poa_chunk, &entropy_chunk);

        // Create vectors of tx headers and txids
        let tx_headers: Vec<DataTransactionHeader> =
            txs.iter().map(|tx| tx.header.clone()).collect();

        let data_tx_ids = tx_headers.iter().map(|h| h.id).collect::<Vec<H256>>();

        let (tx_root, tx_path) = DataTransactionLedger::merklize_tx_root(&tx_headers);

        // Hacked data: DEADBEEF (but padded to chunk_size for proper entropy packing)
        let mut hacked_data = vec![0xde, 0xad, 0xbe, 0xef];
        hacked_data.resize(chunk_size, 0); // Pad to chunk_size like normal chunks

        // Calculate what the hash SHOULD BE after entropy packing
        let mut entropy_chunk = Vec::<u8>::with_capacity(chunk_size);
        compute_entropy_chunk(
            context.miner_address,
            (poa_tx_num * 3 + poa_chunk_num) as u64,
            context.partition_hash.into(),
            context.consensus_config.entropy_packing_iterations,
            chunk_size,
            &mut entropy_chunk,
            context.consensus_config.chain_id,
        );

        // Apply entropy packing to our hacked data to see what it becomes
        let mut entropy_packed_hacked = hacked_data.clone();
        xor_vec_u8_arrays_in_place(&mut entropy_packed_hacked, &entropy_chunk);

        // Trim to actual data size for hash calculation (chunk_size might be larger)
        let trimmed_hacked = &entropy_packed_hacked[0..hacked_data.len().min(chunk_size)];
        let entropy_packed_hash = hash_sha256(trimmed_hacked);

        // Calculate the correct offset for this chunk position
        let chunk_start_offset = poa_tx_num * 3 * 32 + poa_chunk_num * 32; // Each chunk is 32 bytes
        let chunk_end_offset = chunk_start_offset + hacked_data.len().min(32); // This chunk's end

        // Create fake leaf proof with the entropy-packed hash and correct offset
        let mut hacked_data_path = txs[poa_tx_num].proofs[poa_chunk_num].proof.clone();
        let hacked_data_path_len = hacked_data_path.len();
        if hacked_data_path_len < 64 {
            hacked_data_path.resize(64, 0);
        }

        // Overwrite last 64 bytes (LeafProof structure)
        let start = hacked_data_path.len() - 64;

        // 32 bytes: entropy-packed hash (what PoA validation expects to see)
        hacked_data_path[start..start + 32].copy_from_slice(&entropy_packed_hash);

        // 24 bytes: notepad (NOTE_SIZE - 8 = 32 - 8 = 24)
        for i in 0..24 {
            hacked_data_path[start + 32 + i] = 0;
        }

        // 8 bytes: offset as big-endian u64
        let offset_bytes = (chunk_end_offset as u64).to_be_bytes();
        hacked_data_path[start + 56..start + 64].copy_from_slice(&offset_bytes);

        debug!("Hacked attack:");
        debug!("  Original data: {:?}", &hacked_data[0..4]);
        debug!("  Entropy-packed hash: {:?}", &entropy_packed_hash[..4]);
        debug!("  Chunk offset: {}", chunk_end_offset);

        let poa = PoaData {
            tx_path: Some(Base64(tx_path[poa_tx_num].proof.clone())),
            data_path: Some(Base64(hacked_data_path.clone())),
            chunk: Some(Base64(hacked_data.clone())), // Use RAW data, PoA validation will entropy-pack it
            ledger_id: Some(DataLedger::Submit.into()),
            partition_chunk_offset: (poa_tx_num * 3 /* 3 chunks in each tx */ + poa_chunk_num)
                .try_into()
                .expect("Value exceeds u32::MAX"),

            partition_hash: context.partition_hash,
        };

        // Create a block from the tx
        let irys_block = IrysBlockHeader::V1(IrysBlockHeaderV1 {
            height,
            reward_address: context.miner_address,
            poa: poa.clone(),
            block_hash: H256::zero(),
            previous_block_hash: H256::zero(),
            previous_cumulative_diff: U256::from(4000),
            miner_address: context.miner_address,
            signature: Signature::test_signature().into(),
            timestamp: UnixTimestampMs::from_millis(1000),
            data_ledgers: vec![
                // Permanent Publish Ledger
                DataTransactionLedger {
                    ledger_id: DataLedger::Publish.into(),
                    tx_root: H256::zero(),
                    tx_ids: H256List(Vec::new()),
                    total_chunks: 0,
                    expires: None,
                    proofs: None,
                    required_proof_count: Some(1),
                },
                // Term Submit Ledger
                DataTransactionLedger {
                    ledger_id: DataLedger::Submit.into(),
                    tx_root,
                    tx_ids: H256List(data_tx_ids),
                    total_chunks: 9,
                    expires: Some(1622543200),
                    proofs: None,
                    required_proof_count: None,
                },
            ],
            ..IrysBlockHeaderV1::default()
        });

        // Migrate block into the block index
        let block_txs = BlockTransactions {
            data_txs: HashMap::from([(DataLedger::Submit, tx_headers)]),
            ..Default::default()
        };
        let sealed = SealedBlock::new_unchecked(Arc::new(irys_block.clone()), block_txs);
        context
            .block_index
            .db()
            .update_eyre(|tx| {
                BlockIndex::push_block(tx, &sealed, context.consensus_config.chunk_size)
            })
            .expect("Failed to index second block");

        // The data-ledger PoA branch recovers the recall chunk's owning tx (and its
        // data_root) by fetching the owning block header + tx headers from the DB.
        // `push_block` only writes the block index, so persist the header and tx
        // headers here too.
        context
            .block_index
            .db()
            .update_eyre(|tx| {
                irys_database::insert_block_header(tx, &irys_block)?;
                for th in txs.iter().map(|t| &t.header) {
                    irys_database::insert_tx_header(tx, th)?;
                }
                Ok(())
            })
            .expect("Failed to persist owning block header + tx headers for PoA lookup");

        let block_index_guard = BlockIndexReadGuard::new(context.block_index.clone());

        let ledger_chunk_offset = context
            .partition_assignment
            .slot_index
            .expect("Expected to get slot index") as u64
            * context.consensus_config.num_chunks_in_partition
            + (poa_tx_num * 3 /* 3 chunks in each tx */ + poa_chunk_num) as u64;

        assert_eq!(
            ledger_chunk_offset,
            (poa_tx_num * 3 /* 3 chunks in each tx */ + poa_chunk_num) as u64,
            "ledger_chunk_offset mismatch"
        );

        // ledger data -> block
        let bb = block_index_guard
            .read()
            .get_block_bounds(
                DataLedger::Submit,
                LedgerChunkOffset::from(ledger_chunk_offset),
            )
            .expect("expected valid block bounds");
        info!("block bounds: {:?}", bb);

        assert_eq!(bb.start_chunk_offset, 0, "start_chunk_offset should be 0");
        assert_eq!(
            bb.end_chunk_offset, total_chunks_in_tx as u64,
            "end_chunk_offset should be 9, tx has 9 chunks"
        );

        // See parent-anchor comment in `poa_test`: use the just-pushed
        // block's height so the pre-check sees the same `total_chunks`
        // the rest of the assertions exercise. The block_tree fallback in
        // `poa_is_valid` is unreachable here because `height` is in
        // `block_index`; the dummy guard exists only to satisfy the signature.
        let block_tree_guard = dummy_block_tree_guard(&context.consensus_config);
        let poa_valid = poa_is_valid(
            &poa,
            &block_index_guard,
            &block_tree_guard,
            context.block_index.db(),
            H256::zero(),
            height,
            &context.epoch_snapshot,
            &context.consensus_config,
            &context.miner_address,
            0,
        );

        match poa_valid {
            Err(PreValidationError::PoAChunkHashMismatch {
                ledger_id,
                ledger_chunk_offset,
                expected,
                got,
            }) => {
                assert!(ledger_id.is_some(), "expected ledger_id context");
                assert!(
                    ledger_chunk_offset.is_some(),
                    "expected ledger_chunk_offset context"
                );
                assert_ne!(expected, got, "expected and got hashes should differ");
            }
            Err(PreValidationError::MerkleProofInvalid(msg)) => {
                assert!(
                    msg.contains("hash mismatch"),
                    "expected hash mismatch merkle proof error, got: {}",
                    msg
                );
            }
            Err(other) => panic!(
                "expected PoAChunkHashMismatch or MerkleProofInvalid, got {:?}",
                other
            ),
            Ok(_) => panic!("expected invalid PoA, but validation succeeded"),
        }
    }

    #[test]
    /// unit test for acceptable block clock drift into future
    fn test_timestamp_is_valid_future() {
        let consensus_config = ConsensusConfig::testing();
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis();
        let future_ts = now_ms + consensus_config.max_future_timestamp_drift_millis - 1_000; // MAX DRIFT - 1 seconds in the future
        let previous_ts = now_ms - 10_000;
        let result = timestamp_is_valid(
            future_ts,
            previous_ts,
            consensus_config.max_future_timestamp_drift_millis,
        );
        // Expect an error due to block timestamp being too far in the future
        assert!(
            result.is_ok(),
            "Expected acceptable for future timestamp drift"
        );
    }

    #[test]
    /// unit test for block clock drift into past
    fn test_timestamp_is_valid_past() {
        let consensus_config = ConsensusConfig::testing();
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis();
        let block_ts = now_ms - consensus_config.max_future_timestamp_drift_millis - 1_000; // MAX DRIFT + 1 seconds in the past
        let previous_ts = now_ms - 60_000;
        let result = timestamp_is_valid(
            block_ts,
            previous_ts,
            consensus_config.max_future_timestamp_drift_millis,
        );
        // Expect an no error when block timestamp being too far in the past
        assert!(
            result.is_ok(),
            "Expected no error due to past timestamp drift"
        );
    }

    #[test]
    /// unit test for unacceptable block clock drift into future
    fn test_timestamp_is_invalid_future() {
        let consensus_config = ConsensusConfig::testing();
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis();
        let block_ts = now_ms + consensus_config.max_future_timestamp_drift_millis + 1_000; // MAX DRIFT + 1 seconds in the future
        let previous_ts = now_ms - 10_000;
        let result = timestamp_is_valid(
            block_ts,
            previous_ts,
            consensus_config.max_future_timestamp_drift_millis,
        );
        match result {
            Err(super::PreValidationError::TimestampTooFarInFuture { current, now }) => {
                assert!(
                    current > now,
                    "current should be greater than now for future drift"
                );
            }
            other => panic!("expected TimestampTooFarInFuture, got {:?}", other),
        }
    }

    #[test]
    fn timestamp_is_valid_uses_clock_now_for_drift() {
        // Installs the process-global clock to prove `timestamp_is_valid` reads
        // the drift bound from `global_clock()` (not the real OS clock). nextest
        // runs each test in its own process, so this install is isolated — keep
        // this the ONLY clock-installing test in this crate, and do not run it
        // under plain `cargo test` alongside other clock-reading tests.
        //
        // We anchor virtual "now" ~11.6 days ahead of real time (static offset,
        // factor 1): a block at virtual-now is far in the *real* future, so it
        // can only pass the drift check if that check uses the virtual clock.
        let drift = 15_000_u128;
        let real_now = irys_types::UnixTimestampMs::now().unwrap().as_millis();
        let anchor_ms = u64::try_from(real_now).expect("real now fits u64") + 1_000_000_000;
        assert!(
            irys_types::install_clock(irys_types::Clock::Test(std::sync::Arc::new(
                irys_types::TestClock::new(anchor_ms, 1),
            ))),
            "no clock should have been installed before this test"
        );

        let now_ms = irys_types::global_clock().now_ms().unwrap().as_millis();
        // The drift check's "now" is the installed virtual clock, far ahead of real.
        assert!(now_ms >= u128::from(anchor_ms));
        assert!(now_ms > real_now + drift);

        // Within drift of virtual-now, strictly after parent -> ok (would be
        // rejected as far-future if the check used the real clock).
        assert!(timestamp_is_valid(now_ms, now_ms.saturating_sub(1_000), drift).is_ok());

        // Far beyond even virtual-now -> rejected as too far in the future.
        assert!(matches!(
            timestamp_is_valid(now_ms + 10 * 60 * 1000, now_ms.saturating_sub(1_000), drift),
            Err(PreValidationError::TimestampTooFarInFuture { .. })
        ));

        // Not strictly after parent -> rejected regardless of the clock.
        assert!(matches!(
            timestamp_is_valid(now_ms, now_ms, drift),
            Err(PreValidationError::TimestampOlderThanParent { .. })
        ));
    }

    #[test]
    fn timestamp_older_than_parent_is_invalid() {
        let consensus_config = ConsensusConfig::testing();
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis();
        let parent_ts = now_ms;
        let current_ts = parent_ts.saturating_sub(1);
        let result = timestamp_is_valid(
            current_ts,
            parent_ts,
            consensus_config.max_future_timestamp_drift_millis,
        );
        match result {
            Err(super::PreValidationError::TimestampOlderThanParent { current, parent }) => {
                assert_eq!(current, current_ts);
                assert_eq!(parent, parent_ts);
            }
            other => panic!("expected TimestampOlderThanParent, got {:?}", other),
        }
    }

    #[test]
    fn last_diff_timestamp_no_adjustment_ok() {
        let mut prev = IrysBlockHeader::new_mock_header();
        prev.height = 1;
        prev.last_diff_timestamp = UnixTimestampMs::from_millis(1000);

        let mut block = IrysBlockHeader::new_mock_header();
        block.height = 2;
        block.timestamp = UnixTimestampMs::from_millis(1500);
        block.last_diff_timestamp = prev.last_diff_timestamp;

        let mut config = ConsensusConfig::testing();
        config.difficulty_adjustment.difficulty_adjustment_interval = 10;

        let context = EpochConsensusContext::new(&config, None);
        assert_eq!(
            context.child_last_diff_timestamp(block.height, block.timestamp, &prev),
            block.last_diff_timestamp
        );
    }

    #[test]
    fn last_diff_timestamp_adjustment_ok() {
        let mut prev = IrysBlockHeader::new_mock_header();
        prev.height = 9;
        prev.last_diff_timestamp = UnixTimestampMs::from_millis(1000);

        let mut block = IrysBlockHeader::new_mock_header();
        block.height = 10;
        block.timestamp = UnixTimestampMs::from_millis(2000);
        block.last_diff_timestamp = block.timestamp;

        let mut config = ConsensusConfig::testing();
        config.difficulty_adjustment.difficulty_adjustment_interval = 10;

        let context = EpochConsensusContext::new(&config, None);
        assert_eq!(
            context.child_last_diff_timestamp(block.height, block.timestamp, &prev),
            block.last_diff_timestamp
        );
    }

    #[test]
    fn last_diff_timestamp_incorrect_fails() {
        let mut prev = IrysBlockHeader::new_mock_header();
        prev.height = 1;
        prev.last_diff_timestamp = UnixTimestampMs::from_millis(1000);

        let mut block = IrysBlockHeader::new_mock_header();
        block.height = 2;
        block.timestamp = UnixTimestampMs::from_millis(1500);
        block.last_diff_timestamp = UnixTimestampMs::from_millis(999);

        let mut config = ConsensusConfig::testing();
        config.difficulty_adjustment.difficulty_adjustment_interval = 10;

        let context = EpochConsensusContext::new(&config, None);
        assert_ne!(
            context.child_last_diff_timestamp(block.height, block.timestamp, &prev),
            block.last_diff_timestamp
        );
    }

    #[test]
    fn previous_cumulative_difficulty_validates_match() {
        let mut prev = IrysBlockHeader::new_mock_header();
        prev.cumulative_diff = U256::from(12345);

        let mut block = IrysBlockHeader::new_mock_header();
        block.previous_cumulative_diff = prev.cumulative_diff;

        assert!(
            previous_cumulative_difficulty_is_valid(&block, &prev).is_ok(),
            "expected previous_cumulative_diff to match parent's cumulative_diff"
        );
    }

    #[test]
    fn previous_cumulative_difficulty_detects_mismatch() {
        let mut prev = IrysBlockHeader::new_mock_header();
        prev.cumulative_diff = U256::from(12345);

        let mut block = IrysBlockHeader::new_mock_header();
        block.previous_cumulative_diff = U256::from(9999);

        if let Err(PreValidationError::PreviousCumulativeDifficultyMismatch { expected, got }) =
            previous_cumulative_difficulty_is_valid(&block, &prev)
        {
            assert_eq!(expected, prev.cumulative_diff);
            assert_eq!(got, block.previous_cumulative_diff);
        } else {
            panic!("expected PreValidationError::PreviousCumulativeDifficultyMismatch");
        }
    }

    /// Integration check for `get_assigned_ingress_proofs`: with a tx
    /// canonically confirmed via `IrysDataTxMetadata`+`MigratedBlockHashes`,
    /// the function looks up the Submit-ledger range via
    /// `tx_inclusion::find_canonical_ledger_range` and returns successfully.
    ///
    /// Locks in the canonical-trust-root lookup: validation must derive
    /// Submit ranges from `IrysDataTxMetadata` + `MigratedBlockHashes` (which
    /// only retain canonical state) rather than from
    /// `CachedDataRoots.block_set` (which historically retained orphaned
    /// hashes across reorgs and could surface a stale `BlockBoundsLookupError`
    /// once the block_tree purged those blocks).  `block_set` is now only a
    /// cheap "ever-confirmed?" hint maintained atomically with tip changes
    /// by `BlockMigrationService::persist_metadata`.
    #[test_log::test(tokio::test)]
    async fn assigned_ingress_proofs_uses_canonical_tx_metadata() -> eyre::Result<()> {
        use crate::tx_inclusion;
        use irys_database::{
            insert_tx_header, set_data_tx_included_height,
            tables::{IrysBlockHeaders, MigratedBlockHashes},
        };
        use irys_domain::{BlockTree, BlockTreeReadGuard, EpochSnapshot};
        use irys_testing_utils::IrysBlockHeaderTestExt as _;
        use irys_testing_utils::utils::TempDirBuilder;
        use irys_types::{
            ConsensusConfig, DataTransactionHeader, DataTransactionHeaderV1,
            DataTransactionHeaderV1WithMetadata, DataTransactionMetadata, H256, H256List,
        };
        use reth_db::Database as _;
        use reth_db::transaction::DbTxMut as _;
        use std::sync::RwLock;

        let tmp = TempDirBuilder::new().build();
        let db = DatabaseProvider::for_testing(tmp.path(), &tmp.path().join("cache"))?;

        let node_config = NodeConfig::testing();
        let config = Config::new_with_random_peer_id(node_config);

        // Build a two-block canonical chain.  h1 includes tx_id in Submit.
        let tx_id = H256::random();
        let data_root = H256::random();

        let mut h0 = IrysBlockHeader::new_mock_header();
        h0.height = 0;
        h0.previous_block_hash = H256::zero();
        h0.cumulative_diff = U256::from(0);
        h0.data_ledgers[DataLedger::Submit as usize].total_chunks = 10;
        h0.data_ledgers[DataLedger::Submit as usize].tx_ids = H256List(vec![]);
        h0.test_sign();

        let mut h1 = IrysBlockHeader::new_mock_header();
        h1.height = 1;
        h1.previous_block_hash = h0.block_hash;
        h1.cumulative_diff = U256::from(1);
        h1.data_ledgers[DataLedger::Submit as usize].total_chunks = 25;
        h1.data_ledgers[DataLedger::Submit as usize].tx_ids = H256List(vec![tx_id]);
        h1.test_sign();

        // Persist block headers + mark both heights migrated to canonical.
        db.update(|tx| -> eyre::Result<()> {
            tx.put::<IrysBlockHeaders>(h0.block_hash, h0.clone().into())?;
            tx.put::<IrysBlockHeaders>(h1.block_hash, h1.clone().into())?;
            tx.put::<MigratedBlockHashes>(0, h0.block_hash)?;
            tx.put::<MigratedBlockHashes>(1, h1.block_hash)?;
            Ok(())
        })??;

        // Write the canonical tx metadata so the migrated-path lookup succeeds.
        let header = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1 {
                id: tx_id,
                data_root,
                ledger_id: DataLedger::Submit as u32,
                ..Default::default()
            },
            metadata: DataTransactionMetadata::new(),
        });
        db.update(|tx| -> eyre::Result<()> {
            insert_tx_header(tx, &header)?;
            set_data_tx_included_height(tx, &tx_id, 1)?;
            Ok(())
        })??;

        // Empty BlockTree + default EpochSnapshot are sufficient since
        // the tx is found via the migrated-metadata path and no proofs
        // are passed (so partition assignments are unused).
        let mut genesis = IrysBlockHeader::new_mock_header();
        genesis.height = 0;
        genesis.previous_block_hash = H256::zero();
        genesis.cumulative_diff = U256::from(0);
        genesis.test_sign();
        let tree = BlockTree::new(&genesis, ConsensusConfig::testing());
        let block_tree_guard = BlockTreeReadGuard::new(Arc::new(RwLock::new(tree)));

        let epoch_snapshot = EpochSnapshot::default();

        // Sanity: helper resolves the canonical range directly.
        let direct = tx_inclusion::find_canonical_ledger_range(
            &tx_id,
            5,
            config.consensus.block_migration_depth,
            config.consensus.chunk_size,
            &block_tree_guard,
            &db,
        )?;
        assert!(
            direct.is_some(),
            "test setup error: helper should resolve migrated tx"
        );

        let (assigned, miners) = get_assigned_ingress_proofs(
            &[],
            &header,
            /* parent_height */ 5,
            &block_tree_guard,
            &db,
            &config,
            &epoch_snapshot,
        )?;
        assert!(assigned.is_empty());
        assert_eq!(miners, 0);

        Ok(())
    }

    /// Same setup as `assigned_ingress_proofs_uses_canonical_tx_metadata`,
    /// but with a deliberately-corrupt [`CachedDataRoot`] row alongside the
    /// canonical metadata: `block_set` filled with random hashes that point
    /// nowhere, `txid_set` augmented with stale txids that do not match the
    /// canonical tx, and a bogus `data_size`.  Asserts the validation lookup
    /// is unaffected — `get_assigned_ingress_proofs` returns the same
    /// `(vec![], 0)` as the no-CDR case because
    /// `tx_inclusion::find_canonical_ledger_range` derives canonical truth
    /// from `IrysDataTxMetadata` + `MigratedBlockHashes` and never reads
    /// `CachedDataRoots`.  Regression guard against a future refactor
    /// accidentally re-introducing a CDR read into the validation path.
    #[test_log::test(tokio::test)]
    async fn corrupt_cdr_does_not_affect_assigned_ingress_proofs() -> eyre::Result<()> {
        use irys_database::{
            db_cache::CachedDataRoot,
            insert_tx_header, set_data_tx_included_height,
            tables::{CachedDataRoots, IrysBlockHeaders, MigratedBlockHashes},
        };
        use irys_domain::{BlockTree, BlockTreeReadGuard, EpochSnapshot};
        use irys_testing_utils::IrysBlockHeaderTestExt as _;
        use irys_testing_utils::utils::TempDirBuilder;
        use irys_types::{
            ConsensusConfig, DataTransactionHeader, DataTransactionHeaderV1,
            DataTransactionHeaderV1WithMetadata, DataTransactionMetadata, H256, H256List,
            UnixTimestamp,
        };
        use reth_db::Database as _;
        use reth_db::transaction::DbTxMut as _;
        use std::sync::RwLock;

        let tmp = TempDirBuilder::new().build();
        let db = DatabaseProvider::for_testing(tmp.path(), &tmp.path().join("cache"))?;

        let node_config = NodeConfig::testing();
        let config = Config::new_with_random_peer_id(node_config);

        let tx_id = H256::random();
        let data_root = H256::random();

        let mut h0 = IrysBlockHeader::new_mock_header();
        h0.height = 0;
        h0.previous_block_hash = H256::zero();
        h0.cumulative_diff = U256::from(0);
        h0.data_ledgers[DataLedger::Submit as usize].total_chunks = 10;
        h0.data_ledgers[DataLedger::Submit as usize].tx_ids = H256List(vec![]);
        h0.test_sign();

        let mut h1 = IrysBlockHeader::new_mock_header();
        h1.height = 1;
        h1.previous_block_hash = h0.block_hash;
        h1.cumulative_diff = U256::from(1);
        h1.data_ledgers[DataLedger::Submit as usize].total_chunks = 25;
        h1.data_ledgers[DataLedger::Submit as usize].tx_ids = H256List(vec![tx_id]);
        h1.test_sign();

        db.update(|tx| -> eyre::Result<()> {
            tx.put::<IrysBlockHeaders>(h0.block_hash, h0.clone().into())?;
            tx.put::<IrysBlockHeaders>(h1.block_hash, h1.clone().into())?;
            tx.put::<MigratedBlockHashes>(0, h0.block_hash)?;
            tx.put::<MigratedBlockHashes>(1, h1.block_hash)?;
            Ok(())
        })??;

        let header = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1 {
                id: tx_id,
                data_root,
                ledger_id: DataLedger::Submit as u32,
                ..Default::default()
            },
            metadata: DataTransactionMetadata::new(),
        });
        db.update(|tx| -> eyre::Result<()> {
            insert_tx_header(tx, &header)?;
            set_data_tx_included_height(tx, &tx_id, 1)?;
            Ok(())
        })??;

        // Inject a deliberately-corrupt CachedDataRoot:
        //   - block_set points at random hashes that resolve to nothing
        //   - txid_set contains stale txids alongside the canonical tx
        //   - data_size is bogus and marked "confirmed"
        // Any of these, if the validation path were silly enough to consult
        // them, would change the returned range / corrupt the assignment.
        let corrupt_cdr = CachedDataRoot {
            data_size: u64::MAX,
            data_size_confirmed: true,
            txid_set: vec![H256::random(), tx_id, H256::random()],
            block_set: vec![H256::random(), H256::random(), H256::random()],
            expiry_height: Some(0),
            cached_at: UnixTimestamp::from_secs(0),
        };
        db.update_cache_eyre(|tx| {
            tx.put::<CachedDataRoots>(data_root, corrupt_cdr)?;
            Ok(())
        })?;

        let mut genesis = IrysBlockHeader::new_mock_header();
        genesis.height = 0;
        genesis.previous_block_hash = H256::zero();
        genesis.cumulative_diff = U256::from(0);
        genesis.test_sign();
        let tree = BlockTree::new(&genesis, ConsensusConfig::testing());
        let block_tree_guard = BlockTreeReadGuard::new(Arc::new(RwLock::new(tree)));
        let epoch_snapshot = EpochSnapshot::default();

        let (assigned, miners) = get_assigned_ingress_proofs(
            &[],
            &header,
            /* parent_height */ 5,
            &block_tree_guard,
            &db,
            &config,
            &epoch_snapshot,
        )?;
        // Identical result to the no-CDR case in
        // `assigned_ingress_proofs_uses_canonical_tx_metadata` — proof that
        // the corrupt CDR was not consulted.
        assert!(assigned.is_empty());
        assert_eq!(miners, 0);

        Ok(())
    }

    /// Proof-bearing complement to `assigned_ingress_proofs_uses_canonical_tx_metadata`.
    /// The earlier test exits before the per-proof loop because it passes
    /// `&[]`, so the intersection / classification path at the bottom of
    /// `get_assigned_ingress_proofs` is unexercised.  Here we:
    ///   - run the same canonical-metadata setup so the helper resolves
    ///     `block_range = [10, 24]` (h1's Submit added chunks 10..=24),
    ///   - register one signer to Submit slot 1 (chunks `[10, 20)` under
    ///     `ConsensusConfig::testing().num_chunks_in_partition = 10`, so the
    ///     slot range intersects the block range),
    ///   - feed one ingress proof signed by that signer for the same
    ///     `data_root`,
    /// and assert the proof is classified as assigned with `assigned_miners == 1`.
    /// This covers the loop-body and slot-intersection code paths that the
    /// empty-proof tests skip.
    #[test_log::test(tokio::test)]
    async fn assigned_ingress_proofs_classifies_intersecting_proof() -> eyre::Result<()> {
        use crate::tx_inclusion;
        use irys_database::{
            insert_tx_header, set_data_tx_included_height,
            tables::{IrysBlockHeaders, MigratedBlockHashes},
        };
        use irys_domain::{BlockTree, BlockTreeReadGuard, EpochSnapshot};
        use irys_testing_utils::IrysBlockHeaderTestExt as _;
        use irys_testing_utils::utils::TempDirBuilder;
        use irys_types::ingress::generate_ingress_proof;
        use irys_types::partition::PartitionAssignment;
        use irys_types::{
            ConsensusConfig, DataTransactionHeader, DataTransactionHeaderV1,
            DataTransactionHeaderV1WithMetadata, DataTransactionMetadata, H256, H256List,
            irys::IrysSigner,
        };
        use reth_db::Database as _;
        use reth_db::transaction::DbTxMut as _;
        use std::sync::RwLock;

        let tmp = TempDirBuilder::new().build();
        let db = DatabaseProvider::for_testing(tmp.path(), &tmp.path().join("cache"))?;

        let node_config = NodeConfig::testing();
        let config = Config::new_with_random_peer_id(node_config);
        let consensus = ConsensusConfig::testing();

        // Canonical setup: same as the sibling tests.  h1 adds chunks 10..=24
        // to the Submit ledger, so the helper resolves the range [10, 24].
        let tx_id = H256::random();
        let data_root = H256::random();

        let mut h0 = IrysBlockHeader::new_mock_header();
        h0.height = 0;
        h0.previous_block_hash = H256::zero();
        h0.cumulative_diff = U256::from(0);
        h0.data_ledgers[DataLedger::Submit as usize].total_chunks = 10;
        h0.data_ledgers[DataLedger::Submit as usize].tx_ids = H256List(vec![]);
        h0.test_sign();

        let mut h1 = IrysBlockHeader::new_mock_header();
        h1.height = 1;
        h1.previous_block_hash = h0.block_hash;
        h1.cumulative_diff = U256::from(1);
        h1.data_ledgers[DataLedger::Submit as usize].total_chunks = 25;
        h1.data_ledgers[DataLedger::Submit as usize].tx_ids = H256List(vec![tx_id]);
        h1.test_sign();

        db.update(|tx| -> eyre::Result<()> {
            tx.put::<IrysBlockHeaders>(h0.block_hash, h0.clone().into())?;
            tx.put::<IrysBlockHeaders>(h1.block_hash, h1.clone().into())?;
            tx.put::<MigratedBlockHashes>(0, h0.block_hash)?;
            tx.put::<MigratedBlockHashes>(1, h1.block_hash)?;
            Ok(())
        })??;

        let header = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1 {
                id: tx_id,
                data_root,
                ledger_id: DataLedger::Submit as u32,
                ..Default::default()
            },
            metadata: DataTransactionMetadata::new(),
        });
        db.update(|tx| -> eyre::Result<()> {
            insert_tx_header(tx, &header)?;
            set_data_tx_included_height(tx, &tx_id, 1)?;
            Ok(())
        })??;

        let mut genesis = IrysBlockHeader::new_mock_header();
        genesis.height = 0;
        genesis.previous_block_hash = H256::zero();
        genesis.cumulative_diff = U256::from(0);
        genesis.test_sign();
        let tree = BlockTree::new(&genesis, ConsensusConfig::testing());
        let block_tree_guard = BlockTreeReadGuard::new(Arc::new(RwLock::new(tree)));

        // Sanity: helper resolves [10, 24] as expected.
        let resolved = tx_inclusion::find_canonical_ledger_range(
            &tx_id,
            5,
            config.consensus.block_migration_depth,
            config.consensus.chunk_size,
            &block_tree_guard,
            &db,
        )?
        .ok_or_else(|| eyre::eyre!("test setup error: range should resolve"))?;
        assert_eq!(u64::from(resolved.start()), 10);
        assert_eq!(u64::from(resolved.end()), 24);

        // Register one signer to Submit slot 1 = chunks [10, 20).  That
        // overlaps the block range [10, 24], so the proof must classify.
        let signer = IrysSigner::random_signer(&consensus);
        let mut epoch_snapshot = EpochSnapshot::default();
        let assignment = PartitionAssignment {
            partition_hash: H256::random(),
            miner_address: signer.address(),
            ledger_id: Some(DataLedger::Submit as u32),
            slot_index: Some(1),
            packing: irys_types::partition_packing::PartitionPacking::legacy(&config.consensus),
        };
        epoch_snapshot
            .partition_assignments
            .data_partitions
            .insert(assignment.partition_hash, assignment);

        // One ingress proof for the canonical data_root, signed by the
        // miner registered to the intersecting slot above.
        let chunk_bytes: [u8; 32] = [0; 32];
        let proof = generate_ingress_proof(
            &signer,
            data_root,
            std::iter::once(Ok::<_, eyre::Report>(chunk_bytes.as_slice())),
            consensus.chain_id,
            H256::zero(),
        )?;

        let (assigned, miners) = get_assigned_ingress_proofs(
            std::slice::from_ref(&proof),
            &header,
            /* parent_height */ 5,
            &block_tree_guard,
            &db,
            &config,
            &epoch_snapshot,
        )?;

        assert_eq!(
            assigned.len(),
            1,
            "the proof should be classified as assigned"
        );
        assert_eq!(
            assigned[0], proof,
            "the returned proof should be the one we passed in"
        );
        assert_eq!(
            miners, 1,
            "exactly one miner registered to the intersecting slot"
        );

        Ok(())
    }

    /// `DatabaseError` must classify as `NodeFault`, not `Consensus`.
    /// Regression guard: if the arm ever reverts to collapsing DB errors into a
    /// peer-attributed variant, `classify()` will return `Consensus` and this
    /// test will catch it.
    #[test]
    fn database_error_is_node_fault() {
        let err = PreValidationError::DatabaseError {
            error: "MDBX: I/O error".to_string(),
        };
        assert_eq!(
            err.classify(),
            ErrorClass::NodeFault,
            "DatabaseError must be NodeFault"
        );
        assert!(err.is_node_fault(), "is_node_fault() must return true");
        assert!(
            !matches!(err.classify(), ErrorClass::Consensus),
            "DatabaseError must not be Consensus"
        );
    }

    // -----------------------------------------------------------------------
    // assigned_miners determinism tests
    //
    // These tests exercise the new semantics introduced by the consensus rule
    // change in `get_assigned_ingress_proofs`:
    //
    //   assigned_miners = count of unique miner addresses across ALL
    //   Submit-ledger slots intersecting block_range.
    //
    // The shared DB / BlockTree setup is the same across all three tests:
    //   h0: Submit total_chunks = 10  (slot 0 covers [0, 10))
    //   h1: Submit total_chunks = 25  (tx contributes chunks 10..=24, slot 1
    //       covers [10, 20) and slot 2 covers [20, 30))
    //
    // ConsensusConfig::testing() has num_chunks_in_partition = 10, so:
    //   slot 0 = [0, 10), slot 1 = [10, 20), slot 2 = [20, 30)
    //
    // block_range resolves to ii(10, 24) which intersects both slot 1 and
    // slot 2.
    // -----------------------------------------------------------------------

    /// Helper: build the shared DB + BlockTree used by the three determinism
    /// tests.  Returns (tmp_dir, db, block_tree_guard, config, tx_id,
    /// data_root, tx_header); keep `tmp_dir` bound so the DB outlives the test.
    fn build_determinism_test_fixtures() -> eyre::Result<(
        irys_testing_utils::tempfile::TempDir,
        DatabaseProvider,
        irys_domain::BlockTreeReadGuard,
        Config,
        H256,
        H256,
        DataTransactionHeader,
    )> {
        use irys_database::{
            insert_tx_header, set_data_tx_included_height,
            tables::{IrysBlockHeaders, MigratedBlockHashes},
        };
        use irys_domain::BlockTree;
        use irys_testing_utils::IrysBlockHeaderTestExt as _;
        use irys_testing_utils::utils::TempDirBuilder;
        use irys_types::{
            DataTransactionHeaderV1, DataTransactionHeaderV1WithMetadata, DataTransactionMetadata,
            H256List,
        };
        use reth_db::Database as _;
        use reth_db::transaction::DbTxMut as _;
        use std::sync::RwLock;

        let tmp = TempDirBuilder::new().build();
        let db = DatabaseProvider::for_testing(tmp.path(), &tmp.path().join("cache"))?;

        let node_config = NodeConfig::testing();
        let config = Config::new_with_random_peer_id(node_config);

        let tx_id = H256::random();
        let data_root = H256::random();

        let mut h0 = IrysBlockHeader::new_mock_header();
        h0.height = 0;
        h0.previous_block_hash = H256::zero();
        h0.cumulative_diff = U256::from(0);
        h0.data_ledgers[DataLedger::Submit as usize].total_chunks = 10;
        h0.data_ledgers[DataLedger::Submit as usize].tx_ids = H256List(vec![]);
        h0.test_sign();

        // tx contributes chunks 10..=24 to the Submit ledger
        let mut h1 = IrysBlockHeader::new_mock_header();
        h1.height = 1;
        h1.previous_block_hash = h0.block_hash;
        h1.cumulative_diff = U256::from(1);
        h1.data_ledgers[DataLedger::Submit as usize].total_chunks = 25;
        h1.data_ledgers[DataLedger::Submit as usize].tx_ids = H256List(vec![tx_id]);
        h1.test_sign();

        db.update(|tx| -> eyre::Result<()> {
            tx.put::<IrysBlockHeaders>(h0.block_hash, h0.clone().into())?;
            tx.put::<IrysBlockHeaders>(h1.block_hash, h1.clone().into())?;
            tx.put::<MigratedBlockHashes>(0, h0.block_hash)?;
            tx.put::<MigratedBlockHashes>(1, h1.block_hash)?;
            Ok(())
        })??;

        let header = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1 {
                id: tx_id,
                data_root,
                ledger_id: DataLedger::Submit as u32,
                ..Default::default()
            },
            metadata: DataTransactionMetadata::new(),
        });
        db.update(|tx| -> eyre::Result<()> {
            insert_tx_header(tx, &header)?;
            set_data_tx_included_height(tx, &tx_id, 1)?;
            Ok(())
        })??;

        let mut genesis = IrysBlockHeader::new_mock_header();
        genesis.height = 0;
        genesis.previous_block_hash = H256::zero();
        genesis.cumulative_diff = U256::from(0);
        genesis.test_sign();
        let tree = BlockTree::new(&genesis, ConsensusConfig::testing());
        let block_tree_guard = irys_domain::BlockTreeReadGuard::new(Arc::new(RwLock::new(tree)));

        Ok((tmp, db, block_tree_guard, config, tx_id, data_root, header))
    }

    /// Regression: `block_range` spans two slots (slot 1 = [10,20), slot 2 =
    /// [20,30)).  One signer is assigned to both slots (two partitions, same
    /// miner).  `assigned_miners` must equal 1 (one unique address), be
    /// stable across repeated calls, and the proof must be classified as
    /// assigned.
    #[test_log::test(tokio::test)]
    async fn assigned_miners_multi_slot_unique_address_count() -> eyre::Result<()> {
        use irys_types::{
            ConsensusConfig, ingress::generate_ingress_proof, irys::IrysSigner,
            partition::PartitionAssignment,
        };

        let (_tmp, db, block_tree_guard, config, _tx_id, data_root, header) =
            build_determinism_test_fixtures()?;

        let consensus = ConsensusConfig::testing();
        let signer = IrysSigner::random_signer(&consensus);

        // Same miner assigned to two partitions, one in slot 1 and one in
        // slot 2.  Both slots intersect block_range [10, 24].
        let mut epoch_snapshot = EpochSnapshot::default();
        for slot_index in [1_usize, 2_usize] {
            let pa = PartitionAssignment {
                partition_hash: H256::random(),
                miner_address: signer.address(),
                ledger_id: Some(DataLedger::Submit as u32),
                slot_index: Some(slot_index),
                packing: irys_types::partition_packing::PartitionPacking::legacy(
                    &irys_types::ConsensusConfig::testing(),
                ),
            };
            epoch_snapshot
                .partition_assignments
                .data_partitions
                .insert(pa.partition_hash, pa);
        }

        // Generate a proof signed by the miner
        let chunk_bytes: [u8; 32] = [0; 32];
        let proof = generate_ingress_proof(
            &signer,
            data_root,
            std::iter::once(Ok::<_, eyre::Report>(chunk_bytes.as_slice())),
            consensus.chain_id,
            H256::zero(),
        )?;

        // Call multiple times — result must be identical every time.
        for run in 0..5 {
            let (assigned, miners) = get_assigned_ingress_proofs(
                std::slice::from_ref(&proof),
                &header,
                /* parent_height */ 5,
                &block_tree_guard,
                &db,
                &config,
                &epoch_snapshot,
            )?;
            assert_eq!(
                miners, 1,
                "run {run}: assigned_miners must be 1 (one unique address across both slots)"
            );
            assert_eq!(
                assigned.len(),
                1,
                "run {run}: proof from the assigned miner must be classified as assigned"
            );
        }

        Ok(())
    }

    /// Single-slot: `block_range` intersects exactly one slot.  Two distinct
    /// miners each hold a partition in that slot.  `assigned_miners` == 2.
    #[test_log::test(tokio::test)]
    async fn assigned_miners_single_slot_two_miners() -> eyre::Result<()> {
        use irys_types::{
            ConsensusConfig, ingress::generate_ingress_proof, irys::IrysSigner,
            partition::PartitionAssignment,
        };

        let (_tmp, db, block_tree_guard, config, _tx_id, data_root, header) =
            build_determinism_test_fixtures()?;

        let consensus = ConsensusConfig::testing();
        let signer_a = IrysSigner::random_signer(&consensus);
        let signer_b = IrysSigner::random_signer(&consensus);

        // Two miners, both assigned to slot 1 = [10, 20), which intersects
        // the tx's block_range [10, 24].
        let mut epoch_snapshot = EpochSnapshot::default();
        for miner_address in [signer_a.address(), signer_b.address()] {
            let pa = PartitionAssignment {
                partition_hash: H256::random(),
                miner_address,
                ledger_id: Some(DataLedger::Submit as u32),
                slot_index: Some(1),
                packing: irys_types::partition_packing::PartitionPacking::legacy(
                    &irys_types::ConsensusConfig::testing(),
                ),
            };
            epoch_snapshot
                .partition_assignments
                .data_partitions
                .insert(pa.partition_hash, pa);
        }

        // Only signer_a submits a proof.
        let chunk_bytes: [u8; 32] = [0; 32];
        let proof = generate_ingress_proof(
            &signer_a,
            data_root,
            std::iter::once(Ok::<_, eyre::Report>(chunk_bytes.as_slice())),
            consensus.chain_id,
            H256::zero(),
        )?;

        let (assigned, miners) = get_assigned_ingress_proofs(
            std::slice::from_ref(&proof),
            &header,
            /* parent_height */ 5,
            &block_tree_guard,
            &db,
            &config,
            &epoch_snapshot,
        )?;

        assert_eq!(
            miners, 2,
            "assigned_miners must equal the replication count of the intersecting slot"
        );
        assert_eq!(assigned.len(), 1, "signer_a's proof must be classified");

        Ok(())
    }

    /// Rule-change lock-in: distinct miners in DIFFERENT intersecting slots.
    /// This is the exact scenario where the new semantics (unique addresses
    /// across all intersecting slots) diverges from the old semantics (count
    /// from whichever single slot the HashMap happened to yield first).
    ///
    /// Setup: `block_range` = [10, 24] spans slot 1 = [10, 20) and slot 2 =
    /// [20, 30).  Alice holds the only partition in slot 1; Bob holds the
    /// only partition in slot 2.  Alice submits a proof.
    ///
    /// - Old code: would have iterated Alice's slot list, found slot 1 as
    ///   her sole intersecting slot, and returned `assigned_miners = 1`
    ///   (count of addresses in slot 1).
    /// - New code: counts unique addresses across all intersecting slots —
    ///   {Alice, Bob} = 2.
    ///
    /// Asserting `miners == 2` locks in the new value.  A regression to the
    /// old semantics would return 1 and fail this test.
    #[test_log::test(tokio::test)]
    async fn assigned_miners_distinct_miners_across_intersecting_slots() -> eyre::Result<()> {
        use irys_types::{
            ConsensusConfig, ingress::generate_ingress_proof, irys::IrysSigner,
            partition::PartitionAssignment,
        };

        let (_tmp, db, block_tree_guard, config, _tx_id, data_root, header) =
            build_determinism_test_fixtures()?;

        let consensus = ConsensusConfig::testing();
        let alice = IrysSigner::random_signer(&consensus);
        let bob = IrysSigner::random_signer(&consensus);

        // Alice in slot 1, Bob in slot 2.  Both slots intersect block_range.
        let mut epoch_snapshot = EpochSnapshot::default();
        for (miner_address, slot_index) in [(alice.address(), 1_usize), (bob.address(), 2_usize)] {
            let pa = PartitionAssignment {
                partition_hash: H256::random(),
                miner_address,
                ledger_id: Some(DataLedger::Submit as u32),
                slot_index: Some(slot_index),
                packing: irys_types::partition_packing::PartitionPacking::legacy(
                    &irys_types::ConsensusConfig::testing(),
                ),
            };
            epoch_snapshot
                .partition_assignments
                .data_partitions
                .insert(pa.partition_hash, pa);
        }

        // Alice submits a proof.
        let chunk_bytes: [u8; 32] = [0; 32];
        let proof = generate_ingress_proof(
            &alice,
            data_root,
            std::iter::once(Ok::<_, eyre::Report>(chunk_bytes.as_slice())),
            consensus.chain_id,
            H256::zero(),
        )?;

        let (assigned, miners) = get_assigned_ingress_proofs(
            std::slice::from_ref(&proof),
            &header,
            /* parent_height */ 5,
            &block_tree_guard,
            &db,
            &config,
            &epoch_snapshot,
        )?;

        assert_eq!(
            miners, 2,
            "new semantics: unique addresses across both intersecting slots = 2 \
             (old semantics would have returned 1 — the count from Alice's single slot)"
        );
        assert_eq!(
            assigned.len(),
            1,
            "Alice's proof must be classified as assigned"
        );

        Ok(())
    }

    /// The `assigned_miners` rule change is invisible under the current
    /// network config (`number_of_ingress_proofs_from_assignees = 0` across
    /// `ConsensusConfig::testing()` / `testnet()` / `mainnet()`) and only
    /// "lights up" when a future hardfork bumps `from_assignees > 0`.
    ///
    /// Setup mirrors `assigned_miners_distinct_miners_across_intersecting_slots`:
    /// Alice in slot 1, Bob in slot 2, block_range [10,24] spans both, Alice
    /// submits one proof.  Under the two semantics:
    ///   - Old (per-proof, count of unique addresses in the proof signer's
    ///     single intersecting slot): 1
    ///   - New (unique addresses across all intersecting slots): 2
    ///
    /// We model the consumer logic at block_validation.rs:2853-2870 as a pure
    /// function and verify:
    ///   - With `from_assignees = 0`: BOTH values produce ACCEPT (the clamp
    ///     and the count check are both no-ops; the rule change has no
    ///     observable effect on validation).
    ///   - With `from_assignees = 2`: the values diverge — old ACCEPTS
    ///     (assigned.len()=1 >= clamp(2,1)=1) and new REJECTS
    ///     (assigned.len()=1 < clamp(2,2)=2).
    ///
    /// Conclusion: activation of the new semantics is implicitly tied to the
    /// future hardfork that bumps `from_assignees > 0` (which is itself a
    /// coordinated network upgrade), so no separate hardfork gate for this
    /// rule change is required on the current branch.
    #[test_log::test(tokio::test)]
    async fn assigned_miners_rule_change_invisible_under_current_config() -> eyre::Result<()> {
        use irys_types::{
            ConsensusConfig, ingress::generate_ingress_proof, irys::IrysSigner,
            partition::PartitionAssignment,
        };

        let (_tmp, db, block_tree_guard, config, _tx_id, data_root, header) =
            build_determinism_test_fixtures()?;

        let consensus = ConsensusConfig::testing();
        let alice = IrysSigner::random_signer(&consensus);
        let bob = IrysSigner::random_signer(&consensus);

        // Alice in slot 1, Bob in slot 2.  Both slots intersect block_range
        // [10, 24] given num_chunks_in_partition = 10 (slot 1 = [10,20),
        // slot 2 = [20,30)).
        let mut epoch_snapshot = EpochSnapshot::default();
        for (miner_address, slot_index) in [(alice.address(), 1_usize), (bob.address(), 2_usize)] {
            let pa = PartitionAssignment {
                partition_hash: H256::random(),
                miner_address,
                ledger_id: Some(DataLedger::Submit as u32),
                slot_index: Some(slot_index),
                packing: irys_types::partition_packing::PartitionPacking::legacy(
                    &irys_types::ConsensusConfig::testing(),
                ),
            };
            epoch_snapshot
                .partition_assignments
                .data_partitions
                .insert(pa.partition_hash, pa);
        }

        // Alice submits exactly one proof.
        let chunk_bytes: [u8; 32] = [0; 32];
        let proof = generate_ingress_proof(
            &alice,
            data_root,
            std::iter::once(Ok::<_, eyre::Report>(chunk_bytes.as_slice())),
            consensus.chain_id,
            H256::zero(),
        )?;

        let (assigned, new_miners) = get_assigned_ingress_proofs(
            std::slice::from_ref(&proof),
            &header,
            /* parent_height */ 5,
            &block_tree_guard,
            &db,
            &config,
            &epoch_snapshot,
        )?;
        assert_eq!(
            new_miners, 2,
            "new semantics across both intersecting slots"
        );
        assert_eq!(assigned.len(), 1);

        // Reproduce the OLD algorithm's value computation in-place to keep
        // this test honest if anyone later changes `get_assigned_ingress_proofs`:
        // for each proof, take the proof signer's slots, find the first that
        // intersects block_range, return the count of unique addresses
        // assigned to *that* slot (and overwrite on each proof iteration —
        // here there is only one proof so the "last write wins" detail
        // doesn't change the result).
        let proof_address = alice.address();
        let alice_slot_indices: Vec<usize> = epoch_snapshot
            .partition_assignments
            .data_partitions
            .iter()
            .filter(|(_, pa)| {
                pa.miner_address == proof_address && pa.ledger_id == Some(DataLedger::Submit as u32)
            })
            .filter_map(|(_, pa)| pa.slot_index)
            .collect();
        // Alice is assigned only to slot 1, which intersects block_range.
        let old_miners: usize = epoch_snapshot
            .partition_assignments
            .data_partitions
            .iter()
            .filter(|(_, pa)| {
                pa.ledger_id == Some(DataLedger::Submit as u32)
                    && pa
                        .slot_index
                        .is_some_and(|i| alice_slot_indices.contains(&i))
            })
            .map(|(_, pa)| pa.miner_address)
            .collect::<HashSet<IrysAddress>>()
            .len();
        assert_eq!(
            old_miners, 1,
            "old semantics: only Alice in her single intersecting slot"
        );
        assert_ne!(
            old_miners, new_miners,
            "the rule change actually changes the computed value in this scenario"
        );

        // Call the *real* production helper that the publish-tx loop in
        // `data_txs_are_valid` uses.  Same function, same code — no modelling
        // gap between test and prod.
        let accepts = |from_assignees: usize, miners: usize, proofs_len: usize| -> bool {
            check_assigned_proof_count(from_assignees, miners, proofs_len).is_ok()
        };

        // Current network config: from_assignees = 0 in every deployed
        // ConsensusConfig (mainnet/testnet/testing).  The clamp is dead
        // (no usize < 0) and the count check is vacuously true.  Both old
        // and new produce the identical accept-everything outcome — the
        // rule change has zero effect on validation today.
        let from_assignees_current = 0;
        assert!(
            accepts(from_assignees_current, old_miners, assigned.len()),
            "old semantics under from_assignees=0 must ACCEPT"
        );
        assert!(
            accepts(from_assignees_current, new_miners, assigned.len()),
            "new semantics under from_assignees=0 must ACCEPT"
        );
        assert_eq!(
            accepts(from_assignees_current, old_miners, assigned.len()),
            accepts(from_assignees_current, new_miners, assigned.len()),
            "under current network config the rule change is invisible"
        );

        // Future hardfork config: from_assignees = 2 (matches the commented
        // post-Frontier reference at testnet_config.toml:167-168 — total=4,
        // from_assignees=2).  This is the moment the new semantics becomes
        // a visible consensus change.
        let from_assignees_future = 2;
        assert!(
            accepts(from_assignees_future, old_miners, assigned.len()),
            "old semantics under from_assignees=2: 1 proof >= clamp(2,1)=1 → ACCEPT"
        );
        let err = check_assigned_proof_count(from_assignees_future, new_miners, assigned.len())
            .expect_err("new semantics under from_assignees=2 must REJECT");
        assert!(
            matches!(
                err,
                PreValidationError::AssignedProofCountMismatch {
                    expected: 2,
                    actual: 1,
                }
            ),
            "expected AssignedProofCountMismatch {{ expected: 2, actual: 1 }}, got: {err:?}"
        );

        Ok(())
    }

    /// Zero proofs: with at least one intersecting slot `assigned_miners > 0`
    /// and `assigned_proofs` is empty.  With no intersecting slot (block_range
    /// is None / tx unconfirmed) both are 0.
    #[test_log::test(tokio::test)]
    async fn assigned_miners_zero_proofs_returns_correct_counts() -> eyre::Result<()> {
        use irys_types::partition::PartitionAssignment;

        let (_tmp, db, block_tree_guard, config, _tx_id, _data_root, header) =
            build_determinism_test_fixtures()?;

        // Register one miner to slot 1 — intersects block_range [10, 24].
        let mut epoch_snapshot = EpochSnapshot::default();
        let pa = PartitionAssignment {
            partition_hash: H256::random(),
            miner_address: IrysAddress::random(),
            ledger_id: Some(DataLedger::Submit as u32),
            slot_index: Some(1),
            packing: irys_types::partition_packing::PartitionPacking::legacy(
                &irys_types::ConsensusConfig::testing(),
            ),
        };
        epoch_snapshot
            .partition_assignments
            .data_partitions
            .insert(pa.partition_hash, pa);

        // Pass zero proofs — must still count the intersecting miners correctly.
        let (assigned, miners) = get_assigned_ingress_proofs(
            &[],
            &header,
            /* parent_height */ 5,
            &block_tree_guard,
            &db,
            &config,
            &epoch_snapshot,
        )?;
        assert!(assigned.is_empty(), "no proofs submitted");
        assert_eq!(miners, 1, "one miner in the intersecting slot");

        // With an empty epoch_snapshot (no partitions) assigned_miners == 0.
        let empty_snapshot = EpochSnapshot::default();
        let (assigned2, miners2) = get_assigned_ingress_proofs(
            &[],
            &header,
            /* parent_height */ 5,
            &block_tree_guard,
            &db,
            &config,
            &empty_snapshot,
        )?;
        assert!(assigned2.is_empty());
        assert_eq!(miners2, 0, "no partitions → zero assigned_miners");

        Ok(())
    }
}

#[cfg(test)]
mod commitment_version_tests {
    use super::*;
    use irys_types::{
        CommitmentTransactionV1, CommitmentTransactionV2, CommitmentTypeV1, CommitmentTypeV2,
        hardfork_config::{Aurora, FrontierParams, IrysHardforkConfig},
    };
    use proptest::prelude::*;
    use rstest::rstest;

    fn config_with_aurora(activation_secs: u64, min_version: u8) -> ConsensusConfig {
        ConsensusConfig {
            hardforks: IrysHardforkConfig {
                frontier: FrontierParams {
                    number_of_ingress_proofs_total: 1,
                    number_of_ingress_proofs_from_assignees: 0,
                },
                aurora: Some(Aurora {
                    activation_timestamp: UnixTimestamp::from_secs(activation_secs),
                    minimum_commitment_tx_version: min_version,
                }),
                borealis: None,
                cascade: None,
                delta: None,
                echo: None,
                fission: None,
            },
            ..ConsensusConfig::testing()
        }
    }

    fn config_without_aurora() -> ConsensusConfig {
        ConsensusConfig {
            hardforks: IrysHardforkConfig {
                frontier: FrontierParams {
                    number_of_ingress_proofs_total: 1,
                    number_of_ingress_proofs_from_assignees: 0,
                },
                aurora: None,
                borealis: None,
                cascade: None,
                delta: None,
                echo: None,
                fission: None,
            },
            ..ConsensusConfig::testing()
        }
    }

    fn make_v1_commitment(consensus: &ConsensusConfig) -> CommitmentTransaction {
        CommitmentTransaction::V1(irys_types::CommitmentV1WithMetadata {
            tx: CommitmentTransactionV1 {
                commitment_type: CommitmentTypeV1::Stake,
                ..CommitmentTransactionV1::new(consensus)
            },
            metadata: Default::default(),
        })
    }

    fn make_v2_commitment(consensus: &ConsensusConfig) -> CommitmentTransaction {
        CommitmentTransaction::V2(irys_types::CommitmentV2WithMetadata {
            tx: CommitmentTransactionV2 {
                commitment_type: CommitmentTypeV2::Stake,
                ..CommitmentTransactionV2::new(consensus)
            },
            metadata: Default::default(),
        })
    }

    #[rstest]
    #[case::no_hardfork_v1_valid(None, 999, 1, true)]
    #[case::no_hardfork_v2_valid(None, 999, 2, true)]
    #[case::before_activation_v1_valid(Some(1000), 999, 1, true)]
    #[case::before_activation_v2_valid(Some(1000), 999, 2, true)]
    #[case::at_activation_v1_invalid(Some(1000), 1000, 1, false)]
    #[case::at_activation_v2_valid(Some(1000), 1000, 2, true)]
    #[case::after_activation_v1_invalid(Some(1000), 1001, 1, false)]
    #[case::after_activation_v2_valid(Some(1000), 1001, 2, true)]
    fn version_validation_scenarios(
        #[case] activation_secs: Option<u64>,
        #[case] timestamp_secs: u64,
        #[case] tx_version: u8,
        #[case] expect_valid: bool,
    ) {
        let config = match activation_secs {
            Some(ts) => config_with_aurora(ts, 2),
            None => config_without_aurora(),
        };

        let tx = match tx_version {
            1 => make_v1_commitment(&config),
            _ => make_v2_commitment(&config),
        };
        let txs = vec![tx];

        let result = find_invalid_commitment_version(
            &config,
            &txs,
            UnixTimestamp::from_secs(timestamp_secs),
        );

        if expect_valid {
            assert!(result.is_none(), "Expected valid, got invalid");
        } else {
            assert!(result.is_some(), "Expected invalid, got valid");
            let (_, _, version, minimum) = result.unwrap();
            assert_eq!(version, tx_version);
            assert_eq!(minimum, 2);
        }
    }

    #[test]
    fn mixed_versions_returns_first_invalid() {
        let config = config_with_aurora(1000, 2);
        let v2_tx = make_v2_commitment(&config);
        let v1_tx = make_v1_commitment(&config);

        // V2 first, then V1 - should return position 1 (the V1)
        let txs = vec![v2_tx, v1_tx.clone()];
        let result = find_invalid_commitment_version(&config, &txs, UnixTimestamp::from_secs(1001));

        assert!(result.is_some());
        let (tx_id, position, version, _) = result.unwrap();
        assert_eq!(tx_id, v1_tx.id());
        assert_eq!(position, 1);
        assert_eq!(version, 1);
    }

    #[test]
    fn empty_list_returns_none() {
        let config = config_with_aurora(1000, 2);
        let txs: Vec<CommitmentTransaction> = vec![];

        let result = find_invalid_commitment_version(&config, &txs, UnixTimestamp::from_secs(1001));
        assert!(result.is_none());
    }

    proptest! {
        #[test]
        fn version_validation_property(
            activation_ts in 1000_u64..u64::MAX / 2,
            time_offset in 0_i64..2000_i64,
            tx_version in 1_u8..=3_u8,
        ) {
            let query_ts = if time_offset >= 0 {
                activation_ts.saturating_add(time_offset as u64)
            } else {
                activation_ts.saturating_sub(time_offset.unsigned_abs())
            };

            let config = config_with_aurora(activation_ts, 2);
            let tx = match tx_version {
                1 => make_v1_commitment(&config),
                _ => make_v2_commitment(&config),
            };
            let txs = vec![tx];

            let result = find_invalid_commitment_version(
                &config,
                &txs,
                UnixTimestamp::from_secs(query_ts),
            );

            let is_active = query_ts >= activation_ts;
            let should_be_valid = !is_active || tx_version >= 2;

            if should_be_valid {
                prop_assert!(result.is_none());
            } else {
                prop_assert!(result.is_some());
            }
        }
    }
}

#[cfg(test)]
mod ingress_proof_local_bytes_tests {
    use super::*;
    use irys_database::{DatabaseProviderTestExt as _, cache_chunk, cache_data_root};
    use irys_domain::{BlockTree, ChunkType, StorageModule, StorageModuleInfo};
    use irys_testing_utils::IrysBlockHeaderTestExt as _;
    use irys_testing_utils::TempDirBuilder;
    use irys_types::{
        Base64, ConsensusConfig, DataTransaction, DataTransactionLedger, LedgerChunkOffset,
        NodeConfig, PartitionChunkOffset, TxChunkOffset, UnpackedChunk, irys::IrysSigner,
        ledger_chunk_offset_ii, partition::PartitionAssignment, partition_chunk_offset_ie,
    };
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, RwLock};

    fn testing_config(base: std::path::PathBuf) -> Config {
        let node_config = NodeConfig {
            consensus: irys_types::ConsensusOptions::Custom(ConsensusConfig {
                chunk_size: 32,
                num_chunks_in_partition: 4,
                entropy_packing_iterations: 1,
                ..ConsensusConfig::testing()
            }),
            base_directory: base,
            ..NodeConfig::testing()
        };
        Config::new_with_random_peer_id(node_config)
    }

    fn open_db(path: &std::path::Path) -> DatabaseProvider {
        DatabaseProvider::for_testing(path, &path.join("cache")).unwrap()
    }

    fn one_chunk(config: &Config) -> (DataTransaction, Vec<u8>) {
        let data = vec![7_u8; config.consensus.chunk_size as usize];
        let signer = IrysSigner::random_signer(&config.consensus);
        let tx = signer
            .create_transaction(data.clone(), H256::zero())
            .unwrap();
        (signer.sign_transaction(tx).unwrap(), data)
    }

    fn cache_body(db: &DatabaseProvider, tx: &DataTransaction, data: &[u8]) {
        db.update_cache_eyre(|wtx| {
            cache_data_root(wtx, &tx.header, None)?;
            cache_chunk(
                wtx,
                &UnpackedChunk {
                    data_root: tx.header.data_root,
                    data_size: tx.header.data_size,
                    data_path: Base64(tx.proofs[0].proof.clone()),
                    bytes: Base64(data.to_vec()),
                    tx_offset: TxChunkOffset::from(0_u32),
                },
            )?;
            Ok(())
        })
        .unwrap();
    }

    fn strip_body(db: &DatabaseProvider, tx: &DataTransaction) {
        use irys_database::db_cache::CachedChunk;
        use irys_database::tables::CachedChunks;

        let path_hash = UnpackedChunk::hash_data_path(&tx.proofs[0].proof);
        db.update_cache_eyre(|wtx| {
            let existing = wtx.get::<CachedChunks>(path_hash)?.expect("cached chunk");
            wtx.put::<CachedChunks>(
                path_hash,
                CachedChunk {
                    chunk: None,
                    data_path: existing.data_path,
                },
            )?;
            Ok(())
        })
        .unwrap();
    }

    fn empty_modules() -> StorageModulesReadGuard {
        StorageModulesReadGuard::new(Arc::new(RwLock::new(Vec::new())))
    }

    async fn local_bytes(
        db: &DatabaseProvider,
        modules: &StorageModulesReadGuard,
        config: &Config,
        tx: &DataTransaction,
    ) -> Option<Vec<u8>> {
        ingress_proof_chunk_bytes_from_local(
            db,
            modules,
            config,
            tx.header.data_root,
            tx.header.data_size,
            TxChunkOffset::from(0_u32),
        )
        .await
        .unwrap()
        .0
    }

    #[tokio::test]
    async fn cache_body_is_used_when_no_storage_module_is_assigned() {
        let tmp = TempDirBuilder::new()
            .prefix("ingress-cache-body")
            .with_tracing()
            .build();
        let config = testing_config(tmp.path().to_path_buf());
        let db = open_db(&tmp.path().join("db"));
        let (tx, data) = one_chunk(&config);
        cache_body(&db, &tx, &data);
        let modules = empty_modules();
        assert_eq!(
            local_bytes(&db, &modules, &config, &tx).await.as_deref(),
            Some(data.as_slice())
        );
    }

    #[tokio::test]
    async fn index_only_row_with_no_local_body_is_a_miss() {
        let tmp = TempDirBuilder::new()
            .prefix("ingress-index-only-miss")
            .with_tracing()
            .build();
        let config = testing_config(tmp.path().to_path_buf());
        let db = open_db(&tmp.path().join("db"));
        let (tx, data) = one_chunk(&config);
        cache_body(&db, &tx, &data);
        strip_body(&db, &tx);
        let modules = empty_modules();
        assert!(local_bytes(&db, &modules, &config, &tx).await.is_none());
    }

    #[tokio::test]
    async fn index_only_row_uses_the_storage_module_body() {
        let tmp = TempDirBuilder::new()
            .prefix("ingress-index-only-sm")
            .with_tracing()
            .build();
        let config = testing_config(tmp.path().to_path_buf());
        let (tx, data) = one_chunk(&config);
        let assignment = PartitionAssignment {
            partition_hash: H256::repeat_byte(1),
            miner_address: config.node_config.miner_address(),
            ..PartitionAssignment::default()
        };
        let sm = StorageModule::new(
            &StorageModuleInfo {
                id: 0,
                partition_assignment: Some(assignment),
                submodules: vec![(partition_chunk_offset_ie!(0, 4), "hdd0".into())],
            },
            &config,
        )
        .unwrap();
        let (_, proofs) = DataTransactionLedger::merklize_tx_root(std::slice::from_ref(&tx.header));
        sm.index_transaction_data(
            &tx.header,
            &proofs[0].proof,
            LedgerChunkRange(ledger_chunk_offset_ii!(0, 0)),
            0,
        )
        .unwrap();

        let chunk_size = config.consensus.chunk_size as usize;
        let mut entropy = Vec::with_capacity(chunk_size);
        irys_packing::capacity_single::compute_entropy_chunk(
            config.node_config.miner_address(),
            0,
            sm.partition_hash().unwrap().0,
            config.consensus.entropy_packing_iterations,
            chunk_size,
            &mut entropy,
            config.consensus.chain_id,
        );
        assert!(sm.write_chunk(
            PartitionChunkOffset::from(0_u32),
            entropy,
            ChunkType::Entropy,
        ));
        sm.sync_pending_chunks().unwrap();
        sm.write_data_chunk(&UnpackedChunk {
            data_root: tx.header.data_root,
            data_size: tx.header.data_size,
            data_path: Base64(tx.proofs[0].proof.clone()),
            bytes: Base64(data.clone()),
            tx_offset: TxChunkOffset::from(0_u32),
        })
        .unwrap();
        sm.sync_pending_chunks().unwrap();

        let db = open_db(&tmp.path().join("db"));
        cache_body(&db, &tx, &data);
        strip_body(&db, &tx);
        let modules = StorageModulesReadGuard::new(Arc::new(RwLock::new(vec![Arc::new(sm)])));
        assert_eq!(
            local_bytes(&db, &modules, &config, &tx).await.as_deref(),
            Some(data.as_slice())
        );
    }

    fn store_indexed_body(
        config: &Config,
        tx: &DataTransaction,
        bytes: &[u8],
        id: usize,
    ) -> Arc<StorageModule> {
        let assignment = PartitionAssignment {
            partition_hash: H256::repeat_byte(u8::try_from(id).unwrap_or(1).saturating_add(1)),
            miner_address: config.node_config.miner_address(),
            // The module unpacks with the assignment's packing. The entropy
            // written below uses the consensus iteration count, which is legacy.
            packing: irys_types::partition_packing::PartitionPacking::legacy(&config.consensus),
            ..PartitionAssignment::default()
        };
        let sm = StorageModule::new(
            &StorageModuleInfo {
                id,
                partition_assignment: Some(assignment),
                submodules: vec![(partition_chunk_offset_ie!(0, 4), format!("hdd{id}").into())],
            },
            config,
        )
        .unwrap();
        let (_, proofs) = DataTransactionLedger::merklize_tx_root(std::slice::from_ref(&tx.header));
        sm.index_transaction_data(
            &tx.header,
            &proofs[0].proof,
            LedgerChunkRange(ledger_chunk_offset_ii!(0, 0)),
            0,
        )
        .unwrap();
        let chunk_size = config.consensus.chunk_size as usize;
        let mut entropy = Vec::with_capacity(chunk_size);
        irys_packing::capacity_single::compute_entropy_chunk(
            config.node_config.miner_address(),
            0,
            sm.partition_hash().unwrap().0,
            config.consensus.entropy_packing_iterations,
            chunk_size,
            &mut entropy,
            config.consensus.chain_id,
        );
        assert!(sm.write_chunk(
            PartitionChunkOffset::from(0_u32),
            entropy,
            ChunkType::Entropy,
        ));
        sm.sync_pending_chunks().unwrap();
        sm.write_data_chunk(&UnpackedChunk {
            data_root: tx.header.data_root,
            data_size: tx.header.data_size,
            data_path: Base64(tx.proofs[0].proof.clone()),
            bytes: Base64(bytes.to_vec()),
            tx_offset: TxChunkOffset::from(0_u32),
        })
        .unwrap();
        sm.sync_pending_chunks().unwrap();
        Arc::new(sm)
    }

    #[tokio::test]
    async fn corrupt_storage_module_body_falls_through_to_the_next_module() {
        let tmp = TempDirBuilder::new()
            .prefix("ingress-corrupt-sm")
            .with_tracing()
            .build();
        let config = testing_config(tmp.path().to_path_buf());
        let (tx, data) = one_chunk(&config);
        let mut corrupt = data.clone();
        corrupt[0] ^= 0xff;
        let bad = store_indexed_body(&config, &tx, &corrupt, 0);
        let good = store_indexed_body(&config, &tx, &data, 1);

        let db = open_db(&tmp.path().join("db"));
        cache_body(&db, &tx, &data);
        strip_body(&db, &tx);

        let only_bad = StorageModulesReadGuard::new(Arc::new(RwLock::new(vec![Arc::clone(&bad)])));
        assert!(
            local_bytes(&db, &only_bad, &config, &tx).await.is_none(),
            "a body that fails the leaf check is a miss"
        );

        let both = StorageModulesReadGuard::new(Arc::new(RwLock::new(vec![bad, good])));
        assert_eq!(
            local_bytes(&db, &both, &config, &tx).await.as_deref(),
            Some(data.as_slice()),
            "the next module's valid body is used"
        );
    }

    /// Unpacking a storage-module body must leave the async worker free to run
    /// another task. The probe is queued first. It can run only if unpack waits.
    #[tokio::test(flavor = "current_thread")]
    async fn storage_module_unpack_lets_the_async_worker_run() {
        let tmp = TempDirBuilder::new()
            .prefix("ingress-unpack-yields")
            .with_tracing()
            .build();
        let config = Config::new_with_random_peer_id(NodeConfig {
            consensus: irys_types::ConsensusOptions::Custom(ConsensusConfig {
                chunk_size: 32,
                num_chunks_in_partition: 4,
                entropy_packing_iterations: 50_000,
                ..ConsensusConfig::testing()
            }),
            base_directory: tmp.path().to_path_buf(),
            ..NodeConfig::testing()
        });
        let (tx, data) = one_chunk(&config);
        let module = store_indexed_body(&config, &tx, &data, 0);
        let db = open_db(&tmp.path().join("db"));
        cache_body(&db, &tx, &data);
        strip_body(&db, &tx);
        let modules = StorageModulesReadGuard::new(Arc::new(RwLock::new(vec![module])));

        let ran = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&ran);
        tokio::spawn(async move {
            flag.store(true, Ordering::SeqCst);
        });
        let got = ingress_proof_chunk_bytes_from_local(
            &db,
            &modules,
            &config,
            tx.header.data_root,
            tx.header.data_size,
            TxChunkOffset::from(0_u32),
        )
        .await
        .expect("local unpack");
        assert!(
            ran.load(Ordering::SeqCst),
            "unpack ran to completion without letting the async worker poll another task"
        );
        assert_eq!(got.0.as_deref(), Some(data.as_slice()));
    }

    /// Which peer bodies [`validate_full_ingress_case`] serves.
    #[derive(Clone, Copy)]
    enum IngressPeers {
        None,
        /// One unpacked body of the publish bytes.
        OneUnpacked,
        /// First body: a packing neither snapshot assigns.
        /// Second: the publish bytes packed under the parent assignment.
        /// The canonical snapshot assigns the same partition with another packing.
        ParentPackingAfterCanonicalMismatch,
    }

    /// A publish block with one chunk. `peer` serves that chunk over HTTP and
    /// the ingress handler writes it back into the cache, which is what a
    /// successful peer fetch does before the second local read.
    async fn validate_full_ingress(
        local: LocalBytes,
        peer: bool,
    ) -> Result<(), PreValidationError> {
        validate_full_ingress_case(
            local,
            if peer {
                IngressPeers::OneUnpacked
            } else {
                IngressPeers::None
            },
        )
        .await
    }

    async fn validate_full_ingress_case(
        local: LocalBytes,
        peer_case: IngressPeers,
    ) -> Result<(), PreValidationError> {
        let tmp = TempDirBuilder::new()
            .prefix("ingress-full-validation")
            .with_tracing()
            .build();
        let config = full_validation_config(tmp.path().to_path_buf());
        let mut header = IrysBlockHeader::new_mock_header();
        header.height = 0;
        let parent_ema = EmaSnapshot::genesis(&header);
        let timestamp = header.timestamp_secs();
        let epochs = irys_types::ledger_expiry::calculate_submit_ledger_expiry(
            header.height,
            config.consensus.epoch.num_blocks_in_epoch,
            config.consensus.epoch.submit_ledger_epoch_length,
        );
        let data = vec![7_u8; config.consensus.chunk_size as usize];
        let term_fee = calculate_term_storage_base_network_fee(
            data.len() as u64,
            epochs,
            &parent_ema,
            &config,
            config.publish_replica_count_at(timestamp),
            timestamp,
        )
        .expect("term fee");
        let perm_fee = calculate_perm_storage_total_fee(
            data.len() as u64,
            term_fee,
            &parent_ema,
            &config,
            timestamp,
        )
        .expect("perm fee")
        .amount;
        let signer = IrysSigner::random_signer(&config.consensus);
        let tx = signer
            .create_publish_transaction(
                data.clone(),
                H256::zero(),
                BoundedFee::new(perm_fee),
                BoundedFee::new(term_fee),
            )
            .unwrap();
        let tx = signer.sign_transaction(tx).unwrap();
        let proof = irys_types::ingress::generate_ingress_proof(
            &signer,
            tx.header.data_root,
            std::iter::once(Ok(data.as_slice())),
            config.consensus.chain_id,
            tx.header.anchor,
        )
        .unwrap();

        let publish = DataTransactionLedger {
            ledger_id: DataLedger::Publish.into(),
            tx_root: H256::zero(),
            tx_ids: H256List(vec![tx.header.id]),
            total_chunks: 0,
            expires: None,
            proofs: Some(irys_types::IngressProofsList(vec![proof])),
            required_proof_count: Some(1),
        };
        let submit = DataTransactionLedger {
            ledger_id: DataLedger::Submit.into(),
            tx_root: H256::zero(),
            tx_ids: H256List(vec![tx.header.id]),
            total_chunks: 0,
            expires: Some(5),
            proofs: None,
            required_proof_count: None,
        };
        header.data_ledgers = vec![
            publish,
            submit,
            empty_ledger(DataLedger::OneYear),
            empty_ledger(DataLedger::ThirtyDay),
        ];
        header.test_sign();

        let db = open_db(&tmp.path().join("db"));
        // The ancestor walk resolves this block from the DB. The tree genesis
        // stays empty so sealing does not require the publish body.
        db.update_eyre(|wtx| {
            irys_database::insert_block_header(wtx, &header)?;
            Ok(())
        })
        .unwrap();
        cache_body(&db, &tx, &data);
        strip_body(&db, &tx);
        let modules = match local {
            LocalBytes::ReadError => {
                let module = store_indexed_body(&config, &tx, &data, 0);
                std::fs::OpenOptions::new()
                    .write(true)
                    .open(tmp.path().join("hdd0").join("chunks.dat"))
                    .unwrap()
                    .set_len(0)
                    .unwrap();
                StorageModulesReadGuard::new(Arc::new(RwLock::new(vec![module])))
            }
            LocalBytes::IndexedNoBody => {
                let module = index_placement(&config, &tx, 0);
                StorageModulesReadGuard::new(Arc::new(RwLock::new(vec![module])))
            }
            LocalBytes::DataPathHole => {
                let module = index_placement(&config, &tx, 0);
                remember_data_path(&module, &tx);
                StorageModulesReadGuard::new(Arc::new(RwLock::new(vec![module])))
            }
            LocalBytes::NoModule => empty_modules(),
        };

        let mut genesis = IrysBlockHeader::new_mock_header();
        genesis.test_sign();
        let tree = BlockTree::new(&genesis, config.consensus.clone());
        let block_tree_guard = BlockTreeReadGuard::new(Arc::new(RwLock::new(tree)));
        let mut parent_epoch = EpochSnapshot {
            epoch_block: header.clone(),
            ..Default::default()
        };

        let (peer_bodies, parent_assignment, canonical_assignment) =
            ingress_peer_bodies(peer_case, &config, &tx, &data);
        if let Some(assignment) = parent_assignment {
            parent_epoch
                .partition_assignments
                .capacity_partitions
                .insert(assignment.partition_hash, assignment);
        }
        if let Some(assignment) = canonical_assignment {
            let parent_packing = parent_epoch
                .partition_assignments
                .get_assignment(assignment.partition_hash)
                .map(|assigned| assigned.packing);
            assert_ne!(
                parent_packing,
                Some(assignment.packing),
                "the canonical packing must differ from the parent assignment"
            );
            let tip = block_tree_guard.read().tip;
            let mut tree = block_tree_guard.write();
            let entry = tree.blocks.get_mut(&tip).expect("genesis entry");
            let mut snapshot = EpochSnapshot::default();
            // Capacity, so a data-map-only lookup cannot pass.
            snapshot
                .partition_assignments
                .capacity_partitions
                .insert(assignment.partition_hash, assignment);
            entry.epoch_snapshot = Arc::new(snapshot);
        }
        let parent_epoch = Arc::new(parent_epoch);
        let peers = match peer_bodies.as_slice() {
            [] => peer_list(None, &config),
            [body] => peer_list(Some(serve_chunk(body.clone())), &config),
            bodies => peers_sharing_api(
                serve_chunks_in_order(bodies.to_vec()),
                bodies.len(),
                &config,
            ),
        };

        let (service_senders, mut receivers) = ServiceSenders::new();
        let tree_guard = block_tree_guard.clone();
        tokio::spawn(async move {
            while let Some(msg) = receivers.block_tree.recv().await {
                if let BlockTreeServiceMessage::GetBlockTreeReadGuard { response } = msg.inner {
                    let _ = response.send(tree_guard.clone());
                }
            }
        });
        let active_peers = Arc::clone(&peers);
        tokio::spawn(async move {
            while let Some(msg) = receivers.data_sync.recv().await {
                if let crate::DataSyncServiceMessage::GetActivePeersList(response) = msg.inner {
                    let _ = response.send(Arc::clone(&active_peers));
                }
            }
        });
        let cache_db = db.clone();
        let cached_tx = tx.clone();
        let cached_data = data.clone();
        // The shared local-miss tests write the publish bytes. This case
        // writes the peer body, so an unassigned packing that is not skipped
        // fails the ingress proof.
        let persist_peer_bytes =
            matches!(peer_case, IngressPeers::ParentPackingAfterCanonicalMismatch);
        tokio::spawn(async move {
            while let Some(msg) = receivers.chunk_ingress.recv().await {
                let crate::chunk_ingress_service::ChunkIngressMessage::IngestChunk(chunk, reply, _) =
                    msg.inner
                else {
                    continue;
                };
                let bytes = if persist_peer_bytes {
                    chunk.bytes.0
                } else {
                    cached_data.clone()
                };
                put_cached_body(&cache_db, &cached_tx, &bytes);
                if let Some(reply) = reply {
                    let _ = reply.send(Ok(()));
                }
            }
        });

        let mut data_txs = HashMap::new();
        data_txs.insert(DataLedger::Publish, vec![tx.header.clone()]);
        data_txs.insert(DataLedger::Submit, vec![tx.header.clone()]);
        data_txs_are_valid(
            &config,
            &service_senders,
            &header,
            &db,
            &block_tree_guard,
            &BlockTransactions {
                data_txs,
                ..Default::default()
            },
            parent_epoch,
            parent_ema,
            &modules,
        )
        .await
    }

    fn full_validation_config(base: std::path::PathBuf) -> Config {
        let node_config = NodeConfig {
            consensus: irys_types::ConsensusOptions::Custom(ConsensusConfig {
                chunk_size: 32,
                num_chunks_in_partition: 4,
                entropy_packing_iterations: 1,
                enable_full_ingress_proof_validation: true,
                ..ConsensusConfig::testing()
            }),
            base_directory: base,
            ..NodeConfig::testing()
        };
        Config::new_with_random_peer_id(node_config)
    }

    fn empty_ledger(ledger: DataLedger) -> DataTransactionLedger {
        DataTransactionLedger {
            ledger_id: ledger.into(),
            tx_root: H256::zero(),
            tx_ids: H256List::new(),
            total_chunks: 0,
            expires: None,
            proofs: None,
            required_proof_count: None,
        }
    }

    fn index_placement(config: &Config, tx: &DataTransaction, id: usize) -> Arc<StorageModule> {
        let assignment = PartitionAssignment {
            partition_hash: H256::repeat_byte(u8::try_from(id).unwrap_or(1).saturating_add(1)),
            miner_address: config.node_config.miner_address(),
            ..PartitionAssignment::default()
        };
        let sm = StorageModule::new(
            &StorageModuleInfo {
                id,
                partition_assignment: Some(assignment),
                submodules: vec![(partition_chunk_offset_ie!(0, 4), format!("hdd{id}").into())],
            },
            config,
        )
        .unwrap();
        let (_, proofs) = DataTransactionLedger::merklize_tx_root(std::slice::from_ref(&tx.header));
        sm.index_transaction_data(
            &tx.header,
            &proofs[0].proof,
            LedgerChunkRange(ledger_chunk_offset_ii!(0, 0)),
            0,
        )
        .unwrap();
        Arc::new(sm)
    }

    fn put_cached_body(db: &DatabaseProvider, tx: &DataTransaction, data: &[u8]) {
        use irys_database::db_cache::CachedChunk;
        use irys_database::tables::CachedChunks;

        let path_hash = UnpackedChunk::hash_data_path(&tx.proofs[0].proof);
        db.update_cache_eyre(|wtx| {
            let existing = wtx.get::<CachedChunks>(path_hash)?.expect("cached chunk");
            wtx.put::<CachedChunks>(
                path_hash,
                CachedChunk {
                    chunk: Some(Base64(data.to_vec())),
                    data_path: existing.data_path,
                },
            )?;
            Ok(())
        })
        .unwrap();
    }

    fn peer_list(
        api: Option<std::net::SocketAddr>,
        config: &Config,
    ) -> Arc<
        RwLock<
            HashMap<
                IrysAddress,
                crate::data_sync_service::peer_bandwidth_manager::PeerBandwidthManager,
            >,
        >,
    > {
        use crate::data_sync_service::peer_bandwidth_manager::PeerBandwidthManager;
        use irys_types::{PeerAddress, PeerListItem};

        let mut map = HashMap::new();
        if let Some(api) = api {
            let miner = IrysAddress::from([3_u8; 20]);
            let item = PeerListItem {
                mining_address: miner,
                address: PeerAddress {
                    api,
                    gossip: api,
                    ..Default::default()
                },
                is_online: true,
                ..Default::default()
            };
            map.insert(miner, PeerBandwidthManager::new(&miner, &item, config));
        }
        Arc::new(RwLock::new(map))
    }

    fn serve_chunk(body: Vec<u8>) -> std::net::SocketAddr {
        use std::io::{Read as _, Write as _};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let Ok(mut stream) = listener.accept().map(|(stream, _)| stream) else {
                return;
            };
            let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
            let mut buf = Vec::new();
            let mut tmp = [0_u8; 1024];
            loop {
                match stream.read(&mut tmp) {
                    Ok(0) => break,
                    Ok(n) => {
                        buf.extend_from_slice(&tmp[..n]);
                        if buf.windows(4).any(|window| window == b"\r\n\r\n") {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(&body);
        });
        addr
    }

    /// Serves `bodies` in order, one HTTP response per connection.
    /// `accept` gives up after a few seconds so a client that stops early
    /// does not leave the test process waiting on this thread.
    fn serve_chunks_in_order(bodies: Vec<Vec<u8>>) -> std::net::SocketAddr {
        use std::io::{Read as _, Write as _};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
            for body in bodies {
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            if std::time::Instant::now() > deadline {
                                return;
                            }
                            std::thread::sleep(std::time::Duration::from_millis(10));
                        }
                        Err(_) => return,
                    }
                };
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                let mut buf = Vec::new();
                let mut tmp = [0_u8; 1024];
                loop {
                    match stream.read(&mut tmp) {
                        Ok(0) => break,
                        Ok(n) => {
                            buf.extend_from_slice(&tmp[..n]);
                            if buf.windows(4).any(|window| window == b"\r\n\r\n") {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(&body);
            }
        });
        addr
    }

    fn peers_sharing_api(
        api: std::net::SocketAddr,
        count: usize,
        config: &Config,
    ) -> Arc<
        RwLock<
            HashMap<
                IrysAddress,
                crate::data_sync_service::peer_bandwidth_manager::PeerBandwidthManager,
            >,
        >,
    > {
        use crate::data_sync_service::peer_bandwidth_manager::PeerBandwidthManager;
        use irys_types::{PeerAddress, PeerListItem};

        let mut map = HashMap::new();
        for index in 0..count {
            let miner = IrysAddress::repeat_byte(u8::try_from(index + 1).expect("peer index"));
            let item = PeerListItem {
                mining_address: miner,
                address: PeerAddress {
                    api,
                    gossip: api,
                    ..Default::default()
                },
                is_online: true,
                ..Default::default()
            };
            map.insert(miner, PeerBandwidthManager::new(&miner, &item, config));
        }
        Arc::new(RwLock::new(map))
    }

    fn ingress_peer_bodies(
        peer_case: IngressPeers,
        config: &Config,
        tx: &DataTransaction,
        data: &[u8],
    ) -> (
        Vec<Vec<u8>>,
        Option<PartitionAssignment>,
        Option<PartitionAssignment>,
    ) {
        match peer_case {
            IngressPeers::None => (Vec::new(), None, None),
            IngressPeers::OneUnpacked => (
                vec![
                    serde_json::to_vec(&irys_types::ChunkFormat::Unpacked(UnpackedChunk {
                        data_root: tx.header.data_root,
                        data_size: tx.header.data_size,
                        data_path: Base64(tx.proofs[0].proof.clone()),
                        bytes: Base64(data.to_vec()),
                        tx_offset: TxChunkOffset::from(0_u32),
                    }))
                    .unwrap(),
                ],
                None,
                None,
            ),
            IngressPeers::ParentPackingAfterCanonicalMismatch => {
                let miner = IrysAddress::repeat_byte(0xA1);
                let partition_hash = H256::repeat_byte(0x11);
                let parent_packing = PartitionPacking::Sha256Matrix { iterations: 3 };
                let canonical_packing = PartitionPacking::Sha256Matrix { iterations: 9 };
                let parent_assignment = PartitionAssignment {
                    partition_hash,
                    miner_address: miner,
                    ledger_id: None,
                    slot_index: None,
                    packing: parent_packing,
                };
                let canonical_assignment = PartitionAssignment {
                    packing: canonical_packing,
                    ..parent_assignment
                };
                let wrong = PartitionPacking::Sha256Matrix { iterations: 1 };
                let wrong_plain = vec![0xAB_u8; data.len()];
                assert_ne!(wrong_plain, data);
                let chain_id = config.consensus.chain_id;
                (
                    vec![
                        packed_ingress_body(
                            tx,
                            &wrong_plain,
                            miner,
                            partition_hash,
                            wrong,
                            chain_id,
                        ),
                        packed_ingress_body(
                            tx,
                            data,
                            miner,
                            partition_hash,
                            parent_packing,
                            chain_id,
                        ),
                    ],
                    Some(parent_assignment),
                    Some(canonical_assignment),
                )
            }
        }
    }

    fn packed_ingress_body(
        tx: &DataTransaction,
        plain: &[u8],
        miner: IrysAddress,
        partition_hash: H256,
        packing: PartitionPacking,
        chain_id: u64,
    ) -> Vec<u8> {
        let mut entropy = Vec::new();
        irys_packing::compute_entropy(
            packing,
            miner,
            0,
            partition_hash,
            plain.len(),
            &mut entropy,
            chain_id,
        );
        let packed =
            irys_packing::packing_xor_vec_u8(entropy, plain).expect("plain fits the entropy");
        serde_json::to_vec(&irys_types::ChunkFormat::Packed(irys_types::PackedChunk {
            data_root: tx.header.data_root,
            data_size: tx.header.data_size,
            data_path: Base64(tx.proofs[0].proof.clone()),
            bytes: Base64(packed),
            tx_offset: TxChunkOffset::from(0_u32),
            packing_address: miner,
            partition_offset: PartitionChunkOffset::from(0_u32),
            partition_hash,
            packing,
        }))
        .unwrap()
    }

    enum LocalBytes {
        ReadError,
        IndexedNoBody,
        /// Index names a data path and the file has no body.
        DataPathHole,
        NoModule,
    }

    /// Name the chunk in the offset index without writing its bytes.
    fn remember_data_path(sm: &StorageModule, tx: &DataTransaction) {
        use irys_database::submodule::SubmoduleStore as _;

        let path = tx.proofs[0].proof.clone();
        let path_hash = UnpackedChunk::hash_data_path(&path);
        let offset = PartitionChunkOffset::from(0_u32);
        let (_, submodule) = sm.get_submodule_for_offset(offset).unwrap();
        submodule
            .db
            .update(|write| {
                write.write_data_path_updates(vec![(offset, path_hash, path)])?;
                Ok(())
            })
            .unwrap();
    }

    /// A local disk error must not stop validation when a peer has the chunk.
    #[tokio::test]
    async fn local_read_error_with_peer_chunk_is_valid() {
        validate_full_ingress(LocalBytes::ReadError, true)
            .await
            .expect("a peer chunk is valid when the local read failed");
    }

    /// A local disk error, and no peer body, is a node fault.
    #[tokio::test]
    async fn local_read_error_with_no_peer_is_a_node_fault() {
        let err = validate_full_ingress(LocalBytes::ReadError, false)
            .await
            .expect_err("no source produced the chunk");
        assert!(
            err.is_node_fault(),
            "a failed local read must be a node fault, got {err:?}"
        );
        assert!(
            !matches!(err, PreValidationError::InvalidIngressProof { .. }),
            "a failed local read must not be a consensus rejection, got {err:?}"
        );
    }

    /// No placement and no peer is a completed miss.
    #[tokio::test]
    async fn clean_local_miss_with_no_peer_is_invalid_ingress_proof() {
        let err = validate_full_ingress(LocalBytes::NoModule, false)
            .await
            .expect_err("no source produced the chunk");
        assert!(
            matches!(err, PreValidationError::InvalidIngressProof { .. }),
            "a clean miss must stay a consensus rejection, got {err:?}"
        );
    }

    /// An indexed path with no body yet is a miss. A peer can still supply it.
    #[tokio::test]
    async fn indexed_placement_without_body_and_peer_chunk_is_valid() {
        validate_full_ingress(LocalBytes::IndexedNoBody, true)
            .await
            .expect("a peer chunk is valid when the local body is not migrated");
    }

    /// A data-path row with no body is a hole. No peer: consensus rejection.
    /// A truncated `chunks.dat` is still a node fault.
    #[tokio::test]
    async fn data_path_hole_with_no_peer_is_invalid_ingress_proof() {
        let err = validate_full_ingress(LocalBytes::DataPathHole, false)
            .await
            .expect_err("a hole with no peer produces no chunk");
        assert!(
            matches!(err, PreValidationError::InvalidIngressProof { .. }),
            "a storage hole must stay a consensus rejection, got {err:?}"
        );
        assert!(
            !err.is_node_fault(),
            "a storage hole must not abort the node, got {err:?}"
        );

        let err = validate_full_ingress(LocalBytes::ReadError, false)
            .await
            .expect_err("a failed local read with no peer produces no chunk");
        assert!(
            err.is_node_fault(),
            "a failed local read must be a node fault, got {err:?}"
        );
    }

    /// That same miss, with no peer, stays a consensus rejection.
    #[tokio::test]
    async fn indexed_placement_without_body_and_no_peer_is_invalid_ingress_proof() {
        let err = validate_full_ingress(LocalBytes::IndexedNoBody, false)
            .await
            .expect_err("an unmigrated body with no peer is a miss");
        assert!(
            matches!(err, PreValidationError::InvalidIngressProof { .. }),
            "an unmigrated body must stay a consensus rejection, got {err:?}"
        );
        assert!(
            !err.is_node_fault(),
            "an unmigrated body must not abort the node, got {err:?}"
        );
    }

    /// The valid body matches the parent assignment and not the canonical one.
    /// A check against the canonical snapshot skips that body and the proof fails.
    #[tokio::test]
    async fn parent_packing_is_used_when_canonical_packing_differs() {
        validate_full_ingress_case(
            LocalBytes::NoModule,
            IngressPeers::ParentPackingAfterCanonicalMismatch,
        )
        .await
        .expect("the parent assignment accepts the packed peer chunk");
    }
}

#[cfg(test)]
mod canonical_header_field_tests {
    use super::*;
    use irys_types::{Base64, IngressProofsList, Signable as _};

    fn signing_bytes(header: &IrysBlockHeader) -> Vec<u8> {
        let mut buf = Vec::new();
        header.encode_for_signing(&mut buf);
        buf
    }

    fn data_poa_header() -> IrysBlockHeader {
        let mut header = IrysBlockHeader::new_mock_header();
        header.poa.ledger_id = Some(DataLedger::Publish.into());
        header.poa.tx_path = Some(Base64(vec![1, 2, 3]));
        header.poa.data_path = Some(Base64(vec![4, 5, 6]));
        header
    }

    #[test]
    fn honest_headers_are_canonical() {
        assert!(block_header_fields_are_canonical(&IrysBlockHeader::new_mock_header()).is_ok());
        assert!(block_header_fields_are_canonical(&data_poa_header()).is_ok());

        // Entropy PoA from a data partition: ledger_id set, no paths.
        let mut entropy = IrysBlockHeader::new_mock_header();
        entropy.poa.ledger_id = Some(DataLedger::Submit.into());
        assert!(block_header_fields_are_canonical(&entropy).is_ok());
    }

    #[test]
    fn data_poa_without_ledger_id_is_rejected_and_shares_signing_bytes() {
        let honest = data_poa_header();
        let mut twin = honest.clone();
        twin.poa.ledger_id = None;

        assert_eq!(signing_bytes(&honest), signing_bytes(&twin));
        assert!(!twin.poa.is_data_poa());
        assert_eq!(
            block_header_fields_are_canonical(&twin),
            Err(PreValidationError::PoALedgerIdMissing)
        );

        let mut only_tx_path = twin.clone();
        only_tx_path.poa.data_path = None;
        assert_eq!(
            block_header_fields_are_canonical(&only_tx_path),
            Err(PreValidationError::PoALedgerIdMissing)
        );
    }

    /// `Base64` encodes as an RLP list, so an absent `Option<Base64>` PoA field
    /// (`0x80`) and an empty one have different signing bytes, even when a
    /// later field is set. With a byte-string encoding they would share the
    /// block hash, and validation reads the two forms differently.
    #[test]
    fn absent_and_empty_base64_poa_fields_have_different_signing_bytes() {
        let honest = data_poa_header();

        let mut absent_tx_path = honest.clone();
        absent_tx_path.poa.tx_path = None;
        let mut empty_tx_path = honest.clone();
        empty_tx_path.poa.tx_path = Some(Base64(vec![]));
        assert_ne!(
            signing_bytes(&absent_tx_path),
            signing_bytes(&empty_tx_path)
        );

        let mut absent_chunk = honest.clone();
        absent_chunk.poa.chunk = None;
        let mut empty_chunk = honest;
        empty_chunk.poa.chunk = Some(Base64(vec![]));
        assert_ne!(signing_bytes(&absent_chunk), signing_bytes(&empty_chunk));
    }

    /// Data PoA from `data_poa_header` with the given paths.
    fn header_with_paths(tx_path: Option<Vec<u8>>, data_path: Option<Vec<u8>>) -> IrysBlockHeader {
        let mut header = data_poa_header();
        header.poa.tx_path = tx_path.map(Base64);
        header.poa.data_path = data_path.map(Base64);
        header
    }

    /// A mixed pair is not a data PoA, so `poa_is_valid` checks it against
    /// entropy and never reads the path bytes.
    #[test]
    fn capacity_poa_with_a_path_is_rejected() {
        let header = header_with_paths(None, Some(vec![0xAB; 1024]));
        assert!(!header.poa.is_data_poa());
        assert_eq!(
            block_header_fields_are_canonical(&header),
            Err(PreValidationError::PoAPathsNotCanonical)
        );
    }

    #[rstest::rstest]
    #[case::only_tx_path(Some(vec![1, 2, 3]), None)]
    #[case::only_data_path(None, Some(vec![4, 5, 6]))]
    #[case::empty_tx_path(Some(vec![]), Some(vec![4, 5, 6]))]
    #[case::empty_data_path(Some(vec![1, 2, 3]), Some(vec![]))]
    #[case::both_paths_empty(Some(vec![]), Some(vec![]))]
    #[case::only_empty_tx_path(Some(vec![]), None)]
    #[case::only_empty_data_path(None, Some(vec![]))]
    fn poa_paths_must_be_both_non_empty_or_both_absent(
        #[case] tx_path: Option<Vec<u8>>,
        #[case] data_path: Option<Vec<u8>>,
    ) {
        assert_eq!(
            block_header_fields_are_canonical(&header_with_paths(tx_path, data_path)),
            Err(PreValidationError::PoAPathsNotCanonical)
        );
    }

    /// The rule runs first in `prevalidate_block`, before any signature or PoA work.
    #[rstest::rstest]
    #[case::only_data_path(None, Some(vec![4, 5, 6]))]
    #[case::empty_tx_path(Some(vec![]), Some(vec![4, 5, 6]))]
    #[tokio::test]
    async fn prevalidate_block_rejects_non_canonical_poa_paths(
        #[case] tx_path: Option<Vec<u8>>,
        #[case] data_path: Option<Vec<u8>>,
    ) {
        let block = header_with_paths(tx_path, data_path);
        let sealed_block =
            SealedBlock::new_unchecked(Arc::new(block), BlockTransactions::default());
        let previous_block = IrysBlockHeader::new_mock_header();
        let parent_ema_snapshot = EmaSnapshot::genesis(&previous_block);
        let config = Config::new_with_random_peer_id(irys_types::NodeConfig::testing());
        let snapshot = EpochSnapshot {
            config: config.clone(),
            ..Default::default()
        };
        let pool = Arc::new(irys_vdf::build_verification_pool(&config.vdf));
        let reward_curve = Arc::new(crate::block_reward::reward_curve_from_config(
            &config.consensus,
        ));

        let error = prevalidate_block(
            &sealed_block,
            &previous_block,
            Arc::new(snapshot),
            config,
            pool,
            reward_curve,
            &parent_ema_snapshot,
        )
        .await
        .expect_err("a non-canonical PoA must be rejected");
        assert_eq!(error, PreValidationError::PoAPathsNotCanonical);
        assert_eq!(error.classify(), ErrorClass::Consensus);
        assert_eq!(error.metric_reason(), "poa_paths_not_canonical");
    }

    #[test]
    fn publish_ledger_with_expires_is_rejected_and_shares_signing_bytes() {
        let mut honest = IrysBlockHeader::new_mock_header();
        honest.data_ledgers[DataLedger::Publish].proofs = Some(IngressProofsList(vec![]));
        assert_eq!(honest.data_ledgers[DataLedger::Publish].expires, None);
        let mut twin = honest.clone();
        twin.data_ledgers[DataLedger::Publish].expires = Some(0);

        assert!(block_header_fields_are_canonical(&honest).is_ok());
        assert_eq!(signing_bytes(&honest), signing_bytes(&twin));
        assert_eq!(
            block_header_fields_are_canonical(&twin),
            Err(PreValidationError::TermLedgerExpiryMismatch {
                ledger_id: DataLedger::Publish.into(),
                expected: None,
                actual: Some(0),
            })
        );
    }
}

#[cfg(test)]
mod engine_client_error_tests {
    use super::*;
    use jsonrpsee_http_client::transport::Error as HttpTransportError;

    #[test]
    fn oversized_request_is_a_rejected_payload() {
        let error =
            jsonrpsee_core::client::Error::Transport(HttpTransportError::RequestTooLarge.into());
        assert!(matches!(
            classify_engine_client_error(&error),
            SubmitPayloadError::PayloadRejected(_)
        ));
    }

    #[test]
    fn connection_failure_is_a_local_transport_failure() {
        let error = jsonrpsee_core::client::Error::Transport(
            HttpTransportError::Rejected { status_code: 503 }.into(),
        );
        assert!(matches!(
            classify_engine_client_error(&error),
            SubmitPayloadError::LocalTransport(_)
        ));
        assert!(matches!(
            classify_engine_client_error(&jsonrpsee_core::client::Error::RequestTimeout),
            SubmitPayloadError::LocalTransport(_)
        ));
    }

    /// The startup gas-limit check uses a copy of the engine client's request
    /// limit; it must match the jsonrpsee default the client uses.
    #[test]
    fn engine_client_request_limit_copy_matches_jsonrpsee_default() {
        assert_eq!(
            irys_types::config::ENGINE_CLIENT_MAX_REQUEST_BYTES,
            u64::from(jsonrpsee_core::TEN_MB_SIZE_BYTES),
        );
    }
}

#[cfg(test)]
mod pending_resize_tests {
    use super::*;
    use irys_types::{
        ConsensusConfig, DataLedger, UnixTimestamp, hardfork_config::Fission,
        partition_resize::PartitionResizeState,
    };

    #[test]
    fn submit_assignees_follow_epoch_partition_resize() {
        let mut snapshot = EpochSnapshot::default();
        let miner = IrysAddress::repeat_byte(1);
        let hash = H256::repeat_byte(2);
        snapshot.partition_assignments.data_partitions.insert(
            hash,
            irys_types::partition::PartitionAssignment {
                partition_hash: hash,
                miner_address: miner,
                ledger_id: Some(DataLedger::Submit as u32),
                slot_index: Some(1),
                packing: irys_types::partition_packing::PartitionPacking::legacy(
                    &snapshot.config.consensus,
                ),
            },
        );
        let legacy_chunks = snapshot.partition_chunks();
        let resized_chunks = legacy_chunks / 2;
        let range = LedgerChunkRange(ie(
            LedgerChunkOffset::from(resized_chunks),
            LedgerChunkOffset::from(legacy_chunks),
        ));
        assert!(submit_assignees_for_range(&range, &snapshot).is_empty());

        // Slot 1 moves into this range only after the branch-local activation.
        snapshot.partition_resize = Some(PartitionResizeState {
            params: Fission {
                partition_chunks: resized_chunks,
                recall_chunks: 1,
                entropy_packing_iterations: snapshot.config.consensus.entropy_packing_iterations,
                ..Fission::proposed(UnixTimestamp::from_secs(0))
            },
            activation_height: snapshot.config.consensus.epoch.num_blocks_in_epoch,
            activation_hash: H256::repeat_byte(3),
            sampling_origin: 0,
            preserved_id_floor: 0,
            reference_partition_chunks: legacy_chunks,
        });
        assert_eq!(
            submit_assignees_for_range(&range, &snapshot),
            HashSet::from([miner])
        );
    }

    fn block_with_submit_chunks(total_chunks: u64) -> IrysBlockHeader {
        let mut block = IrysBlockHeader::default();
        block.data_ledgers = vec![DataTransactionLedger {
            ledger_id: DataLedger::Submit as u32,
            total_chunks,
            ..Default::default()
        }];
        block
    }

    /// Blocks on a branch where Fission is scheduled but not yet active must
    /// keep the data ledgers empty; once activated, or never scheduled, the
    /// rule does not apply.
    #[test]
    fn pending_resize_rejects_non_empty_data_ledgers() {
        let mut config = ConsensusConfig::testing();
        let fission = Fission::proposed(UnixTimestamp::from_secs(0));
        config.hardforks.fission = Some(fission);
        let pending = EpochConsensusContext::new(&config, None);
        assert!(
            data_ledgers_empty_while_pending_resize(&block_with_submit_chunks(0), &pending).is_ok()
        );
        assert!(matches!(
            data_ledgers_empty_while_pending_resize(&block_with_submit_chunks(1), &pending),
            Err(PreValidationError::DataLedgersNotEmptyWhilePendingResize {
                ledger_id,
                total_chunks: 1,
            }) if ledger_id == DataLedger::Submit as u32
        ));

        let activated = EpochConsensusContext::new(
            &config,
            Some(PartitionResizeState {
                params: fission,
                activation_height: config.epoch.num_blocks_in_epoch,
                activation_hash: H256::repeat_byte(7),
                sampling_origin: 2,
                preserved_id_floor: 0,
                reference_partition_chunks: config.num_chunks_in_partition,
            }),
        );
        assert!(
            data_ledgers_empty_while_pending_resize(&block_with_submit_chunks(1), &activated)
                .is_ok()
        );

        let unscheduled = EpochConsensusContext::new(&ConsensusConfig::testing(), None);
        assert!(
            data_ledgers_empty_while_pending_resize(&block_with_submit_chunks(1), &unscheduled)
                .is_ok()
        );
    }
}
