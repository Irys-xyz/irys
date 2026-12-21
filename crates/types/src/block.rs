//! Contains a common set of types used across all of the `irys-chain` modules.
//!
//! This module implements a single location where these types are managed,
//! making them easy to reference and maintain.
use crate::block_production::SolutionContext;
use crate::hardfork_config::{Activation, Delta};
use crate::storage_pricing::{Amount, phantoms::IrysPrice, phantoms::Usd};
use crate::versioning::{
    Signable, VersionDiscriminant, Versioned, VersioningError, compact_with_discriminant,
    split_discriminant,
};
use crate::{
    Base64, Compact, Config, H256, H256List, IngressProofsList, IrysSignature, U256,
    option_u64_stringify,
    partition::PartitionHash,
    serialization::{optional_string_u64, string_u64},
    time::UnixTimestampMs,
    transaction::DataTransactionHeader,
    u64_stringify,
};
use crate::{CommitmentTransaction, IrysAddress, SystemLedger};
use crate::{IrysTransactionCommon as _, decode_rlp_version, encode_rlp_version};

use crate::versioning::impl_integer_tagged;
use alloy_primitives::map::foldhash::HashSet;
use alloy_primitives::{B256, TxHash, keccak256};
use alloy_rlp::{Encodable as _, RlpDecodable, RlpEncodable};
use derive_more::Display;
pub use irys_data_tree::checked_tx_chunk_count;
use irys_data_tree::{
    NotedError, NotedProof, NotedRoot, NotedTree, NotedVerifyError, TxRootDomain, TxRootEntry,
    verify_noted_path,
};

#[cfg(feature = "db")]
use reth_db::DatabaseError;
#[cfg(feature = "db")]
use reth_db::table::{Decode, Encode};
use reth_primitives_traits::Header;
#[cfg(any(test, feature = "test-utils"))]
use rust_decimal_macros::dec;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;
use std::ops::{Deref, DerefMut, Index, IndexMut};
use std::sync::Arc;
use tracing::debug;

pub type BlockHash = H256;

pub type BlockHeight = u64;

pub type EvmBlockHash = B256;

/// Stores the `vdf_limiter_info` in the [`IrysBlockHeaderV1`]
#[derive(
    Clone,
    Debug,
    Eq,
    Default,
    Serialize,
    Deserialize,
    PartialEq,
    RlpEncodable,
    RlpDecodable,
    Compact,
)]
#[cfg_attr(feature = "arbitrary", derive(arbitrary::Arbitrary))]
#[rlp(trailing)]
#[serde(rename_all = "camelCase")]
pub struct VDFLimiterInfo {
    /// The output of the latest step - the source of the entropy for the mining nonces.
    pub output: H256,
    /// The global sequence number of the nonce limiter step at which the block was found.
    #[serde(with = "string_u64")]
    pub global_step_number: u64,
    /// The hash of the latest block mined below the current reset line.
    pub seed: H256,
    /// The hash of the latest block mined below the future reset line.
    pub next_seed: H256,
    /// The output of the latest step of the previous block
    pub prev_output: H256,
    /// VDF_CHECKPOINT_COUNT_IN_STEP checkpoints from the most recent step in the nonce limiter process.
    pub last_step_checkpoints: H256List,
    /// A list of the output of each step of the nonce limiting process. Note: each step
    /// has VDF_CHECKPOINT_COUNT_IN_STEP checkpoints, the last of which is that step's output.
    /// This field would be more accurately named "steps" as checkpoints are between steps.
    pub steps: H256List,
    /// The number of SHA2-256 iterations in a single VDF checkpoint. The protocol aims to keep the
    /// checkpoint calculation time to around 40ms by varying this parameter. Note: there are
    /// 25 checkpoints in a single VDF step - so the protocol aims to keep the step calculation at
    /// 1 second by varying this parameter.
    #[serde(default, with = "option_u64_stringify")]
    pub vdf_difficulty: Option<u64>,
    /// The VDF difficulty scheduled for to be applied after the next VDF reset line.
    #[serde(default, with = "option_u64_stringify")]
    pub next_vdf_difficulty: Option<u64>,
}

impl VDFLimiterInfo {
    pub fn new(
        solution: &SolutionContext,
        prev_block_header: &IrysBlockHeader,
        steps: H256List,
        config: &Config,
    ) -> Self {
        let mut vdf_limiter_info = Self {
            global_step_number: solution.vdf_step,
            output: solution.seed.clone().into_inner(),
            last_step_checkpoints: solution.checkpoints.clone(),
            prev_output: prev_block_header.vdf_limiter_info.output,
            steps,
            // Next two lines are going to be overridden by `set_next_seed`.
            seed: prev_block_header.vdf_limiter_info.seed,
            next_seed: Default::default(),
            ..Self::default()
        };

        let reset_frequency = config.vdf.reset_frequency;
        vdf_limiter_info.set_seeds(reset_frequency as u64, prev_block_header);

        vdf_limiter_info
    }

    /// Returns the global step number for the first step in the block.
    pub fn first_step_number(&self) -> u64 {
        // It is + 1 because there's always at least one step. I.e., in case if there's only
        // one step, the first step and the last step are the same, in case if there are two
        // steps, the first step is the last step - 1, and so on.
        //
        // Saturating: a declared step count exceeding `global_step_number` is malformed
        // and rejected by prevalidation (`vdf_step_count_is_consistent`) before any
        // validation caller computes this, so guarded paths never observe the clamp.
        // The saturation only shields a FUTURE unguarded caller from an abort-class
        // underflow panic on network data; 0 (a step number below genesis) is the
        // conspicuous out-of-band result.
        self.global_step_number
            .saturating_add(1)
            .saturating_sub(self.steps.len() as u64)
    }

    /// Returns the reset step if the block contains one
    pub fn reset_step(&self, reset_frequency: u64) -> Option<u64> {
        let first_step = self.first_step_number();
        (first_step..=self.global_step_number)
            .find(|step_number| step_number % reset_frequency == 0)
    }

    pub fn set_seeds(&mut self, reset_frequency: u64, parent_header: &IrysBlockHeader) {
        let (next_seed, seed) = self.calculate_seeds(reset_frequency, parent_header);
        debug!(
            "Setting VDF seeds: next_seed: {}, seed: {}",
            next_seed, seed
        );
        self.next_seed = next_seed;
        self.seed = seed;
    }

    /// Returns a pair of expected seeds for the VDF limiter. The first value is the `next_seed`,
    /// and the second value is the `seed`.
    pub fn calculate_seeds(
        &self,
        reset_frequency: u64,
        parent_header: &IrysBlockHeader,
    ) -> (H256, H256) {
        if let Some(step) = self.reset_step(reset_frequency) {
            debug!(
                "VDFInfo contains a reset step {}, switching the seeds",
                step
            );
            (
                parent_header.block_hash,
                parent_header.vdf_limiter_info.next_seed,
            )
        } else {
            debug!(
                "Using previous VDF seeds. First step: {}, last step: {}, reset_frequency: {}",
                self.first_step_number(),
                self.global_step_number,
                reset_frequency
            );
            (
                parent_header.vdf_limiter_info.next_seed,
                parent_header.vdf_limiter_info.seed,
            )
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Display)]
#[cfg_attr(feature = "arbitrary", derive(arbitrary::Arbitrary))]
pub enum IrysBlockHeader {
    V1(IrysBlockHeaderV1),
    V2(IrysBlockHeaderV1),
}

impl_integer_tagged!(IrysBlockHeader, tag = "version", {
    1 => V1(IrysBlockHeaderV1),
    2 => V2(IrysBlockHeaderV1),
});

impl Default for IrysBlockHeader {
    fn default() -> Self {
        Self::V1(IrysBlockHeaderV1::default())
    }
}

impl VersionDiscriminant for IrysBlockHeader {
    fn version(&self) -> u8 {
        match self {
            Self::V1(_) => 1,
            Self::V2(_) => 2,
        }
    }
}

impl Deref for IrysBlockHeader {
    type Target = IrysBlockHeaderV1;

    fn deref(&self) -> &Self::Target {
        match self {
            Self::V1(inner) | Self::V2(inner) => inner,
        }
    }
}

impl DerefMut for IrysBlockHeader {
    fn deref_mut(&mut self) -> &mut Self::Target {
        match self {
            Self::V1(inner) | Self::V2(inner) => inner,
        }
    }
}

impl Compact for IrysBlockHeader {
    fn to_compact<B>(&self, buf: &mut B) -> usize
    where
        B: bytes::BufMut + AsMut<[u8]>,
    {
        match self {
            Self::V1(inner) => compact_with_discriminant(1, inner, buf),
            Self::V2(inner) => compact_with_discriminant(2, inner, buf),
        }
    }

    fn from_compact(buf: &[u8], _len: usize) -> (Self, &[u8]) {
        let (disc, rest) = split_discriminant(buf);
        match disc {
            1 => {
                let (inner, rest2) = IrysBlockHeaderV1::from_compact(rest, rest.len());
                (Self::V1(inner), rest2)
            }
            2 => {
                let (inner, rest2) = IrysBlockHeaderV1::from_compact(rest, rest.len());
                (Self::V2(inner), rest2)
            }
            other => panic!("{:?}", VersioningError::UnsupportedVersion(other)),
        }
    }
}

impl Signable for IrysBlockHeader {
    fn encode_for_signing(&self, out: &mut dyn bytes::BufMut) {
        self.encode_signing_preimage(out);
    }
}

impl alloy_rlp::Encodable for IrysBlockHeader {
    fn encode(&self, out: &mut dyn bytes::BufMut) {
        self.encode_signing_preimage(out);
    }
}

impl alloy_rlp::Decodable for IrysBlockHeader {
    fn decode(buf: &mut &[u8]) -> alloy_rlp::Result<Self> {
        let (version, buf) = decode_rlp_version(buf)?;
        let buf = &mut &buf[..];

        match version {
            1 => {
                let inner = IrysBlockHeaderV1::decode(buf)?;
                Ok(Self::V1(inner))
            }
            2 => {
                let inner = IrysBlockHeaderV2SigningFields::decode(buf)?;
                Ok(Self::V2(inner.into()))
            }
            _ => Err(alloy_rlp::Error::Custom("Unsupported version")),
        }
    }
}

impl IrysBlockHeader {
    /// Write the signing preimage for this header version.
    ///
    /// Version 1 must keep its original encoding because deployed blocks sign
    /// the PoA chunk bytes. Version 2 does not put the raw chunk bytes in the
    /// preimage; `chunk_hash` and `solution_hash` commit to them. So a version
    /// 2 header stays verifiable after its PoA chunk is pruned, and a receipt
    /// does not need the chunk. The version 2 preimage is fixed. A signing
    /// commitment would require a new header version.
    fn encode_signing_preimage(&self, out: &mut dyn bytes::BufMut) {
        let mut inner = Vec::new();
        match self {
            Self::V1(header) => header.encode(&mut inner),
            Self::V2(header) => IrysBlockHeaderV2SigningFields::from(header).encode(&mut inner),
        }
        encode_rlp_version(inner, self.version(), out);
    }

    /// Create a new mock header wrapped in the versioned wrapper
    #[cfg(any(test, feature = "test-utils"))]
    pub fn new_mock_header() -> Self {
        Self::V1(IrysBlockHeaderV1::new_mock_header())
    }

    /// Get the block hash (convenience method for `Arc<IrysBlockHeader>`)
    pub fn block_hash(&self) -> BlockHash {
        self.block_hash
    }

    /// Get the block height (convenience method for `Arc<IrysBlockHeader>`)
    pub fn height(&self) -> u64 {
        self.height
    }

    /// Validate the block signature
    pub fn is_signature_valid(&self) -> bool {
        let inner = self.deref();
        // First, verify the signature is valid for the data.
        let signature_valid = inner
            .signature
            .validate_signature(self.signature_hash(), inner.miner_address);

        // Second, verify the block_hash matches the hash of the signature.
        let expected_block_hash = H256::from(keccak256(inner.signature.as_bytes()).0);
        let block_hash_valid = inner.block_hash == expected_block_hash;

        signature_valid && block_hash_valid
    }

