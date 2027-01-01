//! Contains a common set of types used across all of the `irys-chain` modules.
//!
//! This module implements a single location where these types are managed,
//! making them easy to reference and maintain.
use crate::block_production::SolutionContext;
use crate::hardfork_config::{Activation, Delta};
use crate::header_commitment::{HeaderCommitment, block_signature_digest};
use crate::storage_pricing::{Amount, phantoms::IrysPrice, phantoms::Usd};
use crate::versioning::{
    VersionDiscriminant, VersioningError, compact_with_discriminant, split_discriminant,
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
use crate::{IrysTransactionCommon as _, encode_rlp_version};

use crate::versioning::impl_integer_tagged;
use alloy_primitives::map::foldhash::HashSet;
use alloy_primitives::{B256, ChainId, TxHash, keccak256};
use alloy_rlp::{Encodable as _, RlpDecodable, RlpEncodable};
use derive_more::Display;
pub use irys_data_tree::checked_tx_chunk_count;
use irys_data_tree::{
    TxRootDomain, TxRootEntry, TxRootError, TxRootLeaf, TxRootPath, TxRootTree, TxRootVerifyError,
    verify_tx_root_path,
};

#[cfg(feature = "db")]
use reth_db::DatabaseError;
#[cfg(feature = "db")]
use reth_db::table::{Decode, Encode};
use reth_primitives_traits::Header;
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

/// A version 2 header is outside a bound that full validation also enforces.
///
/// This is not a validation error and it is not an invalid signature.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum V2AdmissionError {
    #[error("version 2 header is outside an admission bound: {0}")]
    Bound(&'static str),
}

fn ledger_ids_are(ledgers: &[DataTransactionLedger], expected: &[DataLedger]) -> bool {
    ledgers.len() == expected.len()
        && ledgers
            .iter()
            .zip(expected)
            .all(|(ledger, expected)| ledger.ledger_id == expected.get_id())
}

fn count_exceeds(len: usize, max: u64) -> bool {
    !u64::try_from(len).is_ok_and(|count| count <= max)
}

/// Validation accepts a step list only when it is non-empty and no longer
/// than `global_step_number`.
fn vdf_steps_are_within_global_step(global_step_number: u64, step_count: usize) -> bool {
    u64::try_from(step_count).is_ok_and(|count| count > 0 && count <= global_step_number)
}

/// A noted transaction path is at most 32 sibling steps of 40 bytes
/// (32-byte sibling hash plus 8-byte `u64` subtree width; tx count is a `u32`).
/// A single-transaction block has depth 0 (0 bytes).
pub fn max_tx_path_len() -> usize {
    32 * (32 + size_of::<u64>())
}

impl IrysBlockHeader {
    /// The digest that the miner signs.
    ///
    /// Version 1 signs the Keccak-256 hash of the RLP header, which contains
    /// the PoA chunk. Version 2 signs a tagged hash of its block hash.
    pub fn signing_digest(&self, chain_id: ChainId) -> [u8; 32] {
        match self {
            Self::V1(header) => version_1_signing_digest(header),
            Self::V2(header) => {
                block_signature_digest(&HeaderCommitment::new(header, chain_id).block_hash())
            }
        }
    }

    /// The block hash that the header fields require. The stored `block_hash`
    /// is not an input.
    ///
    /// Version 1 hashes the signature, so the header must be signed first.
    /// Version 2 hashes the fields and does not read the signature.
    pub fn compute_block_hash(&self, chain_id: ChainId) -> BlockHash {
        match self {
            Self::V1(header) => H256(keccak256(header.signature.as_bytes()).0),
            Self::V2(header) => HeaderCommitment::new(header, chain_id).block_hash(),
        }
    }

    /// Create a new mock header wrapped in the versioned wrapper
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

    /// Check the block hash against the header fields, and the signature
    /// against `miner_address`.
    ///
    /// `chain_id` comes from the consensus config. Version 2 commits to it, so
    /// a header of another chain is not valid here. Version 1 does not use it.
    pub fn is_signature_valid(&self, chain_id: ChainId) -> bool {
        let expected_block_hash = self.compute_block_hash(chain_id);
        if self.block_hash != expected_block_hash {
            return false;
        }
        let digest = match self {
            Self::V1(header) => version_1_signing_digest(header),
            Self::V2(_) => block_signature_digest(&expected_block_hash),
        };
        self.signature
            .validate_signature(digest, self.miner_address)
    }

    /// A version 2 capacity header has no chunk. Every other header carries one.
    pub fn poa_chunk_required(&self) -> bool {
        match self {
            Self::V1(_) => true,
            Self::V2(header) => header.poa.tx_path.is_some() || header.poa.data_path.is_some(),
        }
    }

    /// Validate the signature and the PoA chunk carried by a full header.
    ///
    /// Version 1 signs the chunk bytes directly. The version 2 block hash does
    /// not cover a data chunk; `chunk_hash` and `solution_hash` commit to it.
    /// This check binds a supplied data chunk to `chunk_hash`. A version 2
    /// capacity header has no paths and no chunk. Receipt verification can use
    /// [`Self::is_signature_valid`] when a version 2 header has no chunk.
    ///
    /// The chain id and the chunk size both come from `consensus`. One value
    /// keeps those two `u64`s from being swapped.
    pub fn is_signature_and_poa_chunk_valid(&self, consensus: &crate::ConsensusConfig) -> bool {
        // A version 2 header can carry more ledgers, ids, or proofs than
        // validation allows. The block hash reads every proof group. Refuse
        // that work before the hash. The bounds are the ones validation
        // enforces, so a block validation accepts is not refused here.
        if self.check_v2_admission_bounds(consensus).is_err() {
            return false;
        }
        // Presence and length are known from the parsed header. Check them
        // before the commitment hash and the signature recovery.
        if let Self::V2(_) = self {
            let chunk_required = self.poa_chunk_required();
            match &self.poa.chunk {
                // A capacity header carries no chunk. A data header carries one.
                Some(_) if !chunk_required => return false,
                None if chunk_required => return false,
                Some(chunk) if count_exceeds(chunk.len(), consensus.chunk_size) => return false,
                Some(_) | None => {}
            }
        }
        if !self.is_signature_valid(consensus.chain_id) {
            return false;
        }
        let Self::V2(_) = self else {
            return true;
        };
        let Some(chunk) = &self.poa.chunk else {
            return true;
        };
        H256::from(crate::hash_sha256(chunk.as_ref())) == self.chunk_hash
    }

    /// Structural limits full validation already enforces, applied before the
    /// version 2 block hash reads every proof group, path, and checkpoint.
    ///
    /// The parent epoch is not available here. Admission therefore allows both
    /// data-ledger shapes validation can accept, and it does not check the
    /// stake-clamped `required_proof_count`. An epoch boundary carries at most
    /// one per-block commitment list from each ordinary block in the epoch.
    /// Height 0 is that boundary too: genesis is version 1, so this check does
    /// not see a genesis header. Proof caps use the same hardfork accessors as
    /// validation, at this header's timestamp.
    ///
    /// A version 1 header returns `Ok`. Its bounds are not these rules.
    pub fn check_v2_admission_bounds(
        &self,
        consensus: &crate::ConsensusConfig,
    ) -> Result<(), V2AdmissionError> {
        if !matches!(self, Self::V2(_)) {
            return Ok(());
        }
        // The mining hash reads every path byte. Validation rejects a
        // transaction path above `max_tx_path_len()` (at most 32 40-byte
        // sibling steps), and a data path above the longest chunk path, before
        // it uses the bytes.
        if let Some(path) = &self.poa.tx_path
            && path.len() > max_tx_path_len()
        {
            return Err(V2AdmissionError::Bound("transaction path"));
        }
        if let Some(path) = &self.poa.data_path
            && path.len() > irys_data_tree::max_chunk_path_len()
        {
            return Err(V2AdmissionError::Bound("data path"));
        }
        // Validation compares only the last step with this count. A longer
        // list cannot pass.
        if self.vdf_limiter_info.last_step_checkpoints.len()
            > consensus.vdf.num_checkpoints_in_vdf_step
        {
            return Err(V2AdmissionError::Bound("last step checkpoints"));
        }
        // Validation rejects an empty step list, and a list longer than
        // `global_step_number`, before it trusts the header. The same rule
        // here keeps that work out of the commitment hash.
        if !vdf_steps_are_within_global_step(
            self.vdf_limiter_info.global_step_number,
            self.vdf_limiter_info.steps.len(),
        ) {
            return Err(V2AdmissionError::Bound("vdf steps"));
        }
        if self.system_ledgers.len() > SystemLedger::ALL.len() {
            return Err(V2AdmissionError::Bound("system ledgers"));
        }
        let mut prev_ledger_id: Option<u32> = None;
        for ledger in &self.system_ledgers {
            if SystemLedger::try_from(ledger.ledger_id).is_err() {
                return Err(V2AdmissionError::Bound("system ledger id"));
            }
            if ledger.tx_ids.is_empty() {
                return Err(V2AdmissionError::Bound("system ledger transactions"));
            }
            if let Some(prev) = prev_ledger_id {
                if ledger.ledger_id == prev {
                    return Err(V2AdmissionError::Bound("duplicate system ledger"));
                }
                if ledger.ledger_id < prev {
                    return Err(V2AdmissionError::Bound("system ledger order"));
                }
            }
            prev_ledger_id = Some(ledger.ledger_id);
        }
        // An epoch block can hold one capped list from each ordinary block
        // since the previous epoch, and no more. Validation requires that
        // snapshot. Height 0 is an epoch boundary. Genesis is version 1, so a
        // version 2 header here uses the same ceiling.
        let per_block = consensus.mempool.max_commitment_txs_per_block;
        let cap = if self
            .height
            .is_multiple_of(consensus.epoch.num_blocks_in_epoch)
        {
            per_block.saturating_mul(consensus.epoch.num_blocks_in_epoch.saturating_sub(1))
        } else {
            per_block
        };
        let commitment_ids = self
            .system_ledgers
            .iter()
            .find(|ledger| ledger.ledger_id == SystemLedger::Commitment.get_id())
            .map(|ledger| ledger.tx_ids.len())
            .unwrap_or(0);
        if count_exceeds(commitment_ids, cap) {
            return Err(V2AdmissionError::Bound("commitment transactions"));
        }
        // Publish followed by Submit, or the full ledger list. The parent
        // epoch's cascade state picks one. Both are valid shapes.
        if !self.has_valid_data_ledger_shape() {
            return Err(V2AdmissionError::Bound("data ledgers"));
        }

        let publish = &self.data_ledgers[0];
        if count_exceeds(
            publish.tx_ids.len(),
            consensus.mempool.max_publish_txs_per_block,
        ) {
            return Err(V2AdmissionError::Bound("publish transactions"));
        }
        let mut term_ids = 0_u64;
        for ledger in &self.data_ledgers[1..] {
            if ledger.proofs.is_some() || ledger.required_proof_count.is_some() {
                return Err(V2AdmissionError::Bound("term ledger proofs"));
            }
            let count = u64::try_from(ledger.tx_ids.len()).unwrap_or(u64::MAX);
            term_ids = match term_ids.checked_add(count) {
                Some(sum) => sum,
                None => return Err(V2AdmissionError::Bound("term transactions")),
            };
        }
        if term_ids > consensus.mempool.max_data_txs_per_block {
            return Err(V2AdmissionError::Bound("term transactions"));
        }

        let timestamp = self.timestamp_secs();
        let max_per_tx = usize::from(consensus.hardforks.max_ingress_proofs_per_tx_at(timestamp));
        let max_per_block = usize::from(
            consensus
                .hardforks
                .max_ingress_proofs_per_block_at(timestamp),
        );
        match &publish.proofs {
            None => {
                if !publish.tx_ids.is_empty() {
                    return Err(V2AdmissionError::Bound("publish proofs"));
                }
            }
            Some(proofs) => {
                if publish.tx_ids.is_empty() || proofs.len() != publish.tx_ids.len() {
                    return Err(V2AdmissionError::Bound("publish proofs"));
                }
                let mut total = 0_usize;
                for group in proofs.iter() {
                    if group.is_empty() || group.len() > max_per_tx {
                        return Err(V2AdmissionError::Bound("publish proofs"));
                    }
                    total = total.saturating_add(group.len());
                    if total > max_per_block {
                        return Err(V2AdmissionError::Bound("publish proofs"));
                    }
                }
            }
        }
        Ok(())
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
        self.data_ledger(ledger)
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
) -> Result<u64, TxRootError> {
    txs.iter().try_fold(0_u64, |total, tx| {
        let count = checked_tx_chunk_count(tx.data_size, chunk_size)?;
        total
            .checked_add(count)
            .ok_or(TxRootError::ChunkRangeOverflow {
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
) -> Result<u64, TxRootError> {
    let added = calculate_chunks_added(txs, chunk_size)?;
    parent_total
        .checked_add(added)
        .ok_or(TxRootError::ChunkRangeOverflow {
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

        // Find or create the Commitment system ledger, preserving strictly
        // ascending `ledger_id` order.
        let id: u32 = SystemLedger::Commitment.into();
        let ledger_idx = self.system_ledgers.iter().position(|e| e.ledger_id == id);
        let ledger = match ledger_idx {
            Some(i) => &mut self.system_ledgers[i],
            None => {
                let pos = self.system_ledgers.partition_point(|e| e.ledger_id < id);
                self.system_ledgers.insert(
                    pos,
                    SystemTransactionLedger {
                        ledger_id: id,
                        tx_ids: H256List::new(),
                    },
                );
                &mut self.system_ledgers[pos]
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

/// Stores deserialized fields from a JSON formatted Irys block header.
///
/// Both header versions use these fields. This type has no RLP or `Signable`
/// implementation: [`IrysBlockHeader`] dereferences to it, so a version 2
/// header would get the version 1 preimage.
#[derive(Clone, Debug, Default, Eq, Serialize, Deserialize, PartialEq, Compact)]
#[cfg_attr(feature = "arbitrary", derive(arbitrary::Arbitrary))]
#[serde(rename_all = "camelCase")]
pub struct IrysBlockHeaderV1 {
    /// The block identifier. See [`IrysBlockHeader::compute_block_hash`].
    pub block_hash: BlockHash,

    /// The block signature. See [`IrysBlockHeader::signing_digest`].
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
    /// block hash does not cover the raw chunk bytes, but this hash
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

/// The version 1 signing preimage.
///
/// Deployed blocks sign this exact encoding, so the fields and their order
/// cannot change. It contains the PoA chunk bytes. It omits the signature and
/// the block hash, which is the hash of the signature.
#[derive(RlpEncodable)]
struct Version1SigningFields<'a> {
    height: &'a u64,
    diff: &'a U256,
    cumulative_diff: &'a U256,
    solution_hash: &'a H256,
    last_diff_timestamp: &'a UnixTimestampMs,
    previous_solution_hash: &'a H256,
    last_epoch_hash: &'a H256,
    chunk_hash: &'a H256,
    previous_block_hash: &'a H256,
    previous_cumulative_diff: &'a U256,
    poa: &'a PoaData,
    reward_address: &'a IrysAddress,
    reward_amount: &'a U256,
    miner_address: &'a IrysAddress,
    timestamp: &'a UnixTimestampMs,
    system_ledgers: &'a Vec<SystemTransactionLedger>,
    data_ledgers: &'a Vec<DataTransactionLedger>,
    evm_block_hash: &'a B256,
    vdf_limiter_info: &'a VDFLimiterInfo,
    oracle_irys_price: &'a IrysTokenPrice,
    ema_irys_price: &'a IrysTokenPrice,
    treasury: &'a U256,
}

impl IrysBlockHeaderV1 {
    /// Version 1 signature preimage.
    ///
    /// The PoA chunk is included. The signature and the block hash are not.
    pub fn signing_preimage(&self) -> Vec<u8> {
        let Self {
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
        } = self;
        let mut fields = Vec::new();
        Version1SigningFields {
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
        }
        .encode(&mut fields);
        let mut preimage = Vec::new();
        // The version 1 RLP preimage uses discriminant 1. The body type has no
        // version constant: a version 2 header uses the same body.
        encode_rlp_version(fields, 1, &mut preimage);
        preimage
    }
}

fn version_1_signing_digest(header: &IrysBlockHeaderV1) -> [u8; 32] {
    keccak256(header.signing_preimage()).0
}

pub type IrysTokenPrice = Amount<(IrysPrice, Usd)>;

#[cfg(feature = "test-utils")]
thread_local! {
    static DATA_LEDGER_TX_ID_MAPS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(feature = "test-utils")]
fn note_data_ledger_tx_id_map() {
    DATA_LEDGER_TX_ID_MAPS.with(|count| count.set(count.get().saturating_add(1)));
}

#[cfg(feature = "test-utils")]
pub fn reset_data_ledger_tx_id_map_count() {
    DATA_LEDGER_TX_ID_MAPS.with(|count| count.set(0));
}

#[cfg(feature = "test-utils")]
pub fn data_ledger_tx_id_map_count() -> u64 {
    DATA_LEDGER_TX_ID_MAPS.with(std::cell::Cell::get)
}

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
        #[cfg(feature = "test-utils")]
        note_data_ledger_tx_id_map();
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

    /// Return the header's entry for `ledger`, if present.
    pub fn data_ledger(&self, ledger: DataLedger) -> Option<&DataTransactionLedger> {
        self.data_ledgers
            .iter()
            .find(|dl| dl.ledger_id == u32::from(ledger))
    }

    /// Whether `data_ledgers` matches one of the two protocol shapes:
    /// `[Publish, Submit]` (pre-Cascade) or `DataLedger::ALL` (post-Cascade).
    pub fn has_valid_data_ledger_shape(&self) -> bool {
        const PRE_CASCADE: [DataLedger; 2] = [DataLedger::Publish, DataLedger::Submit];
        ledger_ids_are(&self.data_ledgers, &PRE_CASCADE)
            || ledger_ids_are(&self.data_ledgers, &DataLedger::ALL)
    }

    /// Returns the transaction IDs for a specific data ledger in their original order
    pub fn get_data_ledger_tx_ids_ordered(&self, ledger_id: DataLedger) -> Option<&[H256]> {
        self.data_ledger(ledger_id).map(|l| l.tx_ids.0.as_slice())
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
    /// block hash does not cover them; `IrysBlockHeaderV1::chunk_hash` and
    /// `IrysBlockHeaderV1::solution_hash` commit to them.
    pub chunk: Option<Base64>,
    pub ledger_id: Option<u32>,
    pub tx_path: Option<Base64>,
    pub data_path: Option<Base64>,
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
    /// `TxRootTree` proof bytes for this transaction.
    pub proof: Vec<u8>,
}

/// Verify one transaction-root proof against its complete entry.
///
/// Returns `(block_chunk_range, total_width)` derived from the Merkle sum tree proof.
pub fn verify_tx_root_proof(
    tx_root: &irys_data_tree::TxRoot<TxRootDomain>,
    leaf_index: usize,
    leaf_count: usize,
    tx_path: &TxRootPath<TxRootDomain>,
    entry: &TxRootEntry,
) -> Result<(std::ops::Range<u64>, u64), TxRootVerifyError> {
    verify_tx_root_path(tx_root, leaf_index, leaf_count, tx_path, entry)
}

/// Verify one transaction-root proof and require its range to start at a trusted offset.
pub fn verify_tx_root_proof_at_offset(
    tx_root: &irys_data_tree::TxRoot<TxRootDomain>,
    leaf_index: usize,
    leaf_count: usize,
    tx_path: &TxRootPath<TxRootDomain>,
    entry: &TxRootEntry,
    block_chunk_offset: u64,
) -> Result<(std::ops::Range<u64>, u64), TxRootVerifyError> {
    let (opened, total_width) =
        verify_tx_root_proof(tx_root, leaf_index, leaf_count, tx_path, entry)?;
    if opened.start != block_chunk_offset {
        return Err(TxRootVerifyError::StartMismatch {
            expected: block_chunk_offset,
            actual: opened.start,
        });
    }
    Ok((opened, total_width))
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
    /// Root of the `TxRootTree` built from the ledger transaction leaves.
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

    /// Hash the `tx_root` leaves of a ledger, in transaction order.
    pub fn tx_root_leaves(
        ledger_id: u32,
        data_txs: &[DataTransactionHeader],
        chunk_size: u64,
    ) -> Result<Vec<TxRootLeaf>, TxRootError> {
        let entries = Self::tx_root_entries(ledger_id, data_txs, chunk_size);
        TxRootLeaf::from_entries::<TxRootDomain>(&entries)
            .map_err(|err| Self::map_tx_root_overflow(err, data_txs, chunk_size))
    }

    /// Compute a ledger `tx_root` and all transaction paths.
    ///
    /// Leaves use transaction order and positive subtree chunk widths. An empty
    /// ledger keeps the protocol value `H256::zero()`. Geometry is checked per
    /// entry, so an empty list accepts `chunk_size` 0.
    pub fn merklize_tx_root(
        ledger_id: u32,
        data_txs: &[DataTransactionHeader],
        chunk_size: u64,
    ) -> Result<(H256, Vec<TxRootProof>), TxRootError> {
        let entries = Self::tx_root_entries(ledger_id, data_txs, chunk_size);
        let tree = TxRootTree::<TxRootDomain>::from_entries(&entries)
            .map_err(|err| Self::map_tx_root_overflow(err, data_txs, chunk_size))?;
        let mut proofs = Vec::with_capacity(data_txs.len());
        let mut end = 0_u64;
        for (leaf_index, tx) in data_txs.iter().enumerate() {
            let chunk_count = checked_tx_chunk_count(tx.data_size, chunk_size)?;
            end = end
                .checked_add(chunk_count)
                .ok_or(TxRootError::ChunkRangeOverflow {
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

    /// Compute a ledger `tx_root` and its total chunk width without transaction paths.
    ///
    /// Geometry is checked per entry. An empty list accepts `chunk_size` 0 and returns
    /// `(H256::zero(), 0)`.
    pub fn compute_tx_root_and_width(
        ledger_id: u32,
        data_txs: &[DataTransactionHeader],
        chunk_size: u64,
    ) -> Result<(H256, u64), TxRootError> {
        let entries = Self::tx_root_entries(ledger_id, data_txs, chunk_size);
        let tree = TxRootTree::<TxRootDomain>::from_entries(&entries)
            .map_err(|err| Self::map_tx_root_overflow(err, data_txs, chunk_size))?;
        Ok((H256(*tree.root().as_bytes()), tree.total_width()))
    }

    /// Compute a ledger `tx_root` without transaction paths.
    ///
    /// Geometry is checked per entry. An empty list accepts `chunk_size` 0.
    pub fn compute_tx_root(
        ledger_id: u32,
        data_txs: &[DataTransactionHeader],
        chunk_size: u64,
    ) -> Result<H256, TxRootError> {
        let (root, _) = Self::compute_tx_root_and_width(ledger_id, data_txs, chunk_size)?;
        Ok(root)
    }

    fn map_tx_root_overflow(
        err: TxRootError,
        data_txs: &[DataTransactionHeader],
        chunk_size: u64,
    ) -> TxRootError {
        if !matches!(err, TxRootError::OffsetOverflow { .. }) {
            return err;
        }
        let mut start = 0_u64;
        for tx in data_txs {
            let Ok(width) = checked_tx_chunk_count(tx.data_size, chunk_size) else {
                break;
            };
            match start.checked_add(width) {
                Some(end) => start = end,
                None => return TxRootError::ChunkRangeOverflow { start, width },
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
    /// `chain_id` comes from the consensus config. See
    /// [`IrysBlockHeader::is_signature_valid`].
    ///
    /// A version 2 capacity header has no chunk. A supplied chunk is refused
    /// before the signature check. A version 2 data header that carries
    /// `poa.chunk` must have `sha256(chunk) == chunk_hash`. Version 1 signs
    /// those bytes in its RLP preimage. A version 2 header with no chunk is
    /// not checked here.
    pub fn new(
        header: impl Into<Arc<IrysBlockHeader>>,
        body: BlockBody,
        chain_id: ChainId,
    ) -> eyre::Result<Self> {
        let header: Arc<IrysBlockHeader> = header.into();
        if !header.poa_chunk_required() && header.poa.chunk.is_some() {
            eyre::bail!(
                "version 2 capacity header must not carry a chunk, block hash {:?}",
                header.block_hash
            );
        }
        eyre::ensure!(
            header.is_signature_valid(chain_id),
            "Invalid block signature for block hash {:?}",
            header.block_hash
        );
        if let IrysBlockHeader::V2(_) = header.as_ref()
            && let Some(chunk) = header.poa.chunk.as_ref()
        {
            let got = H256(crate::hash_sha256(chunk.as_ref()));
            eyre::ensure!(
                got == header.chunk_hash,
                "version 2 PoA chunk hash {got:?} does not match chunk_hash {:?}",
                header.chunk_hash
            );
        }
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
    use super::{DataLedger as DL, DataTransactionLedger as Dtl, V2AdmissionError::Bound, *};
    use crate::ingress::{IngressProof, IngressProofV2};
    use crate::{Config, DataRoot, DataTransactionHeaderV1, NodeConfig};
    use alloy_primitives::{Signature, keccak256};
    use alloy_rlp::Decodable;
    use irys_data_tree::{TxRoot as TypedTxRoot, TxRootDomain, TxRootError, TxRootPath};
    use rand::{Rng as _, SeedableRng as _, rngs::StdRng};
    use zerocopy::IntoBytes as _;

    const CHUNK_SZ: u64 = 4;
    const CHAIN_ID: ChainId = 1270;

    fn mock_header() -> IrysBlockHeaderV1 {
        IrysBlockHeaderV1::new_mock_header()
    }

    fn tx_with(id: H256, data_size: u64) -> DataTransactionHeader {
        let mut tx = DataTransactionHeader::default();
        tx.id = id;
        tx.data_size = data_size;
        tx
    }

    fn receipt_tx(root_byte: u8, data_size: u64) -> DataTransactionHeader {
        DataTransactionHeader::V1(crate::DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1 {
                id: H256::from([0x55; 32]),
                data_root: DataRoot(H256::from([root_byte; 32])),
                prefix_size: 7,
                data_size,
                metadata_format: 3,
                ..Default::default()
            },
            metadata: crate::DataTransactionMetadata::new(),
        })
    }

    fn header_with_ledgers(publish: Vec<H256>, submit: Vec<H256>) -> IrysBlockHeader {
        let mut h = IrysBlockHeader::default();
        h.data_ledgers = vec![
            Dtl {
                ledger_id: DL::Publish.into(),
                tx_ids: H256List(publish),
                ..Default::default()
            },
            Dtl {
                ledger_id: DL::Submit.into(),
                tx_ids: H256List(submit),
                ..Default::default()
            },
        ];
        h.system_ledgers = vec![];
        h
    }

    fn rlp_rt<T: alloy_rlp::Encodable + Decodable + PartialEq + fmt::Debug>(val: &T) {
        let mut buf = Vec::new();
        val.encode(&mut buf);
        assert_eq!(T::decode(&mut buf.as_slice()).unwrap(), *val);
    }

    fn compact_rt<T: Compact + PartialEq + fmt::Debug>(val: &T) -> T {
        let mut buf = Vec::new();
        val.to_compact(&mut buf);
        assert!(!buf.is_empty());
        let (dec, rest) = T::from_compact(&buf, buf.len());
        assert!(rest.is_empty());
        assert_eq!(&dec, val);
        dec
    }

    fn assert_u64_max_json<T: Serialize + serde::de::DeserializeOwned>(
        val: &T,
        key: &str,
        get: fn(&T) -> u64,
    ) {
        let json = serde_json::to_string(val).unwrap();
        assert!(json.contains(&format!("\"{key}\":\"{}\"", u64::MAX)));
        assert_eq!(get(&serde_json::from_str::<T>(&json).unwrap()), u64::MAX);
    }

    fn ids(count: u64) -> H256List {
        H256List((1..=count).map(H256::from_low_u64_be).collect())
    }

    fn proof_groups(sizes: &[usize]) -> Option<IngressProofsList> {
        let p = IngressProof::default().to_block_proof();
        Some(IngressProofsList(
            sizes.iter().map(|&n| vec![p.clone(); n]).collect(),
        ))
    }

    fn set_pub(h: &mut IrysBlockHeaderV1, txs: u64, groups: &[usize]) {
        h.data_ledgers[0].tx_ids = ids(txs);
        h.data_ledgers[0].proofs = proof_groups(groups);
    }

    fn commit_ledger(count: u64) -> SystemTransactionLedger {
        SystemTransactionLedger {
            ledger_id: SystemLedger::Commitment.get_id(),
            tx_ids: ids(count),
        }
    }

    fn add_term_ledgers(h: &mut IrysBlockHeaderV1) {
        for l in [DL::OneYear, DL::ThirtyDay] {
            let mut d = h.data_ledgers[1].clone();
            d.ledger_id = l.get_id();
            d.proofs = None;
            d.required_proof_count = None;
            h.data_ledgers.push(d);
        }
    }

    fn set_data_poa(h: &mut IrysBlockHeaderV1, chunk: Vec<u8>) {
        h.poa.ledger_id = Some(DL::Publish.into());
        h.poa.tx_path = Some(Base64(vec![1; 16]));
        h.poa.data_path = Some(Base64(vec![2; 16]));
        h.chunk_hash = H256(crate::hash_sha256(&chunk));
        h.poa.chunk = Some(Base64(chunk));
    }

    fn unbound_v2(edit: impl FnOnce(&mut IrysBlockHeaderV1)) -> IrysBlockHeader {
        let mut h = mock_header();
        h.height = 1;
        // Admission refuses an empty step list; callers replacing `steps` must
        // set `global_step_number` to at least that length.
        h.vdf_limiter_info.global_step_number = 1;
        h.vdf_limiter_info.steps = H256List(vec![H256::zero()]);
        edit(&mut h);
        IrysBlockHeader::V2(h)
    }

    fn signed_v2(cfg: &Config, edit: impl FnOnce(&mut IrysBlockHeaderV1)) -> IrysBlockHeader {
        let mut h = unbound_v2(|inner| {
            edit(inner);
            // A version 2 capacity header carries no chunk. Callers that set
            // both paths keep their data chunk.
            if inner.poa.tx_path.is_none() && inner.poa.data_path.is_none() {
                inner.poa.chunk = None;
                inner.poa.ledger_id = None;
            }
        });
        cfg.irys_signer().sign_block_header(&mut h).unwrap();
        assert!(h.is_signature_valid(cfg.consensus.chain_id));
        h
    }

    /// Admission after signing. Counters ignore the hashes `sign` already did.
    fn groups_hashed(h: &IrysBlockHeader, c: &crate::ConsensusConfig) -> (bool, u64) {
        crate::reset_ingress_proof_group_hash_count();
        (
            h.is_signature_and_poa_chunk_valid(c),
            crate::ingress_proof_group_hash_count(),
        )
    }

    fn mining_hashes(h: &IrysBlockHeader, c: &crate::ConsensusConfig) -> (bool, u64) {
        crate::reset_mining_hash_count();
        (
            h.is_signature_and_poa_chunk_valid(c),
            crate::mining_hash_count(),
        )
    }

    fn assert_v2_groups(
        cfg: &Config,
        c: &crate::ConsensusConfig,
        exp: (bool, u64),
        edit: impl FnOnce(&mut IrysBlockHeaderV1),
    ) {
        assert_eq!(groups_hashed(&signed_v2(cfg, edit), c), exp);
    }

    fn assert_bound(
        c: &crate::ConsensusConfig,
        bound: &'static str,
        at: impl FnOnce(&mut IrysBlockHeaderV1),
        over: impl FnOnce(&mut IrysBlockHeaderV1),
    ) {
        unbound_v2(at).check_v2_admission_bounds(c).expect(bound);
        assert_eq!(
            unbound_v2(over).check_v2_admission_bounds(c),
            Err(Bound(bound)),
            "{bound}"
        );
    }

    fn assert_mining_bound(
        cfg: &Config,
        bound: &'static str,
        ok: &IrysBlockHeader,
        at: impl FnOnce(&mut IrysBlockHeaderV1),
        over: impl FnOnce(&mut IrysBlockHeaderV1),
    ) {
        let c = &cfg.consensus;
        let (at_h, over_h) = (signed_v2(cfg, at), signed_v2(cfg, over));
        assert_eq!(mining_hashes(ok, c), (true, 1));
        at_h.check_v2_admission_bounds(c).expect(bound);
        assert_eq!(mining_hashes(&at_h, c), (true, 1));
        assert_eq!(over_h.check_v2_admission_bounds(c), Err(Bound(bound)));
        assert_eq!(mining_hashes(&over_h, c), (false, 0));
    }

    fn caps_cfg(
        cfg: &Config,
        per_tx: u16,
        per_blk: u16,
        pub_txs: u64,
        data: u64,
        commit: u64,
    ) -> crate::ConsensusConfig {
        let mut c = cfg.consensus.clone();
        c.hardforks.frontier.max_ingress_proofs_per_tx = per_tx;
        c.hardforks.frontier.max_ingress_proofs_per_block = per_blk;
        c.mempool.max_publish_txs_per_block = pub_txs;
        c.mempool.max_data_txs_per_block = data;
        c.mempool.max_commitment_txs_per_block = commit;
        c
    }

    #[test]
    fn chunk_total_bounds_overflow_and_zero_size() {
        let sz = |n| tx_with(H256::zero(), n);
        assert_eq!(
            checked_ledger_total_chunks(u64::MAX - 1, &[sz(1)], 1).unwrap(),
            u64::MAX
        );
        assert_eq!(
            checked_ledger_total_chunks(0, &[sz(u64::MAX)], 1).unwrap(),
            u64::MAX
        );
        assert_eq!(
            checked_ledger_total_chunks(u64::MAX, &[], 1).unwrap(),
            u64::MAX
        );
        let err = checked_ledger_total_chunks(u64::MAX - 1, &[sz(2)], 1).unwrap_err();
        assert_eq!(
            err,
            TxRootError::ChunkRangeOverflow {
                start: u64::MAX - 1,
                width: 2
            }
        );
        let max_tx = sz(u64::MAX);
        let err = calculate_chunks_added(&[max_tx.clone(), max_tx], 1).unwrap_err();
        assert_eq!(
            err,
            TxRootError::ChunkRangeOverflow {
                start: u64::MAX,
                width: u64::MAX
            }
        );
        assert_eq!(
            calculate_chunks_added(&[sz(0)], 32).unwrap_err(),
            TxRootError::DataSizeZero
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
        let (mut buf, mut canon) = (Vec::new(), Vec::new());
        poa.encode(&mut buf);
        let dec_poa = PoaData::decode(&mut buf.as_slice()).unwrap();
        assert_eq!(dec_poa, poa);
        dec_poa.encode(&mut canon);
        assert_eq!(canon, buf);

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
        rlp_rt(&vdf);
        compact_rt(&vdf);
        assert_u64_max_json(&vdf, "globalStepNumber", |v| v.global_step_number);

        // DataTransactionLedger RLP and expires u64::MAX stringified JSON.
        let p = IngressProof::V2(IngressProofV2 {
            signature: IrysSignature::new(Signature::test_signature()),
            tx_id: H256::random(),
            data_root: DataRoot(H256::random()),
            data_size: 1,
            chunk_start: 0,
            chunk_end: 1,
            ingress_root: crate::IngressRoot(H256::random()),
            chain_id: 1,
            anchor: H256::from([10_u8; 32]),
        });
        let dtl = Dtl {
            ledger_id: DL::Submit.into(),
            tx_root: H256::random(),
            tx_ids: H256List(vec![]),
            total_chunks: 55,
            expires: Some(u64::MAX),
            proofs: Some(IngressProofsList(vec![vec![p.to_block_proof()]])),
            required_proof_count: None,
        };
        rlp_rt(&dtl);
        assert_u64_max_json(&dtl, "expires", |l| l.expires.unwrap());

        // SystemTransactionLedger RLP and LedgerIndexItem u64::MAX JSON.
        let sys = SystemTransactionLedger {
            ledger_id: SystemLedger::Commitment.into(),
            tx_ids: H256List(vec![H256::random(), H256::random()]),
        };
        rlp_rt(&sys);
        let item = LedgerIndexItem {
            total_chunks: u64::MAX,
            ..Default::default()
        };
        assert_u64_max_json(&item, "total_chunks", |i| i.total_chunks);
    }

    #[test]
    fn block_header_v1_and_v2_codec_round_trips() {
        // V1 JSON (including u64::MAX height) and Compact with proofs.
        let mut v1 = mock_header();
        v1.height = u64::MAX;
        assert_u64_max_json(&v1, "height", |h| h.height);
        let v1_json = serde_json::to_string(&v1).unwrap();
        assert_eq!(
            serde_json::from_str::<IrysBlockHeaderV1>(&v1_json).unwrap(),
            v1
        );

        let mut p = IngressProof::default();
        p.signature = IrysSignature::new(Signature::test_signature());
        let def = IngressProof::default().to_block_proof();
        v1.data_ledgers[DL::Publish].proofs = Some(IngressProofsList(vec![vec![
            p.to_block_proof(),
            def.clone(),
            def,
        ]]));
        compact_rt(&v1);

        // Signed V2 JSON, CombinedBlockHeader JSON, and Compact round-trips.
        let cfg = Config::new_with_random_peer_id(NodeConfig::testing());
        let mut signed = IrysBlockHeader::V2(mock_header());
        cfg.irys_signer().sign_block_header(&mut signed).unwrap();
        let j = serde_json::to_string(&signed).unwrap();
        let v2_json: IrysBlockHeader = serde_json::from_str(&j).unwrap();
        let comb = CombinedBlockHeader {
            irys: signed.clone(),
            execution: ExecutionHeader::default(),
        };
        let cj = serde_json::to_string(&comb).unwrap();
        let dec_comb: CombinedBlockHeader = serde_json::from_str(&cj).unwrap();
        for h in [v2_json, dec_comb.irys, compact_rt(&signed)] {
            assert_eq!(
                (h.version(), h.is_signature_valid(CHAIN_ID), h),
                (2, true, signed.clone())
            );
        }
    }

    #[test]
    fn version_1_signing_legacy_rlp_fields_and_mismatched_proofs() {
        // V1 signing digest covers poa.chunk.
        let v1_base = IrysBlockHeader::V1(mock_header());
        let mut v1_chunk = v1_base.clone();
        v1_chunk.poa.chunk = Some(Base64(vec![0xA5; 32]));
        assert_ne!(
            v1_base.signing_digest(CHAIN_ID),
            v1_chunk.signing_digest(CHAIN_ID)
        );

        // V1 signing preimage matches legacy field-by-field RLP encoding.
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
            data_ledgers: Vec<Dtl>,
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
        let (mut legacy_inner, mut expected) = (Vec::new(), Vec::new());
        legacy.encode(&mut legacy_inner);
        encode_rlp_version(legacy_inner, 1, &mut expected);
        assert_eq!(
            IrysBlockHeader::V1(h).signing_digest(CHAIN_ID),
            keccak256(expected).0
        );

        // V1 signature covers every signed field, block_hash, and ingress proof signatures.
        let cfg = Config::new_with_random_peer_id(NodeConfig::testing());
        let signer = cfg.irys_signer();
        let mut header = IrysBlockHeader::V1(mock_header());
        let mut proof = IngressProof::default();
        proof.signature = IrysSignature::new(Signature::test_signature());
        header.data_ledgers[DL::Publish].proofs =
            Some(IngressProofsList(vec![vec![proof.to_block_proof()]]));
        signer.sign_block_header(&mut header).unwrap();
        assert_eq!(
            H256::from(keccak256(header.signature.as_bytes()).0),
            header.block_hash
        );
        assert!(header.is_signature_valid(CHAIN_ID));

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
            let mut m = header.clone();
            rng.fill(get_field(&mut m));
            assert!(!m.is_signature_valid(CHAIN_ID));
        }
        let mut mp = header.clone();
        mp.data_ledgers[DL::Publish].proofs.as_mut().unwrap().0[0][0].signature =
            IrysSignature::default();
        assert!(!mp.is_signature_valid(CHAIN_ID));
        header.block_hash = H256::random();
        assert!(!header.is_signature_valid(CHAIN_ID));

        // Version 1 admission does not enforce the version 2 proof-group shape.
        let mut v1_m = mock_header();
        set_pub(&mut v1_m, 1, &[1, 0]);
        let mut v1_m = IrysBlockHeader::V1(v1_m);
        signer.sign_block_header(&mut v1_m).unwrap();
        assert!(v1_m.is_signature_valid(cfg.consensus.chain_id));
        assert!(v1_m.is_signature_and_poa_chunk_valid(&cfg.consensus));
    }

    /// A version 2 capacity header has no PoA chunk; a data header binds the
    /// carried chunk to `chunk_hash` and `chunk_size` before hashing. Chain id
    /// and chunk size are not interchangeable, and high-s signatures are refused.
    #[test]
    fn version_2_poa_chunk_capacity_chain_id_and_high_s() {
        const SECP256K1N: alloy_primitives::U256 = alloy_primitives::uint!(
            0xFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFEBAAEDCE6AF48A03BBFD25E8CD0364141_U256
        );
        let cfg = Config::new_with_random_peer_id(NodeConfig::testing());
        let c = &cfg.consensus;
        let chunk_size = c.chunk_size;
        assert_ne!(chunk_size, crate::ConsensusConfig::CHUNK_SIZE);
        assert_ne!(c.chain_id, chunk_size);

        // Capacity header: no chunk passes and hashes; carried chunk is refused before hashing.
        let capacity = signed_v2(&cfg, |_| {});
        assert_eq!(mining_hashes(&capacity, c), (true, 1));
        let mut carried = capacity;
        carried.poa.chunk = Some(Base64(vec![0xA5; 32]));
        assert!(carried.is_signature_valid(c.chain_id));
        assert_eq!(mining_hashes(&carried, c), (false, 0));

        // Data header: matching chunk passes; wrong/missing/oversized chunks fail.
        let data = signed_v2(&cfg, |h| set_data_poa(h, vec![0xA5; 32]));
        assert!(data.is_signature_and_poa_chunk_valid(c));

        let mut wrong = data.clone();
        wrong.poa.chunk = Some(Base64(vec![0x5A; 32]));
        assert!(wrong.is_signature_valid(CHAIN_ID) && !wrong.is_signature_and_poa_chunk_valid(c));

        let mut missing = data.clone();
        missing.poa.chunk = None;
        assert!(missing.is_signature_valid(c.chain_id));
        assert_eq!(mining_hashes(&missing, c), (false, 0));

        let over = signed_v2(&cfg, |h| set_data_poa(h, vec![0; chunk_size as usize + 1]));
        assert!(over.is_signature_valid(CHAIN_ID));
        let h_over = H256(crate::hash_sha256(
            over.poa.chunk.as_ref().unwrap().as_ref(),
        ));
        assert_eq!(h_over, over.chunk_hash);
        assert_eq!(mining_hashes(&over, c), (false, 0));

        // Exact chunk_size passes; chain_id and chunk_size are both u64 and not interchangeable.
        let full = signed_v2(&cfg, |h| set_data_poa(h, vec![0xA5; chunk_size as usize]));
        assert!(full.is_signature_valid(c.chain_id) && !full.is_signature_valid(c.chunk_size));
        assert!(full.is_signature_and_poa_chunk_valid(c));

        // High-s form (r, n - s, !v) keeps the block hash unchanged but fails signature check.
        let mut hi = data;
        let s = hi.signature.reth_signature();
        hi.signature = IrysSignature::new(Signature::new(s.r(), SECP256K1N - s.s(), !s.v()));
        assert_eq!(hi.compute_block_hash(CHAIN_ID), hi.block_hash);
        assert!(!hi.is_signature_valid(CHAIN_ID));
    }

    /// Each admission bound matches full validation and rejects one step past the
    /// limit before the commitment hash. Configured proof caps, publish-only
    /// proof placement, shared term caps, and epoch commitment ceilings are also
    /// enforced before hashing.
    #[test]
    fn version_2_admission_bounds_and_caps_before_hashing() {
        let cfg = Config::new_with_random_peer_id(NodeConfig::testing());
        let c = &cfg.consensus;
        let (max_tx, max_data) = (max_tx_path_len(), irys_data_tree::max_chunk_path_len());
        assert_eq!(max_tx, 1_280);
        let cp = c.vdf.num_checkpoints_in_vdf_step;
        let (per_blk, epoch_len) = (
            c.mempool.max_commitment_txs_per_block,
            c.epoch.num_blocks_in_epoch,
        );
        let ceiling = per_blk.saturating_mul(epoch_len.saturating_sub(1));
        let (max_pub, max_term) = (
            c.mempool.max_publish_txs_per_block,
            c.mempool.max_data_txs_per_block,
        );
        let base = signed_v2(&cfg, |_| {});
        let max_per_tx = usize::from(
            c.hardforks
                .max_ingress_proofs_per_tx_at(base.timestamp_secs()),
        );

        base.check_v2_admission_bounds(c).unwrap();
        IrysBlockHeader::V1(mock_header())
            .check_v2_admission_bounds(c)
            .unwrap();

        // Proof-group shape matching tx_ids.
        for (n, groups, ok) in [
            (0_u64, None, true),
            (2, proof_groups(&[1, 1]), true),
            (1, proof_groups(&[1, 0]), false),
            (2, proof_groups(&[1]), false),
            (3, proof_groups(&[1, 0, 1]), false),
        ] {
            let hdr = signed_v2(&cfg, |h| {
                h.data_ledgers[0].tx_ids = ids(n);
                h.data_ledgers[0].proofs = groups;
            });
            assert_eq!(hdr.is_signature_and_poa_chunk_valid(c), ok);
        }

        // Mining-field bounds (paths, checkpoints, VDF steps) — rejected before the mining hash.
        let tx_ok = signed_v2(&cfg, |h| h.poa.tx_path = Some(Base64(vec![0; 27 * 40])));
        assert_mining_bound(
            &cfg,
            "transaction path",
            &tx_ok,
            |h| h.poa.tx_path = Some(Base64(vec![0; max_tx])),
            |h| h.poa.tx_path = Some(Base64(vec![0; max_tx + 1])),
        );
        assert_mining_bound(
            &cfg,
            "data path",
            &base,
            |h| h.poa.data_path = Some(Base64(vec![0; max_data])),
            |h| h.poa.data_path = Some(Base64(vec![0; max_data + 1])),
        );
        let step_n = cp + 8;
        assert_mining_bound(
            &cfg,
            "last step checkpoints",
            &base,
            |h| {
                h.vdf_limiter_info.global_step_number = step_n as u64;
                h.vdf_limiter_info.last_step_checkpoints = H256List(vec![H256::zero(); cp]);
                h.vdf_limiter_info.steps = H256List(vec![H256::zero(); step_n]);
            },
            |h| h.vdf_limiter_info.last_step_checkpoints = H256List(vec![H256::zero(); cp + 1]),
        );
        assert_mining_bound(
            &cfg,
            "vdf steps",
            &base,
            |h| {
                h.vdf_limiter_info.global_step_number = 64;
                h.vdf_limiter_info.steps = H256List(vec![H256::repeat_byte(1); 64]);
            },
            |h| {
                h.vdf_limiter_info.global_step_number = 64;
                h.vdf_limiter_info.steps = H256List(vec![H256::repeat_byte(1); 65]);
            },
        );
        let empty = signed_v2(&cfg, |h| h.vdf_limiter_info.steps = H256List::new());
        assert_eq!(empty.check_v2_admission_bounds(c), Err(Bound("vdf steps")));
        assert_eq!(mining_hashes(&empty, c), (false, 0));

        // Commitment, ledger-shape, publish, term, and proof bounds.
        for (ht, lim) in [(1, per_blk), (epoch_len, ceiling)] {
            assert_bound(
                c,
                "commitment transactions",
                |h| {
                    h.height = ht;
                    h.system_ledgers = vec![commit_ledger(lim)];
                },
                |h| {
                    h.height = ht;
                    h.system_ledgers = vec![commit_ledger(lim + 1)];
                },
            );
        }
        let post_cascade = signed_v2(&cfg, |h| {
            set_pub(h, 1, &[1]);
            add_term_ledgers(h);
        });
        post_cascade.check_v2_admission_bounds(c).unwrap();
        assert_eq!(groups_hashed(&post_cascade, c), (true, 1));
        for bad in [
            unbound_v2(|h| h.data_ledgers.swap(0, 1)),
            signed_v2(&cfg, |h| {
                set_pub(h, 1, &[1]);
                for _ in 0..3 {
                    h.data_ledgers.push(h.data_ledgers[1].clone());
                }
            }),
        ] {
            assert_eq!(bad.check_v2_admission_bounds(c), Err(Bound("data ledgers")));
            assert_eq!(groups_hashed(&bad, c), (false, 0));
        }
        assert_bound(
            c,
            "publish transactions",
            |h| set_pub(h, max_pub, &vec![1; max_pub as usize]),
            |h| set_pub(h, max_pub + 1, &vec![1; max_pub as usize + 1]),
        );
        assert_bound(
            c,
            "term transactions",
            |h| h.data_ledgers[1].tx_ids = ids(max_term),
            |h| h.data_ledgers[1].tx_ids = ids(max_term + 1),
        );
        assert_bound(
            c,
            "publish proofs",
            |h| set_pub(h, 1, &[max_per_tx]),
            |h| set_pub(h, 1, &[max_per_tx + 1]),
        );

        // Version 1 does not use the version 2 bounds.
        let mut v1 = mock_header();
        v1.poa.tx_path = Some(Base64(vec![0; max_tx + 1]));
        v1.vdf_limiter_info.last_step_checkpoints = H256List(vec![H256::zero(); cp + 1]);
        let mut v1 = IrysBlockHeader::V1(v1);
        cfg.irys_signer().sign_block_header(&mut v1).unwrap();
        assert_eq!(mining_hashes(&v1, c), (true, 0));

        // Per-tx and per-block proof caps.
        let mut proof_c = caps_cfg(&cfg, 2, 4, 10, 100, 100);
        proof_c
            .hardforks
            .frontier
            .max_ingress_proofs_per_signer_per_tx = 2;
        assert_v2_groups(&cfg, &proof_c, (true, 2), |h| set_pub(h, 2, &[2, 2]));
        for (txs, g) in [(1, vec![3]), (3, vec![2, 2, 1])] {
            assert_v2_groups(&cfg, &proof_c, (false, 0), |h| set_pub(h, txs, &g));
        }

        // Proofs and required_proof_count belong only on non-empty Publish.
        for edit in [
            |h: &mut IrysBlockHeaderV1| {
                h.data_ledgers[1].tx_ids = ids(1);
                h.data_ledgers[1].proofs = proof_groups(&[1]);
            },
            |h: &mut IrysBlockHeaderV1| {
                set_pub(h, 1, &[1]);
                h.data_ledgers[1].required_proof_count = Some(1);
            },
            |h: &mut IrysBlockHeaderV1| {
                h.data_ledgers[0].tx_ids = H256List::new();
                h.data_ledgers[0].proofs = Some(IngressProofsList::default());
            },
            |h: &mut IrysBlockHeaderV1| {
                h.data_ledgers[0].tx_ids = ids(1);
                h.data_ledgers[0].proofs = None;
            },
        ] {
            assert_v2_groups(&cfg, c, (false, 0), edit);
        }

        // Term ids share max_data_txs_per_block across Submit/OneYear/ThirtyDay.
        let tight = caps_cfg(&cfg, 80, 2_200, 2, 1, 1);
        assert_v2_groups(&cfg, &tight, (true, 1), |h| {
            set_pub(h, 1, &[1]);
            h.data_ledgers[1].tx_ids = ids(1);
        });
        assert_v2_groups(&cfg, &tight, (false, 0), |h| {
            set_pub(h, 1, &[1]);
            add_term_ledgers(h);
            h.data_ledgers[1].tx_ids = ids(1);
            h.data_ledgers[2].tx_ids = ids(1);
        });

        // Epoch commitment ceiling at height == 0 and height == epoch_len (V1 stays uncapped).
        let mut ep_c = caps_cfg(&cfg, 80, 2_200, 2, 100, 3);
        ep_c.epoch.num_blocks_in_epoch = 4;
        let ep_ceil = 3_u64 * (4 - 1);
        for ht in [0_u64, 4] {
            for (cnt, exp) in [(ep_ceil, (true, 1)), (ep_ceil + 1, (false, 0))] {
                assert_v2_groups(&cfg, &ep_c, exp, |h| {
                    h.height = ht;
                    set_pub(h, 1, &[1]);
                    h.system_ledgers = vec![commit_ledger(cnt)];
                });
            }
        }
        let mut v1_ep = mock_header();
        v1_ep.height = 0;
        v1_ep.system_ledgers = vec![commit_ledger(ep_ceil + 1)];
        let mut v1_ep = IrysBlockHeader::V1(v1_ep);
        cfg.irys_signer().sign_block_header(&mut v1_ep).unwrap();
        assert!(v1_ep.is_signature_and_poa_chunk_valid(&ep_c));
    }

    /// Sealing binds a carried V2 data chunk to `chunk_hash`, rejects a capacity
    /// chunk before the signature check, and verifies stored id and signer.
    #[test]
    fn version_2_seal_chunk_binding_stored_id_and_signer() {
        let cfg = Config::new_with_random_peer_id(NodeConfig::testing());
        let cid = cfg.consensus.chain_id;
        let seal = |h: IrysBlockHeader| {
            let body = BlockBody {
                block_hash: h.block_hash,
                ..BlockBody::default()
            };
            SealedBlock::new(h, body, cid)
        };
        let seal_err = |h| seal(h).unwrap_err().to_string();

        let matched = signed_v2(&cfg, |h| set_data_poa(h, b"chunk-bytes".to_vec()));
        seal(matched.clone()).expect("matching chunk seals");

        let mut mismatched = matched.clone();
        mismatched.poa.chunk = Some(Base64(b"other-bytes".to_vec()));
        assert!(mismatched.is_signature_valid(cid));
        assert!(seal_err(mismatched).contains("chunk hash"));

        let mut absent = matched.clone();
        absent.poa.chunk = None;
        assert!(absent.is_signature_valid(cid));
        seal(absent).expect("no chunk still seals");

        let mut v1 = IrysBlockHeader::V1(mock_header());
        v1.poa.chunk = Some(Base64(b"v1-chunk".to_vec()));
        v1.chunk_hash = H256::repeat_byte(0x44);
        cfg.irys_signer().sign_block_header(&mut v1).unwrap();
        assert!(v1.is_signature_valid(cid));
        seal(v1).expect("V1 does not bind chunk to chunk_hash");

        let mut cap = IrysBlockHeader::V2(mock_header());
        let cap_chunk = cap.poa.chunk.clone().expect("mock carries chunk");
        cap.chunk_hash = H256(crate::hash_sha256(cap_chunk.as_ref()));
        assert!(cap.poa.tx_path.is_none() && cap.poa.data_path.is_none());
        cap.signature = IrysSignature::default();
        assert!(seal_err(cap).contains("capacity"));

        // Changed stored block_hash (with matching body id) and different signer both fail.
        let mut changed_id = matched.clone();
        changed_id.block_hash = H256::repeat_byte(0x11);
        assert_ne!(changed_id.block_hash, matched.block_hash);
        assert!(!changed_id.is_signature_valid(cid));
        assert!(seal_err(changed_id).contains("Invalid block signature"));

        let other = crate::irys::IrysSigner::random_signer(&cfg.consensus);
        let sig: Signature = other
            .signer
            .sign_prehash_recoverable(&matched.signing_digest(cid))
            .unwrap()
            .into();
        let mut wrong_signer = matched;
        wrong_signer.signature = IrysSignature::new(sig);
        assert!(!wrong_signer.is_signature_valid(cid));
        assert!(seal_err(wrong_signer).contains("Invalid block signature"));
    }

    #[test]
    fn tx_root_merklize_verify_tagged_hash_and_errors() {
        let root_of = |lid, txs: &[DataTransactionHeader]| {
            Dtl::merklize_tx_root(lid, txs, CHUNK_SZ).unwrap().0
        };

        // Independent tagged-hash check for tx_entry_hash.
        let tx = receipt_tx(1, 0x0102_0304_0506_0708);
        let lid = 0x1122_3344_u32;
        let mut msg = Vec::with_capacity(85);
        msg.extend_from_slice(&lid.to_be_bytes());
        msg.extend_from_slice(tx.id.as_bytes());
        msg.extend_from_slice(tx.data_root.0.as_bytes());
        msg.extend_from_slice(&tx.data_size.to_be_bytes());
        msg.extend_from_slice(&tx.prefix_size.to_be_bytes());
        msg.push(tx.metadata_format);
        assert_eq!(
            (msg.len(), &msg[0..4]),
            (85, [0x11, 0x22, 0x33, 0x44].as_slice())
        );
        let tag = crate::hash_sha256(irys_data_tree::TreeDomainTag::TxEntry.name().as_bytes());
        let preimage = [tag.as_slice(), &tag, &msg].concat();
        assert_eq!(
            Dtl::tx_entry_hash(lid, &tx),
            H256(crate::hash_sha256(&preimage))
        );

        // Empty ledger yields H256::zero().
        assert_eq!(root_of(0, &[]), H256::zero());
        assert_eq!(
            Dtl::compute_tx_root(0, &[], CHUNK_SZ).unwrap(),
            H256::zero()
        );

        // Path verification across 10 transactions.
        let mut ten = vec![DataTransactionHeader::default(); 10];
        for t in &mut ten {
            t.data_root = DataRoot(H256::from([3; 32]));
            t.data_size = 64;
        }
        let (tx_root, proofs) = Dtl::merklize_tx_root(0, &ten, CHUNK_SZ).unwrap();
        let root = TypedTxRoot::<TxRootDomain>::from_header(tx_root.0);
        let total_width = 160;
        let mut off = 0;
        for (i, proof) in proofs.into_iter().enumerate() {
            let e = Dtl::tx_root_entry(0, &ten[i], CHUNK_SZ);
            let p = TxRootPath::from_block(proof.proof);
            let (opened, verified_total) =
                verify_tx_root_proof_at_offset(&root, i, ten.len(), &p, &e, off).unwrap();
            assert_eq!(opened.start, off);
            assert_eq!(verified_total, total_width);
            off = opened.end;
        }
        assert_eq!(off, total_width);

        // Commits to prefix_size, metadata_format, data_root, and ledger_id; matches compute_tx_root.
        let (a, b, c) = (receipt_tx(1, 256), receipt_tx(2, 512), receipt_tx(3, 300));
        let base_root = root_of(0, &[a.clone(), b.clone()]);
        for edit in [
            |t: &mut DataTransactionHeader| t.prefix_size += 1,
            |t: &mut DataTransactionHeader| t.metadata_format += 1,
            |t: &mut DataTransactionHeader| t.data_root = DataRoot(H256::from([9; 32])),
        ] {
            let mut b2 = b.clone();
            edit(&mut b2);
            assert_ne!(base_root, root_of(0, &[a.clone(), b2]));
        }
        assert_ne!(
            root_of(0, std::slice::from_ref(&a)),
            root_of(1, std::slice::from_ref(&a))
        );
        let all = [a, b, c];
        for n in 0..=all.len() {
            assert_eq!(
                Dtl::compute_tx_root(1, &all[..n], CHUNK_SZ).unwrap(),
                root_of(1, &all[..n])
            );
        }

        // Zero-size and chunk-range overflow diagnostics.
        assert_eq!(
            Dtl::merklize_tx_root(0, &[receipt_tx(1, 0)], CHUNK_SZ).unwrap_err(),
            TxRootError::DataSizeZero
        );
        let ovf = [receipt_tx(1, u64::MAX), receipt_tx(2, 1)];
        let exp = TxRootError::ChunkRangeOverflow {
            start: u64::MAX,
            width: 1,
        };
        assert_eq!(Dtl::merklize_tx_root(0, &ovf, 1).unwrap_err(), exp);
        assert_eq!(Dtl::compute_tx_root(0, &ovf, 1).unwrap_err(), exp);
    }

    #[test]
    fn order_transactions_and_ledger_tx_ids_validation() {
        let (id, extra) = (H256::random(), H256::random());
        let dtx = |x| tx_with(x, 0);
        let order_err = |h: &IrysBlockHeader, d, c| {
            SealedBlock::order_transactions(h, d, c)
                .unwrap_err()
                .to_string()
        };

        // Extra data tx and extra commitment tx rejected.
        let hdr = header_with_ledgers(vec![id], vec![]);
        assert!(order_err(&hdr, vec![dtx(id), dtx(extra)], vec![]).contains(&format!("{extra:?}")));

        let mut sys = IrysBlockHeader::default();
        sys.data_ledgers = vec![];
        sys.system_ledgers = vec![SystemTransactionLedger {
            ledger_id: SystemLedger::Commitment.into(),
            tx_ids: H256List(vec![id]),
        }];
        let (mut c1, mut c2) = (
            CommitmentTransaction::default(),
            CommitmentTransaction::default(),
        );
        c1.set_id(id);
        c2.set_id(extra);
        assert!(order_err(&sys, vec![], vec![c1, c2]).contains(&format!("{extra:?}")));

        // Duplicate data ledger and duplicate system ledger rejected.
        let mut dup = header_with_ledgers(vec![id], vec![]);
        dup.data_ledgers[1].ledger_id = DL::Publish.into();
        assert!(order_err(&dup, vec![dtx(id)], vec![]).contains("duplicate Publish data ledger"));

        sys.system_ledgers = vec![
            SystemTransactionLedger {
                ledger_id: SystemLedger::Commitment.into(),
                tx_ids: H256List(vec![])
            };
            2
        ];
        assert!(order_err(&sys, vec![], vec![]).contains("duplicate Commitment system ledger"));

        // Tx repeated within a ledger rejected (with or without cross-ledger appearance).
        for pub_ids in [vec![id], vec![]] {
            let h = header_with_ledgers(pub_ids, vec![id, id]);
            assert!(order_err(&h, vec![dtx(id)], vec![]).contains("repeats tx"));
        }

        // Cross-ledger tx (one entry per ledger) allowed.
        let cross = header_with_ledgers(vec![id], vec![id]);
        let ord = SealedBlock::order_transactions(&cross, vec![dtx(id)], vec![]).unwrap();
        assert_eq!(
            (
                ord.get_ledger_txs(DL::Publish).len(),
                ord.get_ledger_txs(DL::Submit).len()
            ),
            (1, 1)
        );

        // get_data_ledger_tx_ids: valid, unknown ledger id 99, duplicate Publish.
        let mut h = IrysBlockHeader::default();
        h.data_ledgers = vec![Dtl {
            ledger_id: DL::Publish.into(),
            tx_ids: H256List(vec![id]),
            ..Default::default()
        }];
        assert_eq!(h.get_data_ledger_tx_ids().unwrap().len(), 1);
        h.data_ledgers.push(Dtl {
            ledger_id: 99,
            ..Default::default()
        });
        assert!(
            h.get_data_ledger_tx_ids()
                .unwrap_err()
                .to_string()
                .contains("unknown data ledger id 99")
        );
        h.data_ledgers[1].ledger_id = DL::Publish.into();
        assert!(
            h.get_data_ledger_tx_ids()
                .unwrap_err()
                .to_string()
                .contains("duplicate Publish data ledger")
        );
    }

    #[test]
    fn ledger_vec_indexing_and_mock_header_defaults() {
        let mut ledgers: Vec<_> = DL::ALL
            .into_iter()
            .enumerate()
            .map(|(i, l)| Dtl {
                ledger_id: l.into(),
                total_chunks: ((i + 1) * 100) as u64,
                ..Default::default()
            })
            .collect();
        for (i, l) in DL::ALL.into_iter().enumerate() {
            assert_eq!(ledgers[l].total_chunks, ((i + 1) * 100) as u64);
        }
        ledgers[DL::OneYear].total_chunks = 999;
        assert_eq!(ledgers[DL::OneYear].total_chunks, 999);

        let items: Vec<_> = DL::ALL
            .into_iter()
            .enumerate()
            .map(|(i, ledger)| LedgerIndexItem {
                ledger,
                total_chunks: ((i + 1) * 10) as u64,
                tx_root: H256::random(),
            })
            .collect();
        for (i, l) in DL::ALL.into_iter().enumerate() {
            assert_eq!(items[l].total_chunks, ((i + 1) * 10) as u64);
        }

        let h = IrysBlockHeader::new_mock_header();
        assert_eq!(h.data_ledgers.len(), 2);
        assert_eq!(h.data_ledgers[0].ledger_id, DL::Publish as u32);
        assert_eq!(h.data_ledgers[1].ledger_id, DL::Submit as u32);
        assert!(h.has_valid_data_ledger_shape());
        assert_eq!(h.data_ledger(DL::Publish).map(|l| l.ledger_id), Some(0));
        assert_eq!(h.data_ledger(DL::Submit).map(|l| l.ledger_id), Some(1));
        assert!(h.data_ledger(DL::OneYear).is_none());

        let mut missing_submit = h.clone();
        missing_submit.data_ledgers.truncate(1);
        assert!(!missing_submit.has_valid_data_ledger_shape());
        assert!(missing_submit.data_ledger(DL::Submit).is_none());

        let mut swapped = h.clone();
        swapped.data_ledgers.swap(0, 1);
        assert!(!swapped.has_valid_data_ledger_shape());

        let mut post_cascade = h;
        post_cascade.data_ledgers.push(Dtl {
            ledger_id: DL::OneYear.into(),
            ..Default::default()
        });
        assert!(!post_cascade.has_valid_data_ledger_shape());
        post_cascade.data_ledgers.push(Dtl {
            ledger_id: DL::ThirtyDay.into(),
            ..Default::default()
        });
        assert!(post_cascade.has_valid_data_ledger_shape());
    }

    #[test]
    #[should_panic(expected = "No transaction ledger found")]
    fn test_vec_data_transaction_ledger_index_missing_ledger_panics() {
        let ledgers = vec![Dtl {
            ledger_id: DL::Publish.into(),
            ..Default::default()
        }];
        let _ = &ledgers[DL::OneYear];
    }

    #[test]
    #[should_panic(expected = "No ledger index item found")]
    fn test_vec_ledger_index_item_missing_ledger_panics() {
        let items = vec![LedgerIndexItem {
            ledger: DL::Publish,
            total_chunks: 10,
            tx_root: H256::zero(),
        }];
        let _ = &items[DL::OneYear];
    }

    #[test]
    fn append_commitments_preserves_ascending_system_ledger_order() {
        let mut header = IrysBlockHeader::new_mock_header();
        header.system_ledgers = vec![SystemTransactionLedger {
            ledger_id: 5,
            tx_ids: H256List(vec![H256::repeat_byte(0xAA)]),
        }];

        let mut commitment = CommitmentTransaction::default();
        let tx_id = H256::repeat_byte(0x11);
        commitment.set_id(tx_id);

        header.append_commitments(&[commitment]).unwrap();

        let ids: Vec<u32> = header.system_ledgers.iter().map(|l| l.ledger_id).collect();
        assert_eq!(ids, vec![SystemLedger::Commitment.into(), 5]);
        assert_eq!(header.system_ledgers[0].tx_ids, H256List(vec![tx_id]));
    }
}
