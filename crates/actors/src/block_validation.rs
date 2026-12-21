use crate::block_reward::{full_block_reward, split_block_reward};
use crate::block_tree_service::BlockTreeServiceMessage;
use crate::data_tx_validation::{DataTxStructuralDefect, data_tx_structural_defect};
use crate::ingress_proof_coverage::{
    CoverageRuleError, IngressProofGroup, check_group_order, check_no_idle_proofs, credit_tx,
    required_coverage, touched_slot_ranges as coverage_touched_slot_ranges,
};
use crate::{
    block_ancestry::walk_ancestors_tree_then_db,
    block_producer::ledger_expiry,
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
use irys_types::DataRoot;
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
    SendTraced as _, SystemLedger, TxChunkOffset, U256, UnixTimestamp, checked_tx_chunk_count,
    consensus_context::EpochConsensusContext,
    data_tree::{verify_data_chunk, verify_data_chunk_path},
    hardfork_config::{Activation, Cascade, ForEpoch, IrysHardforkConfig},
    partition_packing::PartitionPacking,
    partition_resize::PartitionGeometry,
    transaction::fee_distribution::{PublishFeeCharges, TermFeeCharges},
};
use irys_types::{CommitmentTypeV2, IrysTransactionCommon, VersionDiscriminant as _};
use irys_types::{IngressProof, LedgerChunkOffset};
use irys_types::{IrysTransactionId, u256_from_le_bytes as hash_to_number};
use irys_vdf::last_step_checkpoints_is_valid;
use irys_vdf::state::VdfStateReadonly;
use itertools::*;
use nodit::InclusiveInterval as _;
use rayon::prelude::*;
use reth::chainspec::MIN_TRANSACTION_GAS;
use reth::revm::primitives::{Address, FixedBytes};
use reth::rpc::api::EngineApiClient as _;
use reth::rpc::types::engine::ExecutionPayload;
use reth_db::Database as _;
use reth_db::transaction::DbTx as _;
use reth_ethereum_primitives::{Block, TransactionSigned};
use std::{
    collections::{BTreeSet, HashMap, HashSet},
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
    #[error("block header version mismatch: expected {expected}, got {got}")]
    BlockHeaderVersionMismatch { expected: u8, got: u8 },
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
    #[error("Transaction {tx_id} violates an ingress proof coverage rule: {rule}")]
    IngressProofCoverageRule {
        tx_id: H256,
        rule: CoverageRuleError,
    },
    #[error("Invalid last_diff_timestamp (expected {expected} got {got})")]
    LastDiffTimestampMismatch {
        expected: UnixTimestampMs,
        got: UnixTimestampMs,
    },
    #[error("Invalid ledger id {ledger_id}")]
    LedgerIdInvalid { ledger_id: u32 },
    #[error("Invalid merkle proof: {0}")]
    MerkleProofInvalid(String),
    #[error("Non-Publish ledger {ledger_id} must not have ingress proof fields")]
    NonPublishLedgerHasIngressProofFields { ledger_id: u32 },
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
    /// A PoA with `tx_path` or `data_path` set must name its ledger. A version 1
    /// header signature cannot tell `ledger_id = None` from `Some(0)`.
    #[error("PoA carries a tx_path or data_path but no ledger_id")]
    PoALedgerIdMissing,
    /// A PoA carries `tx_path` and `data_path` both non-empty, or neither.
    /// PoA validation checks the paths of a data PoA only, so a path on any
    /// other PoA would be unchecked bytes in the signed header.
    #[error("PoA must carry tx_path and data_path both non-empty, or neither")]
    PoAPathsNotCanonical,
    /// A version 2 capacity PoA has no paths. A ledger id there is not read,
    /// so it would be free bytes in the block hash. Version 1 still allows it:
    /// its signature cannot tell `None` from `Some(0)`.
    #[error("version 2 capacity PoA must not carry ledger_id")]
    PoACapacityLedgerId,
    /// A version 2 capacity PoA has no chunk. The entropy check reads
    /// `chunk_hash` and `solution_hash`. A carried chunk is a second form.
    #[error("version 2 capacity PoA must not carry a chunk")]
    PoACapacityChunkPresent,
    /// A version 2 system ledger entry with no transaction ids adds a hash
    /// input that validation does not read.
    #[error("system ledger {ledger_id} has no transaction ids")]
    SystemLedgerEmpty { ledger_id: u32 },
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
    #[error("Publish ledger has {group_count} ingress proof groups for {tx_count} transactions")]
    PublishLedgerProofGroupCountMismatch { group_count: usize, tx_count: usize },
    #[error(
        "Incorrect Ingress proof count to publish a transaction. Expected: {expected}, Actual: {actual}"
    )]
    IngressProofCountMismatch { expected: usize, actual: usize },
    #[error("Too many ingress proofs in block: max {max}, got {got}")]
    TooManyIngressProofs { max: u16, got: usize },
    #[error(
        "Incorrect number of ingress proofs from assigned owners. Expected {expected}, Actual: {actual}"
    )]
    AssignedProofCountMismatch { expected: usize, actual: usize },
    #[error("Transaction {tx_id} has invalid ingress proof: {reason}")]
    InvalidIngressProof { tx_id: H256, reason: String },
    #[error("Ingress proof mismatch for transaction {tx_id}")]
    IngressProofMismatch { tx_id: H256 },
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

    /// The ledger `tx_root` does not match the noted root of its transactions.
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
    /// Parent `total_chunks` plus this block's chunk counts does not fit in `u64`.
    /// A saturated header would disagree with the transaction root and with the
    /// block index, so the block is invalid. An exact fit at `u64::MAX` is not
    /// this error.
    #[error("ledger {ledger_id} chunk total overflows u64: {start} + {added} does not fit")]
    LedgerChunkTotalOverflow {
        ledger_id: u32,
        start: u64,
        added: u64,
    },

    /// A data transaction with `data_size == 0` was included in a ledger. A zero-size
    /// tx stores no data and would inject a zero-width leaf into the ledger `tx_root`
    /// tree, colliding start offsets with the following transaction and breaking PoA
    /// owning-transaction recovery from the block-relative ranges.
    #[error("zero-size data tx {txid} in ledger {ledger_id}")]
    ZeroSizeDataTx { ledger_id: u32, txid: H256 },

    /// A data transaction's committed `prefix_size` exceeds its `data_size`.
    /// A prefix cannot be longer than the data.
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
            | Self::BlockHeaderVersionMismatch { .. }
            | Self::BlockSignatureInvalid
            | Self::CascadeNotConfigured { .. }
            | Self::CommitmentVersionInvalid { .. }
            | Self::CumulativeDifficultyMismatch { .. }
            | Self::DataLedgersNotEmptyWhilePendingResize { .. }
            | Self::DataLedgerExtractionFailed(_)
            | Self::DifficultyMismatch { .. }
            | Self::EmaMismatch
            | Self::HeightInvalid { .. }
            | Self::IngressProofCountMismatch { .. }
            | Self::TooManyIngressProofs { .. }
            | Self::IngressProofCoverageRule { .. }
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
            | Self::NonPublishLedgerHasIngressProofFields { .. }
            | Self::OraclePriceInvalid
            | Self::PartitionAssignmentMissing { .. }
            | Self::PartitionAssignmentSlotIndexMissing { .. }
            | Self::PartitionAssignmentSlotIndexTooLarge { .. }
            | Self::PoACapacityChunkMismatch { .. }
            | Self::PoAChunkHashMismatch { .. }
            | Self::PoAChunkMissing
            | Self::PoALedgerIdMissing
            | Self::PoAPathsNotCanonical
            | Self::PoACapacityLedgerId
            | Self::PoACapacityChunkPresent
            | Self::SystemLedgerEmpty { .. }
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
            | Self::PublishLedgerProofGroupCountMismatch { .. }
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
            | Self::LedgerChunkTotalOverflow { .. }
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
            Self::BlockHeaderVersionMismatch { .. } => "block_header_version_mismatch",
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
            Self::NonPublishLedgerHasIngressProofFields { .. } => {
                "non_publish_ledger_has_ingress_proof_fields"
            }
            Self::OraclePriceInvalid => "oracle_price_invalid",
            Self::UpdateCacheForScheduledValidationError(_) => "update_cache_scheduled_validation",
            Self::PoACapacityChunkMismatch { .. } => "poa_capacity_chunk_mismatch",
            Self::PoAChunkHashMismatch { .. } => "poa_chunk_hash_mismatch",
            Self::PoAChunkMissing => "poa_chunk_missing",
            Self::PoALedgerIdMissing => "poa_ledger_id_missing",
            Self::PoAPathsNotCanonical => "poa_paths_not_canonical",
            Self::PoACapacityLedgerId => "poa_capacity_ledger_id",
            Self::PoACapacityChunkPresent => "poa_capacity_chunk_present",
            Self::SystemLedgerEmpty { .. } => "system_ledger_empty",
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
            Self::PublishLedgerProofGroupCountMismatch { .. } => {
                "publish_ledger_proof_group_count_mismatch"
            }
            Self::IngressProofCountMismatch { .. } => "ingress_proof_count_mismatch",
            Self::TooManyIngressProofs { .. } => "too_many_ingress_proofs",
            Self::IngressProofCoverageRule { .. } => "ingress_proof_coverage_rule",
            Self::AssignedProofCountMismatch { .. } => "assigned_proof_count_mismatch",
            Self::InvalidIngressProof { .. } => "invalid_ingress_proof",
            Self::IngressProofMismatch { .. } => "ingress_proof_mismatch",
            Self::UnstakedIngressProofSigner { .. } => "unstaked_ingress_proof_signer",
            Self::DatabaseError { .. } => "database_error",
            Self::InvalidEpochSnapshot { .. } => "invalid_epoch_snapshot",
            Self::TooManyDataTxs { .. } => "too_many_data_txs",
            Self::TooManyPublishTxs { .. } => "too_many_publish_txs",
            Self::TxRootMismatch { .. } => "tx_root_mismatch",
            Self::TotalChunksMismatch { .. } => "total_chunks_mismatch",
            Self::LedgerChunkTotalOverflow { .. } => "ledger_chunk_total_overflow",
            Self::DataLedgersNotEmptyWhilePendingResize { .. } => {
                "data_ledgers_not_empty_while_pending_resize"
            }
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
/// The signature of a version 1 header covers its RLP encoding, where an absent
/// `Option` field can share its encoding with a zero value. In every version, a
/// field that validation does not read would be unchecked bytes. A header
/// therefore has one canonical form:
/// - the PoA fields are canonical (see [`poa_fields_are_canonical`]);
/// - version 1: `vdf_difficulty` is not `Some(0)` when `next_vdf_difficulty` is set;
/// - version 2: a capacity PoA has `ledger_id = None`; both VDF difficulty fields
///   are `None`; a system ledger entry has at least one transaction id;
/// - the Publish ledger has `expires = None` (see `validate_term_ledger_expiry`).
/// - only the Publish ledger may carry ingress proofs or a required proof count.
///
/// Cheap and independent of chain state, so it runs first in `prevalidate_block`,
/// before any signature work. Empty `vdf.steps` is rejected later, after the
/// block signature and before ingress-proof signature recovery.
pub fn block_header_fields_are_canonical(
    block: &IrysBlockHeader,
) -> Result<(), PreValidationError> {
    poa_fields_are_canonical(&block.poa)?;
    match block {
        IrysBlockHeader::V1(block) => {
            if block.vdf_limiter_info.vdf_difficulty == Some(0)
                && block.vdf_limiter_info.next_vdf_difficulty.is_some()
            {
                return Err(PreValidationError::VDFCheckpointsInvalid(
                    "vdf_difficulty cannot be zero when next_vdf_difficulty is set".to_owned(),
                ));
            }
        }
        IrysBlockHeader::V2(block) => {
            // Paths are both absent or both non-empty here. A data PoA reads its
            // ledger id. A capacity PoA does not, so the id would be free bytes.
            if block.poa.ledger_id.is_some() && !block.poa.is_data_poa() {
                return Err(PreValidationError::PoACapacityLedgerId);
            }
            // A version 2 capacity PoA carries no chunk. The entropy check uses
            // `chunk_hash` and `solution_hash`. Version 1 still carries the chunk.
            if block.poa.chunk.is_some()
                && block.poa.tx_path.is_none()
                && block.poa.data_path.is_none()
            {
                return Err(PreValidationError::PoACapacityChunkPresent);
            }
            if block.vdf_limiter_info.vdf_difficulty.is_some()
                || block.vdf_limiter_info.next_vdf_difficulty.is_some()
            {
                return Err(PreValidationError::VDFCheckpointsInvalid(
                    "v2 header must leave vdf_difficulty and next_vdf_difficulty unset".to_owned(),
                ));
            }
            for ledger in &block.system_ledgers {
                if ledger.tx_ids.is_empty() {
                    return Err(PreValidationError::SystemLedgerEmpty {
                        ledger_id: ledger.ledger_id,
                    });
                }
            }
        }
    }
    for dl in &block.data_ledgers {
        if dl.ledger_id != DataLedger::Publish as u32
            && (dl.proofs.is_some() || dl.required_proof_count.is_some())
        {
            return Err(PreValidationError::NonPublishLedgerHasIngressProofFields {
                ledger_id: dl.ledger_id,
            });
        }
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
/// - A PoA with `tx_path` or `data_path` has `ledger_id = Some(_)`. The signature
///   of a version 1 header cannot tell `ledger_id = None` from `Some(0)`: with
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
/// The producer writes the same checked sum. Overflow is a consensus rejection.
/// An exact fit at `u64::MAX` is accepted. The sum must stay identical to the
/// producer formula so an honest block passes and a changed frontier is rejected.
fn expected_ledger_total_chunks(
    parent: &IrysBlockHeader,
    ledger: DataLedger,
    txs: &[DataTransactionHeader],
    chunk_size: u64,
) -> Result<u64, PreValidationError> {
    irys_types::checked_ledger_total_chunks(parent.ledger_total_chunks(ledger), txs, chunk_size)
        .map_err(|error| match error {
            irys_types::data_tree::NotedError::ChunkRangeOverflow { start, width } => {
                PreValidationError::LedgerChunkTotalOverflow {
                    ledger_id: ledger.get_id(),
                    start,
                    added: width,
                }
            }
            other => PreValidationError::MerkleProofInvalid(other.to_string()),
        })
}

/// Pin the peer-supplied required coverage count to the stake-clamped consensus
/// value. The total proof count is variable because commitment groups may
/// contain different numbers of range proofs.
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
    max_ingress_proofs_per_block: u16,
    fission_active: bool,
) -> Result<(), PreValidationError> {
    // Before Fission, an empty Publish ledger is not pinned because released
    // producers wrote the configured N there without the stake clamp. From
    // Fission onward, it must carry exactly `Some(N)` with the stake-clamped N:
    // `None` is not a second valid form, even when N is 0.
    if publish_tx_count == 0 {
        if let Some(proofs) = &publish_ledger.proofs {
            return Err(PreValidationError::PublishLedgerProofCountMismatch {
                proof_count: proofs.total_proof_count(),
                tx_count: publish_tx_count,
            });
        }
        if fission_active
            && publish_ledger.required_proof_count != Some(number_of_ingress_proofs_total)
        {
            return Err(PreValidationError::IngressProofCountMismatch {
                expected: usize::from(number_of_ingress_proofs_total),
                actual: publish_ledger.required_proof_count.map_or(0, usize::from),
            });
        }
        return Ok(());
    }
    let Some(proofs) = &publish_ledger.proofs else {
        return Err(PreValidationError::IngressProofsMissing);
    };
    // An empty group adds nothing to the proof count, so bound the groups first.
    if proofs.len() != publish_tx_count {
        return Err(PreValidationError::PublishLedgerProofGroupCountMismatch {
            group_count: proofs.len(),
            tx_count: publish_tx_count,
        });
    }
    let proof_count = proofs.total_proof_count();
    if proof_count > usize::from(max_ingress_proofs_per_block) {
        return Err(PreValidationError::TooManyIngressProofs {
            max: max_ingress_proofs_per_block,
            got: proof_count,
        });
    }
    let n = usize::from(number_of_ingress_proofs_total);
    let required_proof_count = publish_ledger.required_proof_count.map_or(0, usize::from);
    if required_proof_count != n {
        return Err(PreValidationError::IngressProofCountMismatch {
            expected: n,
            actual: required_proof_count,
        });
    }
    Ok(())
}

/// Full pre-validation steps for a block
#[derive(Debug)]
pub struct ValidatedIngressSigners {
    pub block_hash: BlockHash,
    pub proof_ids: Vec<H256>,
    pub signers: Vec<Vec<IrysAddress>>,
}

impl ValidatedIngressSigners {
    pub(crate) fn ordered_proof_ids(sealed_block: &SealedBlock, config: &Config) -> Vec<H256> {
        let block = sealed_block.header();
        let Some(publish_ledger) = block
            .data_ledgers
            .iter()
            .find(|ledger| ledger.ledger_id == u32::from(DataLedger::Publish))
        else {
            return Vec::new();
        };
        decode_publish_ingress_proof_groups(
            publish_ledger,
            sealed_block
                .transactions()
                .get_ledger_txs(DataLedger::Publish),
            config.consensus.chain_id,
            &config.data_tree_geometry(),
            config
                .consensus
                .hardforks
                .max_ingress_proofs_per_tx_at(block.timestamp_secs()),
        )
        .map(|groups| {
            let geometry = config.data_tree_geometry();
            groups
                .iter()
                .flat_map(|group| group.proofs.iter().map(|proof| proof.id(&geometry)))
                .collect()
        })
        .unwrap_or_default()
    }

    fn validate_for(
        &self,
        block: &IrysBlockHeader,
        groups: &[IngressProofGroup<'_>],
        geometry: &irys_data_tree::Geometry,
    ) -> Result<(), PreValidationError> {
        let proof_ids = groups
            .iter()
            .flat_map(|group| group.proofs.iter().map(|proof| proof.id(geometry)))
            .collect::<Vec<_>>();
        if self.block_hash != block.block_hash
            || self.proof_ids != proof_ids
            || self.signers.len() != groups.len()
            || self
                .signers
                .iter()
                .zip(groups)
                .any(|(signers, group)| signers.len() != group.proofs.len())
        {
            return Err(PreValidationError::IngressProofSignatureInvalid(
                "stale recovered signer artifact".to_string(),
            ));
        }
        Ok(())
    }
}

fn validated_ingress_groups(
    block: &IrysBlockHeader,
    publish_ledger: &DataTransactionLedger,
    publish_txs: &[DataTransactionHeader],
    config: &Config,
    artifact: &ValidatedIngressSigners,
) -> Result<Vec<IngressProofGroup<'static>>, PreValidationError> {
    let groups = decode_publish_ingress_proof_groups(
        publish_ledger,
        publish_txs,
        config.consensus.chain_id,
        &config.data_tree_geometry(),
        config
            .consensus
            .hardforks
            .max_ingress_proofs_per_tx_at(block.timestamp_secs()),
    )?;
    artifact.validate_for(block, &groups, &config.data_tree_geometry())?;
    Ok(groups)
}

pub async fn recover_validated_ingress_signers(
    sealed_block: &SealedBlock,
    parent_epoch_snapshot: Arc<EpochSnapshot>,
    config: Config,
    pool: Arc<rayon::ThreadPool>,
) -> Result<Arc<ValidatedIngressSigners>, PreValidationError> {
    let geometry = config.data_tree_geometry();
    recover_validated_ingress_signers_with(
        sealed_block,
        parent_epoch_snapshot,
        config,
        pool,
        move |proof| {
            proof
                .recover_signer(&geometry)
                .map_err(|error| error.to_string())
        },
    )
    .await
}

async fn recover_validated_ingress_signers_with(
    sealed_block: &SealedBlock,
    parent_epoch_snapshot: Arc<EpochSnapshot>,
    config: Config,
    pool: Arc<rayon::ThreadPool>,
    recover: impl Fn(&IngressProof) -> Result<IrysAddress, String> + Send + Sync + 'static,
) -> Result<Arc<ValidatedIngressSigners>, PreValidationError> {
    let block = sealed_block.header();
    let publish_ledger = block
        .data_ledgers
        .iter()
        .find(|ledger| ledger.ledger_id == u32::from(DataLedger::Publish))
        .ok_or_else(|| PreValidationError::InvalidDataLedgersLength {
            expected: DataLedger::Publish.into(),
            got: block.data_ledgers.len(),
        })?;
    let publish_txs = sealed_block
        .transactions()
        .get_ledger_txs(DataLedger::Publish)
        .to_vec();
    let required_copies = required_ingress_proofs_total(
        &config.consensus.hardforks,
        block.timestamp_secs(),
        &parent_epoch_snapshot,
    );
    let fission_active = matches!(
        parent_epoch_snapshot.consensus_context().fission(),
        Activation::Active(_)
    );
    publish_ingress_proof_count_is_valid(
        publish_ledger,
        publish_txs.len(),
        required_copies,
        config
            .consensus
            .hardforks
            .max_ingress_proofs_per_block_at(block.timestamp_secs()),
        fission_active,
    )?;
    let block_hash = block.block_hash;
    let block_timestamp = block.timestamp_secs();
    let publish_ledger = publish_ledger.clone();
    tokio::task::spawn_blocking(move || {
        let groups = decode_publish_ingress_proof_groups(
            &publish_ledger,
            &publish_txs,
            config.consensus.chain_id,
            &config.data_tree_geometry(),
            config
                .consensus
                .hardforks
                .max_ingress_proofs_per_tx_at(block_timestamp),
        )?;
        let signers = validate_ingress_proof_signers_with(
            &groups,
            &publish_txs,
            &parent_epoch_snapshot,
            &pool,
            config
                .consensus
                .hardforks
                .max_ingress_proofs_per_signer_per_tx_at(block_timestamp),
            recover,
        )?;
        let geometry = config.data_tree_geometry();
        Ok(Arc::new(ValidatedIngressSigners {
            block_hash,
            proof_ids: groups
                .iter()
                .flat_map(|group| group.proofs.iter().map(|proof| proof.id(&geometry)))
                .collect(),
            signers,
        }))
    })
    .await
    .map_err(|error| {
        PreValidationError::InternalTaskJoin(format!("recover ingress proof signers: {error}"))
    })?
}

#[tracing::instrument(level = "trace", skip_all, fields(block.hash = %sealed_block.header().block_hash, block.height = sealed_block.header().height))]
pub async fn prevalidate_block(
    sealed_block: &SealedBlock,
    previous_block: &IrysBlockHeader,
    parent_epoch_snapshot: Arc<EpochSnapshot>,
    config: Config,
    pool: Arc<rayon::ThreadPool>,
    reward_curve: Arc<HalvingCurve>,
    parent_ema_snapshot: &EmaSnapshot,
) -> Result<Arc<ValidatedIngressSigners>, PreValidationError> {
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

    // Pin the peer-supplied required coverage count before decoding proof groups.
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
    let required_copies = required_ingress_proofs_total(
        &config.consensus.hardforks,
        block.timestamp_secs(),
        &parent_epoch_snapshot,
    );
    let max_ingress_proofs_per_block = config
        .consensus
        .hardforks
        .max_ingress_proofs_per_block_at(block.timestamp_secs());
    let fission_active = matches!(
        parent_epoch_snapshot.consensus_context().fission(),
        Activation::Active(_)
    );
    publish_ingress_proof_count_is_valid(
        publish_ledger,
        publish_tx_count,
        required_copies,
        max_ingress_proofs_per_block,
        fission_active,
    )?;
    #[cfg(feature = "test-utils")]
    PREVALIDATION_POST_INGRESS_CAP_BLOCKS
        .lock()
        .unwrap()
        .insert(block.block_hash);

    debug!(
        block.hash = ?block.block_hash,
        block.height = ?block.height,
        "Prevalidating block",
    );

    // A version 2 capacity header has no chunk. The blocking PoA check
    // rebuilds the entropy once and checks both hashes. This stage does not.
    let v2_capacity = match block.as_ref() {
        IrysBlockHeader::V1(_) => false,
        IrysBlockHeader::V2(block) => block.poa.tx_path.is_none() && block.poa.data_path.is_none(),
    };
    let poa_chunk: Option<&[u8]> = if v2_capacity {
        None
    } else {
        let Some(chunk) = &block.poa.chunk else {
            return Err(PreValidationError::PoAChunkMissing);
        };
        let poa_chunk = chunk.as_ref();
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
        Some(poa_chunk)
    };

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
    block_header_version_is_valid(block, &consensus_context)?;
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

    // A version 2 capacity header has no chunk here. The blocking PoA check
    // rebuilds the entropy and checks this link when VDF/PoA validation is enabled.
    if let Some(poa_chunk) = poa_chunk {
        solution_hash_link_is_valid(block, poa_chunk, &config.consensus.hardforks)?;
    }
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

    // Authenticate the block before doing per-proof signature work. Signer recovery
    // is costly, so it still follows checks that require real PoA work.
    if !block.is_signature_valid(config.consensus.chain_id) {
        return Err(PreValidationError::BlockSignatureInvalid);
    }

    // Reject an empty step list before ingress-proof signature recovery.
    // `last_step_checkpoints_is_valid` rejects the same header later. This
    // check does not change the accepted set.
    if block.vdf_limiter_info.steps.is_empty() {
        return Err(PreValidationError::VDFCheckpointsInvalid(
            "No steps are found in the block".to_owned(),
        ));
    }

    let validated_ingress_signers = recover_validated_ingress_signers(
        sealed_block,
        Arc::clone(&parent_epoch_snapshot),
        config.clone(),
        Arc::clone(&pool),
    )
    .await?;
    debug!(
        block.hash = ?block.block_hash,
        block.height = ?block.height,
        "ingress_proof_signers_valid",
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

    // Recompute each ledger integrity field from its transactions. Compare each
    // result with the signed header:
    //   * `tx_root` is the noted root of the ordered transaction leaves.
    //   * `total_chunks` — cumulative chunk frontier = parent total + chunks contributed
    //     by this block's txs (same formula the producer writes). Without this check a
    //     peer can inflate/deflate capacity/expiry/PoA bounds while keeping a valid
    //     `tx_root`.
    // `ledger_txs` has `dl.tx_ids` order. `validate_transactions` checks this
    // order. An empty ledger has `H256::zero()` and adds no chunks.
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
        let recomputed_tx_root =
            DataTransactionLedger::compute_tx_root(dl.ledger_id, ledger_txs, chunk_size)
                .map_err(|error| PreValidationError::MerkleProofInvalid(error.to_string()))?;
        if recomputed_tx_root != dl.tx_root {
            return Err(PreValidationError::TxRootMismatch {
                ledger_id: dl.ledger_id,
                expected: dl.tx_root,
                recomputed: recomputed_tx_root,
            });
        }
        let recomputed_total_chunks =
            expected_ledger_total_chunks(previous_block, ledger, ledger_txs, chunk_size)?;
        if recomputed_total_chunks != dl.total_chunks {
            return Err(PreValidationError::TotalChunksMismatch {
                ledger_id: dl.ledger_id,
                expected: dl.total_chunks,
                recomputed: recomputed_total_chunks,
            });
        }
    }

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

    Ok(validated_ingress_signers)
}

#[cfg(feature = "test-utils")]
static PREVALIDATION_POST_INGRESS_CAP_BLOCKS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::BTreeSet<BlockHash>>,
> = std::sync::LazyLock::new(Default::default);

#[cfg(feature = "test-utils")]
pub fn prevalidation_post_ingress_cap_work_seen(block_hash: BlockHash) -> bool {
    PREVALIDATION_POST_INGRESS_CAP_BLOCKS
        .lock()
        .unwrap()
        .contains(&block_hash)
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

/// Require the signing format that the parent branch's Fission state selects.
/// Activation block E uses version 1. Its children and later descendants use
/// version 2 because E's epoch snapshot records activation for that branch.
fn block_header_version_is_valid(
    block: &IrysBlockHeader,
    consensus_context: &EpochConsensusContext,
) -> Result<(), PreValidationError> {
    let expected = match consensus_context.fission() {
        Activation::Active(_) => 2,
        Activation::Inactive => 1,
    };
    let got = block.version();
    if got != expected {
        return Err(PreValidationError::BlockHeaderVersionMismatch { expected, got });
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
            )
            .expect("total fits");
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
            )
            .expect("total fits");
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
            )
            .expect("total fits");
            assert_eq!(expected, 1);
        }

        #[test]
        fn mismatch_is_detectable() {
            let parent = parent_with_submit_total(5);
            let txs = vec![tx_with_data_size(32)];
            let recomputed = expected_ledger_total_chunks(&parent, DataLedger::Submit, &txs, 32)
                .expect("total fits");
            // Honest header would claim 6; inflated claim must not equal recomputed.
            assert_ne!(recomputed, 100);
            assert_eq!(recomputed, 6);
        }

        #[test]
        fn exact_fit_at_u64_max_is_accepted() {
            let parent = parent_with_submit_total(u64::MAX - 1);
            let txs = vec![tx_with_data_size(32)];
            let expected =
                expected_ledger_total_chunks(&parent, DataLedger::Submit, &txs, 32).unwrap();
            assert_eq!(expected, u64::MAX);
        }

        #[test]
        fn overflow_is_rejected() {
            let parent = parent_with_submit_total(u64::MAX - 1);
            let txs = vec![tx_with_data_size(64)];
            let error =
                expected_ledger_total_chunks(&parent, DataLedger::Submit, &txs, 32).unwrap_err();
            assert_eq!(
                error,
                PreValidationError::LedgerChunkTotalOverflow {
                    ledger_id: DataLedger::Submit.get_id(),
                    start: u64::MAX - 1,
                    added: 2,
                }
            );
            assert!(!error.is_internal_failure());
            assert_eq!(error.metric_reason(), "ledger_chunk_total_overflow");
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
            SealedBlock::new(
                header.clone(),
                body,
                irys_types::ConsensusConfig::testing().chain_id,
            )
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
                    irys_types::ConsensusConfig::testing().chain_id,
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
                    tx.put::<IrysBlockHeaders>(
                        hdr.block_hash,
                        irys_database::tables::CompactIrysBlockHeader::for_key(
                            hdr.clone(),
                            hdr.block_hash,
                        )?,
                    )?;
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
    geometry: PartitionGeometry,
    steps_guard: &VdfStateReadonly,
    partition_hash: &H256,
) -> eyre::Result<usize> {
    let num_recall_ranges_in_partition = geometry.recall_ranges();
    let reset_step_number = irys_efficient_sampling::reset_step_from_origin(
        step_num,
        num_recall_ranges_in_partition,
        geometry.sampling_origin,
    )?;
    let steps = steps_guard
        .read()
        .get_steps(ii(reset_step_number, step_num))?;
    irys_efficient_sampling::get_recall_range(
        usize::try_from(num_recall_ranges_in_partition)?,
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

/// The ordered `tx_ids` that a block applied to `ledger`.
/// The ledger transaction tree uses this order.
fn ledger_tx_ids_in(header: &IrysBlockHeader, ledger: DataLedger) -> Option<Vec<H256>> {
    header
        .data_ledgers
        .iter()
        .find(|l| l.ledger_id == ledger as u32)
        .map(|l| l.tx_ids.0.clone())
}

/// Walk the owning block's ledger txs in `tx_ids` order.
///
/// `visit` receives each header and the ledger leaf count. The count is known
/// before the walk: `get_ledger_txs(ledger).len()` when the block is in the
/// tree, and `tx_ids.len()` when the block is read from the consensus DB.
/// Recent blocks live in `block_tree` (not yet migrated). Older blocks are
/// read from the consensus DB, one header at a time, so a `Break` ends the
/// walk without reading the next header. A missing ledger or tx header on the
/// DB path is a local index inconsistency (`BlockBoundsLookupError`), not a
/// consensus reject. When the block is in the tree, a missing ledger is an
/// empty walk — the same as the historical scan.
fn visit_owning_ledger_txs<T>(
    block_tree_guard: &BlockTreeReadGuard,
    db: &DatabaseProvider,
    owning_block_hash: BlockHash,
    ledger: DataLedger,
    mut visit: impl FnMut(&DataTransactionHeader, usize) -> ControlFlow<T>,
) -> Result<Option<T>, PreValidationError> {
    {
        let tree = block_tree_guard.read();
        if let Some(sealed) = tree.get_sealed_block(&owning_block_hash) {
            let headers = sealed.transactions().get_ledger_txs(ledger);
            let leaf_count = headers.len();
            for header in headers {
                if let ControlFlow::Break(found) = visit(header, leaf_count) {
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
        let leaf_count = tx_ids.len();
        for txid in &tx_ids {
            let header = irys_database::tx_header_by_txid(tx, txid)?
                .ok_or_else(|| eyre::eyre!("missing data tx header {txid:?} for PoA owning-tx"))?;
            if let ControlFlow::Break(found) = visit(&header, leaf_count) {
                return Ok(Some(found));
            }
        }
        Ok(None)
    })
    .map_err(|e| PreValidationError::BlockBoundsLookupError(e.to_string()))
}

/// Transaction selected by the whole-chunk layout, plus its proof positions.
struct ChunkLayoutPoaTx {
    tx: DataTransactionHeader,
    /// Position of this transaction in the owning ledger entry.
    leaf_index: usize,
    /// Number of transactions in the owning ledger entry.
    leaf_count: usize,
    /// Start of this transaction in the block's chunk layout.
    block_chunk_start: u64,
    /// Chunk offset of the recall chunk within this transaction.
    tx_chunk_index: u128,
}

/// Select the tx that owns `block_chunk_offset` in the block-index layout.
/// Transaction `i` uses `ceil(data_size_i / chunk_size)` chunks. Structural
/// validation rejects a zero-size transaction. An uncovered offset gives
/// `PoAChunkOffsetOutOfTxBounds`.
fn select_poa_tx_by_chunk_layout(
    block_tree_guard: &BlockTreeReadGuard,
    db: &DatabaseProvider,
    owning_block_hash: BlockHash,
    ledger: DataLedger,
    block_chunk_offset: u128,
    chunk_size: u64,
) -> Result<ChunkLayoutPoaTx, PreValidationError> {
    let mut chunk_start = 0_u128;
    let mut leaf_index = 0_usize;
    let found = visit_owning_ledger_txs(
        block_tree_guard,
        db,
        owning_block_hash,
        ledger,
        |header, leaf_count| {
            let chunk_count = match checked_tx_chunk_count(header.data_size, chunk_size) {
                Ok(chunk_count) => u128::from(chunk_count),
                Err(error) => {
                    return ControlFlow::Break(Err(PreValidationError::MerkleProofInvalid(
                        error.to_string(),
                    )));
                }
            };
            let chunk_end = chunk_start + chunk_count;
            if (chunk_start..chunk_end).contains(&block_chunk_offset) {
                let Ok(block_chunk_start) = u64::try_from(chunk_start) else {
                    return ControlFlow::Break(Err(
                        PreValidationError::PoAChunkOffsetOutOfTxBounds,
                    ));
                };
                return ControlFlow::Break(Ok(ChunkLayoutPoaTx {
                    tx: header.clone(),
                    leaf_index,
                    leaf_count,
                    block_chunk_start,
                    tx_chunk_index: block_chunk_offset - chunk_start,
                }));
            }
            chunk_start = chunk_end;
            leaf_index = leaf_index.saturating_add(1);
            ControlFlow::Continue(())
        },
    )?;
    found
        .transpose()?
        .ok_or(PreValidationError::PoAChunkOffsetOutOfTxBounds)
}

/// Check the tx_root part of a data PoA against trusted block data.
fn validate_poa_tx_path(
    tx_root: H256,
    tx_path: &[u8],
    leaf_index: usize,
    leaf_count: usize,
    block_chunk_start: u64,
    trusted_block_total: u64,
    ledger_id: u32,
    owning_tx: &DataTransactionHeader,
    chunk_size: u64,
) -> Result<(), PreValidationError> {
    let tx_entry = DataTransactionLedger::tx_root_entry(ledger_id, owning_tx, chunk_size);
    let root = irys_types::data_tree::NotedRoot::<irys_types::data_tree::TxRootDomain>::from_header(
        tx_root.0,
    );
    let opened = irys_types::verify_tx_root_proof_at_offset(
        &root,
        leaf_index,
        leaf_count,
        &irys_types::data_tree::NotedProof::from_block(tx_path.to_vec()),
        &tx_entry,
        block_chunk_start,
    )
    .map_err(|error| match error {
        irys_types::data_tree::NotedVerifyError::StartMismatch { .. } => {
            PreValidationError::PoAChunkOffsetOutOfTxBounds
        }
        error => PreValidationError::MerkleProofInvalid(error.to_string()),
    })?;
    // The prover cannot choose the local ledger span. A range past that span,
    // or a last leaf that does not end on it, is a local bounds fault.
    if opened.end > trusted_block_total {
        return Err(PreValidationError::BlockBoundsLookupError(format!(
            "opened ledger end {} is past the local block total of {trusted_block_total} chunks",
            opened.end
        )));
    }
    if leaf_index + 1 == leaf_count && opened.end != trusted_block_total {
        return Err(PreValidationError::BlockBoundsLookupError(format!(
            "last leaf end {} does not match the local block total of {trusted_block_total} chunks",
            opened.end
        )));
    }
    Ok(())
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
    // rejects a tx_path or data_path buffer that cannot be a proof before
    // that fetch, so an empty path is `MerkleProofInvalid` and not a
    // missing-header node fault. The full data path check runs after the
    // fetch.
    // The full path check still needs the tx: its fields define the expected
    // entry value and chunk width. The tree-walk path has the owning header in
    // hand; the index paths use the hash carried by `BlockBounds` so the
    // returned hash and bounds come from the same index snapshot.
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

/// Rejects a data path that is not a chunk path for any upload, without the
/// owning header. A chunk path is the chunk index and chunk root, then the
/// siblings of 32 bytes (spec §5). Chunk 0 at `MAX_CHUNK_COUNT` has
/// the longest proof: `depth(0, C)` grows with `C` (spec §5).
fn reject_malformed_data_path(data_path: &[u8]) -> Result<(), PreValidationError> {
    if irys_data_tree::is_chunk_path_length(data_path.len()) {
        return Ok(());
    }
    let min_length = irys_data_tree::CHUNK_ROOT_ITEM_SIZE;
    let max_length = irys_data_tree::max_chunk_path_len();
    Err(PreValidationError::MerkleProofInvalid(format!(
        "data path is {} bytes, not {min_length} plus a multiple of {} up to {max_length}",
        data_path.len(),
        irys_data_tree::HASH_SIZE
    )))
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

        // The expected entry and chunk range depend on the owning tx, so the
        // full path check follows that lookup. A buffer that cannot be a proof
        // is invalid for every target. Reject it first, or a missing header
        // turns an empty path into a node fault. The same holds for the data path.
        // One 40-byte leaf step, then at most 32 sibling steps. The tx count is a u32.
        const NOTED_STEP: usize = 32 + size_of::<u64>();
        if tx_path.is_empty()
            || !tx_path.len().is_multiple_of(NOTED_STEP)
            || tx_path.len() > irys_types::max_tx_path_len()
        {
            return Err(PreValidationError::MerkleProofInvalid(
                "tx_path length is not 40 bytes times 1 to 33 noted steps".to_owned(),
            ));
        }
        let data_tree_geometry = config
            .data_tree_geometry()
            .expect("data tree geometry is validated at load");
        reject_malformed_data_path(&data_path.0)?;

        // Select the transaction by the block chunk layout, then require its
        // transaction path to open the same chunk range.
        let hit = select_poa_tx_by_chunk_layout(
            block_tree_guard,
            db,
            owning_block_hash,
            ledger,
            block_chunk_offset,
            config.chunk_size,
        )?;
        validate_poa_tx_path(
            bb.tx_root,
            &tx_path.0,
            hit.leaf_index,
            hit.leaf_count,
            hit.block_chunk_start,
            bb.end_chunk_offset - bb.start_chunk_offset,
            ledger_id,
            &hit.tx,
            config.chunk_size,
        )?;
        let owning_tx = hit.tx;
        let tx_chunk_index = hit.tx_chunk_index;

        // The tx author builds the data tree, and PoA is the only check of its
        // shape for a tx without ingress proofs. The data path must open
        // exactly this chunk of the owning tx's real `data_root`, recovered
        // above, as chunk ingress requires. A proof for a wider, shifted, or
        // empty range would let the PoA leave chunk bytes unchecked.
        fn out_of_chunk<E>(_: E) -> PreValidationError {
            PreValidationError::PoAChunkOffsetOutOfDataChunksBounds
        }
        let chunk_index = u32::try_from(tx_chunk_index).map_err(out_of_chunk)?;
        let chunk_length = data_tree_geometry
            .chunk_len(owning_tx.data_size, chunk_index)
            .map_err(out_of_chunk)?;

        // A wrong path costs a few small hashes to reject. Check it before the
        // entropy work. The bytes are checked against the path below.
        verify_data_chunk_path(
            &data_tree_geometry,
            owning_tx.data_commitment(&data_tree_geometry),
            owning_tx.data_size,
            TxChunkOffset(chunk_index),
            &data_path.0,
        )
        .map_err(|error| PreValidationError::MerkleProofInvalid(error.to_string()))?;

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

        let span = usize::try_from(chunk_length).map_err(out_of_chunk)?;
        let (chunk_data, padding) = poa_chunk.split_at(span);
        if padding.iter().any(|byte| *byte != 0) {
            return Err(PreValidationError::PoAChunkPaddingNotZero { span });
        }

        verify_data_chunk(
            &data_tree_geometry,
            owning_tx.data_commitment(&data_tree_geometry),
            owning_tx.data_size,
            TxChunkOffset(chunk_index),
            chunk_data,
            &data_path.0,
        )
        .map_err(|error| PreValidationError::MerkleProofInvalid(error.to_string()))?;
    } else {
        let entropy_chunk =
            capacity_entropy_bytes(poa, epoch_snapshot, config, miner_address, block_height)?;
        if entropy_chunk != poa_chunk {
            return Err(PreValidationError::PoACapacityChunkMismatch {
                entropy_first: entropy_chunk.first().copied(),
                poa_first: poa_chunk.first().copied(),
            });
        }
    }
    Ok(())
}

/// Header hashes a version 2 capacity check compares with one entropy chunk.
#[derive(Debug, Clone, Copy)]
pub struct V2CapacityLink {
    pub chunk_hash: H256,
    pub solution_hash: H256,
    pub vdf_output: H256,
    pub delta: irys_types::hardfork_config::Activation<irys_types::hardfork_config::Delta>,
}

/// Check `chunk_hash` and `solution_hash` against one entropy chunk.
pub fn v2_capacity_entropy_link_is_valid(
    entropy: &[u8],
    partition_chunk_offset: u32,
    link: &V2CapacityLink,
) -> Result<(), PreValidationError> {
    let got: H256 = irys_types::hash_sha256(entropy).into();
    if got != link.chunk_hash {
        return Err(PreValidationError::PoAChunkHashMismatch {
            expected: link.chunk_hash,
            got,
            ledger_id: None,
            ledger_chunk_offset: None,
        });
    }
    let expected = irys_types::compute_solution_hash(
        entropy,
        partition_chunk_offset,
        &link.vdf_output,
        link.delta,
    );
    if link.solution_hash == expected {
        Ok(())
    } else {
        Err(PreValidationError::SolutionHashLinkInvalid {
            expected,
            got: link.solution_hash,
        })
    }
}

/// Entropy for a capacity PoA. One caller computes it once per check.
fn capacity_entropy_bytes(
    poa: &PoaData,
    epoch_snapshot: &EpochSnapshot,
    config: &ConsensusConfig,
    miner_address: &IrysAddress,
    block_height: u64,
) -> Result<Vec<u8>, PreValidationError> {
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
    Ok(entropy_chunk)
}

/// Version 2 capacity PoA. The header has no chunk. This computes entropy once
/// and checks `chunk_hash` and `solution_hash` against those bytes.
pub fn v2_capacity_poa_is_valid(
    poa: &PoaData,
    epoch_snapshot: &EpochSnapshot,
    config: &ConsensusConfig,
    miner_address: &IrysAddress,
    block_height: u64,
    link: &V2CapacityLink,
) -> Result<(), PreValidationError> {
    if poa.chunk.is_some() {
        return Err(PreValidationError::PoACapacityChunkPresent);
    }
    let geometry = epoch_snapshot.geometry();
    if u64::from(poa.partition_chunk_offset) >= geometry.partition_chunks {
        return Err(PreValidationError::PoAChunkOffsetOutOfBlockBounds);
    }
    if config.hardforks.is_echo_active_at_height(block_height) {
        poa_partition_is_owned_by_miner(poa.partition_hash, *miner_address, epoch_snapshot)?;
        poa_ledger_matches_assignment(poa, epoch_snapshot)?;
    }
    let entropy = capacity_entropy_bytes(poa, epoch_snapshot, config, miner_address, block_height)?;
    v2_capacity_entropy_link_is_valid(&entropy, poa.partition_chunk_offset, link)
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
    validated_ingress_signers: Arc<ValidatedIngressSigners>,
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

    // Reth checks the gas limit only after it executes the block, so limit the work here.
    let payload_gas_limit = payload_v3.payload_inner.payload_inner.gas_limit;
    let max_gas_limit = config.consensus.reth.max_gas_limit;
    if payload_gas_limit > max_gas_limit {
        return Err(reject(format!(
            "EVM gas limit {payload_gas_limit} is above the maximum {max_gas_limit}"
        )));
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
    // shadow tx) are payload-level → consensus.
    let txs_slice = &evm_block.body.transactions;
    let block_miner_address: Address = block.miner_address.into();
    let actual_shadow_txs = extract_leading_shadow_txs(txs_slice).map(|res| {
        let (stx, tx_ref) = res?;
        let tx_signer = tx_ref.recover_signer()?;
        ensure!(
            block_miner_address == tx_signer,
            "Shadow tx signer is not the miner"
        );
        Ok((stx, tx_ref))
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
        validated_ingress_signers,
    )
    .await?;
    let shadow_tx_count = expected_txs.len();

    // 5. Validate the packets and their canonical envelopes — any error is consensus.
    validate_shadow_transactions_match(
        actual_shadow_txs,
        expected_txs.into_iter(),
        block,
        config.consensus.chain_id,
    )
    .map_err(|e| reject(e.to_string()))?;

    // 6. Each normal transaction uses at least the minimum transaction gas, so the gas limit also
    // limits their number. Reject the block before the signer recovery below, which is slow.
    let normal_tx_count = evm_block.body.transactions.len() - shadow_tx_count;
    let max_normal_tx_count = payload_gas_limit / MIN_TRANSACTION_GAS;
    if normal_tx_count as u64 > max_normal_tx_count {
        return Err(reject(format!(
            "EVM block has {normal_tx_count} normal transactions, but its gas limit allows {max_normal_tx_count}"
        )));
    }

    // 7. The signer of every normal transaction must be recoverable. Shadow signers were checked
    // above. Reject the block here: Reth reports an unrecoverable signature as an internal error,
    // not as an invalid payload. A block with no normal transactions is already done.
    if normal_tx_count == 0 {
        return Ok(());
    }
    let transactions = evm_block.body.transactions;
    tokio::task::spawn_blocking(move || {
        recover_normal_transaction_signers(&transactions, shadow_tx_count)
    })
    .await
    .map_err(|e| ValidationError::ShadowTxNodeFault(format!("recover EVM signers: {e}")))?
}

/// Recovers the signer of each transaction after the shadow prefix.
///
/// The shadow pass already checked each shadow signer. An error names the transaction's position
/// in the block. When every transaction is a shadow transaction, this returns success.
fn recover_normal_transaction_signers(
    transactions: &[TransactionSigned],
    shadow_tx_count: usize,
) -> Result<(), ValidationError> {
    if transactions.len() == shadow_tx_count {
        return Ok(());
    }
    transactions
        .iter()
        .enumerate()
        .skip(shadow_tx_count)
        .try_for_each(|(idx, tx)| {
            tx.recover_signer().map(|_| ()).map_err(|e| {
                ValidationError::ShadowTransactionInvalid(format!(
                    "EVM transaction at idx {idx} has an invalid signature: {e}"
                ))
            })
        })
}

/// Lazily extract all leading shadow transactions from a block's transactions using a streaming iterator.
///
/// - Yields shadow transactions at the front of the list.
/// - If any shadow transaction appears after the first non-shadow, yields a single error and ends.
fn extract_leading_shadow_txs(
    txs: &[TransactionSigned],
) -> impl Iterator<Item = eyre::Result<(ShadowTransaction, &TransactionSigned)>> + '_ {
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
    validated_ingress_signers: Arc<ValidatedIngressSigners>,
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
    let publish_txs = transactions.get_ledger_txs(DataLedger::Publish).to_vec();
    let own_submit_txs = data_txs
        .iter()
        .map(|tx| (tx.id, tx.data_size))
        .collect::<Vec<_>>();
    let submit_start_offsets_by_tx = crate::tx_inclusion::submit_start_offsets_on_branch(
        &publish_txs.iter().map(|tx| tx.id).collect::<Vec<_>>(),
        block.previous_block_hash,
        &own_submit_txs,
        block_tree_guard,
        db,
        config,
    )
    .map_err(node_fault)?;
    let submit_start_offsets = publish_txs
        .iter()
        .filter_map(|tx| submit_start_offsets_by_tx.get(&tx.id).copied())
        .collect();
    let publish_ledger_with_txs = PublishLedgerWithTxs {
        txs: publish_txs,
        proofs: publish_ledger.proofs.clone(),
        submit_start_offsets,
        recovered_signers: validated_ingress_signers.signers.clone(),
    };
    let _ingress_groups = validated_ingress_groups(
        block,
        publish_ledger,
        &publish_ledger_with_txs.txs,
        config,
        &validated_ingress_signers,
    )
    .map_err(|error| consensus(error.to_string()))?;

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

/// A shadow transaction has one canonical envelope. The EL transfers the
/// priority fee as raw wei from the packet fee-payer to the miner, so the
/// envelope commits to the fee computed by the CL.
/// See `design/docs/shadow-tx-priority-fee-in-packet-hardfork.md`.
#[tracing::instrument(level = "trace", skip_all, err)]
fn validate_shadow_transactions_match<'a>(
    actual: impl Iterator<Item = eyre::Result<(ShadowTransaction, &'a TransactionSigned)>>,
    expected: impl Iterator<Item = ShadowMetadata>,
    block_header: &IrysBlockHeader,
    chain_id: u64,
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
        let (actual_packet, actual_tx) = actual?;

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
        // Keep this explicit check ahead of full envelope equality for a clearer
        // priority-fee diagnostic on envelopes without a tip field.
        let actual_priority_fee = actual_tx.max_priority_fee_per_gas().unwrap_or(0);
        ensure!(
            actual_priority_fee == expected.transaction_fee,
            "Shadow transaction priority fee mismatch at idx {}. expected {}, got {}",
            idx,
            expected.transaction_fee,
            actual_priority_fee
        );

        let actual_envelope = actual_tx
            .as_eip1559()
            .ok_or_else(|| eyre::eyre!("Shadow transaction at idx {idx} must be EIP-1559"))?
            .tx();
        let expected_envelope = expected
            .shadow_tx
            .compose(chain_id, expected.transaction_fee);
        ensure!(
            actual_envelope == &expected_envelope,
            "Shadow transaction envelope mismatch at idx {idx}"
        );
    }

    Ok(())
}

#[cfg(test)]
mod shadow_tx_envelope_tests {
    use super::*;
    use alloy_consensus::{SignableTransaction as _, TxEip1559, TxEip2930, TxLegacy};
    use alloy_eips::eip2930::AccessListItem;
    use alloy_signer_local::PrivateKeySigner;
    use irys_reth::shadow_tx::{
        BalanceDecrement, BalanceIncrement, BlockRewardIncrement, TransactionPacket, UnpledgeDebit,
        UnstakeDebit, UpdateRewardAddressDebit,
    };
    use reth::primitives::transaction::signature::Signature;
    use reth::revm::primitives::U256 as AlloyU256;
    use reth_ethereum_primitives::TransactionSigned;
    use rstest::rstest;

    const CHAIN_ID: u64 = 42;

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

    fn assert_shadow_match(
        tx: TransactionSigned,
        expected_packet: ShadowTransaction,
        fee: u128,
    ) -> eyre::Result<()> {
        let mut header = IrysBlockHeader::new_mock_header();
        header.solution_hash = solution_hash();
        let expected = ShadowMetadata {
            shadow_tx: expected_packet,
            transaction_fee: fee,
        };
        // These fixtures exercise extraction and unsigned envelope validation.
        // Signer recovery is covered separately.
        validate_shadow_transactions_match(
            extract_leading_shadow_txs(std::slice::from_ref(&tx)),
            std::iter::once(expected),
            &header,
            CHAIN_ID,
        )
    }

    #[rstest]
    #[case::zero_fee(0)]
    #[case::nonzero_fee(1_000_000_000)]
    fn accepts_canonical_envelope_for_each_packet(#[case] fee: u128) -> eyre::Result<()> {
        use TransactionPacket::*;

        let decrement = BalanceDecrement::default();
        let increment = BalanceIncrement::default();
        for packet in [
            UnstakeDebit(self::UnstakeDebit::default()),
            BlockReward(BlockRewardIncrement::default()),
            Stake(decrement.clone()),
            StorageFees(decrement.clone()),
            Pledge(decrement),
            Unpledge(UnpledgeDebit::default()),
            UnpledgeRefund(increment.clone()),
            TermFeeReward(increment.clone()),
            IngressProofReward(increment.clone()),
            PermFeeRefund(increment.clone()),
            UnstakeRefund(increment),
            UpdateRewardAddress(UpdateRewardAddressDebit::default()),
        ] {
            match &packet {
                UnstakeDebit(_)
                | BlockReward(_)
                | Stake(_)
                | StorageFees(_)
                | Pledge(_)
                | Unpledge(_)
                | UnpledgeRefund(_)
                | TermFeeReward(_)
                | IngressProofReward(_)
                | PermFeeRefund(_)
                | UnstakeRefund(_)
                | UpdateRewardAddress(_) => {}
            }
            let shadow = ShadowTransaction::new_v1(packet, solution_hash().into());
            let tx = shadow.compose(CHAIN_ID, fee);
            assert_shadow_match(
                tx.into_signed(Signature::test_signature()).into(),
                shadow,
                fee,
            )?;
        }
        Ok(())
    }

    #[rstest]
    #[case::access_list(|tx: &mut TxEip1559| tx.access_list.0.push(AccessListItem {
        address: Address::repeat_byte(0x44),
        storage_keys: Vec::new(),
    }))]
    #[case::value(|tx: &mut TxEip1559| tx.value = AlloyU256::ONE)]
    #[case::nonce(|tx: &mut TxEip1559| tx.nonce = 1)]
    #[case::gas_limit(|tx: &mut TxEip1559| tx.gas_limit += 1)]
    #[case::max_fee(|tx: &mut TxEip1559| tx.max_fee_per_gas += 1)]
    #[case::chain_id(|tx: &mut TxEip1559| tx.chain_id += 1)]
    fn rejects_noncanonical_eip1559_envelope(#[case] mutate: fn(&mut TxEip1559)) {
        let packet = stake_packet(100);
        let mut tx = packet.compose(CHAIN_ID, 0);
        mutate(&mut tx);
        let err = assert_shadow_match(
            tx.into_signed(Signature::test_signature()).into(),
            packet,
            0,
        )
        .expect_err("a shadow transaction has one canonical envelope");
        assert!(
            err.to_string()
                .contains("Shadow transaction envelope mismatch"),
            "{err}"
        );
    }

    #[rstest]
    #[case::legacy(false, 0, "must be EIP-1559")]
    #[case::legacy_with_expected_tip(false, 1, "priority fee mismatch")]
    #[case::eip2930(true, 0, "must be EIP-1559")]
    fn rejects_other_envelope_types(
        #[case] eip2930: bool,
        #[case] expected_fee: u128,
        #[case] reason: &str,
    ) {
        let packet = stake_packet(100);
        let canonical = packet.compose(CHAIN_ID, 0);
        let signature = Signature::test_signature();
        let tx = if eip2930 {
            TxEip2930 {
                chain_id: canonical.chain_id,
                nonce: canonical.nonce,
                gas_price: canonical.max_fee_per_gas,
                gas_limit: canonical.gas_limit,
                to: canonical.to,
                value: canonical.value,
                access_list: canonical.access_list,
                input: canonical.input,
            }
            .into_signed(signature)
            .into()
        } else {
            TxLegacy {
                chain_id: Some(canonical.chain_id),
                nonce: canonical.nonce,
                gas_price: canonical.max_fee_per_gas,
                gas_limit: canonical.gas_limit,
                to: canonical.to,
                value: canonical.value,
                input: canonical.input,
            }
            .into_signed(signature)
            .into()
        };
        let err = assert_shadow_match(tx, packet, expected_fee)
            .expect_err("the canonical shadow envelope must use EIP-1559");
        assert!(err.to_string().contains(reason), "{err}");
    }

    #[rstest]
    #[case::nonzero_expected_fee(1_000_000_000, 1_000_000_001)]
    #[case::zero_expected_fee(0, 1)]
    fn rejects_priority_fee_mismatch(#[case] expected_fee: u128, #[case] actual_fee: u128) {
        let packet = stake_packet(100);
        let tx = packet.compose(CHAIN_ID, actual_fee);
        let err = assert_shadow_match(
            tx.into_signed(Signature::test_signature()).into(),
            packet,
            expected_fee,
        )
        .expect_err("wrong priority fee must be rejected");
        assert!(err.to_string().contains("priority fee mismatch"), "{err}");
    }

    #[test]
    fn rejects_packet_mismatch() {
        let tx = stake_packet(999).compose(CHAIN_ID, 1);
        let err = assert_shadow_match(
            tx.into_signed(Signature::test_signature()).into(),
            stake_packet(100),
            1,
        )
        .expect_err("wrong packet must be rejected");
        assert!(
            err.to_string().contains("Shadow transaction mismatch"),
            "{err}"
        );
    }

    #[test]
    fn rejects_solution_hash_mismatch() {
        let ShadowTransaction::V1 { packet, .. } = stake_packet(100) else {
            unreachable!("stake fixture is a V1 transaction");
        };
        let tx = ShadowTransaction::new_v1(packet, FixedBytes::ZERO).compose(CHAIN_ID, 1);
        let err = assert_shadow_match(
            tx.into_signed(Signature::test_signature()).into(),
            stake_packet(100),
            1,
        )
        .expect_err("wrong solution hash must be rejected");
        assert!(
            err.to_string().contains("Invalid solution hash reference"),
            "{err}"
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

    fn transfer(nonce: u64) -> TxEip1559 {
        use reth::revm::primitives::TxKind;

        TxEip1559 {
            chain_id: CHAIN_ID,
            nonce,
            gas_limit: 21_000,
            max_fee_per_gas: 1,
            max_priority_fee_per_gas: 0,
            to: TxKind::Call(Address::repeat_byte(0x33)),
            value: AlloyU256::from(1),
            input: Default::default(),
            access_list: Default::default(),
        }
    }

    fn into_signed(tx: TxEip1559, signature: Signature) -> TransactionSigned {
        use alloy_consensus::{EthereumTxEnvelope, TxEip4844};

        EthereumTxEnvelope::<TxEip4844>::Eip1559(tx.into_signed(signature))
    }

    fn unrecoverable(tx: TxEip1559) -> TransactionSigned {
        into_signed(tx, Signature::new(AlloyU256::ZERO, AlloyU256::ONE, false))
    }

    fn signed_transfer(nonce: u64, signer: &PrivateKeySigner) -> TransactionSigned {
        use alloy_network::TxSignerSync as _;

        let mut tx = transfer(nonce);
        let signature = signer
            .sign_transaction_sync(&mut tx)
            .expect("the payer can sign");
        into_signed(tx, signature)
    }

    /// A block of only shadow transactions does not recover those signers again.
    #[test]
    fn normal_tx_signer_recovery_skips_shadow_prefix() {
        use alloy_consensus::transaction::SignerRecoverable as _;

        let shadow = unrecoverable(stake_packet(1).compose(CHAIN_ID, 0));
        assert!(shadow.recover_signer().is_err());

        let result = recover_normal_transaction_signers(std::slice::from_ref(&shadow), 1);
        assert!(
            result.is_ok(),
            "shadow signers are already checked, got {result:?}"
        );
    }

    /// A bad signature on the second normal transaction is reported at its block index.
    #[test]
    fn normal_tx_signer_recovery_reports_original_index() {
        use alloy_consensus::transaction::SignerRecoverable as _;

        let payer = PrivateKeySigner::random();
        let shadow = unrecoverable(stake_packet(1).compose(CHAIN_ID, 0));
        let first = signed_transfer(0, &payer);
        let second = unrecoverable(transfer(1));
        assert!(first.recover_signer().is_ok());
        assert!(second.recover_signer().is_err());

        let txs = [shadow, first, second];
        let err = recover_normal_transaction_signers(&txs, 1)
            .expect_err("the second transfer signature is invalid");
        let ValidationError::ShadowTransactionInvalid(msg) = err else {
            panic!("expected a consensus rejection, got {err:?}");
        };
        assert!(
            msg.contains("idx 2") && msg.contains("signature"),
            "the error must name the original index, got {msg}"
        );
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

/// The packed body must name this transaction and open its path.
///
/// Call it before unpack. A miss means the next peer.
fn packed_chunk_opens_under_tx(
    geometry: &irys_types::data_tree::Geometry,
    packed: &irys_types::PackedChunk,
    data_root: irys_types::DataRoot,
    data_size: u64,
    tx_offset: TxChunkOffset,
) -> bool {
    let header = irys_types::data_tree::data_commitment(geometry, data_root, data_size);
    let claimed =
        irys_types::data_tree::data_commitment(geometry, packed.data_root, packed.data_size);
    claimed == header
        && packed.tx_offset == tx_offset
        && verify_data_chunk_path(geometry, header, data_size, tx_offset, &packed.data_path.0)
            .is_ok()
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

    /// Commitment, offset, and path are checked against the transaction
    /// before any unpack. Each miss is a rejection.
    #[test]
    fn packed_peer_chunk_must_open_under_the_transaction() {
        let geometry = irys_types::data_tree::Geometry::TESTING;
        let data = vec![9_u8; 32];
        let tree = irys_data_tree::DataTree::from_bytes(geometry, &data).expect("one chunk");
        let root = irys_types::DataRoot(irys_types::H256(*tree.data_root().as_bytes()));
        let path = tree.chunk_proof(0).expect("chunk 0").into_bytes();
        let packed = irys_types::PackedChunk {
            data_root: root,
            data_size: 32,
            data_path: irys_types::Base64(path),
            tx_offset: irys_types::TxChunkOffset::from(0),
            bytes: irys_types::Base64(vec![1_u8; 32]),
            ..irys_types::PackedChunk::for_test(
                irys_types::partition_packing::PartitionPacking::Sha256Matrix { iterations: 1 },
            )
        };
        let opens = |packed: &irys_types::PackedChunk, size: u64, offset: u32| {
            super::packed_chunk_opens_under_tx(
                &geometry,
                packed,
                root,
                size,
                irys_types::TxChunkOffset::from(offset),
            )
        };
        assert!(opens(&packed, 32, 0));

        assert!(!opens(&packed, 32, 1), "another offset");
        assert!(!opens(&packed, 64, 0), "another size");
        let mut other_root = packed.clone();
        other_root.data_root = irys_types::DataRoot(irys_types::H256::repeat_byte(1));
        assert!(!opens(&other_root, 32, 0), "another data root");
        let mut bad_path = packed;
        bad_path.data_path.0[4] ^= 1;
        assert!(!opens(&bad_path, 32, 0), "a changed chunk root");
    }
}

/// Bytes for one ingress-proof chunk from the local cache or a storage module.
///
/// A cache row with `chunk: None` is a miss. A storage-module body must name
/// this data commitment and tx offset, and it must pass the same content
/// checks as a body copied out of the cache (the chunk seam: chunk length and
/// chunk proof against the commitment of this data root and size).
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
    data_root: DataRoot,
    data_size: u64,
    tx_offset: irys_types::TxChunkOffset,
) -> Result<(Option<Vec<u8>>, bool), PreValidationError> {
    let geometry = config.data_tree_geometry();
    let data_commitment = irys_types::data_tree::data_commitment(&geometry, data_root, data_size);
    let cached = db
        .view_cache_eyre(|tx| {
            irys_database::cached_chunk_by_chunk_offset(tx, data_commitment, tx_offset)
        })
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
        let offsets =
            match module.partition_offsets_for_commitment_chunk(data_commitment, tx_offset) {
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
            if unpacked.data_commitment(&geometry) != data_commitment
                || unpacked.tx_offset != tx_offset
            {
                continue;
            }
            match crate::chunk_migration_service::validate_chunk_parts_for_migration(
                unpacked.data_path,
                unpacked.bytes,
                data_root,
                data_size,
                tx_offset,
                &geometry,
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
async fn ingress_proof_chunks_for_range<FetchChunk, FetchFuture>(
    proof: &IngressProof,
    tx_id: H256,
    mut fetch_chunk: FetchChunk,
) -> Result<Vec<irys_types::ChunkBytes>, PreValidationError>
where
    FetchChunk: FnMut(u32) -> FetchFuture,
    FetchFuture: std::future::Future<Output = Result<irys_types::ChunkBytes, PreValidationError>>,
{
    let range_len = proof
        .chunk_end
        .checked_sub(proof.chunk_start)
        .ok_or_else(|| PreValidationError::InvalidIngressProof {
            tx_id,
            reason: format!(
                "proof range starts at {} after ending at {}",
                proof.chunk_start, proof.chunk_end
            ),
        })?;
    let mut chunks = Vec::with_capacity(usize::try_from(range_len).unwrap_or(usize::MAX));
    for tx_offset in proof.chunk_start..proof.chunk_end {
        chunks.push(fetch_chunk(tx_offset).await?);
    }
    Ok(chunks)
}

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
    validated_ingress_signers: Arc<ValidatedIngressSigners>,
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

    let required_count = required_ingress_proofs_total(
        &config.consensus.hardforks,
        block.timestamp_secs(),
        &parent_epoch_snapshot,
    );
    let decoded_ingress_proofs = validated_ingress_groups(
        block,
        publish_ledger,
        publish_txs,
        config,
        &validated_ingress_signers,
    )?;
    let decoded_ingress_signers = &validated_ingress_signers.signers;
    let own_submit_txs = submit_txs
        .iter()
        .map(|tx| (tx.id, tx.data_size))
        .collect::<Vec<_>>();
    let submit_start_offsets = crate::tx_inclusion::submit_start_offsets_on_branch(
        &publish_txs.iter().map(|tx| tx.id).collect::<Vec<_>>(),
        block.previous_block_hash,
        &own_submit_txs,
        block_tree_guard,
        db,
        config,
    )
    .map_err(|error| PreValidationError::BlockBoundsLookupError(error.to_string()))?;

    for (group_index, (group, signers)) in decoded_ingress_proofs
        .iter()
        .zip(decoded_ingress_signers)
        .enumerate()
    {
        let tx_header = &publish_txs[group.tx_index];
        let Some(&submit_start_offset) = submit_start_offsets.get(&tx_header.id) else {
            return Err(PreValidationError::PublishTxMissingPriorSubmit {
                tx_id: tx_header.id,
            });
        };
        let credited_bytes = credit_ingress_proof_tx(
            &config.consensus,
            block.timestamp_secs(),
            &parent_epoch_snapshot,
            required_count,
            tx_header,
            submit_start_offset,
            group,
            signers,
        )
        .map_err(|rule| PreValidationError::IngressProofCoverageRule {
            tx_id: tx_header.id,
            rule,
        })?;
        check_no_idle_proofs(group_index, &credited_bytes).map_err(|rule| {
            PreValidationError::IngressProofCoverageRule {
                tx_id: tx_header.id,
                rule,
            }
        })?;

        // Enforce data availability by verifying ingress proofs with the actual chunks
        // possible future improvements: refresh peer list on failure of all 5, try peers concurrently
        if config.consensus.enable_full_ingress_proof_validation {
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

            for (proof, prevalidation_signer) in group.proofs.iter().zip(signers) {
                let client = &client;
                let api_addrs = &api_addrs;
                let parent_epoch_snapshot = &parent_epoch_snapshot;
                let fetch_chunk = |tx_offset_u32| async move {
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
                            // Build data_commitment/offset fetch URL using peer API address.
                            let url = format!(
                                "http://{}/v1/chunk/data-commitment/{}/{}/{}",
                                api_addr,
                                publish_ledger.ledger_id,
                                tx_header.data_commitment(&config.data_tree_geometry()),
                                tx_offset_u32,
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
                                    if check_peer_chunk_packing(&p, parent_epoch_snapshot).is_err()
                                    {
                                        continue;
                                    }
                                    // The header is the trusted triple. A packed
                                    // body that names another chunk, or whose
                                    // path does not open under the header, is
                                    // the next peer. Unpack runs only after this.
                                    let geometry = config.data_tree_geometry();
                                    if !packed_chunk_opens_under_tx(
                                        &geometry,
                                        &p,
                                        tx_header.data_root,
                                        tx_header.data_size,
                                        tx_chunk_offset,
                                    ) {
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
                            let geometry = config.data_tree_geometry();
                            if unpacked.data_commitment(&geometry)
                                != tx_header.data_commitment(&geometry)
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
                                        crate::chunk_ingress_service::ChunkIngressSource::Fetched,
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
                                    "local storage read failed for data_root {:?} at tx offset {tx_offset_u32}",
                                    tx_header.data_root
                                ),
                            });
                        }
                        None => {
                            return Err(PreValidationError::InvalidIngressProof {
                                tx_id: tx_header.id,
                                reason: format!(
                                    "Data unavailable: missing chunk at offset {} for data_root {:?}",
                                    tx_offset_u32, tx_header.data_root
                                ),
                            });
                        }
                    };
                    Ok(chunk_bytes)
                };
                let chunks =
                    ingress_proof_chunks_for_range(proof, tx_header.id, fetch_chunk).await?;

                proof
                    .pre_validate_fields(tx_header, &config.data_tree_geometry())
                    .map_err(|error| PreValidationError::InvalidIngressProof {
                        tx_id: tx_header.id,
                        reason: error.to_string(),
                    })?;
                let verified_signer = irys_types::ingress::verify_ingress_proof_range(
                    proof,
                    &chunks,
                    config.consensus.chain_id,
                    &config.data_tree_geometry(),
                    *prevalidation_signer,
                )
                .map_err(|error| PreValidationError::InvalidIngressProof {
                    tx_id: tx_header.id,
                    reason: error.to_string(),
                })?;
                if verified_signer != *prevalidation_signer {
                    return Err(PreValidationError::IngressProofMismatch {
                        tx_id: tx_header.id,
                    });
                }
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

/// Rebuilds the full proofs of each Publish transaction. `proofs[i]` belongs to
/// `publish_txs[i]`. `chain_id` is the node's own chain, so a proof signed for
/// another chain recovers an unrelated signer, whatever chain its transaction names.
pub(crate) fn decode_publish_ingress_proof_groups(
    publish_ledger: &DataTransactionLedger,
    publish_txs: &[DataTransactionHeader],
    chain_id: u64,
    geometry: &irys_data_tree::Geometry,
    max_proofs_per_tx: u16,
) -> Result<Vec<IngressProofGroup<'static>>, PreValidationError> {
    let Some(proofs) = &publish_ledger.proofs else {
        return if publish_txs.is_empty() {
            Ok(Vec::new())
        } else {
            Err(PreValidationError::IngressProofsMissing)
        };
    };
    if publish_txs.is_empty() {
        return Err(PreValidationError::PublishLedgerProofCountMismatch {
            proof_count: proofs.total_proof_count(),
            tx_count: 0,
        });
    }
    if proofs.len() < publish_txs.len() {
        let tx_id = publish_txs[proofs.len()].id;
        return Err(PreValidationError::IngressProofCoverageRule {
            tx_id,
            rule: CoverageRuleError::MissingGroup { tx_id },
        });
    }
    if proofs.len() > publish_txs.len() {
        return Err(PreValidationError::IngressProofCoverageRule {
            tx_id: H256::zero(),
            rule: CoverageRuleError::ProofsAfterLastGroup {
                count: proofs.len() - publish_txs.len(),
            },
        });
    }

    let mut groups = Vec::with_capacity(publish_txs.len());
    for (group_index, (block_proofs, tx)) in proofs.iter().zip(publish_txs).enumerate() {
        if block_proofs.is_empty() {
            return Err(PreValidationError::IngressProofCoverageRule {
                tx_id: tx.id,
                rule: CoverageRuleError::MissingGroup { tx_id: tx.id },
            });
        }
        if block_proofs.len() > usize::from(max_proofs_per_tx) {
            return Err(PreValidationError::IngressProofCoverageRule {
                tx_id: tx.id,
                rule: CoverageRuleError::GroupTooLarge {
                    group_index,
                    actual: block_proofs.len(),
                    limit: usize::from(max_proofs_per_tx),
                },
            });
        }
        let chunk_count = geometry.chunk_count(tx.data_size).map_err(|_| {
            PreValidationError::IngressProofCoverageRule {
                tx_id: tx.id,
                rule: CoverageRuleError::InvalidDataSize {
                    tx_id: tx.id,
                    data_size: tx.data_size,
                },
            }
        })?;
        let mut full_proofs = Vec::with_capacity(block_proofs.len());
        for (proof_index, proof) in block_proofs.iter().enumerate() {
            let proof = proof.to_ingress_proof(tx, chain_id);
            if proof.chunk_start >= proof.chunk_end || proof.chunk_end > chunk_count {
                return Err(PreValidationError::IngressProofCoverageRule {
                    tx_id: tx.id,
                    rule: CoverageRuleError::InvalidProofRange { proof_index },
                });
            }
            full_proofs.push(proof);
        }
        groups.push(IngressProofGroup {
            tx_id: tx.id,
            tx_index: group_index,
            data_root: tx.data_root,
            data_size: tx.data_size,
            proofs: full_proofs.into(),
        });
    }
    Ok(groups)
}

#[cfg(test)]
fn validate_ingress_proof_signers(
    groups: &[IngressProofGroup<'_>],
    publish_txs: &[DataTransactionHeader],
    parent_epoch_snapshot: &EpochSnapshot,
    pool: &rayon::ThreadPool,
    max_proofs_per_signer: u16,
) -> Result<Vec<Vec<IrysAddress>>, PreValidationError> {
    let geometry = parent_epoch_snapshot.config.data_tree_geometry();
    validate_ingress_proof_signers_with(
        groups,
        publish_txs,
        parent_epoch_snapshot,
        pool,
        max_proofs_per_signer,
        move |proof| {
            proof
                .recover_signer(&geometry)
                .map_err(|error| error.to_string())
        },
    )
}

fn validate_ingress_proof_signers_with(
    groups: &[IngressProofGroup<'_>],
    publish_txs: &[DataTransactionHeader],
    parent_epoch_snapshot: &EpochSnapshot,
    pool: &rayon::ThreadPool,
    max_proofs_per_signer: u16,
    recover: impl Fn(&IngressProof) -> Result<IrysAddress, String> + Sync,
) -> Result<Vec<Vec<IrysAddress>>, PreValidationError> {
    let mut decoded_signers = Vec::with_capacity(groups.len());
    for (group_index, group) in groups.iter().enumerate() {
        let tx_id = publish_txs
            .get(group.tx_index)
            .map_or_else(H256::zero, |tx| tx.id);
        let signers = pool.install(|| {
            group
                .proofs
                .par_iter()
                .map(|proof| {
                    let signer = recover(proof).map_err(|reason| {
                        PreValidationError::InvalidIngressProof { tx_id, reason }
                    })?;
                    if !parent_epoch_snapshot.is_staked(signer) {
                        return Err(PreValidationError::UnstakedIngressProofSigner {
                            tx_id,
                            signer,
                        });
                    }
                    Ok(signer)
                })
                .collect::<Result<Vec<_>, PreValidationError>>()
        })?;
        check_group_order(
            group_index,
            group,
            &signers,
            usize::from(max_proofs_per_signer),
        )
        .map_err(|rule| PreValidationError::IngressProofCoverageRule { tx_id, rule })?;
        decoded_signers.push(signers);
    }
    Ok(decoded_signers)
}

#[cfg(test)]
fn decode_and_validate_ingress_proof_signers(
    publish_ledger: &DataTransactionLedger,
    publish_txs: &[DataTransactionHeader],
    parent_epoch_snapshot: &EpochSnapshot,
    geometry: &irys_data_tree::Geometry,
    pool: &rayon::ThreadPool,
    max_proofs_per_tx: u16,
    max_proofs_per_signer: u16,
) -> Result<(Vec<IngressProofGroup<'static>>, Vec<Vec<IrysAddress>>), PreValidationError> {
    let decoded = decode_publish_ingress_proof_groups(
        publish_ledger,
        publish_txs,
        parent_epoch_snapshot.config.consensus.chain_id,
        geometry,
        max_proofs_per_tx,
    )?;
    let signers = validate_ingress_proof_signers(
        &decoded,
        publish_txs,
        parent_epoch_snapshot,
        pool,
        max_proofs_per_signer,
    )?;
    Ok((decoded, signers))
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
/// which proofs a block carries or their order. The ingress-status route uses
/// this aggregate view; block validation and production use per-slot assignees.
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

pub fn submit_slot_assignees(
    epoch_snapshot: &EpochSnapshot,
    slot_index: u64,
) -> BTreeSet<IrysAddress> {
    let Ok(slot_index) = usize::try_from(slot_index) else {
        return BTreeSet::new();
    };
    epoch_snapshot
        .partition_assignments
        .data_partitions
        .values()
        .filter(|assignment| assignment.ledger_id == Some(DataLedger::Submit.into()))
        .filter(|assignment| assignment.slot_index == Some(slot_index))
        .map(|assignment| assignment.miner_address)
        .collect()
}

pub(crate) fn credit_ingress_proof_tx(
    config: &ConsensusConfig,
    block_timestamp_secs: UnixTimestamp,
    epoch_snapshot: &EpochSnapshot,
    required_count: u8,
    tx: &DataTransactionHeader,
    submit_start_offset: u64,
    group: &IngressProofGroup<'_>,
    signers: &[IrysAddress],
) -> Result<Vec<u64>, CoverageRuleError> {
    let chunk_count = u32::try_from(tx.data_size.div_ceil(config.chunk_size))
        .map_err(|_| CoverageRuleError::ChunkCountTooLarge { tx_id: tx.id })?;
    let slot_ranges = coverage_touched_slot_ranges(
        submit_start_offset,
        chunk_count,
        epoch_snapshot.partition_chunks(),
    );
    if chunk_count > 0 && slot_ranges.is_empty() {
        return Err(CoverageRuleError::ChunkCountTooLarge { tx_id: tx.id });
    }
    let slot_assignees = slot_ranges
        .iter()
        .map(|range| submit_slot_assignees(epoch_snapshot, range.slot_index))
        .collect::<Vec<_>>();
    let requirement = required_coverage(
        usize::from(required_count),
        usize::from(
            config
                .hardforks
                .number_of_ingress_proofs_from_assignees_at(block_timestamp_secs),
        ),
        &slot_assignees,
    );
    credit_tx(
        tx.id,
        tx.data_size,
        config.chunk_size,
        group,
        signers,
        &slot_ranges,
        &slot_assignees,
        &requirement,
    )
}

/// Ingress proofs each promoted tx carries in a block at `timestamp`: the
/// configured total clamped to the number of `Active` stakes in
/// `epoch_snapshot`, and never below 1. A signer can cover each chunk at most
/// once and must be staked, so a network with fewer stakes than the configured
/// total could never promote.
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

#[cfg(test)]
mod tests {
    use super::*;

    fn test_pool() -> rayon::ThreadPool {
        rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .unwrap()
    }

    fn decode_test_groups(
        ledger: &DataTransactionLedger,
        txs: &[DataTransactionHeader],
        max: u16,
    ) -> Result<Vec<IngressProofGroup<'static>>, PreValidationError> {
        super::decode_publish_ingress_proof_groups(
            ledger,
            txs,
            ConsensusConfig::testing().chain_id,
            &irys_types::data_tree::Geometry::new(4, 1).unwrap(),
            max,
        )
    }

    fn validate_test_signers(
        groups: &[IngressProofGroup<'_>],
        txs: &[DataTransactionHeader],
        snapshot: &EpochSnapshot,
        max: u16,
    ) -> Result<Vec<Vec<IrysAddress>>, PreValidationError> {
        super::validate_ingress_proof_signers(groups, txs, snapshot, &test_pool(), max)
    }

    fn decode_and_validate_test_signers(
        ledger: &DataTransactionLedger,
        txs: &[DataTransactionHeader],
        snapshot: &EpochSnapshot,
        max_per_tx: u16,
        max_per_signer: u16,
    ) -> Result<(Vec<IngressProofGroup<'static>>, Vec<Vec<IrysAddress>>), PreValidationError> {
        super::decode_and_validate_ingress_proof_signers(
            ledger,
            txs,
            snapshot,
            &irys_types::data_tree::Geometry::new(4, 1).unwrap(),
            &test_pool(),
            max_per_tx,
            max_per_signer,
        )
    }

    fn publish_ingress_proof_count_is_valid_for_test(
        ledger: &DataTransactionLedger,
        tx_count: usize,
        required: u8,
        fission_active: bool,
    ) -> Result<(), PreValidationError> {
        super::publish_ingress_proof_count_is_valid(
            ledger,
            tx_count,
            required,
            2_200,
            fission_active,
        )
    }

    fn signer_artifact(
        block: &IrysBlockHeader,
        txs: &[DataTransactionHeader],
        geometry: &irys_types::data_tree::Geometry,
    ) -> Arc<ValidatedIngressSigners> {
        let groups = decode_test_groups(&block.data_ledgers[DataLedger::Publish], txs, 80).unwrap();
        Arc::new(ValidatedIngressSigners {
            block_hash: block.block_hash,
            proof_ids: groups
                .iter()
                .flat_map(|group| group.proofs.iter().map(|proof| proof.id(geometry)))
                .collect(),
            signers: groups
                .iter()
                .map(|group| {
                    group
                        .proofs
                        .iter()
                        .map(|proof| proof.recover_signer(geometry).unwrap())
                        .collect()
                })
                .collect(),
        })
    }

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
        BlockIndex, BlockState, BlockTree, ChainState, CommitmentSnapshot, EpochSnapshot,
        block_index_guard::BlockIndexReadGuard,
    };
    use irys_testing_utils::tempfile::TempDir;
    use irys_testing_utils::utils::TempDirBuilder;
    use irys_testing_utils::{IrysBlockHeaderTestExt as _, new_mock_signed_header};
    use irys_types::{
        Base64, BlockHash, DataTransaction, DataTransactionHeader, DataTransactionLedger, H256,
        H256List, IrysAddress, IrysBlockHeaderV1, NodeConfig, Signature, U256, irys::IrysSigner,
        partition::PartitionAssignment,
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
            proofs: Some(irys_types::IngressProofsList(vec![vec![
                irys_types::ingress::IngressProof::default().to_block_proof();
                proof_count
            ]])),
            required_proof_count,
        }
    }

    fn publish_tx_header(
        tx_id: H256,
        data_root: DataRoot,
        data_size: u64,
    ) -> DataTransactionHeader {
        let mut tx = DataTransactionHeader::default();
        tx.id = tx_id;
        tx.data_root = data_root;
        tx.data_size = data_size;
        tx.chain_id = ConsensusConfig::testing().chain_id;
        let ample_fee = U256::from(u128::MAX / 4);
        tx.term_fee = ample_fee.into();
        tx.perm_fee = Some(ample_fee.into());
        tx
    }

    fn signed_range_proof(
        signer: &IrysSigner,
        tx_id: H256,
        data_root: DataRoot,
        data_size: u64,
        chunk_start: u32,
        chunk_end: u32,
    ) -> IngressProof {
        let mut proof = IngressProof::V2(irys_types::ingress::IngressProofV2 {
            signature: Default::default(),
            tx_id,
            data_root,
            data_size,
            chunk_start,
            chunk_end,
            ingress_root: irys_types::IngressRoot(H256::random()),
            chain_id: signer.chain_id,
            anchor: H256::random(),
        });
        signer.sign_ingress_proof(&mut proof).unwrap();
        proof
    }

    fn snapshot_with_active_signers(signers: &[&IrysSigner]) -> EpochSnapshot {
        let mut snapshot = EpochSnapshot::default();
        for signer in signers {
            snapshot.commitment_state.stake_commitments.insert(
                signer.address(),
                irys_domain::StakeEntry {
                    id: H256::random(),
                    commitment_status: irys_types::CommitmentStatus::Active,
                    signer: signer.address(),
                    amount: U256::from(1),
                    reward_address: signer.address(),
                },
            );
        }
        snapshot
    }

    fn canonically_sorted_proofs(
        entries: Vec<(IngressProof, IrysAddress)>,
    ) -> (Vec<IngressProof>, Vec<IrysAddress>) {
        let mut entries = entries;
        entries.sort_by_key(|(proof, signer)| (proof.chunk_start, *signer));
        entries.into_iter().unzip()
    }

    fn foreign_chain_ingress_proof_block(
        fission_configured: bool,
    ) -> (IrysBlockHeader, EpochSnapshot, DataTransactionHeader) {
        use irys_types::{CommitmentStatus, hardfork_config::Fission, ingress::IngressProofV2};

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

        let root = DataRoot(H256::repeat_byte(5));
        let tx = publish_tx_header(H256::repeat_byte(4), root, 32);
        let mut proof = IngressProof::V2(IngressProofV2 {
            signature: Default::default(),
            tx_id: tx.id,
            data_root: root,
            data_size: 32,
            chunk_start: 0,
            chunk_end: 1,
            ingress_root: irys_types::IngressRoot(H256::repeat_byte(6)),
            chain_id: expected_chain_id + 1,
            anchor: H256::repeat_byte(7),
        });
        signer.sign_ingress_proof(&mut proof).unwrap();

        let mut block = IrysBlockHeader::new_mock_header();
        block.data_ledgers[DataLedger::Publish].tx_ids = H256List(vec![tx.id]);
        block.data_ledgers[DataLedger::Publish].proofs = Some(irys_types::IngressProofsList(vec![
            vec![proof.to_block_proof()],
        ]));
        block.data_ledgers[DataLedger::Publish].required_proof_count = Some(1);
        (block, snapshot, tx)
    }

    #[rstest::rstest]
    fn foreign_chain_ingress_proof_recovers_an_unstaked_signer(
        #[values(false, true)] fission_configured: bool,
        #[values(false, true)] tx_names_the_foreign_chain: bool,
    ) {
        let (block, snapshot, mut tx) = foreign_chain_ingress_proof_block(fission_configured);
        if tx_names_the_foreign_chain {
            tx.chain_id = snapshot.config.consensus.chain_id + 1;
        }
        let publish_ledger = &block.data_ledgers[DataLedger::Publish];

        let groups = decode_test_groups(publish_ledger, std::slice::from_ref(&tx), 80).unwrap();
        let error = validate_test_signers(&groups, std::slice::from_ref(&tx), &snapshot, 8)
            .expect_err("foreign-chain ingress proofs must recover an unstaked signer");

        assert!(matches!(
            error,
            PreValidationError::UnstakedIngressProofSigner { tx_id, .. } if tx_id == tx.id
        ));
        assert!(!error.is_node_fault());
    }

    #[tokio::test]
    async fn prevalidation_checks_poa_before_ingress_proof_signers() {
        let (mut block, mut snapshot, tx) = foreign_chain_ingress_proof_block(false);
        let unstaked_signer = IrysSigner::random_signer(&snapshot.config.consensus);
        let mut proof = block.data_ledgers[DataLedger::Publish]
            .proofs
            .as_ref()
            .unwrap()
            .0[0][0]
            .to_ingress_proof(&tx, snapshot.config.consensus.chain_id);
        unstaked_signer.sign_ingress_proof(&mut proof).unwrap();
        block.data_ledgers[DataLedger::Publish]
            .proofs
            .as_mut()
            .unwrap()
            .0[0][0] = proof.to_block_proof();
        snapshot.commitment_state.stake_commitments.clear();
        block.poa.chunk = None;
        let transactions = BlockTransactions {
            data_txs: std::collections::HashMap::from([(DataLedger::Publish, vec![tx])]),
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

        let error = result.expect_err("bad PoA must be rejected");
        assert!(
            matches!(error, PreValidationError::PoAChunkMissing),
            "unexpected error: {error:?}"
        );
    }

    #[tokio::test]
    async fn prevalidation_accepts_a_version_2_capacity_header_with_no_chunk() {
        let (block, snapshot, tx) = foreign_chain_ingress_proof_block(false);
        let inner = match block {
            IrysBlockHeader::V1(inner) | IrysBlockHeader::V2(inner) => inner,
        };
        let mut block = IrysBlockHeader::V2(inner);
        block.poa.tx_path = None;
        block.poa.data_path = None;
        block.poa.ledger_id = None;
        block.poa.chunk = None;
        let transactions = BlockTransactions {
            data_txs: std::collections::HashMap::from([(DataLedger::Publish, vec![tx])]),
            ..Default::default()
        };
        let previous_block = IrysBlockHeader::new_mock_header();
        let parent_ema_snapshot = EmaSnapshot::genesis(&previous_block);
        let config = snapshot.config.clone();
        let pool = Arc::new(irys_vdf::build_verification_pool(&config.vdf));
        let reward_curve = Arc::new(crate::block_reward::reward_curve_from_config(
            &config.consensus,
        ));
        let sealed_block =
            SealedBlock::new_unchecked(Arc::new(block.clone()), transactions.clone());
        let result = prevalidate_block(
            &sealed_block,
            &previous_block,
            Arc::new(snapshot.clone()),
            config.clone(),
            Arc::clone(&pool),
            Arc::clone(&reward_curve),
            &parent_ema_snapshot,
        )
        .await;
        let error = result.expect_err("later checks still run");
        assert!(
            !matches!(
                error,
                PreValidationError::PoAChunkMissing | PreValidationError::PoACapacityChunkPresent
            ),
            "a chunk-less version 2 capacity header is not a missing chunk: {error:?}"
        );

        block.poa.chunk = Some(irys_types::Base64(vec![1]));
        let sealed_block = SealedBlock::new_unchecked(Arc::new(block), transactions);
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
        let error = result.expect_err("a carried capacity chunk is refused");
        assert!(
            matches!(error, PreValidationError::PoACapacityChunkPresent),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn prevalidation_checks_block_signature_before_ingress_proof_signers() {
        let mut node_config = NodeConfig::testing();
        let consensus = node_config.consensus.get_mut();
        consensus.hardforks.aurora = None;
        consensus.hardforks.borealis = None;
        consensus.hardforks.cascade = None;
        consensus.hardforks.delta = None;
        consensus.hardforks.echo = None;
        let config = Config::new_with_random_peer_id(node_config);
        let snapshot = EpochSnapshot {
            config: config.clone(),
            ..Default::default()
        };
        let signer = IrysSigner::random_signer(&config.consensus);
        let tx_id = H256::repeat_byte(81);
        let root = DataRoot(H256::repeat_byte(82));
        let tx = publish_tx_header(tx_id, root, config.consensus.chunk_size);
        let proofs = (0..64)
            .map(|_| signed_range_proof(&signer, tx_id, root, config.consensus.chunk_size, 0, 1))
            .collect();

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
        block.data_ledgers[DataLedger::Publish].tx_ids = H256List(vec![tx_id]);
        block.data_ledgers[DataLedger::Publish].proofs =
            Some(irys_types::IngressProofsList::from_full_proofs(&[proofs]));
        block.data_ledgers[DataLedger::Publish].required_proof_count = Some(1);
        assert!(!block.is_signature_valid(irys_types::ConsensusConfig::testing().chain_id));

        let sealed_block = SealedBlock::new_unchecked(
            Arc::new(block),
            BlockTransactions {
                data_txs: HashMap::from([(DataLedger::Publish, vec![tx])]),
                ..Default::default()
            },
        );
        let parent_ema_snapshot = EmaSnapshot::genesis(&previous_block);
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
        .expect_err("an invalid block signature must be rejected before proof recovery");

        assert_eq!(error, PreValidationError::BlockSignatureInvalid);
        assert!(!error.is_node_fault());
    }

    /// The same header, once signed, still has no VDF steps. That reject must
    /// win before ingress-proof signature recovery. The proofs in this header
    /// would fail recovery if it ran.
    #[tokio::test]
    async fn prevalidation_rejects_empty_vdf_steps_before_ingress_proof_signers() {
        let mut node_config = NodeConfig::testing();
        let consensus = node_config.consensus.get_mut();
        consensus.hardforks.aurora = None;
        consensus.hardforks.borealis = None;
        consensus.hardforks.cascade = None;
        consensus.hardforks.delta = None;
        consensus.hardforks.echo = None;
        let config = Config::new_with_random_peer_id(node_config);
        let snapshot = EpochSnapshot {
            config: config.clone(),
            ..Default::default()
        };
        let signer = IrysSigner::random_signer(&config.consensus);
        let tx_id = H256::repeat_byte(81);
        let root = DataRoot(H256::repeat_byte(82));
        let tx = publish_tx_header(tx_id, root, config.consensus.chunk_size);
        let proofs = (0..64)
            .map(|_| signed_range_proof(&signer, tx_id, root, config.consensus.chunk_size, 0, 1))
            .collect();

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
        block.data_ledgers[DataLedger::Publish].tx_ids = H256List(vec![tx_id]);
        block.data_ledgers[DataLedger::Publish].proofs =
            Some(irys_types::IngressProofsList::from_full_proofs(&[proofs]));
        block.data_ledgers[DataLedger::Publish].required_proof_count = Some(1);
        block.test_sign();
        assert!(block.vdf_limiter_info.steps.is_empty());

        let sealed_block = SealedBlock::new_unchecked(
            Arc::new(block),
            BlockTransactions {
                data_txs: HashMap::from([(DataLedger::Publish, vec![tx])]),
                ..Default::default()
            },
        );
        let parent_ema_snapshot = EmaSnapshot::genesis(&previous_block);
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
        .expect_err("empty VDF steps must be rejected before proof recovery");

        assert_eq!(
            error,
            PreValidationError::VDFCheckpointsInvalid("No steps are found in the block".to_owned())
        );
    }

    fn submit_offset_test_header(
        height: u64,
        previous_block_hash: H256,
        cumulative_diff: u64,
        submit_total_chunks: u64,
        submit_tx_ids: Vec<H256>,
    ) -> IrysBlockHeader {
        let mut header = IrysBlockHeader::new_mock_header();
        header.height = height;
        header.previous_block_hash = previous_block_hash;
        header.cumulative_diff = U256::from(cumulative_diff);
        let submit = &mut header.data_ledgers[DataLedger::Submit];
        submit.total_chunks = submit_total_chunks;
        submit.tx_ids = H256List(submit_tx_ids);
        header.test_sign();
        header
    }

    fn add_submit_offset_test_block(
        tree: &mut BlockTree,
        header: &IrysBlockHeader,
        submit_txs: Vec<DataTransactionHeader>,
    ) -> eyre::Result<()> {
        let mut transactions = BlockTransactions::default();
        transactions.data_txs.insert(DataLedger::Submit, submit_txs);
        let sealed = Arc::new(SealedBlock::new_unchecked(
            Arc::new(header.clone()),
            transactions,
        ));
        tree.add_common(
            header.block_hash,
            &sealed,
            Arc::new(CommitmentSnapshot::default()),
            Arc::new(EpochSnapshot::default()),
            EmaSnapshot::genesis(header),
            ChainState::Onchain,
        )?;
        Ok(())
    }

    fn snapshot_with_submit_assignees(
        config: &Config,
        signers: &[&IrysSigner],
        assignments: &[(u64, IrysAddress)],
    ) -> EpochSnapshot {
        let mut snapshot = snapshot_with_active_signers(signers);
        snapshot.config = config.clone();
        for &(slot_index, miner_address) in assignments {
            let assignment = PartitionAssignment {
                partition_hash: H256::random(),
                miner_address,
                ledger_id: Some(DataLedger::Submit.into()),
                slot_index: Some(slot_index.try_into().unwrap()),
                packing: irys_types::partition_packing::PartitionPacking::legacy(&config.consensus),
            };
            snapshot
                .partition_assignments
                .data_partitions
                .insert(assignment.partition_hash, assignment);
        }
        snapshot
    }

    async fn validate_test_publish_groups_on_branch(
        config: &Config,
        db: &DatabaseProvider,
        block_tree: &BlockTreeReadGuard,
        parent_hash: H256,
        own_submit_txs: &[(H256, u64)],
        publish_ledger: &DataTransactionLedger,
        publish_txs: &[DataTransactionHeader],
        parent_epoch_snapshot: &EpochSnapshot,
    ) -> Result<(), PreValidationError> {
        let parent = block_tree
            .read()
            .blocks
            .get(&parent_hash)
            .expect("test parent in block tree")
            .block
            .header()
            .clone();
        let mut candidate = IrysBlockHeader::new_mock_header();
        candidate.height = parent.height + 1;
        candidate.previous_block_hash = parent_hash;
        candidate.cumulative_diff = parent.cumulative_diff + U256::from(1);
        candidate.data_ledgers[DataLedger::Publish] = publish_ledger.clone();
        candidate.data_ledgers[DataLedger::Submit].tx_ids =
            H256List(own_submit_txs.iter().map(|(tx_id, _)| *tx_id).collect());
        candidate.data_ledgers[DataLedger::Submit].total_chunks =
            parent.data_ledgers[DataLedger::Submit].total_chunks
                + own_submit_txs
                    .iter()
                    .map(|(_, data_size)| data_size.div_ceil(config.consensus.chunk_size))
                    .sum::<u64>();
        for ledger_id in [DataLedger::OneYear, DataLedger::ThirtyDay] {
            candidate.data_ledgers.push(DataTransactionLedger {
                ledger_id: ledger_id.into(),
                ..Default::default()
            });
        }
        candidate.test_sign();

        let submit_txs = own_submit_txs
            .iter()
            .map(|&(tx_id, data_size)| {
                publish_txs
                    .iter()
                    .find(|tx| tx.id == tx_id)
                    .cloned()
                    .unwrap_or_else(|| {
                        publish_tx_header(tx_id, DataRoot(H256::random()), data_size)
                    })
            })
            .collect::<Vec<_>>();
        let mut transactions = BlockTransactions::default();
        transactions
            .data_txs
            .insert(DataLedger::Publish, publish_txs.to_vec());
        transactions.data_txs.insert(DataLedger::Submit, submit_txs);
        let sealed = Arc::new(SealedBlock::new_unchecked(
            Arc::new(candidate.clone()),
            transactions.clone(),
        ));
        block_tree
            .write()
            .add_common(
                candidate.block_hash,
                &sealed,
                Arc::new(CommitmentSnapshot::default()),
                Arc::new(parent_epoch_snapshot.clone()),
                EmaSnapshot::genesis(&parent),
                ChainState::NotOnchain(BlockState::Unknown),
            )
            .expect("add candidate test block");

        let (service_senders, mut receivers) = crate::test_helpers::build_test_service_senders();
        let responder_guard = block_tree.clone();
        tokio::spawn(async move {
            while let Some(msg) = receivers.block_tree.recv().await {
                if let BlockTreeServiceMessage::GetBlockTreeReadGuard { response } = msg.inner {
                    let _ = response.send(responder_guard.clone());
                }
            }
        });
        data_txs_are_valid(
            config,
            &service_senders,
            &candidate,
            db,
            block_tree,
            &transactions,
            Arc::new(parent_epoch_snapshot.clone()),
            EmaSnapshot::genesis(&parent),
            &StorageModulesReadGuard::new(Arc::new(RwLock::new(Vec::new()))),
            signer_artifact(&candidate, publish_txs, &config.data_tree_geometry()),
        )
        .await
    }

    #[test]
    fn validator_rejects_an_idle_proof() {
        use crate::ingress_proof_coverage::{
            CoverageRuleError, IngressProofGroup, check_no_idle_proofs, credit_tx,
            required_coverage, touched_slot_ranges,
        };

        let consensus = ConsensusConfig::testing();
        let a = IrysSigner::random_signer(&consensus);
        let b = IrysSigner::random_signer(&consensus);
        let root = DataRoot(H256::repeat_byte(34));
        let tx_id = H256::repeat_byte(35);
        let (proofs, signers) = canonically_sorted_proofs(vec![
            (signed_range_proof(&a, tx_id, root, 10, 0, 10), a.address()),
            (signed_range_proof(&b, tx_id, root, 10, 0, 10), b.address()),
        ]);
        let group = IngressProofGroup {
            tx_id,
            tx_index: 0,
            data_root: root,
            data_size: 10,
            proofs: proofs.as_slice().into(),
        };
        let ranges = touched_slot_ranges(0, 10, 10);
        let assignees = vec![BTreeSet::new()];
        let credited = credit_tx(
            tx_id,
            10,
            1,
            &group,
            &signers,
            &ranges,
            &assignees,
            &required_coverage(1, 0, &assignees),
        )
        .unwrap();

        assert!(matches!(
            check_no_idle_proofs(0, &credited),
            Err(CoverageRuleError::IdleProof { group_index: 0, .. })
        ));
    }

    #[test]
    fn validator_rejects_unsorted_group() {
        use crate::ingress_proof_coverage::CoverageRuleError;

        let consensus = ConsensusConfig::testing();
        let a = IrysSigner::random_signer(&consensus);
        let b = IrysSigner::random_signer(&consensus);
        let snapshot = snapshot_with_active_signers(&[&a, &b]);
        let tx_id = H256::repeat_byte(36);
        let root = DataRoot(H256::repeat_byte(37));
        let data_size = consensus.chunk_size * 10;
        let tx = publish_tx_header(tx_id, root, data_size);
        let ledger = DataTransactionLedger {
            ledger_id: DataLedger::Publish.into(),
            tx_root: H256::zero(),
            tx_ids: H256List(vec![tx_id]),
            total_chunks: 0,
            expires: None,
            proofs: Some(irys_types::IngressProofsList::from_full_proofs(&[vec![
                signed_range_proof(&a, tx_id, root, data_size, 5, 10),
                signed_range_proof(&b, tx_id, root, data_size, 0, 5),
            ]])),
            required_proof_count: Some(1),
        };
        let groups = decode_test_groups(&ledger, std::slice::from_ref(&tx), 80).unwrap();

        assert!(matches!(
            validate_test_signers(&groups, std::slice::from_ref(&tx), &snapshot, 8),
            Err(PreValidationError::IngressProofCoverageRule {
                rule: CoverageRuleError::ProofsNotSorted { group_index: 0, .. },
                ..
            })
        ));
    }

    #[test]
    fn validator_rejects_an_assignee_proof_that_does_not_contain_its_slot() {
        use crate::ingress_proof_coverage::{
            CoverageRuleError, IngressProofGroup, credit_tx, required_coverage, touched_slot_ranges,
        };

        let consensus = ConsensusConfig::testing();
        let assignee = IrysSigner::random_signer(&consensus);
        let other = IrysSigner::random_signer(&consensus);
        let root = DataRoot(H256::repeat_byte(38));
        let (proofs, signers) = canonically_sorted_proofs(vec![
            (
                signed_range_proof(&assignee, H256::repeat_byte(39), root, 10, 6, 10),
                assignee.address(),
            ),
            (
                signed_range_proof(&other, H256::repeat_byte(39), root, 10, 0, 10),
                other.address(),
            ),
        ]);
        let group = IngressProofGroup {
            tx_id: H256::repeat_byte(39),
            tx_index: 0,
            data_root: root,
            data_size: 10,
            proofs: proofs.as_slice().into(),
        };
        let ranges = touched_slot_ranges(25, 10, 10);
        let assignees = vec![BTreeSet::new(), BTreeSet::from([assignee.address()])];

        assert!(matches!(
            credit_tx(
                H256::repeat_byte(39),
                10,
                1,
                &group,
                &signers,
                &ranges,
                &assignees,
                &required_coverage(1, 1, &assignees),
            ),
            Err(CoverageRuleError::AssigneeRuleNotMet { slot_index: 3, .. })
        ));
    }

    /// A 10-chunk tx crosses two Submit slots.
    /// Offset 5 maps chunks `[0, 5)` to slot 0 and `[5, 10)` to slot 1.
    /// Offset 8 maps chunks `[0, 2)` to slot 0 and `[2, 10)` to slot 1.
    /// Proof `[0, 5)` contains slot 0 at both offsets.
    /// Proof `[5, 10)` contains slot 1 only at offset 5.
    #[rstest::rstest]
    #[case::at_submit_offset_5(5, true)]
    #[case::at_submit_offset_8(8, false)]
    fn publish_coverage_credits_a_partial_range_at_the_current_submit_placement(
        #[case] submit_start_offset: u64,
        #[case] promotable: bool,
    ) {
        let mut node_config = NodeConfig::testing();
        let consensus = node_config.consensus.get_mut();
        consensus.chunk_size = 4;
        consensus.num_chunks_in_partition = 10;
        consensus.hardforks.frontier.number_of_ingress_proofs_total = 1;
        consensus
            .hardforks
            .frontier
            .number_of_ingress_proofs_from_assignees = 1;
        let config = Config::new_with_random_peer_id(node_config);
        let slot_zero = IrysSigner::random_signer(&config.consensus);
        let slot_one = IrysSigner::random_signer(&config.consensus);
        let snapshot = snapshot_with_submit_assignees(
            &config,
            &[&slot_zero, &slot_one],
            &[(0, slot_zero.address()), (1, slot_one.address())],
        );
        let tx_id = H256::repeat_byte(47);
        let root = DataRoot(H256::repeat_byte(48));
        let data_size = 40;
        let tx = publish_tx_header(tx_id, root, data_size);
        let proofs = vec![
            signed_range_proof(&slot_zero, tx_id, root, data_size, 0, 5),
            signed_range_proof(&slot_one, tx_id, root, data_size, 5, 10),
        ];
        let signers = vec![slot_zero.address(), slot_one.address()];
        let group = IngressProofGroup {
            tx_id,
            tx_index: 0,
            data_root: root,
            data_size,
            proofs: proofs.as_slice().into(),
        };

        let credited = credit_ingress_proof_tx(
            &config.consensus,
            UnixTimestamp::from_secs(0),
            &snapshot,
            1,
            &tx,
            submit_start_offset,
            &group,
            &signers,
        );
        match credited {
            Ok(credited) => {
                assert!(promotable);
                assert_eq!(credited, vec![20, 20]);
                let slot_zero_only = IngressProofGroup {
                    proofs: (&proofs[..1]).into(),
                    ..group
                };
                assert!(matches!(
                    credit_ingress_proof_tx(
                        &config.consensus,
                        UnixTimestamp::from_secs(0),
                        &snapshot,
                        1,
                        &tx,
                        submit_start_offset,
                        &slot_zero_only,
                        &signers[..1],
                    ),
                    Err(CoverageRuleError::AssigneeRuleNotMet {
                        slot_index: 1,
                        found: 0,
                        required: 1,
                    })
                ));
            }
            Err(error) => {
                assert!(!promotable);
                assert!(matches!(
                    error,
                    CoverageRuleError::AssigneeRuleNotMet {
                        slot_index: 1,
                        found: 0,
                        required: 1,
                    }
                ));
            }
        }
    }

    #[tokio::test]
    async fn validator_uses_the_candidates_branch_offset() -> eyre::Result<()> {
        let mut node_config = NodeConfig::testing();
        let consensus = node_config.consensus.get_mut();
        consensus.chunk_size = 4;
        consensus.num_chunks_in_partition = 10;
        consensus.hardforks.frontier.number_of_ingress_proofs_total = 1;
        consensus
            .hardforks
            .frontier
            .number_of_ingress_proofs_from_assignees = 1;
        let config = Config::new_with_random_peer_id(node_config);
        let candidate_assignee = IrysSigner::random_signer(&config.consensus);
        let canonical_assignee = IrysSigner::random_signer(&config.consensus);
        let snapshot = snapshot_with_submit_assignees(
            &config,
            &[&candidate_assignee, &canonical_assignee],
            &[
                (3, candidate_assignee.address()),
                (2, canonical_assignee.address()),
            ],
        );
        let target_tx = H256::repeat_byte(40);
        let canonical_other_tx = H256::repeat_byte(41);
        let candidate_other_tx = H256::repeat_byte(42);
        let root = DataRoot(H256::repeat_byte(43));
        let tx = publish_tx_header(target_tx, root, 20);
        let other = |id| publish_tx_header(id, DataRoot(H256::random()), 20);
        let genesis = submit_offset_test_header(0, H256::zero(), 0, 25, vec![]);
        let canonical_submit = submit_offset_test_header(
            1,
            genesis.block_hash,
            2,
            35,
            vec![target_tx, canonical_other_tx],
        );
        let candidate_submit = submit_offset_test_header(
            1,
            genesis.block_hash,
            1,
            35,
            vec![candidate_other_tx, target_tx],
        );
        let canonical_parent =
            submit_offset_test_header(2, canonical_submit.block_hash, 4, 35, vec![]);
        let candidate_parent =
            submit_offset_test_header(2, candidate_submit.block_hash, 2, 35, vec![]);
        let mut tree = BlockTree::new(&genesis, config.consensus.clone());
        add_submit_offset_test_block(
            &mut tree,
            &canonical_submit,
            vec![tx.clone(), other(canonical_other_tx)],
        )?;
        add_submit_offset_test_block(
            &mut tree,
            &candidate_submit,
            vec![other(candidate_other_tx), tx.clone()],
        )?;
        add_submit_offset_test_block(&mut tree, &canonical_parent, vec![])?;
        add_submit_offset_test_block(&mut tree, &candidate_parent, vec![])?;
        tree.mark_tip(&canonical_parent.block_hash)?;
        let block_tree = BlockTreeReadGuard::new(Arc::new(RwLock::new(tree)));
        let tmp = TempDirBuilder::new().build();
        let db = DatabaseProvider::for_testing(tmp.path(), &tmp.path().join("cache"))?;
        let ledger = DataTransactionLedger {
            ledger_id: DataLedger::Publish.into(),
            tx_ids: H256List(vec![target_tx]),
            proofs: Some(irys_types::IngressProofsList::from_full_proofs(&[vec![
                signed_range_proof(&candidate_assignee, target_tx, root, 20, 0, 5),
            ]])),
            required_proof_count: Some(1),
            ..Default::default()
        };

        validate_test_publish_groups_on_branch(
            &config,
            &db,
            &block_tree,
            candidate_parent.block_hash,
            &[],
            &ledger,
            std::slice::from_ref(&tx),
            &snapshot,
        )
        .await?;
        assert!(matches!(
            validate_test_publish_groups_on_branch(
                &config,
                &db,
                &block_tree,
                canonical_parent.block_hash,
                &[],
                &ledger,
                std::slice::from_ref(&tx),
                &snapshot,
            )
            .await,
            Err(PreValidationError::IngressProofCoverageRule {
                rule: CoverageRuleError::AssigneeRuleNotMet { slot_index: 2, .. },
                ..
            })
        ));
        Ok(())
    }

    #[tokio::test]
    async fn same_block_promotion_with_assignees_uses_candidate_offset() -> eyre::Result<()> {
        let mut node_config = NodeConfig::testing();
        let consensus = node_config.consensus.get_mut();
        consensus.chunk_size = 4;
        consensus.num_chunks_in_partition = 10;
        consensus.hardforks.frontier.number_of_ingress_proofs_total = 1;
        consensus
            .hardforks
            .frontier
            .number_of_ingress_proofs_from_assignees = 1;
        let config = Config::new_with_random_peer_id(node_config);
        let candidate_assignee = IrysSigner::random_signer(&config.consensus);
        let parent_slot_assignee = IrysSigner::random_signer(&config.consensus);
        let snapshot = snapshot_with_submit_assignees(
            &config,
            &[&candidate_assignee, &parent_slot_assignee],
            &[
                (3, candidate_assignee.address()),
                (2, parent_slot_assignee.address()),
            ],
        );
        let earlier_tx = H256::repeat_byte(44);
        let promoted_tx = H256::repeat_byte(45);
        let root = DataRoot(H256::repeat_byte(46));
        let tx = publish_tx_header(promoted_tx, root, 20);
        let parent = submit_offset_test_header(0, H256::zero(), 0, 25, vec![]);
        let block_tree = BlockTreeReadGuard::new(Arc::new(RwLock::new(BlockTree::new(
            &parent,
            config.consensus.clone(),
        ))));
        let tmp = TempDirBuilder::new().build();
        let db = DatabaseProvider::for_testing(tmp.path(), &tmp.path().join("cache"))?;
        let own_submit_txs = vec![(earlier_tx, 20), (promoted_tx, 20)];
        let offsets = crate::tx_inclusion::submit_start_offsets_on_branch(
            &[promoted_tx],
            parent.block_hash,
            &own_submit_txs,
            &block_tree,
            &db,
            &config,
        )?;
        assert_eq!(offsets[&promoted_tx], 30);
        let ledger = DataTransactionLedger {
            ledger_id: DataLedger::Publish.into(),
            tx_ids: H256List(vec![promoted_tx]),
            proofs: Some(irys_types::IngressProofsList::from_full_proofs(&[vec![
                signed_range_proof(&candidate_assignee, promoted_tx, root, 20, 0, 5),
            ]])),
            required_proof_count: Some(1),
            ..Default::default()
        };

        validate_test_publish_groups_on_branch(
            &config,
            &db,
            &block_tree,
            parent.block_hash,
            &own_submit_txs,
            &ledger,
            std::slice::from_ref(&tx),
            &snapshot,
        )
        .await?;
        assert!(matches!(
            validate_test_publish_groups_on_branch(
                &config,
                &db,
                &block_tree,
                parent.block_hash,
                &[(promoted_tx, 20), (earlier_tx, 20)],
                &ledger,
                std::slice::from_ref(&tx),
                &snapshot,
            )
            .await,
            Err(PreValidationError::IngressProofCoverageRule {
                rule: CoverageRuleError::AssigneeRuleNotMet { slot_index: 2, .. },
                ..
            })
        ));
        Ok(())
    }

    #[tokio::test]
    async fn interleaved_commitments_validate() -> eyre::Result<()> {
        let mut node_config = NodeConfig::testing();
        let consensus = node_config.consensus.get_mut();
        consensus.chunk_size = 4;
        consensus.num_chunks_in_partition = 10;
        consensus.hardforks.frontier.number_of_ingress_proofs_total = 1;
        consensus
            .hardforks
            .frontier
            .number_of_ingress_proofs_from_assignees = 0;
        let config = Config::new_with_random_peer_id(node_config);
        let signer = IrysSigner::random_signer(&config.consensus);
        let snapshot = snapshot_with_submit_assignees(&config, &[&signer], &[]);
        let roots = [41_u8, 42, 41, 43].map(|byte| DataRoot(H256::repeat_byte(byte)));
        let txs = roots
            .iter()
            .enumerate()
            .map(|(index, &root)| publish_tx_header(H256::repeat_byte(index as u8 + 1), root, 40))
            .collect::<Vec<_>>();
        let proofs = txs
            .iter()
            .map(|tx| signed_range_proof(&signer, tx.id, tx.data_root, 40, 0, 10))
            .collect::<Vec<_>>();
        let ledger = DataTransactionLedger {
            ledger_id: DataLedger::Publish.into(),
            tx_root: H256::zero(),
            tx_ids: H256List(txs.iter().map(|tx| tx.id).collect()),
            total_chunks: 0,
            expires: None,
            proofs: Some(irys_types::IngressProofsList::from_full_proofs(
                &proofs
                    .into_iter()
                    .map(|proof| vec![proof])
                    .collect::<Vec<_>>(),
            )),
            required_proof_count: Some(1),
        };

        let groups = decode_test_groups(&ledger, &txs, 80).unwrap();
        assert_eq!(groups.len(), 4);
        assert!(
            groups
                .iter()
                .enumerate()
                .all(|(index, group)| group.tx_index == index)
        );

        let parent = submit_offset_test_header(0, H256::zero(), 0, 0, vec![]);
        let block_tree = BlockTreeReadGuard::new(Arc::new(RwLock::new(BlockTree::new(
            &parent,
            config.consensus.clone(),
        ))));
        let tmp = TempDirBuilder::new().build();
        let db = DatabaseProvider::for_testing(tmp.path(), &tmp.path().join("cache"))?;
        let own_submit_txs = txs
            .iter()
            .map(|tx| (tx.id, tx.data_size))
            .collect::<Vec<_>>();
        validate_test_publish_groups_on_branch(
            &config,
            &db,
            &block_tree,
            parent.block_hash,
            &own_submit_txs,
            &ledger,
            &txs,
            &snapshot,
        )
        .await?;

        let misplaced = DataTransactionLedger {
            proofs: Some(irys_types::IngressProofsList::from_full_proofs(&[
                vec![signed_range_proof(&signer, txs[0].id, roots[1], 40, 0, 10)],
                vec![signed_range_proof(&signer, txs[1].id, roots[0], 40, 0, 10)],
                vec![signed_range_proof(&signer, txs[2].id, roots[3], 40, 0, 10)],
                vec![signed_range_proof(&signer, txs[3].id, roots[3], 40, 0, 10)],
            ])),
            ..ledger
        };
        assert!(matches!(
            decode_and_validate_test_signers(&misplaced, &txs, &snapshot, 80, 80),
            Err(PreValidationError::UnstakedIngressProofSigner { .. })
        ));
        Ok(())
    }

    /// A Publish proof is bound to the tx's full data commitment, not just its
    /// data-tree root: a proof that names another size is rejected whether that
    /// size has the same or a different number of chunks.
    #[rstest::rstest]
    #[case::same_chunk_count(8)]
    #[case::different_chunk_count(9)]
    fn ingress_proof_for_another_size_is_rejected(#[case] signed_size: u64) {
        let consensus = ConsensusConfig::testing();
        let signer = IrysSigner::random_signer(&consensus);
        let snapshot = snapshot_with_active_signers(&[&signer]);
        let root = DataRoot(H256::repeat_byte(46));
        let tx = publish_tx_header(H256::repeat_byte(47), root, 5);
        let validate = |size| {
            let mut ledger = publish_ledger_with_proofs(vec![tx.id], 1, Some(1));
            ledger.proofs = Some(irys_types::IngressProofsList::from_full_proofs(&[vec![
                signed_range_proof(&signer, tx.id, root, size, 0, 1),
            ]]));
            decode_and_validate_test_signers(&ledger, std::slice::from_ref(&tx), &snapshot, 80, 8)
        };

        assert_eq!(validate(tx.data_size).unwrap().1, [[signer.address()]]);
        assert!(matches!(
            validate(signed_size),
            Err(PreValidationError::UnstakedIngressProofSigner { tx_id, .. }) if tx_id == tx.id
        ));
    }

    /// Block recovery must run the production signer callback. The tagged
    /// signature names the staked signer. The same proof signed over the
    /// version-2 RLP preimage does not. A helper callback can miss a fallback
    /// that this path would accept.
    #[tokio::test]
    async fn recover_validated_ingress_signers_rejects_an_old_rlp_signature() {
        let mut snapshot = EpochSnapshot::default();
        let config = snapshot.config.clone();
        let signer = IrysSigner::random_signer(&config.consensus);
        snapshot.commitment_state.stake_commitments.insert(
            signer.address(),
            irys_domain::StakeEntry {
                id: H256::random(),
                commitment_status: irys_types::CommitmentStatus::Active,
                signer: signer.address(),
                amount: U256::from(1),
                reward_address: signer.address(),
            },
        );

        let data_size = config.consensus.chunk_size;
        let root = DataRoot(H256::repeat_byte(46));
        let tx = publish_tx_header(H256::repeat_byte(47), root, data_size);
        let proof = signed_range_proof(&signer, tx.id, root, data_size, 0, 1);
        let mut old = proof.clone();
        crate::test_helpers::replace_ingress_signature_with_old_rlp(&signer, &mut old);
        let snapshot = Arc::new(snapshot);
        let pool = Arc::new(test_pool());
        let seal = |proof: IngressProof| {
            let mut block = IrysBlockHeader::new_mock_header();
            block.data_ledgers[DataLedger::Publish].tx_ids = H256List(vec![tx.id]);
            block.data_ledgers[DataLedger::Publish].proofs =
                Some(irys_types::IngressProofsList::from_full_proofs(&[vec![
                    proof,
                ]]));
            block.data_ledgers[DataLedger::Publish].required_proof_count = Some(1);
            block.test_sign();
            SealedBlock::new_unchecked(
                Arc::new(block),
                BlockTransactions {
                    data_txs: HashMap::from([(DataLedger::Publish, vec![tx.clone()])]),
                    ..Default::default()
                },
            )
        };

        let accepted = recover_validated_ingress_signers(
            &seal(proof),
            Arc::clone(&snapshot),
            config.clone(),
            Arc::clone(&pool),
        )
        .await
        .expect("the tagged signature recovers the staked signer");
        assert_eq!(accepted.signers, vec![vec![signer.address()]]);

        let rejected = recover_validated_ingress_signers(&seal(old), snapshot, config, pool)
            .await
            .expect_err("the version-2 RLP signature must not recover a staked signer");
        assert!(matches!(
            rejected,
            PreValidationError::UnstakedIngressProofSigner { tx_id, .. } if tx_id == tx.id
        ));
    }

    /// The decoder is the only consensus check that a proof's range is not empty
    /// and stays inside its transaction. The transaction here has two chunks.
    #[rstest::rstest]
    #[case::full_range(0, 2, true)]
    #[case::empty_range(1, 1, false)]
    #[case::reversed_range(2, 1, false)]
    #[case::end_after_the_last_chunk(0, 3, false)]
    fn publish_proof_range_must_be_inside_its_transaction(
        #[case] chunk_start: u32,
        #[case] chunk_end: u32,
        #[case] is_valid: bool,
    ) {
        let signer = IrysSigner::random_signer(&ConsensusConfig::testing());
        let root = DataRoot(H256::repeat_byte(46));
        let tx = publish_tx_header(H256::repeat_byte(47), root, 5);
        let mut ledger = publish_ledger_with_proofs(vec![tx.id], 1, Some(1));
        ledger.proofs = Some(irys_types::IngressProofsList::from_full_proofs(&[vec![
            signed_range_proof(&signer, tx.id, root, 5, chunk_start, chunk_end),
        ]]));

        let decoded = decode_test_groups(&ledger, std::slice::from_ref(&tx), 80);
        if is_valid {
            assert_eq!(decoded.unwrap()[0].proofs[0].chunk_end, chunk_end);
        } else {
            assert!(matches!(
                decoded,
                Err(PreValidationError::IngressProofCoverageRule {
                    tx_id,
                    rule: CoverageRuleError::InvalidProofRange { proof_index: 0 },
                }) if tx_id == tx.id
            ));
        }
    }
    /// Two transactions with the same data: only the group order tells their
    /// proofs apart.
    #[test]
    fn swapped_publish_proof_groups_are_rejected() {
        let consensus = ConsensusConfig::testing();
        let signer = IrysSigner::random_signer(&consensus);
        let snapshot = snapshot_with_active_signers(&[&signer]);
        let root = DataRoot(H256::repeat_byte(46));
        let txs = [47, 48].map(|byte| publish_tx_header(H256::repeat_byte(byte), root, 4));
        let mut groups = txs
            .iter()
            .map(|tx| vec![signed_range_proof(&signer, tx.id, root, 4, 0, 1)])
            .collect::<Vec<_>>();
        let validate = |groups: &[Vec<IngressProof>]| {
            let mut ledger =
                publish_ledger_with_proofs(txs.iter().map(|tx| tx.id).collect(), 1, Some(1));
            ledger.proofs = Some(irys_types::IngressProofsList::from_full_proofs(groups));
            decode_and_validate_test_signers(&ledger, &txs, &snapshot, 80, 8)
        };

        assert!(validate(&groups).is_ok());
        groups.swap(0, 1);
        assert!(matches!(
            validate(&groups),
            Err(PreValidationError::UnstakedIngressProofSigner { tx_id, .. }) if tx_id == txs[0].id
        ));
    }

    #[test]
    fn signer_validation_reports_the_unsorted_group_index() {
        let consensus = ConsensusConfig::testing();
        let first = IrysSigner::random_signer(&consensus);
        let second = IrysSigner::random_signer(&consensus);
        let (lower, higher) = if first.address() < second.address() {
            (&first, &second)
        } else {
            (&second, &first)
        };
        let root_a = DataRoot(H256::repeat_byte(44));
        let root_b = DataRoot(H256::repeat_byte(45));
        let data_size = consensus.chunk_size * 10;
        let tx_a = publish_tx_header(H256::repeat_byte(47), root_a, data_size);
        let tx_b = publish_tx_header(H256::repeat_byte(48), root_b, data_size);
        let txs = vec![tx_a, tx_b.clone()];
        let ledger = |proofs: Vec<Vec<IngressProof>>| DataTransactionLedger {
            ledger_id: DataLedger::Publish.into(),
            tx_root: H256::zero(),
            tx_ids: H256List(txs.iter().map(|tx| tx.id).collect()),
            total_chunks: 0,
            expires: None,
            proofs: Some(irys_types::IngressProofsList::from_full_proofs(&proofs)),
            required_proof_count: Some(1),
        };

        let proof_a = signed_range_proof(lower, txs[0].id, root_a, data_size, 0, 10);
        let unsorted = ledger(vec![
            vec![proof_a],
            vec![
                signed_range_proof(higher, tx_b.id, root_b, data_size, 0, 5),
                signed_range_proof(lower, tx_b.id, root_b, data_size, 0, 10),
            ],
        ]);
        let groups = decode_test_groups(&unsorted, &txs, 80).unwrap();
        let snapshot = snapshot_with_active_signers(&[lower, higher]);
        assert!(matches!(
            validate_test_signers(&groups, &txs, &snapshot, 8),
            Err(PreValidationError::IngressProofCoverageRule {
                tx_id,
                rule: CoverageRuleError::ProofsNotSorted {
                    group_index: 1,
                    proof_index: 1,
                },
            }) if tx_id == tx_b.id
        ));
    }

    #[test]
    fn signer_validation_stops_before_recovering_later_groups() {
        let consensus = ConsensusConfig::testing();
        let staked = IrysSigner::random_signer(&consensus);
        let unstaked = IrysSigner::random_signer(&consensus);
        let first_id = H256::repeat_byte(49);
        let second_id = H256::repeat_byte(50);
        let root = DataRoot(H256::repeat_byte(50));
        let data_size = consensus.chunk_size;
        let first_tx = publish_tx_header(first_id, root, data_size);
        let second_tx = publish_tx_header(second_id, root, data_size);
        let first_proofs = vec![signed_range_proof(
            &unstaked, first_id, root, data_size, 0, 1,
        )];
        let second_proofs = vec![signed_range_proof(
            &staked, second_id, root, data_size, 0, 1,
        )];
        let attempts = std::sync::atomic::AtomicUsize::new(0);
        let snapshot = snapshot_with_active_signers(&[&staked]);
        let first_groups = vec![
            IngressProofGroup {
                tx_id: first_id,
                tx_index: 0,
                data_root: root,
                data_size,
                proofs: first_proofs.as_slice().into(),
            },
            IngressProofGroup {
                tx_id: second_id,
                tx_index: 1,
                data_root: root,
                data_size,
                proofs: second_proofs.as_slice().into(),
            },
        ];
        let result = validate_ingress_proof_signers_with(
            &first_groups,
            &[first_tx.clone(), second_tx.clone()],
            &snapshot,
            &test_pool(),
            8,
            |proof| {
                attempts.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if proof.tx_id == second_id {
                    Err("invalid test signature".to_string())
                } else {
                    Ok(unstaked.address())
                }
            },
        );
        assert!(matches!(
            result,
            Err(PreValidationError::UnstakedIngressProofSigner {
                tx_id: rejected,
                signer,
            }) if rejected == first_id && signer == unstaked.address()
        ));
        assert_eq!(attempts.load(std::sync::atomic::Ordering::Relaxed), 1);

        let reversed_groups = vec![
            IngressProofGroup {
                tx_id: second_id,
                tx_index: 0,
                data_root: root,
                data_size,
                proofs: second_proofs.as_slice().into(),
            },
            IngressProofGroup {
                tx_id: first_id,
                tx_index: 1,
                data_root: root,
                data_size,
                proofs: first_proofs.as_slice().into(),
            },
        ];
        let result = validate_ingress_proof_signers_with(
            &reversed_groups,
            &[second_tx, first_tx],
            &snapshot,
            &test_pool(),
            8,
            |proof| {
                attempts.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if proof.tx_id == second_id {
                    Err("invalid test signature".to_string())
                } else {
                    Ok(unstaked.address())
                }
            },
        );
        assert!(matches!(
            result,
            Err(PreValidationError::InvalidIngressProof {
                tx_id: rejected,
                ..
            }) if rejected == second_id
        ));
        assert_eq!(attempts.load(std::sync::atomic::Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn valid_block_signature_with_one_bad_proof_among_many_is_rejected() {
        let mut snapshot = EpochSnapshot::default();
        let config = snapshot.config.clone();
        let signer = IrysSigner::random_signer(&config.consensus);
        snapshot.commitment_state.stake_commitments.insert(
            signer.address(),
            irys_domain::StakeEntry {
                id: H256::random(),
                commitment_status: irys_types::CommitmentStatus::Active,
                signer: signer.address(),
                amount: U256::from(1),
                reward_address: signer.address(),
            },
        );

        let data_size = config.consensus.chunk_size;
        let mut txs = Vec::new();
        let mut proofs = Vec::new();
        for byte in 1..=32 {
            let tx_id = H256::repeat_byte(byte);
            let root = DataRoot(H256::repeat_byte(byte.wrapping_add(64)));
            txs.push(publish_tx_header(tx_id, root, data_size));
            proofs.push(signed_range_proof(&signer, tx_id, root, data_size, 0, 1));
        }
        let bad_tx_id = txs[15].id;
        proofs[15].signature = Default::default();

        let mut block = IrysBlockHeader::new_mock_header();
        block.data_ledgers[DataLedger::Publish].tx_ids =
            H256List(txs.iter().map(|tx| tx.id).collect());
        block.data_ledgers[DataLedger::Publish].proofs =
            Some(irys_types::IngressProofsList::from_full_proofs(
                &proofs
                    .into_iter()
                    .map(|proof| vec![proof])
                    .collect::<Vec<_>>(),
            ));
        block.data_ledgers[DataLedger::Publish].required_proof_count = Some(1);
        block.test_sign();
        assert!(block.is_signature_valid(irys_types::ConsensusConfig::testing().chain_id));

        let sealed_block = SealedBlock::new_unchecked(
            Arc::new(block),
            BlockTransactions {
                data_txs: HashMap::from([(DataLedger::Publish, txs)]),
                ..Default::default()
            },
        );
        let error = recover_validated_ingress_signers(
            &sealed_block,
            Arc::new(snapshot),
            config,
            Arc::new(test_pool()),
        )
        .await
        .expect_err("the bad ingress proof signature must be rejected");

        assert!(matches!(
            error,
            PreValidationError::InvalidIngressProof { tx_id, .. } if tx_id == bad_tx_id
        ));
        assert!(!error.is_node_fault());
    }

    #[test]
    fn empty_publish_proof_group_is_rejected() {
        let tx_id = H256::repeat_byte(1);
        let data_root = DataRoot(H256::repeat_byte(2));
        let tx = publish_tx_header(tx_id, data_root, 32);
        let ledger = DataTransactionLedger {
            ledger_id: DataLedger::Publish.into(),
            tx_root: H256::zero(),
            tx_ids: H256List(vec![tx_id]),
            total_chunks: 0,
            expires: None,
            proofs: Some(irys_types::IngressProofsList::from_full_proofs(&[
                Vec::new(),
            ])),
            required_proof_count: Some(1),
        };

        let error = decode_test_groups(&ledger, std::slice::from_ref(&tx), 80).unwrap_err();
        assert!(matches!(
            error,
            PreValidationError::IngressProofCoverageRule {
                rule: CoverageRuleError::MissingGroup { tx_id: missing },
                ..
            } if missing == tx_id
        ));
    }

    #[test]
    fn extra_publish_proof_group_is_rejected() {
        let consensus = ConsensusConfig::testing();
        let signer = IrysSigner::random_signer(&consensus);
        let tx_id = H256::repeat_byte(51);
        let trailing_tx_id = H256::repeat_byte(52);
        let root = DataRoot(H256::repeat_byte(53));
        let tx = publish_tx_header(tx_id, root, 32);
        let ledger = DataTransactionLedger {
            ledger_id: DataLedger::Publish.into(),
            tx_root: H256::zero(),
            tx_ids: H256List(vec![tx_id]),
            total_chunks: 0,
            expires: None,
            proofs: Some(irys_types::IngressProofsList::from_full_proofs(&[
                vec![signed_range_proof(&signer, tx_id, root, 32, 0, 1)],
                vec![signed_range_proof(&signer, trailing_tx_id, root, 32, 0, 1)],
            ])),
            required_proof_count: Some(1),
        };
        assert!(matches!(
            decode_test_groups(&ledger, std::slice::from_ref(&tx), 80),
            Err(PreValidationError::IngressProofCoverageRule {
                rule: CoverageRuleError::ProofsAfterLastGroup { count: 1 },
                ..
            })
        ));
    }

    #[test]
    fn publish_group_rejects_a_proof_signed_for_another_transaction_as_unstaked() {
        let consensus = ConsensusConfig::testing();
        let signer = IrysSigner::random_signer(&consensus);
        let first_id = H256::repeat_byte(54);
        let second_id = H256::repeat_byte(55);
        let shared_root = DataRoot(H256::repeat_byte(56));
        let txs = vec![publish_tx_header(second_id, shared_root, 32)];
        let snapshot = snapshot_with_active_signers(&[&signer]);
        let ledger = DataTransactionLedger {
            ledger_id: DataLedger::Publish.into(),
            tx_root: H256::zero(),
            tx_ids: H256List(vec![second_id]),
            total_chunks: 0,
            expires: None,
            proofs: Some(irys_types::IngressProofsList::from_full_proofs(&[vec![
                signed_range_proof(&signer, first_id, shared_root, 32, 0, 1),
            ]])),
            required_proof_count: Some(1),
        };
        assert!(matches!(
            decode_and_validate_test_signers(&ledger, &txs, &snapshot, 80, 8),
            Err(PreValidationError::UnstakedIngressProofSigner {
                tx_id: reported,
                ..
            }) if reported == second_id
        ));
    }

    #[test]
    fn validator_rejects_overlapping_proofs_of_one_signer() {
        let consensus = ConsensusConfig::testing();
        let signer = IrysSigner::random_signer(&consensus);
        let snapshot = snapshot_with_active_signers(&[&signer]);
        let tx_id = H256::repeat_byte(3);
        let data_root = DataRoot(H256::repeat_byte(4));
        let tx = publish_tx_header(tx_id, data_root, 96);
        let ledger = DataTransactionLedger {
            ledger_id: DataLedger::Publish.into(),
            tx_root: H256::zero(),
            tx_ids: H256List(vec![tx_id]),
            total_chunks: 0,
            expires: None,
            proofs: Some(irys_types::IngressProofsList::from_full_proofs(&[vec![
                signed_range_proof(&signer, tx_id, data_root, 96, 0, 2),
                signed_range_proof(&signer, tx_id, data_root, 96, 1, 3),
            ]])),
            required_proof_count: Some(1),
        };

        assert!(matches!(
            decode_and_validate_test_signers(&ledger, std::slice::from_ref(&tx), &snapshot, 80, 8,),
            Err(PreValidationError::IngressProofCoverageRule {
                rule: CoverageRuleError::OverlappingProofsForSigner { .. },
                ..
            })
        ));
    }

    #[test]
    fn signer_validation_rejects_too_many_proofs_from_one_signer() {
        let consensus = ConsensusConfig::testing();
        let max_proofs_per_tx = consensus.hardforks.frontier.max_ingress_proofs_per_tx;
        let max_proofs_per_signer = consensus
            .hardforks
            .frontier
            .max_ingress_proofs_per_signer_per_tx;
        let signer = IrysSigner::random_signer(&consensus);
        let snapshot = snapshot_with_active_signers(&[&signer]);
        let tx_id = H256::repeat_byte(5);
        let data_root = DataRoot(H256::repeat_byte(6));
        let proof_count = usize::from(max_proofs_per_signer) + 1;
        let data_size = consensus.chunk_size * u64::try_from(proof_count).unwrap();
        let tx = publish_tx_header(tx_id, data_root, data_size);
        let proofs = (0..u32::try_from(proof_count).unwrap())
            .map(|chunk_start| {
                signed_range_proof(
                    &signer,
                    tx_id,
                    data_root,
                    data_size,
                    chunk_start,
                    chunk_start + 1,
                )
            })
            .collect();
        let publish_ledger = DataTransactionLedger {
            ledger_id: DataLedger::Publish.into(),
            tx_root: H256::zero(),
            tx_ids: H256List(vec![tx_id]),
            total_chunks: 0,
            expires: None,
            proofs: Some(irys_types::IngressProofsList::from_full_proofs(&[proofs])),
            required_proof_count: Some(1),
        };

        let result = decode_and_validate_test_signers(
            &publish_ledger,
            std::slice::from_ref(&tx),
            &snapshot,
            max_proofs_per_tx,
            max_proofs_per_signer,
        );

        assert!(matches!(
            result,
            Err(PreValidationError::IngressProofCoverageRule {
                tx_id: rejected_tx_id,
                rule: CoverageRuleError::TooManyProofsForSigner {
                    group_index: 0,
                    signer: rejected_signer,
                    count,
                    limit,
                },
            }) if rejected_tx_id == tx_id
                && rejected_signer == signer.address()
                && count == proof_count
                && limit == usize::from(max_proofs_per_signer)
        ));
    }

    #[test]
    fn validator_accepts_disjoint_proofs_from_one_signer() {
        let consensus = ConsensusConfig::testing();
        let signer = IrysSigner::random_signer(&consensus);
        let second = IrysSigner::random_signer(&consensus);
        let third = IrysSigner::random_signer(&consensus);
        let snapshot = snapshot_with_active_signers(&[&signer, &second, &third]);
        let tx_id = H256::repeat_byte(5);
        let data_root = DataRoot(H256::repeat_byte(6));
        let tx = publish_tx_header(tx_id, data_root, 64);
        let (proofs, _) = canonically_sorted_proofs(vec![
            (
                signed_range_proof(&signer, tx_id, data_root, 64, 0, 1),
                signer.address(),
            ),
            (
                signed_range_proof(&second, tx_id, data_root, 64, 1, 2),
                second.address(),
            ),
            (
                signed_range_proof(&third, tx_id, data_root, 64, 0, 1),
                third.address(),
            ),
            (
                signed_range_proof(&signer, tx_id, data_root, 64, 1, 2),
                signer.address(),
            ),
        ]);
        let ledger = DataTransactionLedger {
            ledger_id: DataLedger::Publish.into(),
            tx_root: H256::zero(),
            tx_ids: H256List(vec![tx_id]),
            total_chunks: 0,
            expires: None,
            proofs: Some(irys_types::IngressProofsList::from_full_proofs(&[proofs])),
            required_proof_count: Some(2),
        };

        assert!(
            decode_and_validate_test_signers(&ledger, std::slice::from_ref(&tx), &snapshot, 80, 8,)
                .is_ok()
        );
    }

    #[test]
    fn validator_rejects_a_non_assignee_on_the_candidates_branch() {
        let consensus = ConsensusConfig::testing();
        let signer = IrysSigner::random_signer(&consensus);
        let candidate_assignee = IrysSigner::random_signer(&consensus);
        let mut candidate_parent_snapshot =
            snapshot_with_active_signers(&[&signer, &candidate_assignee]);
        let candidate_assignment = PartitionAssignment {
            partition_hash: H256::random(),
            miner_address: candidate_assignee.address(),
            ledger_id: Some(DataLedger::Submit.into()),
            slot_index: Some(0),
            packing: irys_types::partition_packing::PartitionPacking::legacy(&consensus),
        };
        candidate_parent_snapshot
            .partition_assignments
            .data_partitions
            .insert(candidate_assignment.partition_hash, candidate_assignment);
        let mut canonical_snapshot = candidate_parent_snapshot.clone();
        canonical_snapshot
            .partition_assignments
            .data_partitions
            .clear();
        let canonical_assignment = PartitionAssignment {
            partition_hash: H256::random(),
            miner_address: signer.address(),
            ledger_id: Some(DataLedger::Submit.into()),
            slot_index: Some(0),
            packing: irys_types::partition_packing::PartitionPacking::legacy(&consensus),
        };
        canonical_snapshot
            .partition_assignments
            .data_partitions
            .insert(canonical_assignment.partition_hash, canonical_assignment);
        let tx_id = H256::repeat_byte(7);
        let data_root = DataRoot(H256::repeat_byte(8));
        let tx = publish_tx_header(tx_id, data_root, 32);
        let ledger = DataTransactionLedger {
            ledger_id: DataLedger::Publish.into(),
            tx_root: H256::zero(),
            tx_ids: H256List(vec![tx_id]),
            total_chunks: 0,
            expires: None,
            proofs: Some(irys_types::IngressProofsList::from_full_proofs(&[vec![
                signed_range_proof(&signer, tx_id, data_root, 32, 0, 1),
            ]])),
            required_proof_count: Some(1),
        };
        let (groups, signers) = decode_and_validate_test_signers(
            &ledger,
            std::slice::from_ref(&tx),
            &candidate_parent_snapshot,
            80,
            8,
        )
        .unwrap();
        let slot_ranges = coverage_touched_slot_ranges(0, 1, 4);
        let canonical_assignees = vec![submit_slot_assignees(&canonical_snapshot, 0)];
        let candidate_assignees = vec![submit_slot_assignees(&candidate_parent_snapshot, 0)];
        let canonical_requirement = required_coverage(1, 1, &canonical_assignees);
        let candidate_requirement = required_coverage(1, 1, &candidate_assignees);

        assert!(
            credit_tx(
                tx.id,
                tx.data_size,
                32,
                &groups[0],
                &signers[0],
                &slot_ranges,
                &canonical_assignees,
                &canonical_requirement,
            )
            .is_ok(),
            "the proof signer is assigned on the canonical snapshot"
        );

        assert!(
            matches!(
                credit_tx(
                    tx.id,
                    tx.data_size,
                    32,
                    &groups[0],
                    &signers[0],
                    &slot_ranges,
                    &candidate_assignees,
                    &candidate_requirement,
                ),
                Err(CoverageRuleError::AssigneeRuleNotMet { .. })
            ),
            "the candidate parent's snapshot controls validation"
        );
    }

    #[tokio::test]
    async fn full_validation_fetches_only_the_proof_range() {
        let consensus = ConsensusConfig::testing();
        let signer = IrysSigner::random_signer(&consensus);
        let proof = signed_range_proof(
            &signer,
            H256::repeat_byte(9),
            DataRoot(H256::repeat_byte(9)),
            consensus.chunk_size * 5,
            2,
            4,
        );
        let fetched_offsets = std::cell::RefCell::new(Vec::new());
        let chunks = ingress_proof_chunks_for_range(&proof, H256::repeat_byte(10), |offset| {
            fetched_offsets.borrow_mut().push(offset);
            std::future::ready(Ok::<_, PreValidationError>(vec![offset as u8]))
        })
        .await
        .unwrap();

        assert_eq!(*fetched_offsets.borrow(), vec![2, 3]);
        assert_eq!(chunks, vec![vec![2], vec![3]]);
    }

    #[test]
    fn proof_with_a_different_chain_id_fails_verification() -> eyre::Result<()> {
        let mut consensus = ConsensusConfig::testing();
        consensus.chunk_size = 32;
        let signer = IrysSigner::random_signer(&consensus);
        let chunks = vec![vec![11_u8; 32], vec![12_u8; 32]];
        let tx = signer.create_transaction(chunks.concat(), H256::zero())?;
        let proof = irys_types::ingress::generate_ingress_proof(
            &signer,
            tx.header.id,
            tx.header.data_root,
            tx.header.data_size,
            0,
            2,
            chunks.iter().map(Ok),
            consensus.chain_id + 1,
            H256::zero(),
        )?;

        assert!(
            irys_types::ingress::verify_ingress_proof_range(
                &proof,
                &chunks,
                consensus.chain_id,
                &consensus.data_tree_geometry()?,
                signer.address(),
            )
            .is_err()
        );
        Ok(())
    }

    /// The ledger count is a copy count, so variable-length proof chains are
    /// accepted here and decoded separately. The peer cannot understate the
    /// required copy count to leave proofs outside prevalidation.
    #[test]
    fn ingress_proof_count_guard_rejects_short_proof_list() {
        let tx_id = H256::from([1_u8; 32]);
        // The attack understates the required copy count.
        let short = publish_ledger_with_proofs(vec![tx_id], 1, Some(1));
        assert!(matches!(
            publish_ingress_proof_count_is_valid_for_test(&short, 1, 3, true),
            Err(PreValidationError::IngressProofCountMismatch { .. })
        ));

        // Empty publish txs but proofs present is also a mismatch (0 * N == 0).
        let orphan_proofs = publish_ledger_with_proofs(vec![], 1, Some(3));
        assert!(matches!(
            publish_ingress_proof_count_is_valid_for_test(&orphan_proofs, 0, 3, true),
            Err(PreValidationError::PublishLedgerProofCountMismatch { .. })
        ));

        // Aggregate length matches (1 tx * N=3 = 3 proofs) but the peer
        // understated `required_proof_count`, which would make the per-tx
        // signature check verify only a subset. Must be rejected.
        let understated = publish_ledger_with_proofs(vec![tx_id], 3, Some(1));
        assert!(matches!(
            publish_ingress_proof_count_is_valid_for_test(&understated, 1, 3, true),
            Err(PreValidationError::IngressProofCountMismatch {
                expected: 3,
                actual: 1
            })
        ));

        // A variable number of range proofs is valid at this stage.
        let ok = publish_ledger_with_proofs(vec![tx_id], 3, Some(3));
        assert!(publish_ingress_proof_count_is_valid_for_test(&ok, 1, 3, true).is_ok());
        let split_copy = publish_ledger_with_proofs(vec![tx_id], 5, Some(3));
        assert!(publish_ingress_proof_count_is_valid_for_test(&split_copy, 1, 3, true).is_ok());

        let noncanonical_empty = publish_ledger_with_proofs(vec![], 0, Some(3));
        assert_eq!(
            publish_ingress_proof_count_is_valid_for_test(&noncanonical_empty, 0, 3, true),
            Err(PreValidationError::PublishLedgerProofCountMismatch {
                proof_count: 0,
                tx_count: 0,
            })
        );

        let mut empty_groups = publish_ledger_with_proofs(vec![tx_id], 3, Some(3));
        empty_groups
            .proofs
            .as_mut()
            .unwrap()
            .0
            .extend(vec![Vec::new(); 1_000]);
        assert_eq!(
            publish_ingress_proof_count_is_valid_for_test(&empty_groups, 1, 3, true),
            Err(PreValidationError::PublishLedgerProofGroupCountMismatch {
                group_count: 1_001,
                tx_count: 1,
            })
        );

        let missing_proofs = ledger_with_tx(DataLedger::Publish, tx_id);
        assert_eq!(
            publish_ingress_proof_count_is_valid_for_test(&missing_proofs, 1, 3, true),
            Err(PreValidationError::IngressProofsMissing)
        );
    }

    #[test]
    fn empty_publish_ledger_is_not_pinned_before_fission() {
        let mut ledger = ledger_with_tx(DataLedger::Publish, H256::zero());
        ledger.tx_ids = H256List::new();
        ledger.required_proof_count = Some(2);
        assert!(publish_ingress_proof_count_is_valid_for_test(&ledger, 0, 3, false).is_ok());

        ledger.required_proof_count = None;
        assert!(publish_ingress_proof_count_is_valid_for_test(&ledger, 0, 3, false).is_ok());
    }

    #[test]
    fn empty_publish_ledger_is_pinned_from_fission() {
        let mut ledger = ledger_with_tx(DataLedger::Publish, H256::zero());
        ledger.tx_ids = H256List::new();
        ledger.required_proof_count = Some(3);
        assert!(publish_ingress_proof_count_is_valid_for_test(&ledger, 0, 3, true).is_ok());

        ledger.required_proof_count = Some(2);
        assert_eq!(
            publish_ingress_proof_count_is_valid_for_test(&ledger, 0, 3, true),
            Err(PreValidationError::IngressProofCountMismatch {
                expected: 3,
                actual: 2,
            })
        );

        ledger.required_proof_count = None;
        assert_eq!(
            publish_ingress_proof_count_is_valid_for_test(&ledger, 0, 3, true),
            Err(PreValidationError::IngressProofCountMismatch {
                expected: 3,
                actual: 0,
            })
        );

        // With N = 0, `Some(0)` is the one valid form; `None` must not pass.
        ledger.required_proof_count = Some(0);
        assert!(publish_ingress_proof_count_is_valid_for_test(&ledger, 0, 0, true).is_ok());
        ledger.required_proof_count = None;
        assert_eq!(
            publish_ingress_proof_count_is_valid_for_test(&ledger, 0, 0, true),
            Err(PreValidationError::IngressProofCountMismatch {
                expected: 0,
                actual: 0,
            })
        );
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
                tx.put::<IrysBlockHeaders>(
                    h.block_hash,
                    irys_database::tables::CompactIrysBlockHeader::for_key(
                        h.clone(),
                        h.block_hash,
                    )?,
                )?;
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
        let (tx_root, tx_paths) = DataTransactionLedger::merklize_tx_root(
            DataLedger::Submit.get_id(),
            &headers,
            context.consensus_config.chunk_size,
        )
        .unwrap();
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
        // A chunk shorter than the configured chunk size is rejected.
        let mut packed = data[..32].to_vec();
        xor_vec_u8_arrays_in_place(&mut packed, &entropy);
        let poa = IndexedChunkPoa {
            tx_index: 0,
            chunk_index: 0,
            block_offset: 0,
            poa: PoaData {
                tx_path: Some(Base64(tx_paths[0].proof.clone())),
                data_path: Some(tx.chunk_proof(TxChunkOffset::from(0_u32)).unwrap()),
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

    /// Index one Submit tx whose header names `data_root` and `data_size`,
    /// with one PoA per chunk slot. PoA `i` carries `data_paths[i]`.
    fn index_authored_data_tree(
        context: &mut TestContext,
        data_size: u64,
        data_root: [u8; 32],
        chunks: &[&[u8]],
        data_paths: &[Vec<u8>],
    ) -> IndexedSubmit {
        let mut header = DataTransactionHeader::new(&context.consensus_config);
        header.id = H256([0xA1; 32]);
        header.ledger_id = DataLedger::Submit as u32;
        header.data_size = data_size;
        header.data_root = DataRoot(H256(data_root));
        let (tx_root, tx_paths) = DataTransactionLedger::merklize_tx_root(
            DataLedger::Submit.get_id(),
            std::slice::from_ref(&header),
            context.consensus_config.chunk_size,
        )
        .unwrap();
        let poas = chunks
            .iter()
            .zip(data_paths)
            .enumerate()
            .map(|(offset, (chunk, data_path))| {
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

    /// The chunk seam rejects a data path that does not open exactly this chunk.
    fn assert_data_leaf_rejected(result: Result<(), PreValidationError>, what: &str) {
        assert!(
            matches!(result, Err(PreValidationError::MerkleProofInvalid(_))),
            "{what}: expected MerkleProofInvalid, got {result:?}"
        );
    }

    /// The header names the root of a three-chunk tree with the size of its
    /// first two chunks. Under v2 the root binds the tree shape, so the
    /// honest proofs of the larger tree do not open the prefix size.
    #[tokio::test]
    async fn poa_rejects_a_root_built_for_another_size() {
        let (_tmp, _cache_tmp, mut context) = init().await;
        let chunk_len = context.consensus_config.chunk_size as usize;
        let geometry = context.consensus_config.data_tree_geometry().unwrap();
        let data: Vec<u8> = (0..chunk_len * 3).map(|byte| byte as u8).collect();
        let tree = irys_data_tree::DataTree::from_bytes(geometry, &data).unwrap();
        let proofs: Vec<Vec<u8>> = (0..2)
            .map(|chunk_index| tree.chunk_proof(chunk_index).unwrap().into_bytes())
            .collect();
        let built = index_authored_data_tree(
            &mut context,
            (chunk_len * 2) as u64,
            *tree.data_root().as_bytes(),
            &[&data[..chunk_len], &data[chunk_len..chunk_len * 2]],
            &proofs,
        );
        for poa in &built.poas {
            assert_data_leaf_rejected(
                validate_indexed_poa(&context, &built, poa),
                &format!("prefix-size chunk at offset {}", poa.block_offset),
            );
        }
    }

    /// A 40-byte tx under the testing geometry: the last chunk holds 8 data
    /// bytes and 24 zero bytes. The chunk proof checks only the 8 data bytes,
    /// and the padding must unpack to zero.
    #[tokio::test]
    async fn data_poa_on_a_short_last_chunk() {
        let (_tmp, _cache_tmp, context, built, tail) = tail_chunk_poa().await;
        assert!(validate_indexed_poa(&context, &built, &tail).is_ok());

        let mut padding_changed = tail.clone();
        padding_changed.poa.chunk.as_mut().expect("packed chunk").0[31] ^= 1;
        match validate_indexed_poa(&context, &built, &padding_changed) {
            Err(PreValidationError::PoAChunkPaddingNotZero { span }) => assert_eq!(span, 8),
            other => panic!("expected PoAChunkPaddingNotZero, got {other:?}"),
        }

        let mut data_changed = tail;
        data_changed.poa.chunk.as_mut().expect("packed chunk").0[7] ^= 1;
        assert_data_leaf_rejected(
            validate_indexed_poa(&context, &built, &data_changed),
            "changed data byte",
        );
    }

    /// The padding is known only after the entropy work. With wrong padding and
    /// a wrong path together, the path error shows that the path check ran first.
    #[tokio::test]
    async fn data_poa_checks_the_path_before_the_entropy_work() {
        let (_tmp, _cache_tmp, context, built, tail) = tail_chunk_poa().await;

        let mut both_changed = tail;
        both_changed.poa.chunk.as_mut().expect("packed chunk").0[31] ^= 1;
        both_changed.poa.data_path.as_mut().expect("data path").0[4] ^= 1;
        assert_data_leaf_rejected(
            validate_indexed_poa(&context, &built, &both_changed),
            "changed chunk root and padding",
        );
    }

    /// Flip one bit in each part of an honest data path in turn: the chunk
    /// index, the chunk root and each sibling. Every tampered path is rejected,
    /// and so is the honest path of another chunk.
    #[tokio::test]
    async fn tampered_v2_data_path_is_rejected() {
        let (_tmp, _cache_tmp, mut context) = init().await;
        let chunk_size = context.consensus_config.chunk_size as usize;
        // Five chunks: chunk 0 has three siblings.
        let data: Vec<u8> = (0..chunk_size * 5).map(|byte| byte as u8).collect();
        let built = index_submit_poas(&mut context, &[data]);
        let honest = &built.poas[0];
        assert!(validate_indexed_poa(&context, &built, honest).is_ok());
        let data_path = honest.poa.data_path.clone().expect("data path").0;
        let siblings_start = irys_data_tree::CHUNK_ROOT_ITEM_SIZE;
        assert_eq!(
            data_path.len(),
            siblings_start + 3 * irys_data_tree::HASH_SIZE
        );

        for byte_index in [
            3,
            4,
            siblings_start,
            siblings_start + 32,
            siblings_start + 64,
        ] {
            let mut tampered = honest.clone();
            tampered.poa.data_path.as_mut().expect("data path").0[byte_index] ^= 1;
            assert_data_leaf_rejected(
                validate_indexed_poa(&context, &built, &tampered),
                &format!("bit flip in byte {byte_index}"),
            );
        }

        let mut other_chunk = honest.clone();
        other_chunk
            .poa
            .data_path
            .clone_from(&built.poas[1].poa.data_path);
        assert_data_leaf_rejected(
            validate_indexed_poa(&context, &built, &other_chunk),
            "path of another chunk",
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

    /// The block index and transaction root both place every transaction on
    /// whole-chunk boundaries. Here tx0 is 40 bytes (chunks 0-1) and tx1 is
    /// 40 bytes (chunks 2-3). Every chunk validates.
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
    /// tx entry starts at chunk 2. Every chunk validates. A proof whose
    /// tx_path and data_path belong to a different tx than the chunk layout is
    /// rejected.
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

    #[test]
    fn poa_tx_path_check_rejects_all_binding_negatives() {
        let config = ConsensusConfig::testing();
        let signer = IrysSigner::random_signer(&config);
        let txs = [
            sign_data_tx(&signer, vec![1_u8; 32]),
            sign_data_tx(&signer, vec![2_u8; 32]),
            sign_data_tx(&signer, vec![3_u8; 32]),
        ];
        let headers: Vec<_> = txs.iter().map(|tx| tx.header.clone()).collect();
        let ledger_id = DataLedger::Submit.get_id();
        let chunk_size = config.chunk_size;
        let (root, paths) =
            DataTransactionLedger::merklize_tx_root(ledger_id, &headers, chunk_size).unwrap();
        let proof = &paths[1].proof;
        let block_chunk_start = 1;

        validate_poa_tx_path(
            root,
            proof,
            1,
            3,
            block_chunk_start,
            3,
            ledger_id,
            &headers[1],
            chunk_size,
        )
        .expect("the honest PoA tx path must pass");
        // Middle leaf opens [1, 2). A trusted total below that end is a local
        // bounds fault, so the peer must not get the blame.
        let past_local_total = validate_poa_tx_path(
            root,
            proof,
            1,
            3,
            block_chunk_start,
            1,
            ledger_id,
            &headers[1],
            chunk_size,
        )
        .expect_err("the opened end is past the local block total");
        assert!(past_local_total.is_node_fault(), "{past_local_total}");
        // Last leaf opens [2, 3). A longer local total exercises the last-leaf
        // equality guard (distinct from `opened.end > trusted_block_total`).
        let last_proof = &paths[2].proof;
        let long_last_leaf = validate_poa_tx_path(
            root,
            last_proof,
            2,
            3,
            2,
            4,
            ledger_id,
            &headers[2],
            chunk_size,
        )
        .expect_err("the last leaf does not end at the local block total");
        assert!(long_last_leaf.is_node_fault(), "{long_last_leaf}");

        // Valid middle proof checked against the wrong trusted start reports
        // `StartMismatch` directly and maps to `PoAChunkOffsetOutOfTxBounds` in PoA.
        let wrong_start_entry =
            DataTransactionLedger::tx_root_entry(ledger_id, &headers[1], chunk_size);
        assert_eq!(
            irys_types::verify_tx_root_proof_at_offset(
                &irys_types::data_tree::NotedRoot::from_header(root.0),
                1,
                3,
                &irys_types::data_tree::NotedProof::from_block(proof.clone()),
                &wrong_start_entry,
                block_chunk_start + 1,
            ),
            Err(irys_types::data_tree::NotedVerifyError::StartMismatch {
                expected: block_chunk_start + 1,
                actual: block_chunk_start,
            })
        );
        let wrong_start_poa = validate_poa_tx_path(
            root,
            proof,
            1,
            3,
            block_chunk_start + 1,
            3,
            ledger_id,
            &headers[1],
            chunk_size,
        )
        .expect_err("wrong trusted start must be rejected");
        assert!(
            matches!(
                wrong_start_poa,
                PreValidationError::PoAChunkOffsetOutOfTxBounds
            ),
            "{wrong_start_poa}"
        );
        assert!(matches!(
            validate_poa_tx_path(
                root,
                proof,
                1,
                3,
                block_chunk_start,
                3,
                DataLedger::Publish.get_id(),
                &headers[1],
                chunk_size,
            ),
            Err(PreValidationError::MerkleProofInvalid(_))
        ));
        assert!(matches!(
            validate_poa_tx_path(
                root,
                proof,
                1,
                3,
                block_chunk_start,
                3,
                ledger_id,
                &headers[2],
                chunk_size,
            ),
            Err(PreValidationError::MerkleProofInvalid(_))
        ));

        let mut wrong_size = headers[1].clone();
        wrong_size.data_size -= 1;
        assert!(matches!(
            validate_poa_tx_path(
                root,
                proof,
                1,
                3,
                block_chunk_start,
                3,
                ledger_id,
                &wrong_size,
                chunk_size,
            ),
            Err(PreValidationError::MerkleProofInvalid(_))
        ));
        assert!(matches!(
            validate_poa_tx_path(
                root,
                proof,
                0,
                3,
                block_chunk_start,
                3,
                ledger_id,
                &headers[1],
                chunk_size,
            ),
            Err(PreValidationError::MerkleProofInvalid(_))
        ));
        assert!(matches!(
            validate_poa_tx_path(
                root,
                proof,
                1,
                2,
                block_chunk_start,
                3,
                ledger_id,
                &headers[1],
                chunk_size,
            ),
            Err(PreValidationError::MerkleProofInvalid(_))
        ));
    }

    /// The DB walk stops at the owning tx. A later missing header does not fail
    /// the lookup of an earlier tx. The missing header still fails when that
    /// later tx is the one the offset selects.
    #[tokio::test]
    async fn owning_tx_lookup_stops_before_a_later_missing_header() {
        let (_tmp, _cache_tmp, context) = init().await;
        let built = build_submit_chunk_poas(&context, &[vec![1_u8; 32], vec![2_u8; 32]]);
        assert_eq!(built.headers.len(), 2);
        assert_eq!(built.total_chunks, 2);

        let block_hash = H256::from([0xA5; 32]);
        let irys_block = IrysBlockHeader::V1(IrysBlockHeaderV1 {
            height: 1,
            block_hash,
            reward_address: context.miner_address,
            miner_address: context.miner_address,
            signature: Signature::test_signature().into(),
            timestamp: UnixTimestampMs::from_millis(1000),
            data_ledgers: vec![DataTransactionLedger {
                ledger_id: DataLedger::Submit.into(),
                tx_root: built.tx_root,
                tx_ids: H256List(built.headers.iter().map(|header| header.id).collect()),
                total_chunks: built.total_chunks,
                expires: Some(1622543200),
                proofs: None,
                required_proof_count: None,
            }],
            ..IrysBlockHeaderV1::default()
        });
        context
            .block_index
            .db()
            .update_eyre(|tx| {
                irys_database::insert_block_header(tx, &irys_block)?;
                irys_database::insert_tx_header(tx, &built.headers[0])?;
                Ok(())
            })
            .expect("persist the block and the first tx header");

        let block_tree_guard = dummy_block_tree_guard(&context.consensus_config);
        let found = select_poa_tx_by_chunk_layout(
            &block_tree_guard,
            context.block_index.db(),
            block_hash,
            DataLedger::Submit,
            0,
            context.consensus_config.chunk_size,
        )
        .expect("the first tx header is present");
        assert_eq!(found.tx.id, built.headers[0].id);
        assert_eq!(found.leaf_index, 0);
        assert_eq!(found.leaf_count, 2);

        let missing = select_poa_tx_by_chunk_layout(
            &block_tree_guard,
            context.block_index.db(),
            block_hash,
            DataLedger::Submit,
            1,
            context.consensus_config.chunk_size,
        );
        match missing {
            Err(PreValidationError::BlockBoundsLookupError(_)) => {}
            Err(other) => panic!("the selected later header is absent, got {other:?}"),
            Ok(_) => panic!("the selected later header is absent, got a tx"),
        }
    }

    /// A tx path that is empty, cut inside a field, or deeper than a `u32` tx
    /// count permits is invalid for every target. It is rejected before the
    /// owning tx headers are read, so a missing owning header cannot turn it
    /// into a node fault.
    #[tokio::test]
    async fn poa_rejects_a_malformed_tx_path_before_the_header_fetch() {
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

        for length in [0, 17, 39, 34 * 40] {
            let mut malformed = built.poas[0].clone();
            malformed.poa.tx_path = Some(Base64(vec![0_u8; length]));
            match validate_indexed_poa(&context, &built, &malformed) {
                Err(err @ PreValidationError::MerkleProofInvalid(_)) => {
                    assert!(
                        err.to_string()
                            .contains("40 bytes times 1 to 33 noted steps"),
                        "{length}: {err}"
                    );
                    assert!(!err.is_node_fault(), "{length}");
                }
                other => panic!("{length}: expected MerkleProofInvalid, got {other:?}"),
            }
        }
    }

    /// A data path that is not a chunk path for any upload is rejected before
    /// the owning tx headers are read: too short, a multiple of 32 bytes as in
    /// the old layout, or longer than the proof of chunk 0 of the
    /// largest upload. A missing owning header cannot turn it into a node fault.
    #[tokio::test]
    async fn poa_rejects_a_malformed_data_path_before_the_header_fetch() {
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
        let max_depth = irys_data_tree::depth(0, irys_data_tree::MAX_CHUNK_COUNT).unwrap() as usize;
        let hash_size = irys_data_tree::HASH_SIZE;
        let min_length = irys_data_tree::CHUNK_ROOT_ITEM_SIZE;

        for length in [
            0,
            4,
            min_length - 1,
            min_length + 1,
            2 * hash_size,
            min_length + (max_depth + 1) * hash_size,
        ] {
            let mut malformed = built.poas[0].clone();
            malformed.poa.data_path = Some(Base64(vec![0_u8; length]));
            match validate_indexed_poa(&context, &built, &malformed) {
                Err(err @ PreValidationError::MerkleProofInvalid(_)) => {
                    assert!(err.to_string().contains("data path"), "{length}: {err}");
                    assert!(!err.is_node_fault(), "{length}");
                }
                other => panic!("{length}: expected MerkleProofInvalid, got {other:?}"),
            }
        }
    }

    /// The early bound is exact. A data path with `max_depth` siblings passes
    /// it and fails later, in the chunk seam. One more hash fails the early
    /// check.
    #[tokio::test]
    async fn poa_data_path_length_bound_is_exact() {
        let (_tmp, _cache_tmp, mut context) = init().await;
        let built = index_submit_poas(&mut context, &[vec![3_u8; 32]]);
        let max_depth = irys_data_tree::depth(0, irys_data_tree::MAX_CHUNK_COUNT).unwrap() as usize;
        let hash_size = irys_data_tree::HASH_SIZE;
        let max_length = irys_data_tree::CHUNK_ROOT_ITEM_SIZE + max_depth * hash_size;

        let mut longest = built.poas[0].clone();
        longest.poa.data_path = Some(Base64(vec![0_u8; max_length]));
        match validate_indexed_poa(&context, &built, &longest) {
            Err(err @ PreValidationError::MerkleProofInvalid(_)) => {
                assert!(!err.to_string().contains("data path is"), "{err}");
                assert!(err.to_string().contains("proof length"), "{err}");
            }
            other => panic!("expected a seam MerkleProofInvalid, got {other:?}"),
        }

        let mut too_long = built.poas[0].clone();
        too_long.poa.data_path = Some(Base64(vec![0_u8; max_length + hash_size]));
        match validate_indexed_poa(&context, &built, &too_long) {
            Err(err @ PreValidationError::MerkleProofInvalid(_)) => {
                assert!(err.to_string().contains("data path is"), "{err}");
            }
            other => panic!("expected the early MerkleProofInvalid, got {other:?}"),
        }
    }

    /// A zero-size tx cannot enter a transaction-root tree.
    #[tokio::test]
    async fn poa_tree_rejects_zero_size_tx() {
        let (_tmp, _cache_tmp, context) = init().await;
        let chunk_size = context.consensus_config.chunk_size as usize;
        let signer = IrysSigner::random_signer(&context.consensus_config);
        let left = sign_data_tx(&signer, vec![3_u8; chunk_size]);
        let right = sign_data_tx(&signer, vec![5_u8; chunk_size]);
        let mut zero = DataTransactionHeader::new(&context.consensus_config);
        zero.data_size = 0;
        zero.ledger_id = DataLedger::Submit as u32;
        let zero = zero.sign(&signer).expect("a zero-size header still signs");

        let headers = vec![left.header, zero, right.header];
        DataTransactionLedger::merklize_tx_root(
            DataLedger::Submit.get_id(),
            &headers,
            context.consensus_config.chunk_size,
        )
        .expect_err("a zero-size leaf must fail");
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
        let (tx_root, tx_paths) = DataTransactionLedger::merklize_tx_root(
            DataLedger::Submit.get_id(),
            &headers,
            context.consensus_config.chunk_size,
        )
        .unwrap();

        let mut poas = Vec::new();
        let mut block_offset = 0_u64;
        for (tx_index, tx) in txs.iter().enumerate() {
            let tx_bytes = &data[tx_index];
            for chunk_index in 0..tx.data_chunks().unwrap().len() {
                let start = chunk_index * chunk_size;
                let end = (start + chunk_size).min(tx_bytes.len());
                let mut built = pack_chunk_poa(
                    context,
                    &tx_bytes[start..end],
                    &tx_paths[tx_index].proof,
                    &tx.chunk_proof(TxChunkOffset::from(u32::try_from(chunk_index).unwrap()))
                        .unwrap()
                        .0,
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
            matches!(with_active, Err(PreValidationError::MerkleProofInvalid(_))),
            "active Fission packing must not validate: {with_active:?}"
        );
        assert!(
            matches!(with_global, Err(PreValidationError::MerkleProofInvalid(_))),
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

        let (tx_root, tx_path) = DataTransactionLedger::merklize_tx_root(
            DataLedger::Submit.get_id(),
            &tx_headers,
            context.consensus_config.chunk_size,
        )
        .unwrap();

        let poa = PoaData {
            tx_path: Some(Base64(tx_path[poa_tx_num].proof.clone())),
            data_path: Some(
                txs[poa_tx_num]
                    .chunk_proof(TxChunkOffset::from(u32::try_from(poa_chunk_num).unwrap()))
                    .unwrap(),
            ),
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
                    max_ingress_proofs_per_tx: 80,
                    max_ingress_proofs_per_block: 2_200,
                    max_ingress_proofs_per_signer_per_tx: 8,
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
                    max_ingress_proofs_per_tx: 80,
                    max_ingress_proofs_per_block: 2_200,
                    max_ingress_proofs_per_signer_per_tx: 8,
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
            cache_data_root(
                wtx,
                &tx.header,
                None,
                &irys_types::data_tree::Geometry::TESTING,
            )?;
            cache_chunk(
                wtx,
                &UnpackedChunk {
                    data_root: tx.header.data_root,
                    data_size: tx.header.data_size,
                    data_path: tx.chunk_proof(TxChunkOffset::from(0_u32)).unwrap(),
                    bytes: Base64(data.to_vec()),
                    tx_offset: TxChunkOffset::from(0_u32),
                },
                &irys_types::data_tree::Geometry::TESTING,
            )?;
            Ok(())
        })
        .unwrap();
    }

    fn strip_body(db: &DatabaseProvider, tx: &DataTransaction) {
        use irys_database::db_cache::CachedChunk;
        use irys_database::tables::CachedChunks;

        let chunk_key = irys_types::data_tree::chunk_key(
            tx.header
                .data_commitment(&irys_types::data_tree::Geometry::TESTING),
            TxChunkOffset::from(0),
        );
        db.update_cache_eyre(|wtx| {
            let existing = wtx.get::<CachedChunks>(chunk_key)?.expect("cached chunk");
            wtx.put::<CachedChunks>(
                chunk_key,
                CachedChunk {
                    chunk: None,
                    ..existing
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
            DataRoot(tx.header.data_root.0),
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
        let (_, proofs) = DataTransactionLedger::merklize_tx_root(
            tx.header.ledger_id,
            std::slice::from_ref(&tx.header),
            config.consensus.chunk_size,
        )
        .unwrap();
        sm.index_transaction_data(
            &tx.header,
            &proofs[0].proof,
            LedgerChunkRange(ledger_chunk_offset_ii!(0, 0)),
            0,
            DataLedger::Publish,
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
            data_path: tx.chunk_proof(TxChunkOffset::from(0_u32)).unwrap(),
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
        let (_, proofs) = DataTransactionLedger::merklize_tx_root(
            tx.header.ledger_id,
            std::slice::from_ref(&tx.header),
            config.consensus.chunk_size,
        )
        .unwrap();
        sm.index_transaction_data(
            &tx.header,
            &proofs[0].proof,
            LedgerChunkRange(ledger_chunk_offset_ii!(0, 0)),
            0,
            DataLedger::Publish,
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
            data_path: tx.chunk_proof(TxChunkOffset::from(0_u32)).unwrap(),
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
            DataRoot(tx.header.data_root.0),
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

    /// Which peer bodies [`validate_full_ingress_options`] serves.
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
        let peer_case = if peer {
            IngressPeers::OneUnpacked
        } else {
            IngressPeers::None
        };
        validate_full_ingress_options(local, peer_case, true, false, None).await
    }

    async fn validate_full_ingress_options(
        local: LocalBytes,
        peer_case: IngressPeers,
        full_validation: bool,
        check_consumers: bool,
        root_mutation: Option<ProofRootMutation>,
    ) -> Result<(), PreValidationError> {
        let tmp = TempDirBuilder::new()
            .prefix("ingress-full-validation")
            .with_tracing()
            .build();
        let config = full_validation_config(tmp.path().to_path_buf(), full_validation);
        let mut genesis = IrysBlockHeader::new_mock_header();
        genesis.height = 0;
        genesis.previous_block_hash = H256::zero();
        genesis.test_sign();
        let mut header = IrysBlockHeader::new_mock_header();
        header.height = genesis.height + 1;
        header.previous_block_hash = genesis.block_hash;
        let parent_ema = EmaSnapshot::genesis(&genesis);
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
        let mut proof = irys_types::ingress::generate_ingress_proof(
            &signer,
            tx.header.id,
            tx.header.data_root,
            tx.header.data_size,
            0,
            config
                .data_tree_geometry()
                .chunk_count(tx.header.data_size)
                .unwrap(),
            std::iter::once(Ok(data.as_slice())),
            config.consensus.chain_id,
            tx.header.anchor,
        )
        .unwrap();
        match root_mutation {
            Some(ProofRootMutation::OtherSigner) => {
                let other_signer = IrysSigner::random_signer(&config.consensus);
                let other_proof = irys_types::ingress::generate_ingress_proof(
                    &other_signer,
                    tx.header.id,
                    tx.header.data_root,
                    tx.header.data_size,
                    0,
                    config
                        .data_tree_geometry()
                        .chunk_count(tx.header.data_size)
                        .unwrap(),
                    std::iter::once(Ok(data.as_slice())),
                    config.consensus.chain_id,
                    tx.header.anchor,
                )
                .unwrap();
                proof.ingress_root = other_proof.ingress_root;
            }
            Some(ProofRootMutation::Changed) => {
                proof.ingress_root = irys_types::IngressRoot(H256::repeat_byte(0xa5));
            }
            None => {}
        }
        if root_mutation.is_some() {
            proof.signature = Default::default();
            signer.sign_ingress_proof(&mut proof).unwrap();
        }
        let signed_proof = proof.clone();
        let geometry = config.data_tree_geometry();
        if check_consumers {
            proof.signature = Default::default();
        }

        let publish = DataTransactionLedger {
            ledger_id: DataLedger::Publish.into(),
            tx_root: H256::zero(),
            tx_ids: H256List(vec![tx.header.id]),
            total_chunks: 0,
            expires: None,
            proofs: Some(irys_types::IngressProofsList(vec![vec![
                proof.to_block_proof(),
            ]])),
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
        // Keep both headers available to the ancestry helpers without sealing
        // the candidate into the in-memory tree.
        db.update_eyre(|wtx| {
            irys_database::insert_block_header(wtx, &genesis)?;
            irys_database::insert_block_header(wtx, &header)?;
            Ok(())
        })
        .unwrap();
        cache_body(&db, &tx, &data);
        if !check_consumers && root_mutation.is_none() {
            strip_body(&db, &tx);
        }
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

        let tree = BlockTree::new(&genesis, config.consensus.clone());
        let block_tree_guard = BlockTreeReadGuard::new(Arc::new(RwLock::new(tree)));
        let mut parent_epoch = EpochSnapshot {
            config: config.clone(),
            epoch_block: genesis.clone(),
            ..Default::default()
        };
        parent_epoch.commitment_state.stake_commitments.insert(
            signer.address(),
            irys_domain::StakeEntry {
                id: H256::random(),
                commitment_status: irys_types::CommitmentStatus::Active,
                signer: signer.address(),
                amount: U256::from(1),
                reward_address: signer.address(),
            },
        );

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
                let crate::chunk_ingress_service::ChunkIngressMessage::IngestChunk(
                    chunk,
                    reply,
                    ..,
                ) = msg.inner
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
        let transactions = BlockTransactions {
            data_txs,
            ..Default::default()
        };
        if check_consumers {
            let reward_curve = crate::block_reward::reward_curve_from_config(&config.consensus);
            let reward = full_block_reward(
                &reward_curve,
                config.consensus.difficulty_adjustment.block_time,
                genesis.height,
            )
            .and_then(|reward| {
                split_block_reward(
                    reward,
                    &config.consensus,
                    header.timestamp_secs(),
                    !header.poa.is_data_poa(),
                )
            })
            .unwrap();
            let publish = PublishLedgerWithTxs {
                txs: vec![tx.header.clone()],
                proofs: header.data_ledgers[DataLedger::Publish].proofs.clone(),
                submit_start_offsets: vec![0],
                recovered_signers: vec![vec![signer.address()]],
            };
            let expiry = ledger_expiry::LedgerExpiryBalanceDelta::default();
            let mut generator = ShadowTxGenerator::new(
                &header.height,
                &header.reward_address,
                &header.reward_amount,
                reward.treasury.amount,
                header.timestamp_secs(),
                &header.solution_hash,
                &config.consensus,
                &[],
                transactions.get_ledger_txs(DataLedger::Submit),
                &[],
                &[],
                &publish,
                genesis.treasury,
                &expiry,
                &[],
                &[],
                &parent_epoch,
            )
            .unwrap();
            for metadata in generator.by_ref() {
                metadata.unwrap();
            }
            header.treasury = generator.treasury_balance();
            header.test_sign();
            db.update_eyre(|wtx| irys_database::insert_block_header(wtx, &header))
                .unwrap();

            let sealed = SealedBlock::new_unchecked(Arc::new(header.clone()), transactions.clone());
            let key = (
                header.block_hash,
                ValidatedIngressSigners::ordered_proof_ids(&sealed, &config),
            );
            let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let mut cache = crate::validation_service::IngressSignerCache::new();
            let pool = Arc::new(
                rayon::ThreadPoolBuilder::new()
                    .num_threads(2)
                    .build()
                    .unwrap(),
            );
            for cache_hit in [false, true] {
                let cached = crate::validation_service::cached_ingress_signers(&cache, &key);
                assert_eq!(cached.is_some(), cache_hit);
                let artifact = match cached {
                    Some(artifact) => artifact,
                    None => {
                        let attempts = Arc::clone(&attempts);
                        let signed_proof = signed_proof.clone();
                        let artifact = recover_validated_ingress_signers_with(
                            &sealed,
                            Arc::clone(&parent_epoch),
                            config.clone(),
                            Arc::clone(&pool),
                            move |proof| {
                                assert_eq!(attempts.fetch_add(1, Ordering::SeqCst), 0);
                                assert_eq!(
                                    proof.signing_digest(&geometry),
                                    signed_proof.signing_digest(&geometry)
                                );
                                // Only this boundary has the usable signature.
                                signed_proof
                                    .recover_signer(&geometry)
                                    .map_err(|error| error.to_string())
                            },
                        )
                        .await
                        .expect("cache miss recovery");
                        crate::validation_service::store_ingress_signers(
                            &mut cache,
                            Arc::clone(&artifact),
                        );
                        artifact
                    }
                };
                data_txs_are_valid(
                    &config,
                    &service_senders,
                    &header,
                    &db,
                    &block_tree_guard,
                    &transactions,
                    Arc::clone(&parent_epoch),
                    parent_ema.clone(),
                    &modules,
                    Arc::clone(&artifact),
                )
                .await
                .unwrap_or_else(|error| {
                    panic!("data consumer: full={full_validation}, hit={cache_hit}: {error:?}")
                });
                let shadows = generate_expected_shadow_transactions(
                    &config,
                    &block_tree_guard,
                    &MempoolReadGuard::stub(),
                    &header,
                    &db,
                    Arc::clone(&parent_epoch),
                    Arc::new(CommitmentSnapshot::default()),
                    BlockIndex::new_for_testing(db.clone()),
                    &transactions,
                    &reward_curve,
                    artifact,
                )
                .await
                .unwrap_or_else(|error| {
                    panic!("shadow consumer: full={full_validation}, hit={cache_hit}: {error:?}")
                });
                assert!(shadows.iter().any(|metadata| matches!(
                    &metadata.shadow_tx,
                    ShadowTransaction::V1 {
                        packet: irys_reth::shadow_tx::TransactionPacket::IngressProofReward(_),
                        ..
                    }
                )));
                assert_eq!(attempts.load(Ordering::SeqCst), 1);
            }
            return Ok(());
        }
        let artifact = Arc::new(ValidatedIngressSigners {
            block_hash: header.block_hash,
            proof_ids: vec![signed_proof.id(&geometry)],
            signers: vec![vec![signer.address()]],
        });
        data_txs_are_valid(
            &config,
            &service_senders,
            &header,
            &db,
            &block_tree_guard,
            &transactions,
            parent_epoch,
            parent_ema,
            &modules,
            artifact,
        )
        .await
    }

    fn full_validation_config(base: std::path::PathBuf, full_validation: bool) -> Config {
        let node_config = NodeConfig {
            consensus: irys_types::ConsensusOptions::Custom(ConsensusConfig {
                chunk_size: 32,
                num_chunks_in_partition: 4,
                entropy_packing_iterations: 1,
                enable_full_ingress_proof_validation: full_validation,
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
        let (_, proofs) = DataTransactionLedger::merklize_tx_root(
            tx.header.ledger_id,
            std::slice::from_ref(&tx.header),
            config.consensus.chunk_size,
        )
        .unwrap();
        sm.index_transaction_data(
            &tx.header,
            &proofs[0].proof,
            LedgerChunkRange(ledger_chunk_offset_ii!(0, 0)),
            0,
            DataLedger::Publish,
        )
        .unwrap();
        Arc::new(sm)
    }

    fn put_cached_body(db: &DatabaseProvider, tx: &DataTransaction, data: &[u8]) {
        use irys_database::db_cache::CachedChunk;
        use irys_database::tables::CachedChunks;

        let chunk_key = irys_types::data_tree::chunk_key(
            tx.header
                .data_commitment(&irys_types::data_tree::Geometry::TESTING),
            TxChunkOffset::from(0),
        );
        db.update_cache_eyre(|wtx| {
            let existing = wtx.get::<CachedChunks>(chunk_key)?.expect("cached chunk");
            wtx.put::<CachedChunks>(
                chunk_key,
                CachedChunk {
                    chunk: Some(Base64(data.to_vec())),
                    ..existing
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
                        data_path: tx.chunk_proof(TxChunkOffset::from(0_u32)).unwrap(),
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
            data_path: tx.chunk_proof(TxChunkOffset::from(0_u32)).unwrap(),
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

    #[derive(Clone, Copy)]
    enum ProofRootMutation {
        OtherSigner,
        Changed,
    }

    /// Name the chunk in the offset index without writing its bytes.
    fn remember_data_path(sm: &StorageModule, tx: &DataTransaction) {
        use irys_database::submodule::SubmoduleStore as _;

        let path = tx.chunk_proof(TxChunkOffset::from(0_u32)).unwrap().0;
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

    #[tokio::test]
    async fn signer_recovery_runs_once_on_cache_miss_for_both_validation_consumers() {
        for full_validation in [false, true] {
            validate_full_ingress_options(
                LocalBytes::IndexedNoBody,
                IngressPeers::None,
                full_validation,
                true,
                None,
            )
            .await
            .unwrap_or_else(|error| {
                panic!("full_validation={full_validation} recovered a signer twice: {error:?}")
            });
        }
    }

    #[tokio::test]
    async fn full_validation_rejects_copied_and_changed_ingress_roots() {
        for mutation in [ProofRootMutation::OtherSigner, ProofRootMutation::Changed] {
            let error = validate_full_ingress_options(
                LocalBytes::NoModule,
                IngressPeers::None,
                true,
                false,
                Some(mutation),
            )
            .await
            .expect_err("the ingress root must bind the chunks and recovered signer");
            assert!(matches!(
                error,
                PreValidationError::InvalidIngressProof { reason, .. }
                    if reason == "Ingress proof root mismatch"
            ));
        }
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
        validate_full_ingress_options(
            LocalBytes::NoModule,
            IngressPeers::ParentPackingAfterCanonicalMismatch,
            true,
            false,
            None,
        )
        .await
        .expect("the parent assignment accepts the packed peer chunk");
    }
}

#[cfg(test)]
mod canonical_header_field_tests {
    use super::*;
    use irys_types::{Base64, IngressProofsList, IrysBlockHeaderV1, SystemTransactionLedger};

    fn signing_digest(header: &IrysBlockHeader) -> [u8; 32] {
        header.signing_digest(irys_types::ConsensusConfig::testing().chain_id)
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
    fn submit_ledger_with_proofs_is_rejected() {
        let mut header = IrysBlockHeader::new_mock_header();
        header.data_ledgers[DataLedger::Submit].proofs = Some(IngressProofsList(vec![]));

        assert_eq!(
            block_header_fields_are_canonical(&header),
            Err(PreValidationError::NonPublishLedgerHasIngressProofFields {
                ledger_id: DataLedger::Submit.into(),
            })
        );
    }

    #[test]
    fn submit_ledger_with_required_proof_count_is_rejected() {
        let mut header = IrysBlockHeader::new_mock_header();
        header.data_ledgers[DataLedger::Submit].required_proof_count = Some(1);

        assert_eq!(
            block_header_fields_are_canonical(&header),
            Err(PreValidationError::NonPublishLedgerHasIngressProofFields {
                ledger_id: DataLedger::Submit.into(),
            })
        );
    }

    #[test]
    fn term_ledger_with_proofs_is_rejected() {
        let mut header = IrysBlockHeader::new_mock_header();
        let mut term_ledger = header.data_ledgers[DataLedger::Submit].clone();
        term_ledger.ledger_id = DataLedger::OneYear.into();
        term_ledger.proofs = Some(IngressProofsList(vec![]));
        header.data_ledgers.push(term_ledger);

        assert_eq!(
            block_header_fields_are_canonical(&header),
            Err(PreValidationError::NonPublishLedgerHasIngressProofFields {
                ledger_id: DataLedger::OneYear.into(),
            })
        );
    }

    #[test]
    fn term_ledger_with_required_proof_count_is_rejected() {
        let mut header = IrysBlockHeader::new_mock_header();
        let mut term_ledger = header.data_ledgers[DataLedger::Submit].clone();
        term_ledger.ledger_id = DataLedger::ThirtyDay.into();
        term_ledger.required_proof_count = Some(1);
        header.data_ledgers.push(term_ledger);

        assert_eq!(
            block_header_fields_are_canonical(&header),
            Err(PreValidationError::NonPublishLedgerHasIngressProofFields {
                ledger_id: DataLedger::ThirtyDay.into(),
            })
        );
    }

    #[test]
    fn data_poa_without_ledger_id_is_rejected_and_shares_the_signing_digest() {
        let honest = data_poa_header();
        let mut twin = honest.clone();
        twin.poa.ledger_id = None;

        assert_eq!(signing_digest(&honest), signing_digest(&twin));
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
            signing_digest(&absent_tx_path),
            signing_digest(&empty_tx_path)
        );

        let mut absent_chunk = honest.clone();
        absent_chunk.poa.chunk = None;
        let mut empty_chunk = honest;
        empty_chunk.poa.chunk = Some(Base64(vec![]));
        assert_ne!(signing_digest(&absent_chunk), signing_digest(&empty_chunk));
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
    fn publish_ledger_with_expires_is_rejected_and_shares_the_signing_digest() {
        let mut honest = IrysBlockHeader::new_mock_header();
        honest.data_ledgers[DataLedger::Publish].proofs = Some(IngressProofsList(vec![]));
        assert_eq!(honest.data_ledgers[DataLedger::Publish].expires, None);
        let mut twin = honest.clone();
        twin.data_ledgers[DataLedger::Publish].expires = Some(0);

        assert!(block_header_fields_are_canonical(&honest).is_ok());
        assert_eq!(signing_digest(&honest), signing_digest(&twin));
        assert_eq!(
            block_header_fields_are_canonical(&twin),
            Err(PreValidationError::TermLedgerExpiryMismatch {
                ledger_id: DataLedger::Publish.into(),
                expected: None,
                actual: Some(0),
            })
        );
    }

    #[test]
    fn zero_vdf_difficulty_with_next_difficulty_is_rejected_and_shares_the_signing_digest() {
        let mut honest = IrysBlockHeader::new_mock_header();
        honest.vdf_limiter_info.vdf_difficulty = None;
        honest.vdf_limiter_info.next_vdf_difficulty = Some(7);
        let mut twin = honest.clone();
        twin.vdf_limiter_info.vdf_difficulty = Some(0);

        assert_eq!(signing_digest(&honest), signing_digest(&twin));
        assert!(block_header_fields_are_canonical(&honest).is_ok());
        assert_eq!(
            block_header_fields_are_canonical(&twin),
            Err(PreValidationError::VDFCheckpointsInvalid(
                "vdf_difficulty cannot be zero when next_vdf_difficulty is set".to_owned(),
            ))
        );
    }

    fn v2_header() -> IrysBlockHeader {
        let mut header = IrysBlockHeader::V2(IrysBlockHeaderV1::new_mock_header());
        // The mock body is a capacity PoA that still carries the version 1 chunk.
        header.poa.chunk = None;
        header
    }

    #[test]
    fn v2_capacity_poa_with_a_chunk_is_rejected_and_v1_keeps_it() {
        let mut v2 = v2_header();
        assert!(block_header_fields_are_canonical(&v2).is_ok());
        v2.poa.chunk = Some(Base64(vec![0xA5]));
        assert_eq!(
            block_header_fields_are_canonical(&v2),
            Err(PreValidationError::PoACapacityChunkPresent)
        );
        assert_eq!(
            PreValidationError::PoACapacityChunkPresent.metric_reason(),
            "poa_capacity_chunk_present"
        );

        let v1 = IrysBlockHeader::new_mock_header();
        assert!(v1.poa.chunk.is_some());
        assert!(block_header_fields_are_canonical(&v1).is_ok());
    }

    #[test]
    fn v2_capacity_checks_both_hashes_from_one_entropy_chunk() {
        let mut consensus = ConsensusConfig::testing();
        consensus.chunk_size = 32;
        consensus.entropy_packing_iterations = 1_000;
        consensus.hardforks.echo = None;
        let snapshot = EpochSnapshot::default();
        let miner = IrysAddress::repeat_byte(7);
        let partition_hash = H256::repeat_byte(9);
        let packing = PartitionPacking::legacy(&consensus);
        let mut entropy = Vec::new();
        compute_entropy(
            packing,
            miner,
            0,
            partition_hash,
            consensus.chunk_size as usize,
            &mut entropy,
            consensus.chain_id,
        );
        let chunk_hash = H256::from(irys_types::hash_sha256(&entropy));
        let solution_hash =
            irys_types::compute_solution_hash(&entropy, 0, &H256::zero(), Activation::Inactive);
        let poa = PoaData {
            partition_chunk_offset: 0,
            partition_hash,
            chunk: None,
            ledger_id: None,
            tx_path: None,
            data_path: None,
        };
        let link = V2CapacityLink {
            chunk_hash,
            solution_hash,
            vdf_output: H256::zero(),
            delta: Activation::Inactive,
        };

        let ok = v2_capacity_poa_is_valid(&poa, &snapshot, &consensus, &miner, 1, &link);
        assert!(matches!(ok, Ok(())), "{ok:?}");

        let mut bad_chunk = link;
        bad_chunk.chunk_hash = H256::repeat_byte(1);
        let chunk_error =
            v2_capacity_poa_is_valid(&poa, &snapshot, &consensus, &miner, 1, &bad_chunk);
        assert!(
            matches!(
                chunk_error,
                Err(PreValidationError::PoAChunkHashMismatch { .. })
            ),
            "{chunk_error:?}"
        );

        let mut bad_solution = link;
        bad_solution.solution_hash = H256::repeat_byte(2);
        let solution_error =
            v2_capacity_poa_is_valid(&poa, &snapshot, &consensus, &miner, 1, &bad_solution);
        assert!(
            matches!(
                solution_error,
                Err(PreValidationError::SolutionHashLinkInvalid { .. })
            ),
            "{solution_error:?}"
        );

        let carried = PoaData {
            chunk: Some(Base64(entropy)),
            ..poa.clone()
        };
        let carried_error =
            v2_capacity_poa_is_valid(&carried, &snapshot, &consensus, &miner, 1, &link);
        assert!(
            matches!(
                carried_error,
                Err(PreValidationError::PoACapacityChunkPresent)
            ),
            "{carried_error:?}"
        );

        consensus.hardforks.echo = ConsensusConfig::testing().hardforks.echo;
        let unowned_error = v2_capacity_poa_is_valid(
            &poa,
            &snapshot,
            &consensus,
            &IrysAddress::repeat_byte(0xEE),
            1,
            &link,
        );
        assert!(
            matches!(
                unowned_error,
                Err(PreValidationError::PoAPartitionNotOwned { .. })
            ),
            "{unowned_error:?}"
        );
    }

    #[test]
    fn v2_capacity_poa_with_a_ledger_id_is_rejected_and_v1_keeps_it() {
        let mut v2 = v2_header();
        v2.poa.ledger_id = Some(DataLedger::Submit.into());
        assert_eq!(
            block_header_fields_are_canonical(&v2),
            Err(PreValidationError::PoACapacityLedgerId)
        );
        v2.poa.ledger_id = None;
        assert!(block_header_fields_are_canonical(&v2).is_ok());
        v2.poa.ledger_id = Some(0);
        v2.poa.tx_path = Some(Base64(vec![1]));
        v2.poa.data_path = Some(Base64(vec![2]));
        assert!(
            block_header_fields_are_canonical(&v2).is_ok(),
            "Some(0) stays a valid Publish ledger id on a data PoA"
        );

        let mut v1 = IrysBlockHeader::new_mock_header();
        v1.poa.ledger_id = Some(DataLedger::Submit.into());
        assert!(block_header_fields_are_canonical(&v1).is_ok());
    }

    #[test]
    fn v2_rejects_either_vdf_difficulty_and_v1_keeps_its_rule() {
        let mut v2 = v2_header();
        v2.vdf_limiter_info.next_vdf_difficulty = Some(7);
        assert_eq!(
            block_header_fields_are_canonical(&v2),
            Err(PreValidationError::VDFCheckpointsInvalid(
                "v2 header must leave vdf_difficulty and next_vdf_difficulty unset".to_owned(),
            ))
        );
        v2.vdf_limiter_info.next_vdf_difficulty = None;
        v2.vdf_limiter_info.vdf_difficulty = Some(0);
        assert!(block_header_fields_are_canonical(&v2).is_err());

        let mut v1 = IrysBlockHeader::new_mock_header();
        v1.vdf_limiter_info.next_vdf_difficulty = Some(7);
        assert!(block_header_fields_are_canonical(&v1).is_ok());
    }

    #[test]
    fn v2_rejects_a_system_ledger_with_no_tx_ids() {
        let mut v2 = v2_header();
        v2.system_ledgers.push(SystemTransactionLedger {
            ledger_id: SystemLedger::Commitment.into(),
            tx_ids: H256List::new(),
        });
        assert_eq!(
            block_header_fields_are_canonical(&v2),
            Err(PreValidationError::SystemLedgerEmpty {
                ledger_id: SystemLedger::Commitment.into(),
            })
        );

        let mut v1 = IrysBlockHeader::new_mock_header();
        v1.system_ledgers.push(SystemTransactionLedger {
            ledger_id: SystemLedger::Commitment.into(),
            tx_ids: H256List::new(),
        });
        assert!(block_header_fields_are_canonical(&v1).is_ok());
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
        ConsensusConfig, DataLedger, IrysBlockHeaderV1, UnixTimestamp, hardfork_config::Fission,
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

        let mut unscheduled_config = ConsensusConfig::testing();
        // Unscheduled control case: the testing preset now schedules Fission.
        unscheduled_config.hardforks.fission = None;
        let unscheduled = EpochConsensusContext::new(&unscheduled_config, None);
        assert!(
            data_ledgers_empty_while_pending_resize(&block_with_submit_chunks(1), &unscheduled)
                .is_ok()
        );
    }

    #[test]
    fn block_header_version_follows_parent_fission_state() {
        let mut config = ConsensusConfig::testing();
        let fission = Fission::proposed(UnixTimestamp::from_secs(0));
        config.hardforks.fission = Some(fission);
        let pending = EpochConsensusContext::new(&config, None);

        // The activation block E uses its parent's pending state. Thus, blocks
        // before E and block E use version 1.
        let before_e = IrysBlockHeader::V1(IrysBlockHeaderV1 {
            height: 3,
            ..Default::default()
        });
        let at_e = IrysBlockHeader::V1(IrysBlockHeaderV1 {
            height: 4,
            ..Default::default()
        });
        assert!(block_header_version_is_valid(&before_e, &pending).is_ok());
        assert!(block_header_version_is_valid(&at_e, &pending).is_ok());
        assert_eq!(
            block_header_version_is_valid(&IrysBlockHeader::V2((*before_e).clone()), &pending),
            Err(PreValidationError::BlockHeaderVersionMismatch {
                expected: 1,
                got: 2,
            })
        );
        assert_eq!(
            block_header_version_is_valid(&IrysBlockHeader::V2((*at_e).clone()), &pending),
            Err(PreValidationError::BlockHeaderVersionMismatch {
                expected: 1,
                got: 2,
            })
        );

        let active = EpochConsensusContext::new(
            &config,
            Some(PartitionResizeState {
                params: fission,
                activation_height: 4,
                activation_hash: H256::repeat_byte(7),
                sampling_origin: 2,
                preserved_id_floor: 0,
                reference_partition_chunks: config.num_chunks_in_partition,
            }),
        );
        let child = IrysBlockHeader::V2(IrysBlockHeaderV1 {
            height: 5,
            ..Default::default()
        });
        assert!(block_header_version_is_valid(&child, &active).is_ok());
        assert_eq!(
            block_header_version_is_valid(&IrysBlockHeader::V1((*child).clone()), &active),
            Err(PreValidationError::BlockHeaderVersionMismatch {
                expected: 2,
                got: 1,
            })
        );
    }
}