    /// Validate the signature and the PoA chunk carried by a full header.
    ///
    /// Version 1 signs the chunk bytes directly. Version 2 omits the raw chunk
    /// bytes; `chunk_hash` and `solution_hash` commit to them. This cheap check
    /// binds the supplied chunk to `chunk_hash`. Receipt verification can use
    /// [`Self::is_signature_valid`] when a version 2 header has no chunk.
    ///
    /// `chunk_size` comes from the consensus configuration.
    pub fn is_signature_and_poa_chunk_valid(&self, chunk_size: u64) -> bool {
        if !self.is_signature_valid() {
            return false;
        }
        let Self::V2(_) = self else {
            return true;
        };
        let Some(chunk) = &self.poa.chunk else {
            return false;
        };
        let Ok(chunk_limit) = usize::try_from(chunk_size) else {
            return false;
        };
        chunk.len() <= chunk_limit
            && H256::from(crate::hash_sha256(chunk.as_ref())) == self.chunk_hash
    }

    /// Get the timestamp as seconds (convenience for hardfork comparisons)
    pub fn timestamp_secs(&self) -> crate::UnixTimestamp {
        self.timestamp.to_secs()
    }

    /// Cumulative `total_chunks` recorded for `ledger` in this block's data
    /// ledgers, or `0` when the ledger is absent (e.g. the Cascade term ledgers
    /// before activation). This is the canonical chunk count both the producer
    /// and validator feed into the ledger-expiry fee calculation.
    pub fn ledger_total_chunks(&self, ledger: DataLedger) -> u64 {
        self.data_ledgers
            .iter()
            .find(|dl| dl.ledger_id == ledger)
            .map(|dl| dl.total_chunks)
            .unwrap_or(0)
    }
}

/// Sum the chunk counts of `txs`.
///
/// Each count is `data_size` rounded up to `chunk_size`. A zero size, a zero
/// chunk size, or a sum that does not fit in `u64` is an error. The sum does
/// not saturate.
pub fn calculate_chunks_added(
    txs: &[DataTransactionHeader],
    chunk_size: u64,
) -> Result<u64, NotedError> {
    txs.iter().try_fold(0_u64, |total, tx| {
        let count = checked_tx_chunk_count(tx.data_size, chunk_size)?;
        total
            .checked_add(count)
            .ok_or(NotedError::ChunkRangeOverflow {
                start: total,
                width: count,
            })
    })
}

/// Parent ledger total plus the chunks in `txs`.
///
/// This is the consensus `total_chunks` of the child block. Overflow rejects
/// the block. A sum that lands on `u64::MAX` is a valid exact fit.
pub fn checked_ledger_total_chunks(
    parent_total: u64,
    txs: &[DataTransactionHeader],
    chunk_size: u64,
) -> Result<u64, NotedError> {
    let added = calculate_chunks_added(txs, chunk_size)?;
    parent_total
        .checked_add(added)
        .ok_or(NotedError::ChunkRangeOverflow {
            start: parent_total,
            width: added,
        })
}

impl IrysBlockHeader {
    /// Append commitment transactions to this block's commitment system ledger.
    ///
    /// Creates the `Commitment` ledger if it doesn't already exist, appends each
    /// commitment's txid, and returns the total treasury delta (the sum of
    /// [`CommitmentTransaction::treasury_delta`] across all commitments).
    ///
    /// This is the single source of truth for "commitments → ledger + treasury"
    /// logic, used by both genesis block builders and test helpers.
    ///
    /// # Errors
    ///
    /// Returns an error if the sum of treasury deltas overflows `U256::MAX`, or if
    /// any commitment txid is a duplicate — either appearing more than once in the
    /// incoming slice or already present in the ledger. Duplicate registration would
    /// inflate the treasury. Note: this method does not assume that
    /// `validate_genesis_commitments` pre-validation has been run.
    pub fn append_commitments(
        &mut self,
        commitments: &[CommitmentTransaction],
    ) -> eyre::Result<U256> {
        if commitments.is_empty() {
            return Ok(U256::zero());
        }

        // Guard: seed a HashSet with txids already in the ledger, then extend it with
        // incoming commitments. A failed insert means a duplicate — either intra-slice
        // or against the existing ledger — which would inflate the treasury.
        {
            use std::collections::HashSet;
            let mut seen: HashSet<_> = self
                .system_ledgers
                .iter()
                .find(|e| e.ledger_id == SystemLedger::Commitment)
                .map(|existing| existing.tx_ids.iter().copied().collect())
                .unwrap_or_default();
            for commitment in commitments {
                let id = commitment.id();
                eyre::ensure!(
                    seen.insert(id),
                    "append_commitments: commitment txid {id:?} is a duplicate \
                     (already present in the ledger or appears more than once in the \
                     incoming commitments slice)"
                );
            }
        }

        // Find or create the Commitment system ledger.
        let ledger_idx = self
            .system_ledgers
            .iter()
            .position(|e| e.ledger_id == SystemLedger::Commitment);
        let ledger = match ledger_idx {
            Some(i) => &mut self.system_ledgers[i],
            None => {
                self.system_ledgers.push(SystemTransactionLedger {
                    ledger_id: SystemLedger::Commitment.into(),
                    tx_ids: H256List::new(),
                });
                self.system_ledgers.last_mut().unwrap()
            }
        };

        let mut treasury_delta = U256::zero();
        for commitment in commitments {
            ledger.tx_ids.push(commitment.id());
            treasury_delta = treasury_delta
                .checked_add(commitment.treasury_delta())
                .ok_or_else(|| {
                    eyre::eyre!(
                        "treasury_delta overflow: sum of commitment deltas exceeded U256::MAX"
                    )
                })?;
        }
        Ok(treasury_delta)
    }
}

impl Versioned for IrysBlockHeaderV1 {
    const VERSION: u8 = 1;
}

/// Stores deserialized fields from a JSON formatted Irys block header.
#[derive(
    Clone,
    Debug,
    Default,
    Eq,
    Serialize,
    Deserialize,
    PartialEq,
    RlpEncodable,
    RlpDecodable,
    Compact,
)]
#[cfg_attr(feature = "arbitrary", derive(arbitrary::Arbitrary))]
#[rlp(trailing)]
#[serde(rename_all = "camelCase")]
pub struct IrysBlockHeaderV1 {
    /// The block identifier.
    /// Excluded from RLP encoding as it's derived from the signature hash.
    #[rlp(skip)]
    #[rlp(default)]
    pub block_hash: BlockHash,

    /// The block signature.
    /// Excluded from RLP encoding as signatures are computed over the RLP-encoded data.
    #[rlp(skip)]
    #[rlp(default)]
    pub signature: IrysSignature,

    /// The block height.
    #[serde(with = "string_u64")]
    pub height: u64,

    /// Difficulty threshold used to produce the current block.
    pub diff: U256,

    /// The sum of the average number of hashes computed by the network to
    /// produce the past blocks including this one.
    pub cumulative_diff: U256,

    /// The solution hash for the block hash(chunk_bytes + partition_chunk_offset + mining_seed)
    pub solution_hash: H256,

    /// timestamp (in milliseconds) since UNIX_EPOCH of the last difficulty adjustment
    pub last_diff_timestamp: UnixTimestampMs,

    /// The solution hash of the previous block in the chain.
    pub previous_solution_hash: H256,

    /// The block hash of the last epoch block
    pub last_epoch_hash: H256,

    /// `SHA-256` hash of the PoA chunk bytes before encoding.
    ///
    /// A version 1 block signs this hash and the PoA chunk bytes. A version 2
    /// block omits the raw chunk bytes from its signing preimage, but this hash
    /// and `solution_hash` commit to them. Block validation must check the chunk
    /// against this hash before it uses the chunk.
    pub chunk_hash: H256,

    // Previous block identifier.
    pub previous_block_hash: H256,

    /// The cumulative difficulty of the previous block
    pub previous_cumulative_diff: U256,

    /// The recall chunk proof
    pub poa: PoaData,

    /// The address that the block reward should be sent to
    // #[serde(with = "address_base58_stringify")]
    pub reward_address: IrysAddress,

    /// The amount of Irys tokens that must be rewarded to the `self.reward_address`
    pub reward_amount: U256,

    /// The address of the block producer - used to validate the block hash/signature & the PoA chunk (as the packing key)
    /// We allow for miners to send rewards to a separate address
    // #[serde(with = "address_base58_stringify")]
    pub miner_address: IrysAddress,

    /// timestamp (in milliseconds) since UNIX_EPOCH of when the block was discovered/produced
    pub timestamp: UnixTimestampMs,

    /// A list of system transaction ledgers
    pub system_ledgers: Vec<SystemTransactionLedger>,

    /// A list of storage transaction ledgers, one for each active data ledger
    /// Maintains the block->tx_root->data_root relationship for each block
    /// and ledger.
    pub data_ledgers: Vec<DataTransactionLedger>,

    /// Evm block hash (32 bytes)
    pub evm_block_hash: B256,

    /// Metadata about the verifiable delay function, used for block verification purposes
    pub vdf_limiter_info: VDFLimiterInfo,

    /// $IRYS token price expressed in $USD, returned from the oracle
    pub oracle_irys_price: IrysTokenPrice,

    /// $IRYS token price expressed in $USD, updated only on EMA recalculation blocks.
    /// This is what the protocol uses for different pricing calculation purposes.
    pub ema_irys_price: IrysTokenPrice,

    /// Treasury balance tracking
    pub treasury: U256,
}

/// The version 2 signing fields.
///
/// This type is not a block header format. It only defines the version 2 RLP
/// signing preimage. It omits the block hash, signature, and PoA chunk bytes.
#[derive(RlpEncodable, RlpDecodable)]
#[rlp(trailing)]
struct IrysBlockHeaderV2SigningFields {
    height: u64,
    diff: U256,
    cumulative_diff: U256,
    solution_hash: H256,
    last_diff_timestamp: UnixTimestampMs,
    previous_solution_hash: H256,
    last_epoch_hash: H256,
    chunk_hash: H256,
    previous_block_hash: H256,
    previous_cumulative_diff: U256,
    poa: PoaDataV2SigningFields,
    reward_address: IrysAddress,
    reward_amount: U256,
    miner_address: IrysAddress,
    timestamp: UnixTimestampMs,
    system_ledgers: Vec<SystemTransactionLedger>,
    data_ledgers: Vec<DataTransactionLedger>,
    evm_block_hash: B256,
    vdf_limiter_info: VDFLimiterInfo,
    oracle_irys_price: IrysTokenPrice,
    ema_irys_price: IrysTokenPrice,
    treasury: U256,
}

impl From<&IrysBlockHeaderV1> for IrysBlockHeaderV2SigningFields {
    fn from(header: &IrysBlockHeaderV1) -> Self {
        let IrysBlockHeaderV1 {
            // The block hash is derived from the signature, so neither value is signed.
            block_hash: _,
            signature: _,
            height,
            diff,
            cumulative_diff,
            solution_hash,
            last_diff_timestamp,
            previous_solution_hash,
            last_epoch_hash,
            chunk_hash,
            previous_block_hash,
            previous_cumulative_diff,
            poa,
            reward_address,
            reward_amount,
            miner_address,
            timestamp,
            system_ledgers,
            data_ledgers,
            evm_block_hash,
            vdf_limiter_info,
            oracle_irys_price,
            ema_irys_price,
            treasury,
        } = header;
        Self {
            height: *height,
            diff: *diff,
            cumulative_diff: *cumulative_diff,
            solution_hash: *solution_hash,
            last_diff_timestamp: *last_diff_timestamp,
            previous_solution_hash: *previous_solution_hash,
            last_epoch_hash: *last_epoch_hash,
            chunk_hash: *chunk_hash,
            previous_block_hash: *previous_block_hash,
            previous_cumulative_diff: *previous_cumulative_diff,
            poa: poa.into(),
            reward_address: *reward_address,
            reward_amount: *reward_amount,
            miner_address: *miner_address,
            timestamp: *timestamp,
            system_ledgers: system_ledgers.clone(),
            data_ledgers: data_ledgers.clone(),
            evm_block_hash: *evm_block_hash,
            vdf_limiter_info: vdf_limiter_info.clone(),
            oracle_irys_price: *oracle_irys_price,
            ema_irys_price: *ema_irys_price,
            treasury: *treasury,
        }
    }
}

impl From<IrysBlockHeaderV2SigningFields> for IrysBlockHeaderV1 {
    fn from(header: IrysBlockHeaderV2SigningFields) -> Self {
        Self {
            block_hash: BlockHash::zero(),
            signature: IrysSignature::default(),
            height: header.height,
            diff: header.diff,
            cumulative_diff: header.cumulative_diff,
            solution_hash: header.solution_hash,
            last_diff_timestamp: header.last_diff_timestamp,
            previous_solution_hash: header.previous_solution_hash,
            last_epoch_hash: header.last_epoch_hash,
            chunk_hash: header.chunk_hash,
            previous_block_hash: header.previous_block_hash,
            previous_cumulative_diff: header.previous_cumulative_diff,
            poa: header.poa.into(),
            reward_address: header.reward_address,
            reward_amount: header.reward_amount,
            miner_address: header.miner_address,
            timestamp: header.timestamp,
            system_ledgers: header.system_ledgers,
            data_ledgers: header.data_ledgers,
            evm_block_hash: header.evm_block_hash,
            vdf_limiter_info: header.vdf_limiter_info,
            oracle_irys_price: header.oracle_irys_price,
            ema_irys_price: header.ema_irys_price,
            treasury: header.treasury,
        }
    }
}

pub type IrysTokenPrice = Amount<(IrysPrice, Usd)>;

impl IrysBlockHeaderV1 {
    /// Returns true if the block is the genesis block, false otherwise
    pub fn is_genesis(&self) -> bool {
        self.height == 0
    }

    /// Returns a borrowed slice of commitment ledger transaction IDs.
    pub fn commitment_tx_ids(&self) -> &[H256] {
        self.system_ledgers
            .iter()
            .find(|l| l.ledger_id == SystemLedger::Commitment as u32)
            .map(|l| l.tx_ids.0.as_slice())
            .unwrap_or_default()
    }

    /// Retrieves a map of the data transaction ids by ledger type, uses a Vec
    /// to ensure the txids are ordered identically to their order in the block.
    /// Errors on an unknown ledger id or a ledger listed more than once.
    pub fn get_data_ledger_tx_ids(&self) -> eyre::Result<HashMap<DataLedger, Vec<H256>>> {
        let mut data_txids: HashMap<DataLedger, Vec<H256>> = HashMap::new();
        for data_ledger in self.data_ledgers.iter() {
            let ledger = DataLedger::try_from(data_ledger.ledger_id).map_err(|_| {
                eyre::eyre!(
                    "Malformed block {:?}: unknown data ledger id {}",
                    self.block_hash,
                    data_ledger.ledger_id
                )
            })?;
            eyre::ensure!(
                data_txids
                    .insert(ledger, data_ledger.tx_ids.0.clone())
                    .is_none(),
                "Malformed block {:?}: duplicate {:?} data ledger",
                self.block_hash,
                ledger,
            );
        }
        Ok(data_txids)
    }

    /// Returns the transaction IDs for a specific data ledger in their original order
    pub fn get_data_ledger_tx_ids_ordered(&self, ledger_id: DataLedger) -> Option<&[H256]> {
        self.data_ledgers
            .iter()
            .find(|l| l.ledger_id == ledger_id as u32)
            .map(|l| l.tx_ids.0.as_slice())
    }
}

#[derive(
    Default,
    Clone,
    Debug,
    Eq,
    PartialEq,
    Serialize,
    Deserialize,
    RlpDecodable,
    RlpEncodable,
    Compact,
)]
#[cfg_attr(feature = "arbitrary", derive(arbitrary::Arbitrary))]
#[rlp(trailing)]
#[serde(rename_all = "camelCase")]
/// Stores deserialized fields from a `poa` (Proof of Access) JSON
pub struct PoaData {
    pub partition_chunk_offset: u32,
    pub partition_hash: PartitionHash,
    /// The PoA chunk bytes. A version 1 block signs these bytes. A version 2
    /// block omits the raw bytes; `IrysBlockHeaderV1::chunk_hash` and
    /// `IrysBlockHeaderV1::solution_hash` commit to them.
    pub chunk: Option<Base64>,
    pub ledger_id: Option<u32>,
    pub tx_path: Option<Base64>,
    pub data_path: Option<Base64>,
}

/// The PoA fields in the version 2 signing preimage.
#[derive(RlpEncodable, RlpDecodable)]
#[rlp(trailing)]
struct PoaDataV2SigningFields {
    partition_chunk_offset: u32,
    partition_hash: PartitionHash,
    ledger_id: Option<u32>,
    tx_path: Option<Base64>,
    data_path: Option<Base64>,
}

impl From<&PoaData> for PoaDataV2SigningFields {
    fn from(poa: &PoaData) -> Self {
        let PoaData {
            partition_chunk_offset,
            partition_hash,
            // Version 2 commits to the chunk through the header hashes.
            chunk: _,
            ledger_id,
            tx_path,
            data_path,
        } = poa;
        Self {
            partition_chunk_offset: *partition_chunk_offset,
            partition_hash: *partition_hash,
            ledger_id: *ledger_id,
            tx_path: tx_path.clone(),
            data_path: data_path.clone(),
        }
    }
}

impl From<PoaDataV2SigningFields> for PoaData {
    fn from(poa: PoaDataV2SigningFields) -> Self {
        Self {
            partition_chunk_offset: poa.partition_chunk_offset,
            partition_hash: poa.partition_hash,
            chunk: None,
            ledger_id: poa.ledger_id,
            tx_path: poa.tx_path,
            data_path: poa.data_path,
        }
    }
}

impl PoaData {
    /// A data PoA proves a chunk of a ledger tx. Any other PoA proves entropy.
    pub fn is_data_poa(&self) -> bool {
        self.data_path.is_some() && self.tx_path.is_some() && self.ledger_id.is_some()
    }
}

pub type TxRoot = H256;

/// One transaction proof in a ledger `tx_root`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TxRootProof {
    /// Last block-relative chunk index of this transaction.
    pub last_chunk_index: u64,
    /// Noted-tree proof bytes for this transaction.
    pub proof: Vec<u8>,
}

/// Verify one transaction-root proof against its complete entry.
///
/// Returns the block-relative chunk range the proof opens.
pub fn verify_tx_root_proof(
    tx_root: &NotedRoot<TxRootDomain>,
    leaf_index: usize,
    leaf_count: usize,
    tx_path: &NotedProof<TxRootDomain>,
    entry: &TxRootEntry,
) -> Result<std::ops::Range<u64>, NotedVerifyError> {
    verify_noted_path(tx_root, leaf_index, leaf_count, tx_path, entry)
}

/// Verify one transaction-root proof and require its range to start at a trusted offset.
pub fn verify_tx_root_proof_at_offset(
    tx_root: &NotedRoot<TxRootDomain>,
    leaf_index: usize,
    leaf_count: usize,
    tx_path: &NotedProof<TxRootDomain>,
    entry: &TxRootEntry,
    block_chunk_offset: u64,
) -> Result<std::ops::Range<u64>, NotedVerifyError> {
    let opened = verify_tx_root_proof(tx_root, leaf_index, leaf_count, tx_path, entry)?;
    if opened.start != block_chunk_offset {
        return Err(NotedVerifyError::StartMismatch {
            expected: block_chunk_offset,
            actual: opened.start,
        });
    }
    Ok(opened)
}

#[derive(
    Default,
    Clone,
    Debug,
    Eq,
    PartialEq,
    Serialize,
    Deserialize,
    RlpDecodable,
    RlpEncodable,
    Compact,
)]
#[cfg_attr(feature = "arbitrary", derive(arbitrary::Arbitrary))]
#[rlp(trailing)]
#[serde(rename_all = "camelCase")]
pub struct DataTransactionLedger {
    /// Unique identifier for this ledger, maps to discriminant in `Ledger` enum
    pub ledger_id: u32,
    /// Root of the noted tree built from the ledger transaction leaves.
    pub tx_root: H256,
    /// List of transaction ids included in the block
    pub tx_ids: H256List,
    /// The total number of chunks in this ledger since genesis
    #[serde(default, with = "u64_stringify")]
    pub total_chunks: u64,
    /// This ledger expires after how many epochs
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "optional_string_u64"
    )]
    pub expires: Option<u64>,
    /// When transactions are promoted they must include their ingress proofs
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proofs: Option<IngressProofsList>,
    /// Ingress proofs required per transaction for promotion. Stored per-ledger to enable
    /// different replication levels per ledger and simplify validation / config mappings.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub required_proof_count: Option<u8>,
}

impl DataTransactionLedger {
    /// Return the hash of one transaction entry in a ledger `tx_root`.
    ///
    /// The tagged-hash message is `be32(ledger_id) || tx.id || data_root ||
    /// be64(data_size) || be64(prefix_size) || metadata_format`.
    ///
    /// This tx entry lets a receipt identify the transaction and its inclusion ledger from
    /// block-header data. A verifier does not need a transaction-header lookup or a
    /// transaction-signature check. Submit inclusion and Publish promotion use different
    /// tx entries for the same transaction.
    pub fn tx_entry_hash(ledger_id: u32, tx: &DataTransactionHeader) -> H256 {
        Self::tx_entry_hash_fields(
            ledger_id,
            tx.id,
            tx.data_root,
            tx.data_size,
            tx.prefix_size,
            tx.metadata_format,
        )
    }

    /// Return the transaction-entry hash from its complete field set.
    ///
    /// Stored indexes use this function to rebuild a tx entry without a transaction
    /// header. Keep this function equivalent to [`Self::tx_entry_hash`].
    pub fn tx_entry_hash_fields(
        ledger_id: u32,
        tx_id: H256,
        data_root: crate::DataRoot,
        data_size: u64,
        prefix_size: u64,
        metadata_format: u8,
    ) -> H256 {
        H256(irys_data_tree::tx_entry_hash_fields(
            ledger_id,
            tx_id.0,
            data_root.0.0,
            data_size,
            prefix_size,
            metadata_format,
        ))
    }

    /// Build the complete typed tx-root entry for one transaction.
    pub fn tx_root_entry(
        ledger_id: u32,
        tx: &DataTransactionHeader,
        chunk_size: u64,
    ) -> TxRootEntry {
        TxRootEntry {
            ledger_id,
            tx_id: tx.id.0,
            data_root: tx.data_root.0.0,
            data_size: tx.data_size,
            prefix_size: tx.prefix_size,
            metadata_format: tx.metadata_format,
            chunk_size,
        }
    }

    fn tx_root_entries(
        ledger_id: u32,
        data_txs: &[DataTransactionHeader],
        chunk_size: u64,
    ) -> Vec<TxRootEntry> {
        data_txs
            .iter()
            .map(|tx| Self::tx_root_entry(ledger_id, tx, chunk_size))
            .collect()
    }

    /// Compute a ledger `tx_root` and all transaction paths.
    ///
    /// Leaves use transaction order and cumulative chunk ends. An empty
    /// ledger keeps the protocol value `H256::zero()`. Geometry is checked per
    /// entry, so an empty list accepts `chunk_size` 0.
    pub fn merklize_tx_root(
        ledger_id: u32,
        data_txs: &[DataTransactionHeader],
        chunk_size: u64,
    ) -> Result<(H256, Vec<TxRootProof>), NotedError> {
        let entries = Self::tx_root_entries(ledger_id, data_txs, chunk_size);
        let tree = NotedTree::<TxRootDomain>::from_entries(&entries)
            .map_err(|err| Self::map_tx_root_overflow(err, data_txs, chunk_size))?;
        let mut proofs = Vec::with_capacity(data_txs.len());
        let mut end = 0_u64;
        for (leaf_index, tx) in data_txs.iter().enumerate() {
            let chunk_count = checked_tx_chunk_count(tx.data_size, chunk_size)?;
            end = end
                .checked_add(chunk_count)
                .ok_or(NotedError::ChunkRangeOverflow {
                    start: end,
                    width: chunk_count,
                })?;
            proofs.push(TxRootProof {
                last_chunk_index: end - 1,
                proof: tree.proof(leaf_index)?.into_bytes(),
            });
        }
        Ok((H256(*tree.root().as_bytes()), proofs))
    }

    /// Compute a ledger `tx_root` without transaction paths.
    ///
    /// Geometry is checked per entry. An empty list accepts `chunk_size` 0.
    pub fn compute_tx_root(
        ledger_id: u32,
        data_txs: &[DataTransactionHeader],
        chunk_size: u64,
    ) -> Result<H256, NotedError> {
        let entries = Self::tx_root_entries(ledger_id, data_txs, chunk_size);
        let tree = NotedTree::<TxRootDomain>::from_entries(&entries)
            .map_err(|err| Self::map_tx_root_overflow(err, data_txs, chunk_size))?;
        Ok(H256(*tree.root().as_bytes()))
    }

    fn map_tx_root_overflow(
        err: NotedError,
        data_txs: &[DataTransactionHeader],
        chunk_size: u64,
    ) -> NotedError {
        if !matches!(err, NotedError::OffsetOverflow { .. }) {
            return err;
        }
        let mut start = 0_u64;
        for tx in data_txs {
            let Ok(width) = checked_tx_chunk_count(tx.data_size, chunk_size) else {
                break;
            };
            match start.checked_add(width) {
                Some(end) => start = end,
                None => return NotedError::ChunkRangeOverflow { start, width },
            }
        }
        err
    }
}

impl Index<DataLedger> for Vec<DataTransactionLedger> {
    type Output = DataTransactionLedger;

    fn index(&self, ledger: DataLedger) -> &Self::Output {
        self.iter()
            .find(|tx_ledger| tx_ledger.ledger_id == ledger as u32)
            .expect("No transaction ledger found for given ledger type")
    }
}

impl IndexMut<DataLedger> for Vec<DataTransactionLedger> {
    fn index_mut(&mut self, ledger: DataLedger) -> &mut Self::Output {
        self.iter_mut()
            .find(|tx_ledger| tx_ledger.ledger_id == ledger as u32)
            .expect("No transaction ledger found for given ledger type")
    }
}

#[derive(
    Default,
    Clone,
    Debug,
    Eq,
    PartialEq,
    Serialize,
    Deserialize,
    RlpDecodable,
    RlpEncodable,
    Compact,
)]
#[cfg_attr(feature = "arbitrary", derive(arbitrary::Arbitrary))]
#[rlp(trailing)]
#[serde(rename_all = "camelCase")]
pub struct SystemTransactionLedger {
    /// Unique identifier for this ledger, maps to discriminant in `SystemLedger` enum
    pub ledger_id: u32,
    /// List of system transaction ids added to the system ledger in this block
    pub tx_ids: H256List,
}

impl fmt::Display for IrysBlockHeaderV1 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Convert the struct to a JSON string using serde_json
        match serde_json::to_string_pretty(self) {
            Ok(json) => write!(f, "{json}"), // Write the JSON string to the formatter
            Err(_) => write!(f, "Failed to serialize IrysBlockHeader"), // Handle serialization errors
        }
    }
}

/// Compute the solution hash.
///
/// - Delta inactive: sha256(poa_chunk || offset_le || seed)
/// - Delta active: sha256(seed || offset_le || poa_chunk)
///
/// `delta` is Delta resolved at the block's own timestamp.
///
/// This is the canonical utility used across the codebase to avoid duplicate
/// implementations of the hashing logic.
///
/// # Examples
/// ```
/// use irys_types::{compute_solution_hash, hardfork_config::Activation, H256};
///
/// let poa_chunk = b"example chunk data";
/// let offset = 42u32;
/// let seed = H256::from([7u8; 32]);
///
/// // This should compile and produce a 32-byte hash.
/// let _hash = compute_solution_hash(poa_chunk, offset, &seed, Activation::Inactive);
/// ```
pub fn compute_solution_hash(
    poa_chunk: &[u8],
    offset_le: u32,
    seed: &H256,
    delta: Activation<Delta>,
) -> H256 {
    use sha2::{Digest as _, Sha256};
    let mut hasher = Sha256::new();
    match delta {
        Activation::Inactive => {
            hasher.update(poa_chunk);
            hasher.update(offset_le.to_le_bytes());
            hasher.update(seed.as_bytes());
        }
        Activation::Active(_) => {
            hasher.update(seed.as_bytes());
            hasher.update(offset_le.to_le_bytes());
            hasher.update(poa_chunk);
        }
    }
    H256::from(<[u8; 32]>::from(hasher.finalize()))
}

impl IrysBlockHeaderV1 {
    #[cfg(any(test, feature = "test-utils"))]
    pub fn new_mock_header() -> Self {
        use std::str::FromStr as _;
        use std::time::{SystemTime, UNIX_EPOCH};

        let tx_ids = H256List::new();
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();

        // Compute default PoA chunk, chunk_hash, and solution_hash so mock headers satisfy solution_hash_link_is_valid
        // while Delta is inactive (pre-Delta hash order)
        let default_poa_chunk: Vec<u8> = Vec::new();
        let default_partition_chunk_offset: u32 = 0;
        let default_vdf_output = H256::zero();
        let default_chunk_hash: H256 = H256(crate::hash_sha256(&default_poa_chunk));
        let default_solution_hash = compute_solution_hash(
            &default_poa_chunk,
            default_partition_chunk_offset,
            &default_vdf_output,
            Activation::Inactive,
        );

        // Create a sample IrysBlockHeader object with mock data
        Self {
            diff: U256::from(1000),
            cumulative_diff: U256::from(5000),
            last_diff_timestamp: UnixTimestampMs::from_millis(1622543200),
            solution_hash: default_solution_hash,
            previous_solution_hash: H256::zero(),
            last_epoch_hash: H256::random(),
            chunk_hash: default_chunk_hash,
            height: 42,
            block_hash: H256::zero(),
            previous_block_hash: H256::zero(),
            previous_cumulative_diff: U256::from(4000),
            poa: PoaData {
                tx_path: None,
                data_path: None,
                chunk: Some(Base64::from_str("").unwrap()),
                partition_hash: PartitionHash::zero(),
                partition_chunk_offset: 0,

                ledger_id: None,
            },
            reward_address: IrysAddress::ZERO,
            signature: IrysSignature::new(alloy_signer::Signature::test_signature()),
            timestamp: UnixTimestampMs::from_millis(now.as_millis()),
            system_ledgers: vec![], // Many tests will fail if you add fake txids to this ledger
            data_ledgers: vec![
                // Permanent Publish Ledger
                DataTransactionLedger {
                    ledger_id: DataLedger::Publish.into(),
                    tx_root: H256::zero(),
                    tx_ids,
                    total_chunks: 0,
                    expires: None,
                    proofs: None,
                    required_proof_count: Some(1),
                },
                // Term Submit Ledger
                DataTransactionLedger {
                    ledger_id: DataLedger::Submit.into(),
                    tx_root: H256::zero(),
                    tx_ids: H256List::new(),
                    total_chunks: 0,
                    expires: Some(5),
                    proofs: None,
                    required_proof_count: None,
                },
            ],
            evm_block_hash: B256::ZERO,
            miner_address: IrysAddress::ZERO,
            oracle_irys_price: Amount::token(dec!(1.0))
                .expect("dec!(1.0) must evaluate to a valid token amount"),
            ema_irys_price: Amount::token(dec!(1.0))
                .expect("dec!(1.0) must evaluate to a valid token amount"),
            treasury: U256::zero(),
            ..Default::default()
        }
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ExecutionHeader {
    #[serde(flatten)]
    pub header: Header,
    pub transactions: Vec<TxHash>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CombinedBlockHeader {
    #[serde(flatten)]
    pub irys: IrysBlockHeader,
    pub execution: ExecutionHeader,
}

/// Names for each of the data ledgers as well as their `ledger_id` discriminant
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    PartialOrd,
    Ord,
    Hash,
    Compact,
    strum::VariantArray,
)]
#[cfg_attr(feature = "arbitrary", derive(arbitrary::Arbitrary))]
#[repr(u32)]
#[derive(Default)]
pub enum DataLedger {
    /// The permanent publish ledger
    #[default]
    Publish = 0,
    /// Internal staging ledger for Publish; never user-targetable
    Submit = 1,
    // Add more term ledgers as they exist
    OneYear = 10,
    ThirtyDay = 20,
}

impl PartialEq<u32> for DataLedger {
    fn eq(&self, other: &u32) -> bool {
        self.get_id() == *other
    }
}

impl PartialEq<DataLedger> for u32 {
    fn eq(&self, other: &DataLedger) -> bool {
        *self == other.get_id()
    }
}

#[cfg(feature = "db")]
impl Decode for DataLedger {
    fn decode(value: &[u8]) -> Result<Self, DatabaseError> {
        if value.len() != 4 {
            return Err(DatabaseError::Decode);
        }

        // Decode bytes to u32 (big-endian for consistent database key ordering)
        let id = u32::from_be_bytes(value.try_into().map_err(|_| DatabaseError::Decode)?);

        // Convert u32 to DataLedger
        Self::from_u32(id).ok_or(DatabaseError::Decode)
    }
}

#[cfg(feature = "db")]
impl Encode for DataLedger {
    type Encoded = [u8; 4]; // u32 is 4 bytes

    fn encode(self) -> Self::Encoded {
        self.get_id().to_be_bytes()
    }
}

// `VARIANTS` is derived from the enum itself, so a variant missing from
// `DataLedger::ALL`, or `ALL` out of ledger-id order, fails to compile.
const _: () = {
    let variants = <DataLedger as strum::VariantArray>::VARIANTS;
    assert!(
        variants.len() == DataLedger::ALL.len(),
        "DataLedger::ALL must list every variant"
    );
    let mut i = 0;
    while i < variants.len() {
        assert!(
            variants[i] as u32 == DataLedger::ALL[i] as u32,
            "DataLedger::ALL must match the declaration order"
        );
        assert!(
            i == 0 || (DataLedger::ALL[i - 1] as u32) < (DataLedger::ALL[i] as u32),
            "DataLedger::ALL must be in ledger-id order"
        );
        i += 1;
    }
};

impl DataLedger {
    /// An array of all the Ledger numbers in order
    pub const ALL: [Self; 4] = [Self::Publish, Self::Submit, Self::OneYear, Self::ThirtyDay];

    /// Make it possible to iterate over all the data ledgers in order
    pub fn iter() -> impl Iterator<Item = Self> {
        Self::ALL.iter().copied()
    }
    /// get the associated numeric ID
    pub const fn get_id(&self) -> u32 {
        *self as u32
    }

    /// Ledgers that users are allowed to target directly in tx headers.
    pub fn is_user_targetable(&self) -> bool {
        matches!(self, Self::Publish | Self::OneYear | Self::ThirtyDay)
    }

    fn from_u32(value: u32) -> Option<Self> {
        match value {
            0 => Some(Self::Publish),
            1 => Some(Self::Submit),
            10 => Some(Self::OneYear),
            20 => Some(Self::ThirtyDay),
            _ => None,
        }
    }
}

impl From<DataLedger> for u32 {
    fn from(ledger: DataLedger) -> Self {
        ledger as Self
    }
}

impl TryFrom<DataLedger> for usize {
    type Error = eyre::Report;

    fn try_from(value: DataLedger) -> Result<Self, Self::Error> {
        match value {
            DataLedger::Publish => Ok(0),
            DataLedger::Submit => Ok(1),
            DataLedger::OneYear => Ok(10),
            DataLedger::ThirtyDay => Ok(20),
        }
    }
}

impl TryFrom<u32> for DataLedger {
    type Error = eyre::Report;

    fn try_from(value: u32) -> eyre::Result<Self> {
        Self::from_u32(value).ok_or_else(|| eyre::eyre!("Invalid ledger number"))
    }
}

impl TryFrom<&str> for DataLedger {
    type Error = eyre::Report;

    fn try_from(value: &str) -> eyre::Result<Self> {
        let x = value.parse()?;
        Self::from_u32(x).ok_or_else(|| eyre::eyre!("Invalid ledger number"))
    }
}

impl std::fmt::Display for DataLedger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Publish => write!(f, "publish"),
            Self::Submit => write!(f, "submit"),
            Self::OneYear => write!(f, "one_year"),
            Self::ThirtyDay => write!(f, "one_month"),
        }
    }
}

/// The highest `limit` of a block index query that the gossip server accepts.
/// The server rejects a query with a higher limit.
pub const MAX_BLOCK_INDEX_QUERY_LIMIT: usize = 1_000;

/// The number of entries the gossip server returns for a block index query
/// with a `limit` of 0.
pub const DEFAULT_BLOCK_INDEX_QUERY_LIMIT: usize = 100;

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct BlockIndexQuery {
    pub height: usize,
    pub limit: usize,
}

/// Core metadata that lets the block index track each ledger's size and
/// transaction root per block. It supports `tx_root` lookups by ledger chunk offset.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockIndexItem {
    /// The hash of the block
    pub block_hash: H256, // 32 bytes
    /// The number of ledgers this block tracks
    pub num_ledgers: u8, // 1 byte
    /// The metadata about each of the blocks ledgers
    pub ledgers: Vec<LedgerIndexItem>, // Vec of 40 byte items
}

/// A [`BlockIndexItem`] contains a vec of [`LedgerIndexItem`]s which store the size
/// and and the `tx_root` of the ledger in that block.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize, Compact)]
#[cfg_attr(feature = "arbitrary", derive(arbitrary::Arbitrary))]
pub struct LedgerIndexItem {
    /// The total number of chunks in this ledger since genesis
    #[serde(with = "string_u64")]
    pub total_chunks: u64, // 8 bytes
    /// The merkle root of the TX that apply to this ledger in the current block
    pub tx_root: H256, // 32 bytes
    pub ledger: DataLedger, // SubKey
}

// Used exclusively for reading to and from the block_index file, can be removed
// after all nodes have mdbx based block_index's
#[cfg(any(test, feature = "test-utils"))]
impl LedgerIndexItem {
    fn to_bytes(&self) -> [u8; 40] {
        // Fixed size of 40 bytes
        let mut bytes = [0_u8; 40];
        bytes[0..8].copy_from_slice(&self.total_chunks.to_le_bytes()); // First 8 bytes
        bytes[8..40].copy_from_slice(self.tx_root.as_bytes()); // Next 32 bytes
        bytes
    }
}

impl Index<DataLedger> for Vec<LedgerIndexItem> {
    type Output = LedgerIndexItem;

    fn index(&self, ledger: DataLedger) -> &Self::Output {
        self.iter()
            .find(|item| item.ledger == ledger)
            .expect("No ledger index item found for given ledger type")
    }
}

impl IndexMut<DataLedger> for Vec<LedgerIndexItem> {
    fn index_mut(&mut self, ledger: DataLedger) -> &mut Self::Output {
        self.iter_mut()
            .find(|item| item.ledger == ledger)
            .expect("No ledger index item found for given ledger type")
    }
}

impl BlockIndexItem {
    // Serialize the BlockIndexItem to bytes
    #[cfg(any(test, feature = "test-utils"))]
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(33 + self.ledgers.len() * 40);

        // Write fixed fields
        bytes.extend_from_slice(self.block_hash.as_bytes()); // 32 bytes
        bytes.push(self.num_ledgers); // 1 byte

        // Write each ledger item
        for ledger_index_item in &self.ledgers {
            bytes.extend_from_slice(&ledger_index_item.to_bytes()); // 40 bytes each
        }

        bytes
    }
}

/// Transactions for a block, organized by ledger type.
/// Used to pass pre-fetched transactions to block discovery.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BlockTransactions {
    /// System transactions organized by ledger type (commitments, etc.)
    pub system_txs: HashMap<SystemLedger, Vec<CommitmentTransaction>>,
    /// Data transactions organized by ledger type
    pub data_txs: HashMap<DataLedger, Vec<DataTransactionHeader>>,
}

impl BlockTransactions {
    /// Get transactions for a specific data ledger
    pub fn get_ledger_txs(&self, ledger: DataLedger) -> &[DataTransactionHeader] {
        self.data_txs
            .get(&ledger)
            .map(std::vec::Vec::as_slice)
            .unwrap_or(&[])
    }

    /// Iterate over all data transactions across all ledgers
    pub fn all_data_txs(&self) -> impl Iterator<Item = &DataTransactionHeader> {
        self.data_txs.values().flatten()
    }

    /// Get transactions for a specific system ledger
    pub fn get_ledger_system_txs(&self, ledger: SystemLedger) -> &[CommitmentTransaction] {
        self.system_txs
            .get(&ledger)
            .map(std::vec::Vec::as_slice)
            .unwrap_or(&[])
    }

    /// Iterate over all system transactions across all system ledgers
    pub fn all_system_txs(&self) -> impl Iterator<Item = &CommitmentTransaction> {
        self.system_txs.values().flatten()
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct BlockBody {
    pub block_hash: BlockHash,
    pub data_transactions: Vec<DataTransactionHeader>,
    pub commitment_transactions: Vec<CommitmentTransaction>,
}

/// Compare two [`BlockBody`] values for equality.
///
/// Uses [`DataTransactionHeader::eq_tx`] for data transaction comparison
/// (which intentionally excludes metadata fields that don't survive serialization roundtrips).
/// This is a standalone function rather than a `PartialEq` impl to avoid silently applying
/// these custom comparison semantics wherever `==` is used.
///
/// Transactions are compared as **sets** (sorted by id) rather than by position,
/// because `BlockBody` vecs may be flattened from a `HashMap` with nondeterministic
/// iteration order.
/// Note: expensive due to the above, but this is only used in fixture testing
#[cfg(any(test, feature = "test-utils"))]
pub fn cmp_block_body(a: &BlockBody, b: &BlockBody) -> bool {
    if a.block_hash != b.block_hash
        || a.data_transactions.len() != b.data_transactions.len()
        || a.commitment_transactions.len() != b.commitment_transactions.len()
    {
        return false;
    }

    let mut a_data: Vec<_> = a.data_transactions.iter().collect();
    let mut b_data: Vec<_> = b.data_transactions.iter().collect();
    a_data.sort_by_key(|tx| tx.id);
    b_data.sort_by_key(|tx| tx.id);
    if !a_data.iter().zip(b_data.iter()).all(|(a, b)| a.eq_tx(b)) {
        return false;
    }

    let mut a_commit: Vec<_> = a.commitment_transactions.iter().collect();
    let mut b_commit: Vec<_> = b.commitment_transactions.iter().collect();
    a_commit.sort_by_key(|tx| tx.id());
    b_commit.sort_by_key(|tx| tx.id());
    a_commit == b_commit
}

impl BlockBody {
    /// Verify all transaction signatures and ids
    pub fn verify_tx_signatures(&self) -> bool {
        for tx in &self.data_transactions {
            if !tx.is_signature_valid() {
                return false;
            }
        }

        for tx in &self.commitment_transactions {
            if !tx.is_signature_valid() {
                return false;
            }
        }

        true
    }
}

#[derive(Debug)]
pub struct SealedBlock {
    header: Arc<IrysBlockHeader>,
    transactions: Arc<BlockTransactions>,
}

impl SealedBlock {
    pub fn new(header: impl Into<Arc<IrysBlockHeader>>, body: BlockBody) -> eyre::Result<Self> {
        let header: Arc<IrysBlockHeader> = header.into();
        eyre::ensure!(
            header.is_signature_valid(),
            "Invalid block signature for block hash {:?}",
            header.block_hash
        );
        eyre::ensure!(
            header.block_hash == body.block_hash,
            "Header block hash does not match body block hash. Header: {:?}, Body: {:?}",
            header.block_hash,
            body.block_hash
        );
        eyre::ensure!(
            body.verify_tx_signatures(),
            "Invalid transaction signatures for block {:?}",
            header.block_hash
        );

        // Order and validate transactions against header specification
        let transactions = Self::order_transactions(
            &header,
            body.data_transactions,
            body.commitment_transactions,
        )?;

        Ok(Self {
            header,
            transactions: Arc::new(transactions),
        })
    }

    /// Test-only constructor that skips signature and hash validation.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn new_unchecked(header: Arc<IrysBlockHeader>, transactions: BlockTransactions) -> Self {
        Self {
            header,
            transactions: Arc::new(transactions),
        }
    }

    pub fn header(&self) -> &Arc<IrysBlockHeader> {
        &self.header
    }

    pub fn transactions(&self) -> &Arc<BlockTransactions> {
        &self.transactions
    }

    /// Reconstruct a [`BlockBody`] from the sealed block's header and transactions.
    /// Used for P2P serving when peers request the block body.
    pub fn to_block_body(&self) -> BlockBody {
        BlockBody {
            block_hash: self.header.block_hash,
            data_transactions: self.transactions.all_data_txs().cloned().collect(),
            commitment_transactions: self.transactions.all_system_txs().cloned().collect(),
        }
    }

    /// Order pre-fetched transactions into BlockTransactions structure.
    ///
    /// Transactions are returned in the exact order specified in the block header,
    /// which is critical for commitment transaction validation (e.g., stake must come before pledge).
    fn order_transactions(
        block_header: &IrysBlockHeader,
        data_txs: Vec<DataTransactionHeader>,
        commitment_txs: Vec<CommitmentTransaction>,
    ) -> eyre::Result<BlockTransactions> {
        // Single lookup map for all body data transactions
        let mut data_tx_map: HashMap<H256, DataTransactionHeader> =
            HashMap::with_capacity(data_txs.len());
        for tx in data_txs {
            data_tx_map.insert(tx.id, tx);
        }

        // Build per-ledger ordered lists by iterating header IDs directly (no clones).
        // A tx can appear in multiple ledgers (e.g. published after submission), so:
        //  - first ledger to claim a tx moves it out of the map (no clone)
        //  - subsequent ledgers find it in already-built results and clone
        let mut result_data_txs: HashMap<DataLedger, Vec<DataTransactionHeader>> = HashMap::new();
        for ledger in &block_header.data_ledgers {
            let ledger_type = DataLedger::try_from(ledger.ledger_id).map_err(|_| {
                eyre::eyre!(
                    "Invalid ledger_id {} in block {:?}",
                    ledger.ledger_id,
                    block_header.block_hash
                )
            })?;
            // One entry per ledger. A second entry would replace the first in
            // `result_data_txs`, so checks that read the header entry and checks
            // that read the ordered txs would see different lists.
            eyre::ensure!(
                !result_data_txs.contains_key(&ledger_type),
                "Malformed block {:?}: duplicate {:?} data ledger",
                block_header.block_hash,
                ledger_type,
            );

            // A tx ID appears at most once per ledger, so its tx_root position and receipt range
            // are unique.
            let mut seen_in_ledger: HashSet<H256> = HashSet::default();
            let mut ledger_txs = Vec::with_capacity(ledger.tx_ids.0.len());
            for expected_id in &ledger.tx_ids.0 {
                eyre::ensure!(
                    seen_in_ledger.insert(*expected_id),
                    "Malformed block {:?}: {:?} ledger repeats tx {}",
                    block_header.block_hash,
                    ledger_type,
                    expected_id,
                );
                if let Some(tx) = data_tx_map.remove(expected_id) {
                    ledger_txs.push(tx);
                } else {
                    // TX was already claimed by another ledger (cross-ledger tx) — clone it
                    let tx = result_data_txs
                        .values()
                        .flat_map(|txs| txs.iter())
                        .find(|tx| tx.id == *expected_id)
                        .cloned()
                        .ok_or_else(|| {
                            eyre::eyre!(
                                "Header/body mismatch in block {:?}: {:?} ledger missing tx {}",
                                block_header.block_hash,
                                ledger_type,
                                expected_id,
                            )
                        })?;
                    ledger_txs.push(tx);
                }
            }
            result_data_txs.insert(ledger_type, ledger_txs);
        }

        if !data_tx_map.is_empty() {
            let extra_ids: Vec<_> = data_tx_map.keys().collect();
            return Err(eyre::eyre!(
                "Header/body mismatch in block {:?}: body contains {} extra data transaction(s) \
                 not referenced by header: {:?}",
                block_header.block_hash,
                extra_ids.len(),
                extra_ids,
            ));
        }

        // System transactions — each appears in exactly one ledger, so simple remove suffices
        let mut commitment_tx_map: HashMap<H256, CommitmentTransaction> =
            HashMap::with_capacity(commitment_txs.len());
        for tx in commitment_txs {
            commitment_tx_map.insert(tx.id(), tx);
        }

        let mut result_system_txs: HashMap<SystemLedger, Vec<CommitmentTransaction>> =
            HashMap::new();
        for ledger in &block_header.system_ledgers {
            let ledger_type = SystemLedger::try_from(ledger.ledger_id).map_err(|_| {
                eyre::eyre!(
                    "Invalid system ledger_id {} in block {:?}",
                    ledger.ledger_id,
                    block_header.block_hash
                )
            })?;
            // One entry per ledger, for the same reason as the data ledgers above.
            eyre::ensure!(
                !result_system_txs.contains_key(&ledger_type),
                "Malformed block {:?}: duplicate {:?} system ledger",
                block_header.block_hash,
                ledger_type,
            );

            let mut ledger_txs = Vec::with_capacity(ledger.tx_ids.0.len());
            for expected_id in &ledger.tx_ids.0 {
                let tx = commitment_tx_map.remove(expected_id).ok_or_else(|| {
                    eyre::eyre!(
                        "Header/body mismatch in block {:?}: {:?} system ledger missing tx {}",
                        block_header.block_hash,
                        ledger_type,
                        expected_id,
                    )
                })?;
                ledger_txs.push(tx);
            }
            result_system_txs.insert(ledger_type, ledger_txs);
        }

        if !commitment_tx_map.is_empty() {
            let extra_ids: Vec<_> = commitment_tx_map.keys().collect();
            return Err(eyre::eyre!(
                "Header/body mismatch in block {:?}: body contains {} extra commitment \
                 transaction(s) not referenced by header: {:?}",
                block_header.block_hash,
                extra_ids.len(),
                extra_ids,
            ));
        }

        Ok(BlockTransactions {
            system_txs: result_system_txs,
            data_txs: result_data_txs,
        })
    }
}

#[cfg(test)]
#[expect(
    clippy::useless_vec,
    reason = "Tests need Vec to exercise Index<DataLedger> for Vec<T> impls"
)]
mod tests {
    use super::*;
    use crate::ingress::{IngressProof, IngressProofV2};
    use crate::{Config, DataRoot, DataTransactionHeaderV1, NodeConfig};
    use alloy_primitives::{Signature, keccak256};
    use alloy_rlp::Decodable;
    use irys_data_tree::{NotedError, NotedProof, NotedRoot, TxRootDomain};
    use rand::{Rng as _, SeedableRng as _, rngs::StdRng};
    use zerocopy::IntoBytes as _;

    const TX_ROOT_TEST_CHUNK_SIZE: u64 = 4;

    fn mock_header() -> IrysBlockHeaderV1 {
        IrysBlockHeaderV1::new_mock_header()
    }

    fn tx_with_data_size(data_size: u64) -> DataTransactionHeader {
        let mut tx = DataTransactionHeader::default();
        tx.data_size = data_size;
        tx
    }

    fn receipt_tx(data_root: H256, data_size: u64) -> DataTransactionHeader {
        DataTransactionHeader::V1(crate::DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1 {
                id: H256::from([0x55; 32]),
                data_root: DataRoot(data_root),
                prefix_size: 7,
                data_size,
                metadata_format: 3,
                ..Default::default()
            },
            metadata: crate::DataTransactionMetadata::new(),
        })
    }

    fn header_with_ledgers(publish: Vec<H256>, submit: Vec<H256>) -> IrysBlockHeader {
        let mut header = IrysBlockHeader::default();
        header.data_ledgers = vec![
            DataTransactionLedger {
                ledger_id: DataLedger::Publish.into(),
                tx_ids: H256List(publish),
                ..Default::default()
            },
            DataTransactionLedger {
                ledger_id: DataLedger::Submit.into(),
                tx_ids: H256List(submit),
                ..Default::default()
            },
        ];
        header.system_ledgers = vec![];
        header
    }

    fn data_tx_with_id(id: H256) -> DataTransactionHeader {
        let mut tx = DataTransactionHeader::default();
        tx.id = id;
        tx
    }

    fn rlp_round_trip<T: alloy_rlp::Encodable + Decodable + PartialEq + fmt::Debug>(val: &T) {
        let mut buf = Vec::new();
        val.encode(&mut buf);
        let decoded = T::decode(&mut buf.as_slice()).unwrap();
        assert_eq!(&decoded, val);
    }

    #[test]
    fn chunk_total_bounds_overflow_and_zero_size() {
        assert_eq!(
            checked_ledger_total_chunks(u64::MAX - 1, &[tx_with_data_size(1)], 1).unwrap(),
            u64::MAX
        );
        assert_eq!(
            checked_ledger_total_chunks(0, &[tx_with_data_size(u64::MAX)], 1).unwrap(),
            u64::MAX
        );
        assert_eq!(
            checked_ledger_total_chunks(u64::MAX, &[], 1).unwrap(),
            u64::MAX
        );
        assert_eq!(
            checked_ledger_total_chunks(u64::MAX - 1, &[tx_with_data_size(2)], 1).unwrap_err(),
            NotedError::ChunkRangeOverflow {
                start: u64::MAX - 1,
                width: 2,
            }
        );
        let max_tx = tx_with_data_size(u64::MAX);
        assert_eq!(
            calculate_chunks_added(&[max_tx.clone(), max_tx], 1).unwrap_err(),
            NotedError::ChunkRangeOverflow {
                start: u64::MAX,
                width: u64::MAX,
            }
        );
        assert_eq!(
            calculate_chunks_added(&[tx_with_data_size(0)], 32).unwrap_err(),
            NotedError::DataSizeZero
        );
    }

    #[test]
    fn subtypes_rlp_compact_and_u64_json_round_trips() {
        // PoaData canonical RLP includes chunk bytes.
        let poa = PoaData {
            partition_chunk_offset: 321,
            partition_hash: H256::random(),
            chunk: Some(Base64(vec![42; 16])),
            ledger_id: Some(44),
            tx_path: None,
            data_path: Some(Base64(vec![13; 16])),
        };
        let mut buf = Vec::new();
        poa.encode(&mut buf);
        let decoded_poa = PoaData::decode(&mut buf.as_slice()).unwrap();
        assert_eq!(decoded_poa, poa);
        let mut canonical = Vec::new();
        decoded_poa.encode(&mut canonical);
        assert_eq!(canonical, buf);

        // VDFLimiterInfo RLP, Compact, and u64::MAX stringified JSON.
        let vdf = VDFLimiterInfo {
            output: H256::random(),
            global_step_number: u64::MAX,
            seed: H256::random(),
            next_seed: H256::random(),
            prev_output: H256::random(),
            last_step_checkpoints: H256List(vec![H256::random(), H256::random()]),
            steps: H256List(vec![H256::random(), H256::random()]),
            vdf_difficulty: Some(123),
            next_vdf_difficulty: Some(321),
        };
        rlp_round_trip(&vdf);
        buf.clear();
        vdf.to_compact(&mut buf);
        assert_eq!(VDFLimiterInfo::from_compact(&buf, buf.len()).0, vdf);
        let vdf_json = serde_json::to_string(&vdf).unwrap();
        assert!(vdf_json.contains(&format!("\"globalStepNumber\":\"{}\"", u64::MAX)));
        assert_eq!(
            serde_json::from_str::<VDFLimiterInfo>(&vdf_json)
                .unwrap()
                .global_step_number,
            u64::MAX
        );

        // DataTransactionLedger RLP and expires u64::MAX stringified JSON.
        let dtl = DataTransactionLedger {
            ledger_id: DataLedger::Submit.into(),
            tx_root: H256::random(),
            tx_ids: H256List(vec![]),
            total_chunks: 55,
            expires: Some(u64::MAX),
            proofs: Some(IngressProofsList(vec![vec![
                IngressProof::V2(IngressProofV2 {
                    signature: IrysSignature::new(Signature::test_signature()),
                    tx_id: H256::random(),
                    data_root: DataRoot(H256::random()),
                    data_size: 1,
                    chunk_start: 0,
                    chunk_end: 1,
                    ingress_root: crate::IngressRoot(H256::random()),
                    chain_id: 1,
                    anchor: H256::from([10_u8; 32]),
                })
                .to_block_proof(),
            ]])),
            required_proof_count: None,
        };
        rlp_round_trip(&dtl);
        let dtl_json = serde_json::to_string(&dtl).unwrap();
        assert!(dtl_json.contains(&format!("\"expires\":\"{}\"", u64::MAX)));
        assert_eq!(
            serde_json::from_str::<DataTransactionLedger>(&dtl_json)
                .unwrap()
                .expires,
            Some(u64::MAX)
        );

        // SystemTransactionLedger RLP.
        rlp_round_trip(&SystemTransactionLedger {
            ledger_id: SystemLedger::Commitment.into(),
            tx_ids: H256List(vec![H256::random(), H256::random()]),
        });

        // LedgerIndexItem u64::MAX stringified JSON.
        let item = LedgerIndexItem {
            total_chunks: u64::MAX,
            ..Default::default()
        };
        let item_json = serde_json::to_string(&item).unwrap();
        assert!(item_json.contains(&format!("\"total_chunks\":\"{}\"", u64::MAX)));
        assert_eq!(
            serde_json::from_str::<LedgerIndexItem>(&item_json)
                .unwrap()
                .total_chunks,
            u64::MAX
        );
    }

    #[test]
    fn block_header_v1_and_v2_codec_round_trips() {
        // V1 JSON (including u64::MAX height), signing RLP, and Compact with proofs.
        let mut v1 = mock_header();
        v1.height = u64::MAX;
        let json = serde_json::to_string(&v1).unwrap();
        assert!(json.contains(&format!("\"height\":\"{}\"", u64::MAX)));
        assert_eq!(
            serde_json::from_str::<IrysBlockHeaderV1>(&json).unwrap(),
            v1
        );

        let mut proof = IngressProof::default();
        proof.signature = IrysSignature::new(Signature::test_signature());
        v1.data_ledgers[DataLedger::Publish].proofs = Some(IngressProofsList(vec![vec![
            proof.to_block_proof(),
            IngressProof::default().to_block_proof(),
            IngressProof::default().to_block_proof(),
        ]]));

        let mut buf = Vec::new();
        v1.to_compact(&mut buf);
        assert!(!buf.is_empty());
        let (dec_compact, rest) = IrysBlockHeaderV1::from_compact(&buf, buf.len());
        assert!(rest.is_empty());
        assert_eq!(dec_compact, v1);

        buf.clear();
        alloy_rlp::Encodable::encode(&v1, &mut buf);
        let dec_rlp = IrysBlockHeaderV1::decode(&mut buf.as_slice()).unwrap();
        // RLP is the signing preimage; block_hash and signature are excluded.
        let mut expected_rlp = v1.clone();
        expected_rlp.block_hash = H256::zero();
        expected_rlp.signature =
            IrysSignature::new(Signature::try_from([0_u8; 65].as_slice()).unwrap());
        assert_eq!(dec_rlp, expected_rlp);

        // V2 RLP round-trip omits poa.chunk, block_hash, and signature.
        let mut expected_v2 = IrysBlockHeader::V2(mock_header());
        buf.clear();
        expected_v2.encode(&mut buf);
        let dec_v2 = IrysBlockHeader::decode(&mut buf.as_slice()).unwrap();
        expected_v2.block_hash = H256::zero();
        expected_v2.signature = IrysSignature::default();
        expected_v2.poa.chunk = None;
        assert_eq!(dec_v2, expected_v2);

        // Signed V2 JSON, CombinedBlockHeader JSON, and Compact round-trips.
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let mut signed_v2 = IrysBlockHeader::V2(mock_header());
        config
            .irys_signer()
            .sign_block_header(&mut signed_v2)
            .unwrap();

        let v2_json: IrysBlockHeader =
            serde_json::from_str(&serde_json::to_string(&signed_v2).unwrap()).unwrap();
        assert_eq!(v2_json.version(), 2);
        assert!(v2_json.is_signature_valid());
        assert_eq!(v2_json, signed_v2);

        let combined = CombinedBlockHeader {
            irys: signed_v2.clone(),
            execution: ExecutionHeader::default(),
        };
        let dec_combined: CombinedBlockHeader =
            serde_json::from_str(&serde_json::to_string(&combined).unwrap()).unwrap();
        assert_eq!(dec_combined.irys.version(), 2);
        assert!(dec_combined.irys.is_signature_valid());
        assert_eq!(dec_combined.irys, signed_v2);

        buf.clear();
        signed_v2.to_compact(&mut buf);
        let (dec_v2_compact, rest) = IrysBlockHeader::from_compact(&buf, buf.len());
        assert!(rest.is_empty());
        assert_eq!(dec_v2_compact.version(), 2);
        assert!(dec_v2_compact.is_signature_valid());
        assert_eq!(dec_v2_compact, signed_v2);
    }

    #[test]
    fn block_header_signing_v1_v2_and_poa_authentication() {
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let signer = config.irys_signer();

        // V1 signature hash includes poa.chunk; V2 excludes poa.chunk and includes chunk_hash.
        let v1_base = IrysBlockHeader::V1(mock_header());
        let mut v1_chunk = v1_base.clone();
        v1_chunk.poa.chunk = Some(Base64(vec![0xA5; 32]));
        assert_ne!(v1_base.signature_hash(), v1_chunk.signature_hash());

        let v2_base = IrysBlockHeader::V2(mock_header());
        let mut v2_chunk = v2_base.clone();
        v2_chunk.poa.chunk = Some(Base64(vec![0xA5; 32]));
        assert_eq!(v2_base.signature_hash(), v2_chunk.signature_hash());
        let mut v2_chunk_hash = v2_base.clone();
        v2_chunk_hash.chunk_hash = H256::repeat_byte(0x5A);
        assert_ne!(v2_base.signature_hash(), v2_chunk_hash.signature_hash());

        // V1 signature covers every signed field, block_hash, and ingress proof signatures.
        let mut header = IrysBlockHeader::V1(mock_header());
        let mut proof = IngressProof::default();
        proof.signature = IrysSignature::new(Signature::test_signature());
        header.data_ledgers[DataLedger::Publish].proofs =
            Some(IngressProofsList(vec![vec![proof.to_block_proof()]]));
        signer.sign_block_header(&mut header).unwrap();
        assert_eq!(
            H256::from(keccak256(header.signature.as_bytes()).0),
            header.block_hash
        );
        assert!(header.is_signature_valid());

        let mut rng = StdRng::from_seed([42_u8; 32]);
        let fields: &[fn(&mut IrysBlockHeader) -> &mut [u8]] = &[
            |h| h.height.as_mut_bytes(),
            |h| h.last_diff_timestamp.as_mut_bytes(),
            |h| h.solution_hash.as_bytes_mut(),
            |h| h.previous_solution_hash.as_bytes_mut(),
            |h| h.last_epoch_hash.as_bytes_mut(),
            |h| h.chunk_hash.as_bytes_mut(),
            |h| h.previous_block_hash.as_bytes_mut(),
            |h| h.reward_address.as_mut_bytes(),
            |h| h.miner_address.as_mut_bytes(),
            |h| h.timestamp.as_mut_bytes(),
            |h| h.data_ledgers[0].ledger_id.as_mut_bytes(),
            |h| h.data_ledgers[0].total_chunks.as_mut_bytes(),
            |h| h.evm_block_hash.as_mut_bytes(),
            |h| h.vdf_limiter_info.global_step_number.as_mut_bytes(),
        ];
        for get_field in fields {
            let mut h = header.clone();
            rng.fill(get_field(&mut h));
            assert!(!h.is_signature_valid());
        }
        let mut mutated_proof = header.clone();
        mutated_proof.data_ledgers[DataLedger::Publish]
            .proofs
            .as_mut()
            .unwrap()
            .0[0][0]
            .signature = IrysSignature::default();
        assert!(!mutated_proof.is_signature_valid());
        header.block_hash = H256::random();
        assert!(!header.is_signature_valid());

        // V2 full header authentication checks the PoA chunk against chunk_hash and chunk_size.
        let chunk = vec![0xA5; 32];
        let mut v2 = IrysBlockHeader::V2(mock_header());
        v2.chunk_hash = H256::from(crate::hash_sha256(&chunk));
        v2.poa.chunk = Some(Base64(chunk));
        signer.sign_block_header(&mut v2).unwrap();
        let chunk_size = config.consensus.chunk_size;
        assert_ne!(chunk_size, crate::ConsensusConfig::CHUNK_SIZE);
        assert!(v2.is_signature_and_poa_chunk_valid(chunk_size));

        let mut wrong_chunk = v2.clone();
        wrong_chunk.poa.chunk = Some(Base64(vec![0x5A; 32]));
        assert!(wrong_chunk.is_signature_valid());
        assert!(!wrong_chunk.is_signature_and_poa_chunk_valid(chunk_size));

        let mut missing_chunk = v2.clone();
        missing_chunk.poa.chunk = None;
        assert!(missing_chunk.is_signature_valid());
        assert!(!missing_chunk.is_signature_and_poa_chunk_valid(chunk_size));

        let mut too_long = v2;
        let oversized = vec![0; usize::try_from(chunk_size).unwrap() + 1];
        too_long.chunk_hash = H256::from(crate::hash_sha256(&oversized));
        too_long.poa.chunk = Some(Base64(oversized));
        signer.sign_block_header(&mut too_long).unwrap();
        assert!(too_long.is_signature_valid());
        assert!(!too_long.is_signature_and_poa_chunk_valid(chunk_size));
    }

    #[test]
    fn version_1_legacy_rlp_and_version_2_golden_signature_hash() {
        // Version 2 golden signature hash.
        let mut inner = IrysBlockHeaderV1 {
            height: 0x0102_0304_0506_0708,
            diff: U256::from(0x1122_3344_u64),
            cumulative_diff: U256::from(0x5566_7788_u64),
            solution_hash: H256::repeat_byte(0x11),
            last_diff_timestamp: UnixTimestampMs::from_millis(0x0102_0304),
            previous_solution_hash: H256::repeat_byte(0x22),
            last_epoch_hash: H256::repeat_byte(0x33),
            chunk_hash: H256::repeat_byte(0x44),
            previous_block_hash: H256::repeat_byte(0x55),
            previous_cumulative_diff: U256::from(0x99AA_BBCC_u64),
            reward_address: IrysAddress::from([0x66; 20]),
            reward_amount: U256::from(0xDDEE_FF00_u64),
            miner_address: IrysAddress::from([0x77; 20]),
            timestamp: UnixTimestampMs::from_millis(0x0506_0708),
            evm_block_hash: B256::repeat_byte(0x88),
            treasury: U256::from(0x1234_5678_u64),
            ..Default::default()
        };
        inner.poa = PoaData {
            partition_chunk_offset: 9,
            partition_hash: PartitionHash::repeat_byte(0x99),
            chunk: Some(Base64(vec![0xAA; 17])),
            ledger_id: Some(DataLedger::Submit.get_id()),
            tx_path: Some(Base64(vec![0xBB; 3])),
            data_path: Some(Base64(vec![0xCC; 5])),
        };
        assert_eq!(
            hex::encode(IrysBlockHeader::V2(inner).signature_hash()),
            "18576804f13e01af3a6bfa04a44f3ade15cf6ef3d54007b6f84715d8c75d4d1b"
        );

        // Version 1 signing preimage matches legacy field-by-field RLP encoding.
        #[derive(RlpEncodable)]
        #[rlp(trailing)]
        struct LegacyPoaData {
            partition_chunk_offset: u32,
            partition_hash: PartitionHash,
            chunk: Option<Base64>,
            ledger_id: Option<u32>,
            tx_path: Option<Base64>,
            data_path: Option<Base64>,
        }
        #[derive(RlpEncodable)]
        #[rlp(trailing)]
        struct LegacyHeaderSigningFields {
            height: u64,
            diff: U256,
            cumulative_diff: U256,
            solution_hash: H256,
            last_diff_timestamp: UnixTimestampMs,
            previous_solution_hash: H256,
            last_epoch_hash: H256,
            chunk_hash: H256,
            previous_block_hash: H256,
            previous_cumulative_diff: U256,
            poa: LegacyPoaData,
            reward_address: IrysAddress,
            reward_amount: U256,
            miner_address: IrysAddress,
            timestamp: UnixTimestampMs,
            system_ledgers: Vec<SystemTransactionLedger>,
            data_ledgers: Vec<DataTransactionLedger>,
            evm_block_hash: B256,
            vdf_limiter_info: VDFLimiterInfo,
            oracle_irys_price: IrysTokenPrice,
            ema_irys_price: IrysTokenPrice,
            treasury: U256,
        }
        let h = mock_header();
        let legacy = LegacyHeaderSigningFields {
            height: h.height,
            diff: h.diff,
            cumulative_diff: h.cumulative_diff,
            solution_hash: h.solution_hash,
            last_diff_timestamp: h.last_diff_timestamp,
            previous_solution_hash: h.previous_solution_hash,
            last_epoch_hash: h.last_epoch_hash,
            chunk_hash: h.chunk_hash,
            previous_block_hash: h.previous_block_hash,
            previous_cumulative_diff: h.previous_cumulative_diff,
            poa: LegacyPoaData {
                partition_chunk_offset: h.poa.partition_chunk_offset,
                partition_hash: h.poa.partition_hash,
                chunk: h.poa.chunk.clone(),
                ledger_id: h.poa.ledger_id,
                tx_path: h.poa.tx_path.clone(),
                data_path: h.poa.data_path.clone(),
            },
            reward_address: h.reward_address,
            reward_amount: h.reward_amount,
            miner_address: h.miner_address,
            timestamp: h.timestamp,
            system_ledgers: h.system_ledgers.clone(),
            data_ledgers: h.data_ledgers.clone(),
            evm_block_hash: h.evm_block_hash,
            vdf_limiter_info: h.vdf_limiter_info.clone(),
            oracle_irys_price: h.oracle_irys_price,
            ema_irys_price: h.ema_irys_price,
            treasury: h.treasury,
        };
        let mut legacy_inner = Vec::new();
        legacy.encode(&mut legacy_inner);
        let mut expected = Vec::new();
        encode_rlp_version(legacy_inner, 1, &mut expected);

        let versioned = IrysBlockHeader::V1(h);
        let mut actual = Vec::new();
        versioned.encode_for_signing(&mut actual);
        assert_eq!(actual, expected);
        assert_eq!(versioned.signature_hash(), keccak256(expected).0);
    }

    #[test]
    fn tx_root_merklize_verify_tagged_hash_and_errors() {
        // Independent tagged-hash check for tx_entry_hash.
        let tx = receipt_tx(H256::from([1; 32]), 0x0102_0304_0506_0708);
        let ledger_id = 0x1122_3344_u32;
        let mut msg = Vec::with_capacity(85);
        msg.extend_from_slice(&ledger_id.to_be_bytes());
        msg.extend_from_slice(tx.id.as_bytes());
        msg.extend_from_slice(tx.data_root.0.as_bytes());
        msg.extend_from_slice(&tx.data_size.to_be_bytes());
        msg.extend_from_slice(&tx.prefix_size.to_be_bytes());
        msg.push(tx.metadata_format);
        assert_eq!(msg.len(), 85);
        assert_eq!(&msg[0..4], &[0x11, 0x22, 0x33, 0x44]);
        let tag_hash = crate::hash_sha256(irys_data_tree::TreeDomainTag::TxEntry.name().as_bytes());
        let mut preimage = Vec::with_capacity(64 + msg.len());
        preimage.extend_from_slice(&tag_hash);
        preimage.extend_from_slice(&tag_hash);
        preimage.extend_from_slice(&msg);
        assert_eq!(
            DataTransactionLedger::tx_entry_hash(ledger_id, &tx),
            H256(crate::hash_sha256(&preimage))
        );

        // Empty ledger yields H256::zero().
        assert_eq!(
            DataTransactionLedger::merklize_tx_root(0, &[], TX_ROOT_TEST_CHUNK_SIZE)
                .unwrap()
                .0,
            H256::zero()
        );
        assert_eq!(
            DataTransactionLedger::compute_tx_root(0, &[], TX_ROOT_TEST_CHUNK_SIZE).unwrap(),
            H256::zero()
        );

        // Path verification across 10 transactions.
        let mut ten = vec![DataTransactionHeader::default(); 10];
        for t in &mut ten {
            t.data_root = DataRoot(H256::from([3_u8; 32]));
            t.data_size = 64;
        }
        let (tx_root, proofs) =
            DataTransactionLedger::merklize_tx_root(0, &ten, TX_ROOT_TEST_CHUNK_SIZE).unwrap();
        let root = NotedRoot::<TxRootDomain>::from_header(tx_root.0);
        let mut offset = 0;
        for (i, proof) in proofs.into_iter().enumerate() {
            let entry = DataTransactionLedger::tx_root_entry(0, &ten[i], TX_ROOT_TEST_CHUNK_SIZE);
            let opened = verify_tx_root_proof_at_offset(
                &root,
                i,
                ten.len(),
                &NotedProof::from_block(proof.proof),
                &entry,
                offset,
            )
            .unwrap();
            assert_eq!(opened.start, offset);
            offset = opened.end;
        }
        assert_eq!(offset, 160);

        // Commits to prefix_size, metadata_format, data_root, and ledger_id; matches compute_tx_root.
        let a = receipt_tx(H256::from([1_u8; 32]), 256);
        let b = receipt_tx(H256::from([2_u8; 32]), 512);
        let c = receipt_tx(H256::from([3_u8; 32]), 300);
        let base_root = DataTransactionLedger::merklize_tx_root(
            0,
            &[a.clone(), b.clone()],
            TX_ROOT_TEST_CHUNK_SIZE,
        )
        .unwrap()
        .0;
        let mut b_prefix = b.clone();
        b_prefix.prefix_size += 1;
        assert_ne!(
            base_root,
            DataTransactionLedger::merklize_tx_root(
                0,
                &[a.clone(), b_prefix],
                TX_ROOT_TEST_CHUNK_SIZE
            )
            .unwrap()
            .0
        );
        let mut b_meta = b.clone();
        b_meta.metadata_format += 1;
        assert_ne!(
            base_root,
            DataTransactionLedger::merklize_tx_root(
                0,
                &[a.clone(), b_meta],
                TX_ROOT_TEST_CHUNK_SIZE
            )
            .unwrap()
            .0
        );
        assert_ne!(
            base_root,
            DataTransactionLedger::merklize_tx_root(
                0,
                &[receipt_tx(H256::from([9_u8; 32]), 256), b.clone()],
                TX_ROOT_TEST_CHUNK_SIZE
            )
            .unwrap()
            .0
        );
        assert_ne!(
            DataTransactionLedger::merklize_tx_root(
                0,
                std::slice::from_ref(&a),
                TX_ROOT_TEST_CHUNK_SIZE
            )
            .unwrap()
            .0,
            DataTransactionLedger::merklize_tx_root(
                1,
                std::slice::from_ref(&a),
                TX_ROOT_TEST_CHUNK_SIZE
            )
            .unwrap()
            .0
        );
        let all = [a, b, c];
        for n in 0..=all.len() {
            assert_eq!(
                DataTransactionLedger::compute_tx_root(1, &all[..n], TX_ROOT_TEST_CHUNK_SIZE)
                    .unwrap(),
                DataTransactionLedger::merklize_tx_root(1, &all[..n], TX_ROOT_TEST_CHUNK_SIZE)
                    .unwrap()
                    .0
            );
        }

        // Zero-size and chunk-range overflow diagnostics.
        assert_eq!(
            DataTransactionLedger::merklize_tx_root(
                0,
                &[receipt_tx(H256::from([1; 32]), 0)],
                TX_ROOT_TEST_CHUNK_SIZE
            )
            .unwrap_err(),
            NotedError::DataSizeZero
        );
        let overflow_txs = [
            receipt_tx(H256::from([1; 32]), u64::MAX),
            receipt_tx(H256::from([2; 32]), 1),
        ];
        let expected_err = NotedError::ChunkRangeOverflow {
            start: u64::MAX,
            width: 1,
        };
        assert_eq!(
            DataTransactionLedger::merklize_tx_root(0, &overflow_txs, 1).unwrap_err(),
            expected_err
        );
        assert_eq!(
            DataTransactionLedger::compute_tx_root(0, &overflow_txs, 1).unwrap_err(),
            expected_err
        );
    }

    #[test]
    fn order_transactions_and_ledger_tx_ids_validation() {
        let id = H256::random();
        let extra = H256::random();

        // Extra data tx rejected.
        let hdr = header_with_ledgers(vec![id], vec![]);
        let err = SealedBlock::order_transactions(
            &hdr,
            vec![data_tx_with_id(id), data_tx_with_id(extra)],
            vec![],
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains(&format!("{extra:?}")), "{err}");

        // Extra commitment tx rejected.
        let mut sys_hdr = IrysBlockHeader::default();
        sys_hdr.data_ledgers = vec![];
        sys_hdr.system_ledgers = vec![SystemTransactionLedger {
            ledger_id: SystemLedger::Commitment.into(),
            tx_ids: H256List(vec![id]),
        }];
        let mut c1 = CommitmentTransaction::default();
        c1.set_id(id);
        let mut c2 = CommitmentTransaction::default();
        c2.set_id(extra);
        let err = SealedBlock::order_transactions(&sys_hdr, vec![], vec![c1, c2])
            .unwrap_err()
            .to_string();
        assert!(err.contains(&format!("{extra:?}")), "{err}");

        // Duplicate data ledger rejected.
        let mut dup_data = IrysBlockHeader::default();
        dup_data.data_ledgers = vec![
            DataTransactionLedger {
                ledger_id: DataLedger::Publish.into(),
                tx_ids: H256List(vec![id]),
                ..Default::default()
            },
            DataTransactionLedger {
                ledger_id: DataLedger::Publish.into(),
                ..Default::default()
            },
        ];
        dup_data.system_ledgers = vec![];
        let err = SealedBlock::order_transactions(&dup_data, vec![data_tx_with_id(id)], vec![])
            .unwrap_err()
            .to_string();
        assert!(err.contains("duplicate Publish data ledger"), "{err}");

        // Duplicate system ledger rejected.
        let mut dup_sys = IrysBlockHeader::default();
        dup_sys.data_ledgers = vec![];
        dup_sys.system_ledgers = vec![
            SystemTransactionLedger {
                ledger_id: SystemLedger::Commitment.into(),
                tx_ids: H256List(vec![]),
            },
            SystemTransactionLedger {
                ledger_id: SystemLedger::Commitment.into(),
                tx_ids: H256List(vec![]),
            },
        ];
        let err = SealedBlock::order_transactions(&dup_sys, vec![], vec![])
            .unwrap_err()
            .to_string();
        assert!(err.contains("duplicate Commitment system ledger"), "{err}");

        // Tx repeated within a ledger rejected (with or without cross-ledger appearance).
        for pub_ids in [vec![id], vec![]] {
            let h = header_with_ledgers(pub_ids, vec![id, id]);
            let err = SealedBlock::order_transactions(&h, vec![data_tx_with_id(id)], vec![])
                .unwrap_err()
                .to_string();
            assert!(err.contains("repeats tx"), "{err}");
        }

        // Cross-ledger tx (one entry per ledger) allowed.
        let cross = header_with_ledgers(vec![id], vec![id]);
        let ordered =
            SealedBlock::order_transactions(&cross, vec![data_tx_with_id(id)], vec![]).unwrap();
        assert_eq!(ordered.get_ledger_txs(DataLedger::Publish).len(), 1);
        assert_eq!(ordered.get_ledger_txs(DataLedger::Submit).len(), 1);

        // get_data_ledger_tx_ids: valid, unknown ledger id 99, duplicate Publish.
        let mut h = IrysBlockHeader::default();
        h.data_ledgers = vec![DataTransactionLedger {
            ledger_id: DataLedger::Publish.into(),
            tx_ids: H256List(vec![id]),
            ..Default::default()
        }];
        assert_eq!(h.get_data_ledger_tx_ids().unwrap().len(), 1);
        h.data_ledgers.push(DataTransactionLedger {
            ledger_id: 99,
            ..Default::default()
        });
        assert!(
            h.get_data_ledger_tx_ids()
                .unwrap_err()
                .to_string()
                .contains("unknown data ledger id 99")
        );
        h.data_ledgers[1].ledger_id = DataLedger::Publish.into();
        assert!(
            h.get_data_ledger_tx_ids()
                .unwrap_err()
                .to_string()
                .contains("duplicate Publish data ledger")
        );
    }

    #[test]
    fn ledger_vec_indexing_and_mock_header_defaults() {
        let mut ledgers: Vec<_> = DataLedger::ALL
            .into_iter()
            .enumerate()
            .map(|(i, l)| DataTransactionLedger {
                ledger_id: l.into(),
                total_chunks: ((i + 1) * 100) as u64,
                ..Default::default()
            })
            .collect();
        for (i, l) in DataLedger::ALL.into_iter().enumerate() {
            assert_eq!(ledgers[l].total_chunks, ((i + 1) * 100) as u64);
        }
        ledgers[DataLedger::OneYear].total_chunks = 999;
        assert_eq!(ledgers[DataLedger::OneYear].total_chunks, 999);

        let items: Vec<_> = DataLedger::ALL
            .into_iter()
            .enumerate()
            .map(|(i, ledger)| LedgerIndexItem {
                ledger,
                total_chunks: ((i + 1) * 10) as u64,
                tx_root: H256::random(),
            })
            .collect();
        for (i, l) in DataLedger::ALL.into_iter().enumerate() {
            assert_eq!(items[l].total_chunks, ((i + 1) * 10) as u64);
        }

        let header = IrysBlockHeader::new_mock_header();
        assert_eq!(header.data_ledgers.len(), 2);
        assert_eq!(header.data_ledgers[0].ledger_id, DataLedger::Publish as u32);
        assert_eq!(header.data_ledgers[1].ledger_id, DataLedger::Submit as u32);
    }

    #[test]
    #[should_panic(expected = "No transaction ledger found")]
    fn test_vec_data_transaction_ledger_index_missing_ledger_panics() {
        let ledgers = vec![DataTransactionLedger {
            ledger_id: DataLedger::Publish.into(),
            ..Default::default()
        }];
        let _ = &ledgers[DataLedger::OneYear];
    }

    #[test]
    #[should_panic(expected = "No ledger index item found")]
    fn test_vec_ledger_index_item_missing_ledger_panics() {
        let items = vec![LedgerIndexItem {
            ledger: DataLedger::Publish,
            total_chunks: 10,
            tx_root: H256::zero(),
        }];
        let _ = &items[DataLedger::OneYear];
    }
}
