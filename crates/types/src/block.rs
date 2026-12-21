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

use alloy_primitives::map::foldhash::HashSet;
use alloy_primitives::{B256, ChainId, TxHash, keccak256};
use alloy_rlp::{Encodable as _, RlpDecodable, RlpEncodable};
use derive_more::Display;
pub use irys_data_tree::checked_tx_chunk_count;
use irys_data_tree::{
    NotedError, NotedProof, NotedRoot, NotedTree, NotedVerifyError, TxRootDomain, TxRootEntry,
    verify_noted_path,
};
use irys_macros_integer_tagged::IntegerTagged;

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

#[derive(Clone, Debug, Eq, IntegerTagged, PartialEq, Display)]
#[cfg_attr(feature = "arbitrary", derive(arbitrary::Arbitrary))]
#[integer_tagged(tag = "version")]
pub enum IrysBlockHeader {
    #[integer_tagged(version = 1)]
    V1(IrysBlockHeaderV1),
    #[integer_tagged(
        version = 2,
        check = "v2_header_json_recovery_is_strict",
        encode = "omit_v2_capacity_chunk_key",
        decode = "restore_v2_capacity_chunk_key"
    )]
    V2(IrysBlockHeaderV1),
}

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

/// Version 2 JSON stores a recovery byte of 27 or 28 on the header signature
/// and on every ingress proof inside the header.
pub fn v2_header_json_recovery_is_strict(
    fields: &serde_json::Map<String, serde_json::Value>,
) -> Result<(), String> {
    if let Some(signature) = fields.get("signature") {
        require_json_recovery_byte(signature)?;
    }
    let Some(serde_json::Value::Array(ledgers)) = fields.get("dataLedgers") else {
        return Ok(());
    };
    for ledger in ledgers {
        let proofs = match ledger {
            serde_json::Value::Object(fields) => fields.get("proofs"),
            // Field order: ledger id, tx root, tx ids, total chunks, expires, proofs.
            serde_json::Value::Array(fields) => fields.get(5),
            _ => None,
        };
        let Some(serde_json::Value::Array(groups)) = proofs else {
            continue;
        };
        for group in groups {
            let serde_json::Value::Array(proofs) = group else {
                continue;
            };
            for proof in proofs {
                if let Some(signature) = proof.get("signature") {
                    require_json_recovery_byte(signature)?;
                }
            }
        }
    }
    Ok(())
}

fn json_field_absent_or_null(map: &serde_json::Map<String, serde_json::Value>, key: &str) -> bool {
    matches!(map.get(key), None | Some(serde_json::Value::Null))
}

fn json_poa_is_capacity(poa: &serde_json::Map<String, serde_json::Value>) -> bool {
    json_field_absent_or_null(poa, "txPath")
        && json_field_absent_or_null(poa, "dataPath")
        && json_field_absent_or_null(poa, "ledgerId")
}

/// Version 2 capacity JSON omits `poa.chunk`. A byte string stays, so a
/// supplied chunk can still be refused. Version 1 is not passed here.
pub fn omit_v2_capacity_chunk_key(value: &mut serde_json::Value) {
    let Some(header) = value.as_object_mut() else {
        return;
    };
    let Some(serde_json::Value::Object(poa)) = header.get_mut("poa") else {
        return;
    };
    if !json_poa_is_capacity(poa) {
        return;
    }
    if json_field_absent_or_null(poa, "chunk") {
        poa.remove("chunk");
    }
}

/// A missing `poa.chunk` on version 2 capacity JSON is the same value as null.
pub fn restore_v2_capacity_chunk_key(fields: &mut serde_json::Map<String, serde_json::Value>) {
    let Some(serde_json::Value::Object(poa)) = fields.get_mut("poa") else {
        return;
    };
    if json_poa_is_capacity(poa) && !poa.contains_key("chunk") {
        poa.insert("chunk".to_owned(), serde_json::Value::Null);
    }
}

fn require_json_recovery_byte(value: &serde_json::Value) -> Result<(), String> {
    let Some(text) = value.as_str() else {
        return Ok(());
    };
    let bytes = crate::decode_base58_exact::<65>(text).map_err(|err| err.to_string())?;
    if bytes[64] == 27 || bytes[64] == 28 {
        Ok(())
    } else {
        Err(format!(
            "version 2 recovery byte must be 27 or 28, got {}",
            bytes[64]
        ))
    }
}

/// Version 2 compact stores a recovery byte of 0 or 1 on the header signature
/// and on every ingress proof inside the header. `body` is the compact header
/// after the version byte.
pub fn v2_compact_recovery_is_strict(body: &[u8]) -> Result<(), String> {
    let flag_len = IrysBlockHeaderV1::bitflag_encoded_bytes();
    if body.len() < flag_len {
        return Err("version 2 header flags are short".to_owned());
    }
    let (flags, mut buf) = IrysBlockHeaderV1Flags::from(body);
    buf = take_hash(buf)?;
    require_compact_recovery_byte(buf)?;
    buf = take::<IrysSignature>(buf, buf.len())?;
    buf = take::<u64>(buf, flags.height_len() as usize)?;
    buf = take::<U256>(buf, flags.diff_len() as usize)?;
    buf = take::<U256>(buf, flags.cumulative_diff_len() as usize)?;
    buf = take_hash(buf)?;
    buf = take::<UnixTimestampMs>(buf, flags.last_diff_timestamp_len() as usize)?;
    buf = take_hash(buf)?;
    buf = take_hash(buf)?;
    buf = take_hash(buf)?;
    buf = take_hash(buf)?;
    buf = take::<U256>(buf, flags.previous_cumulative_diff_len() as usize)?;
    buf = take::<PoaData>(buf, buf.len())?;
    buf = take::<IrysAddress>(buf, buf.len())?;
    buf = take::<U256>(buf, flags.reward_amount_len() as usize)?;
    buf = take::<IrysAddress>(buf, buf.len())?;
    buf = take::<UnixTimestampMs>(buf, flags.timestamp_len() as usize)?;
    buf = take::<Vec<SystemTransactionLedger>>(buf, buf.len())?;
    reject_data_ledger_recovery_bytes(buf)
}

fn take<T: Compact>(buf: &[u8], len: usize) -> Result<&[u8], String> {
    if len > buf.len() {
        return Err("version 2 compact field is short".to_owned());
    }
    let (_, next) = T::from_compact(buf, len);
    Ok(next)
}

fn take_hash(buf: &[u8]) -> Result<&[u8], String> {
    if buf.len() < 32 {
        return Err("version 2 compact hash is short".to_owned());
    }
    let (_, next) = H256::from_compact(buf, buf.len());
    Ok(next)
}

fn require_compact_recovery_byte(buf: &[u8]) -> Result<(), String> {
    if buf.len() < 65 {
        return Err("version 2 signature is shorter than 65 bytes".to_owned());
    }
    if buf[64] > 1 {
        return Err(format!(
            "version 2 compact recovery byte must be 0 or 1, got {}",
            buf[64]
        ));
    }
    Ok(())
}

fn reject_data_ledger_recovery_bytes(mut buf: &[u8]) -> Result<(), String> {
    let (count, rest) = decode_varuint_checked(buf)?;
    buf = rest;
    for _ in 0..count {
        let (len, rest) = decode_varuint_checked(buf)?;
        if rest.len() < len {
            return Err("version 2 data ledger is short".to_owned());
        }
        reject_ledger_proof_recovery(&rest[..len])?;
        buf = &rest[len..];
    }
    Ok(())
}

fn reject_ledger_proof_recovery(element: &[u8]) -> Result<(), String> {
    let flag_len = DataTransactionLedger::bitflag_encoded_bytes();
    if element.len() < flag_len {
        return Err("version 2 data ledger flags are short".to_owned());
    }
    let (flags, mut buf) = DataTransactionLedgerFlags::from(element);
    buf = take::<u32>(buf, flags.ledger_id_len() as usize)?;
    buf = take_hash(buf)?;
    buf = take::<H256List>(buf, buf.len())?;
    buf = take::<u64>(buf, flags.total_chunks_len() as usize)?;
    buf = take::<Option<u64>>(buf, flags.expires_len() as usize)?;
    if flags.proofs_len() == 0 {
        return Ok(());
    }
    let (payload_len, rest) = decode_varuint_checked(buf)?;
    if rest.len() < payload_len {
        return Err("version 2 proof list is short".to_owned());
    }
    reject_proof_list_recovery(&rest[..payload_len])
}

fn reject_proof_list_recovery(mut buf: &[u8]) -> Result<(), String> {
    let (groups, rest) = decode_varuint_checked(buf)?;
    buf = rest;
    for _ in 0..groups {
        let (len, rest) = decode_varuint_checked(buf)?;
        if rest.len() < len {
            return Err("version 2 proof group is short".to_owned());
        }
        reject_proof_group_recovery(&rest[..len])?;
        buf = &rest[len..];
    }
    Ok(())
}

fn reject_proof_group_recovery(mut buf: &[u8]) -> Result<(), String> {
    let (count, rest) = decode_varuint_checked(buf)?;
    buf = rest;
    for _ in 0..count {
        let (len, rest) = decode_varuint_checked(buf)?;
        if rest.len() < len {
            return Err("version 2 ingress proof is short".to_owned());
        }
        reject_one_proof_recovery(&rest[..len])?;
        buf = &rest[len..];
    }
    Ok(())
}

fn reject_one_proof_recovery(buf: &[u8]) -> Result<(), String> {
    let offset = 1 + crate::ingress::BlockIngressProofV2::bitflag_encoded_bytes() + 64;
    let Some(&recovery) = buf.get(offset) else {
        return Err("version 2 ingress proof signature is short".to_owned());
    };
    if recovery > 1 {
        return Err(format!(
            "version 2 compact recovery byte must be 0 or 1, got {recovery}"
        ));
    }
    Ok(())
}

fn decode_varuint_checked(buf: &[u8]) -> Result<(usize, &[u8]), String> {
    let mut value = 0_usize;
    for i in 0..10 {
        let Some(&byte) = buf.get(i) else {
            return Err("version 2 compact list length is short".to_owned());
        };
        value |= usize::from(byte & 0x7F) << (i * 7);
        if byte < 0x80 {
            return Ok((value, &buf[i + 1..]));
        }
    }
    Err("version 2 compact list length is too wide".to_owned())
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
                if let Err(error) = v2_compact_recovery_is_strict(rest) {
                    panic!("{error}");
                }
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
    match u64::try_from(len) {
        Ok(count) => count > max,
        Err(_) => true,
    }
}

/// Validation accepts a step list only when it is non-empty and no longer
/// than `global_step_number`.
fn vdf_steps_are_within_global_step(global_step_number: u64, step_count: usize) -> bool {
    match u64::try_from(step_count) {
        Ok(count) => count > 0 && count <= global_step_number,
        Err(_) => false,
    }
}

/// A noted transaction path is one 40-byte leaf step plus at most 32 sibling
/// steps of 40 bytes (32-byte hash plus 8-byte `u64` note; tx count is a `u32`).
pub fn max_tx_path_len() -> usize {
    33 * (32 + size_of::<u64>())
}

/// Validation rejects a longer transaction path before it reads the path.
fn tx_path_exceeds_validation_max(path: &Base64) -> bool {
    path.len() > max_tx_path_len()
}

/// Validation rejects a longer data path before it reads the path.
/// The maximum is the chunk path of chunk 0 at `MAX_CHUNK_COUNT`.
fn data_path_exceeds_validation_max(path: &Base64) -> bool {
    path.len() > irys_data_tree::max_chunk_path_len()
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
            let no_paths = self.poa.tx_path.is_none() && self.poa.data_path.is_none();
            match &self.poa.chunk {
                // A capacity header carries no chunk. A data header carries one.
                Some(_) if no_paths => return false,
                None if !no_paths => return false,
                None => {}
                Some(chunk) => {
                    let Ok(chunk_limit) = usize::try_from(consensus.chunk_size) else {
                        return false;
                    };
                    if chunk.len() > chunk_limit {
                        return false;
                    }
                }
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
        // transaction path above `max_tx_path_len()` (one 40-byte leaf step
        // plus at most 32 40-byte sibling steps), and a data path above the
        // longest chunk path, before it uses the bytes.
        if let Some(path) = &self.poa.tx_path
            && tx_path_exceeds_validation_max(path)
        {
            return Err(V2AdmissionError::Bound("transaction path"));
        }
        if let Some(path) = &self.poa.data_path
            && data_path_exceeds_validation_max(path)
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
        for (index, ledger) in self.system_ledgers.iter().enumerate() {
            if SystemLedger::try_from(ledger.ledger_id).is_err() {
                return Err(V2AdmissionError::Bound("system ledger id"));
            }
            if ledger.tx_ids.is_empty() {
                return Err(V2AdmissionError::Bound("system ledger transactions"));
            }
            if self.system_ledgers[..index]
                .iter()
                .any(|earlier| earlier.ledger_id == ledger.ledger_id)
            {
                return Err(V2AdmissionError::Bound("duplicate system ledger"));
            }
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
        let pre_cascade = [DataLedger::Publish, DataLedger::Submit];
        if !ledger_ids_are(&self.data_ledgers, &pre_cascade)
            && !ledger_ids_are(&self.data_ledgers, &DataLedger::ALL)
        {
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

    /// Get the chunk hash (convenience method)
    pub fn chunk_hash(&self) -> H256 {
        self.chunk_hash
    }

    /// Get the timestamp (convenience method)
    pub fn timestamp(&self) -> UnixTimestampMs {
        self.timestamp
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

// impl HasInnerVersion for IrysBlockHeaderV1 {
//     fn inner_version(&self) -> u8 {
//         self.version
//     }
// }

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

    /// Term ledgers share expiry/lifecycle mechanics.
    pub fn is_term_ledger(&self) -> bool {
        matches!(self, Self::Submit | Self::OneYear | Self::ThirtyDay)
    }

    /// Submit is the internal staging ledger for Publish.
    pub fn is_staging_submit(&self) -> bool {
        matches!(self, Self::Submit)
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

    fn from_bytes(bytes: &[u8]) -> Self {
        let mut item = Self::default();

        // Read ledger size (first 8 bytes)
        let mut size_bytes = [0_u8; 8];
        size_bytes.copy_from_slice(&bytes[0..8]);
        item.total_chunks = u64::from_le_bytes(size_bytes);

        // Read tx root (next 32 bytes)
        item.tx_root = H256::from_slice(&bytes[8..40]);

        item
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

    // Deserialize bytes to BlockIndexItem
    pub fn from_bytes(bytes: &[u8]) -> Self {
        let mut item = Self {
            block_hash: H256::from_slice(&bytes[0..32]),
            num_ledgers: bytes[32],
            ..Default::default()
        };

        // Read ledger items
        let num_ledgers = item.num_ledgers as usize;
        item.ledgers = Vec::with_capacity(num_ledgers);

        for i in 0..num_ledgers {
            let start = 33 + (i * 40);
            let ledger_bytes = &bytes[start..start + 40];
            item.ledgers.push(LedgerIndexItem::from_bytes(ledger_bytes));
        }

        item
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
    pub fn tx_ids_match_the_header(&self, header: &IrysBlockHeader) -> eyre::Result<bool> {
        let res = self.verify_tx_signatures();

        if !res {
            return Ok(false);
        }

        let expected_commitment_tx_ids: HashSet<H256> =
            header.commitment_tx_ids().iter().copied().collect();
        let expected_data_tx_ids: HashSet<H256> = header
            .data_ledgers
            .iter()
            .flat_map(|ledger| ledger.tx_ids.0.iter().copied())
            .collect();

        let actual_commitment_tx_ids: HashSet<H256> = self
            .commitment_transactions
            .iter()
            .map(super::transaction::IrysTransactionCommon::id)
            .collect();
        let actual_data_tx_ids: HashSet<H256> = self
            .data_transactions
            .iter()
            .map(super::transaction::IrysTransactionCommon::id)
            .collect();

        Ok(expected_commitment_tx_ids == actual_commitment_tx_ids
            && expected_data_tx_ids == actual_data_tx_ids)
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
        if let IrysBlockHeader::V2(_) = header.as_ref()
            && header.poa.chunk.is_some()
            && header.poa.tx_path.is_none()
            && header.poa.data_path.is_none()
        {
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
    use crate::DataRoot;
    use crate::ingress::{IngressProof, IngressProofV2};
    use crate::{Config, DataTransactionHeaderV1, NodeConfig};

    use super::*;
    use alloy_primitives::{Signature, keccak256};
    use alloy_rlp::Decodable;
    use irys_data_tree::{NotedError, NotedProof, NotedRoot, TxRootDomain};
    use rand::{Rng as _, SeedableRng as _, rngs::StdRng};
    use serde_json;
    use zerocopy::IntoBytes as _;

    const TX_ROOT_TEST_CHUNK_SIZE: u64 = 4;
    const CHAIN_ID: ChainId = 1270;

    fn tx_with_data_size(data_size: u64) -> DataTransactionHeader {
        let mut tx = DataTransactionHeader::default();
        tx.data_size = data_size;
        tx
    }

    #[test]
    fn chunk_total_accepts_an_exact_fit() {
        let one_chunk = tx_with_data_size(1);
        let exact = checked_ledger_total_chunks(u64::MAX - 1, &[one_chunk], 1).unwrap();
        assert_eq!(exact, u64::MAX);

        let full_width = tx_with_data_size(u64::MAX);
        let from_zero = checked_ledger_total_chunks(0, &[full_width], 1).unwrap();
        assert_eq!(from_zero, u64::MAX);

        let unchanged = checked_ledger_total_chunks(u64::MAX, &[], 1).unwrap();
        assert_eq!(unchanged, u64::MAX);
    }

    #[test]
    fn chunk_total_rejects_overflow_and_a_zero_size() {
        let two_chunks = tx_with_data_size(2);
        let overflow = checked_ledger_total_chunks(u64::MAX - 1, &[two_chunks], 1).unwrap_err();
        assert_eq!(
            overflow,
            NotedError::ChunkRangeOverflow {
                start: u64::MAX - 1,
                width: 2,
            }
        );

        let max_tx = tx_with_data_size(u64::MAX);
        let sum_overflow = calculate_chunks_added(&[max_tx.clone(), max_tx], 1).unwrap_err();
        assert_eq!(
            sum_overflow,
            NotedError::ChunkRangeOverflow {
                start: u64::MAX,
                width: u64::MAX,
            }
        );

        let zero = tx_with_data_size(0);
        assert_eq!(
            calculate_chunks_added(&[zero], 32).unwrap_err(),
            NotedError::DataSizeZero
        );
    }

    #[test]
    fn poa_data_rlp_round_trip_includes_chunk() {
        let data = PoaData {
            partition_chunk_offset: 321,
            partition_hash: H256::random(),
            chunk: Some(Base64(vec![42; 16])),
            ledger_id: Some(44),
            tx_path: None,
            data_path: Some(Base64(vec![13; 16])),
        };

        let mut buffer = vec![];
        data.encode(&mut buffer);

        let decoded: PoaData = Decodable::decode(&mut buffer.as_slice()).unwrap();
        assert_eq!(decoded, data);

        let mut canonical = vec![];
        decoded.encode(&mut canonical);
        assert_eq!(canonical, buffer);
    }

    #[test]
    fn test_vdf_limiter_info_rlp_round_trip() {
        let data = VDFLimiterInfo {
            output: H256::random(),
            global_step_number: 42,
            seed: H256::random(),
            next_seed: H256::random(),
            prev_output: H256::random(),
            last_step_checkpoints: H256List(vec![H256::random(), H256::random()]),
            steps: H256List(vec![H256::random(), H256::random()]),
            vdf_difficulty: Some(123),
            next_vdf_difficulty: Some(321),
        };

        // action
        let mut buffer = vec![];
        data.encode(&mut buffer);
        let decoded = Decodable::decode(&mut buffer.as_slice()).unwrap();

        // Assert
        assert_eq!(data, decoded);
    }

    #[test]
    fn test_vdf_limiter_info_compact_round_trip() {
        let data = VDFLimiterInfo {
            output: H256::random(),
            global_step_number: 42,
            seed: H256::random(),
            next_seed: H256::random(),
            prev_output: H256::random(),
            last_step_checkpoints: H256List(vec![H256::random(), H256::random()]),
            steps: H256List(vec![H256::random(), H256::random()]),
            vdf_difficulty: Some(123),
            next_vdf_difficulty: Some(321),
        };

        // action
        let mut buffer = vec![];
        data.to_compact(&mut buffer);
        let (decoded, ..) = VDFLimiterInfo::from_compact(buffer.as_slice(), buffer.len());

        // Assert
        assert_eq!(data, decoded);
    }

    #[test]
    fn test_storage_transaction_ledger_rlp_round_trip() {
        // setup
        let data = DataTransactionLedger {
            ledger_id: DataLedger::Submit.into(),
            tx_root: H256::random(),
            tx_ids: H256List(vec![]),
            total_chunks: 55,
            expires: None,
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

        // action
        let mut buffer = vec![];
        data.encode(&mut buffer);
        let decoded = Decodable::decode(&mut buffer.as_slice()).unwrap();

        // Assert
        assert_eq!(data, decoded);
    }

    #[test]
    fn test_system_transaction_ledger_rlp_round_trip() {
        // setup
        let system = SystemTransactionLedger {
            ledger_id: SystemLedger::Commitment.into(),
            tx_ids: H256List(vec![H256::random(), H256::random()]),
        };

        // action
        let mut buffer = vec![];
        system.encode(&mut buffer);
        let decoded = Decodable::decode(&mut buffer.as_slice()).unwrap();

        // Assert
        assert_eq!(system, decoded);
    }

    #[test]
    fn test_irys_block_header_serde_round_trip() {
        // setup
        let header = mock_header();

        // action
        let serialized = serde_json::to_string_pretty(&header).unwrap();
        let deserialized: IrysBlockHeaderV1 = serde_json::from_str(&serialized).unwrap();

        // Assert
        assert_eq!(header, deserialized);
    }

    #[test]
    fn version_1_signature_hash_includes_poa_chunk() {
        let header = IrysBlockHeader::V1(mock_header());

        let mut changed_chunk = header.clone();
        changed_chunk.poa.chunk = Some(Base64(vec![0xA5; 32]));
        assert_ne!(
            header.signing_digest(CHAIN_ID),
            changed_chunk.signing_digest(CHAIN_ID)
        );
    }

    #[test]
    fn version_1_signing_preimage_matches_legacy_rlp() {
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

        let header = mock_header();
        let legacy = LegacyHeaderSigningFields {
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
            poa: LegacyPoaData {
                partition_chunk_offset: header.poa.partition_chunk_offset,
                partition_hash: header.poa.partition_hash,
                chunk: header.poa.chunk.clone(),
                ledger_id: header.poa.ledger_id,
                tx_path: header.poa.tx_path.clone(),
                data_path: header.poa.data_path.clone(),
            },
            reward_address: header.reward_address,
            reward_amount: header.reward_amount,
            miner_address: header.miner_address,
            timestamp: header.timestamp,
            system_ledgers: header.system_ledgers.clone(),
            data_ledgers: header.data_ledgers.clone(),
            evm_block_hash: header.evm_block_hash,
            vdf_limiter_info: header.vdf_limiter_info.clone(),
            oracle_irys_price: header.oracle_irys_price,
            ema_irys_price: header.ema_irys_price,
            treasury: header.treasury,
        };
        let mut legacy_inner = Vec::new();
        legacy.encode(&mut legacy_inner);
        let mut expected = Vec::new();
        encode_rlp_version(legacy_inner, 1, &mut expected);

        assert_eq!(
            IrysBlockHeader::V1(header).signing_digest(CHAIN_ID),
            keccak256(expected).0
        );
    }

    #[test]
    fn signed_version_2_json_api_and_compact_round_trip() {
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let signer = config.irys_signer();
        let mut header = IrysBlockHeader::V2(mock_header());
        signer.sign_block_header(&mut header).unwrap();

        let json = serde_json::to_string(&header).unwrap();
        let json_header: IrysBlockHeader = serde_json::from_str(&json).unwrap();
        assert_eq!(json_header.version(), 2);
        assert!(json_header.is_signature_valid(CHAIN_ID));
        assert_eq!(json_header, header);

        let combined = CombinedBlockHeader {
            irys: header.clone(),
            execution: ExecutionHeader::default(),
        };
        let api_json = serde_json::to_string(&combined).unwrap();
        let api_header: CombinedBlockHeader = serde_json::from_str(&api_json).unwrap();
        assert_eq!(api_header.irys.version(), 2);
        assert!(api_header.irys.is_signature_valid(CHAIN_ID));
        assert_eq!(api_header.irys, header);

        let mut buffer = Vec::new();
        header.to_compact(&mut buffer);
        let (compact_header, rest) = IrysBlockHeader::from_compact(&buffer, buffer.len());
        assert!(rest.is_empty());
        assert_eq!(compact_header.version(), 2);
        assert!(compact_header.is_signature_valid(CHAIN_ID));
        assert_eq!(compact_header, header);
    }

    #[test]
    fn test_irys_header_compact_round_trip() {
        // setup
        let mut header = mock_header();
        let mut buf = vec![];

        header.data_ledgers[DataLedger::Publish].proofs = Some(IngressProofsList(vec![vec![
            IngressProof::default().to_block_proof(),
            IngressProof::default().to_block_proof(),
            IngressProof::default().to_block_proof(),
        ]]));

        println!("{}", serde_json::to_string_pretty(&header).unwrap());

        // action
        header.to_compact(&mut buf);
        assert!(!buf.is_empty(), "expect data to be written into the buffer");
        let (derived_header, rest_of_the_buffer) = IrysBlockHeaderV1::from_compact(&buf, buf.len());
        assert!(
            rest_of_the_buffer.is_empty(),
            "the whole buffer should be read"
        );

        // assert
        assert_eq!(derived_header, header);
    }

    #[test]
    fn test_validate_tx_path() {
        let mut txs: Vec<DataTransactionHeader> = vec![DataTransactionHeader::default(); 10];
        for tx in txs.iter_mut() {
            tx.data_root = DataRoot(H256::from([3_u8; 32]));
            tx.data_size = 64
        }

        let (tx_root, proofs) =
            DataTransactionLedger::merklize_tx_root(0, &txs, TX_ROOT_TEST_CHUNK_SIZE).unwrap();

        let root = NotedRoot::<TxRootDomain>::from_header(tx_root.0);
        let mut block_chunk_offset = 0;
        for (leaf_index, proof) in proofs.into_iter().enumerate() {
            let entry =
                DataTransactionLedger::tx_root_entry(0, &txs[leaf_index], TX_ROOT_TEST_CHUNK_SIZE);
            let opened = verify_tx_root_proof_at_offset(
                &root,
                leaf_index,
                txs.len(),
                &NotedProof::from_block(proof.proof),
                &entry,
                block_chunk_offset,
            )
            .unwrap();
            assert_eq!(opened.start, block_chunk_offset);
            block_chunk_offset = opened.end;
        }
        assert_eq!(block_chunk_offset, 160);
    }

    #[test]
    fn test_irys_block_header_signing() {
        // setup
        let mut header = IrysBlockHeader::V1(mock_header());
        let testing_config = NodeConfig::testing();
        let config = Config::new_with_random_peer_id(testing_config);
        let signer = config.irys_signer();

        // action
        // sign the block header
        signer.sign_block_header(&mut header).unwrap();
        let block_hash = keccak256(header.signature.as_bytes()).0;

        // assert signature
        assert_eq!(H256::from(block_hash), header.block_hash);
        assert!(header.is_signature_valid(CHAIN_ID));
        let mut rng = StdRng::from_seed([42_u8; 32]);

        // assert that updating values changes the hash
        let fields: &[fn(&mut IrysBlockHeader) -> &mut [u8]] = &[
            |h: &mut IrysBlockHeader| h.height.as_mut_bytes(),
            |h: &mut IrysBlockHeader| h.last_diff_timestamp.as_mut_bytes(),
            |h: &mut IrysBlockHeader| h.solution_hash.as_bytes_mut(),
            |h: &mut IrysBlockHeader| h.previous_solution_hash.as_bytes_mut(),
            |h: &mut IrysBlockHeader| h.last_epoch_hash.as_bytes_mut(),
            |h: &mut IrysBlockHeader| h.chunk_hash.as_bytes_mut(),
            |h: &mut IrysBlockHeader| h.previous_block_hash.as_bytes_mut(),
            |h: &mut IrysBlockHeader| h.reward_address.as_mut_bytes(),
            |h: &mut IrysBlockHeader| h.miner_address.as_mut_bytes(),
            |h: &mut IrysBlockHeader| h.timestamp.as_mut_bytes(),
            |h: &mut IrysBlockHeader| h.data_ledgers[0].ledger_id.as_mut_bytes(),
            |h: &mut IrysBlockHeader| h.data_ledgers[0].total_chunks.as_mut_bytes(),
            |h: &mut IrysBlockHeader| h.evm_block_hash.as_mut_bytes(),
            |h: &mut IrysBlockHeader| h.vdf_limiter_info.global_step_number.as_mut_bytes(),
        ];
        for get_field in fields {
            let mut header_clone = header.clone();
            let get_field = get_field(&mut header_clone);
            rng.fill(get_field);
            assert!(!header_clone.is_signature_valid(CHAIN_ID));
        }

        // assert that changing the block hash changes the validation result to invalid
        header.block_hash = H256::random();
        assert!(!header.is_signature_valid(CHAIN_ID));
    }

    /// A version 2 capacity header has no PoA chunk. A data header still
    /// binds the carried chunk to `chunk_hash` before the signature check
    /// spends a commitment hash on a chunk that cannot pass.
    #[test]
    fn version_2_capacity_header_carries_no_poa_chunk() {
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let consensus = &config.consensus;

        let mut capacity = IrysBlockHeader::V2(mock_header());
        capacity.vdf_limiter_info.global_step_number = 1;
        capacity.vdf_limiter_info.steps = H256List(vec![H256::zero()]);
        capacity.poa.tx_path = None;
        capacity.poa.data_path = None;
        capacity.poa.ledger_id = None;
        capacity.poa.chunk = None;
        config
            .irys_signer()
            .sign_block_header(&mut capacity)
            .unwrap();
        crate::reset_mining_hash_count();
        assert!(
            capacity.is_signature_and_poa_chunk_valid(consensus),
            "a version 2 capacity header with no chunk is authentic"
        );
        assert!(
            crate::mining_hash_count() > 0,
            "a valid capacity header reaches the commitment hash"
        );

        let mut carried = capacity.clone();
        carried.poa.chunk = Some(Base64(vec![0xA5; 32]));
        assert!(carried.is_signature_valid(consensus.chain_id));
        crate::reset_mining_hash_count();
        assert!(
            !carried.is_signature_and_poa_chunk_valid(consensus),
            "a version 2 capacity header must not carry a chunk"
        );
        assert_eq!(
            crate::mining_hash_count(),
            0,
            "a carried capacity chunk is refused before the commitment hash"
        );

        let chunk = vec![0xA5; 32];
        let mut data = capacity;
        data.poa.ledger_id = Some(DataLedger::Publish.into());
        data.poa.tx_path = Some(Base64(vec![1; 16]));
        data.poa.data_path = Some(Base64(vec![2; 16]));
        data.poa.chunk = Some(Base64(chunk.clone()));
        data.chunk_hash = H256::from(crate::hash_sha256(&chunk));
        config.irys_signer().sign_block_header(&mut data).unwrap();
        assert!(data.is_signature_and_poa_chunk_valid(consensus));

        let mut missing = data;
        missing.poa.chunk = None;
        assert!(missing.is_signature_valid(consensus.chain_id));
        crate::reset_mining_hash_count();
        assert!(!missing.is_signature_and_poa_chunk_valid(consensus));
        assert_eq!(crate::mining_hash_count(), 0);
    }

    #[test]
    fn version_2_capacity_json_omits_the_chunk_key() {
        let mut capacity = IrysBlockHeader::V2(mock_header());
        capacity.poa.tx_path = None;
        capacity.poa.data_path = None;
        capacity.poa.ledger_id = None;
        capacity.poa.chunk = None;
        let json = serde_json::to_value(&capacity).unwrap();
        assert!(
            json.pointer("/poa/chunk").is_none(),
            "capacity JSON omits chunk: {json}"
        );
        let back: IrysBlockHeader = serde_json::from_value(json).unwrap();
        assert_eq!(back.poa.chunk, None);
        assert_eq!(back, capacity);

        let mut carried = capacity.clone();
        carried.poa.chunk = Some(Base64(vec![1]));
        let carried_json = serde_json::to_value(&carried).unwrap();
        assert!(carried_json.pointer("/poa/chunk").is_some());

        let mut v1 = IrysBlockHeader::V1(mock_header());
        v1.poa.chunk = None;
        let v1_json = serde_json::to_value(&v1).unwrap();
        assert!(v1_json.pointer("/poa/chunk").unwrap().is_null());
    }

    #[test]
    fn version_2_full_header_authentication_checks_the_poa_chunk() {
        let chunk = vec![0xA5; 32];
        let mut header = IrysBlockHeader::V2(mock_header());
        header.vdf_limiter_info.global_step_number = 1;
        header.vdf_limiter_info.steps = H256List(vec![H256::zero()]);
        header.poa.ledger_id = Some(DataLedger::Publish.into());
        header.poa.tx_path = Some(Base64(vec![1; 16]));
        header.poa.data_path = Some(Base64(vec![2; 16]));
        header.chunk_hash = H256::from(crate::hash_sha256(&chunk));
        header.poa.chunk = Some(Base64(chunk));
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        config.irys_signer().sign_block_header(&mut header).unwrap();
        // The testing chunk size is not the mainnet one, so the limit must follow the config.
        let chunk_size = config.consensus.chunk_size;
        assert_ne!(chunk_size, crate::ConsensusConfig::CHUNK_SIZE);

        assert!(header.is_signature_and_poa_chunk_valid(&config.consensus));

        let mut changed = header.clone();
        changed.poa.chunk = Some(Base64(vec![0x5A; 32]));
        assert!(changed.is_signature_valid(CHAIN_ID));
        assert!(!changed.is_signature_and_poa_chunk_valid(&config.consensus));

        let mut missing = header.clone();
        missing.poa.chunk = None;
        assert!(missing.is_signature_valid(CHAIN_ID));
        assert!(!missing.is_signature_and_poa_chunk_valid(&config.consensus));

        let mut too_long = header;
        let chunk_limit = usize::try_from(chunk_size).unwrap();
        let oversized_chunk = vec![0; chunk_limit + 1];
        too_long.chunk_hash = H256::from(crate::hash_sha256(&oversized_chunk));
        too_long.poa.chunk = Some(Base64(oversized_chunk));
        config
            .irys_signer()
            .sign_block_header(&mut too_long)
            .unwrap();
        assert!(too_long.is_signature_valid(CHAIN_ID));
        assert_eq!(
            H256::from(crate::hash_sha256(
                too_long.poa.chunk.as_ref().unwrap().as_ref()
            )),
            too_long.chunk_hash
        );
        assert!(!too_long.is_signature_and_poa_chunk_valid(&config.consensus));
    }

    /// A peer can send proof groups that do not match the transaction ids.
    /// The block hash still covers that list, so a correct hash and signature
    /// are not enough. Full-header admission rejects the shape before it hashes.
    #[test]
    fn version_2_full_header_rejects_unmatched_proof_groups() {
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let consensus = &config.consensus;
        let proof = IngressProof::default().to_block_proof();

        let signed = |tx_count: usize, groups: Option<Vec<Vec<_>>>| {
            let mut inner = mock_header();
            inner.vdf_limiter_info.global_step_number = 1;
            inner.vdf_limiter_info.steps = H256List(vec![H256::zero()]);
            inner.data_ledgers[0].tx_ids = H256List(
                (1..=tx_count)
                    .map(|byte| H256::from([u8::try_from(byte).unwrap(); 32]))
                    .collect(),
            );
            inner.data_ledgers[0].proofs = groups.map(IngressProofsList);
            // The mock PoA is capacity. A version 2 capacity header has no chunk.
            inner.poa.chunk = None;
            inner.poa.ledger_id = None;
            let mut header = IrysBlockHeader::V2(inner);
            config.irys_signer().sign_block_header(&mut header).unwrap();
            assert!(
                header.is_signature_valid(consensus.chain_id),
                "the block hash and signature are correct"
            );
            header
        };

        let absent = signed(0, None);
        assert!(absent.is_signature_and_poa_chunk_valid(consensus));

        let matched = signed(2, Some(vec![vec![proof.clone()], vec![proof.clone()]]));
        assert!(matched.is_signature_and_poa_chunk_valid(consensus));

        let extra_empty = signed(1, Some(vec![vec![proof.clone()], vec![]]));
        assert!(!extra_empty.is_signature_and_poa_chunk_valid(consensus));

        let missing = signed(2, Some(vec![vec![proof.clone()]]));
        assert!(!missing.is_signature_and_poa_chunk_valid(consensus));

        let empty_middle = signed(3, Some(vec![vec![proof.clone()], vec![], vec![proof]]));
        assert!(!empty_middle.is_signature_and_poa_chunk_valid(consensus));
    }

    fn ids(count: u64) -> H256List {
        H256List((1..=count).map(H256::from_low_u64_be).collect())
    }

    fn proof_groups(sizes: &[usize]) -> Option<IngressProofsList> {
        let proof = IngressProof::default().to_block_proof();
        Some(IngressProofsList(
            sizes
                .iter()
                .map(|size| vec![proof.clone(); *size])
                .collect(),
        ))
    }

    fn signed_v2(config: &Config, build: impl FnOnce(&mut IrysBlockHeaderV1)) -> IrysBlockHeader {
        let mut inner = mock_header();
        // Admission refuses an empty step list. A caller that replaces `steps`
        // must set `global_step_number` to at least that length.
        inner.vdf_limiter_info.global_step_number = 1;
        inner.vdf_limiter_info.steps = H256List(vec![H256::zero()]);
        build(&mut inner);
        // A version 2 capacity header carries no chunk. Callers that set both
        // paths keep the chunk the mock header already has.
        if inner.poa.tx_path.is_none() && inner.poa.data_path.is_none() {
            inner.poa.chunk = None;
            inner.poa.ledger_id = None;
        }
        let mut header = IrysBlockHeader::V2(inner);
        config.irys_signer().sign_block_header(&mut header).unwrap();
        assert!(
            header.is_signature_valid(config.consensus.chain_id),
            "the block hash and signature are correct, so only the admission bounds can reject"
        );
        header
    }

    /// Admission after signing. The counter ignores the hashes `sign` already did.
    fn groups_hashed_by_admission(
        header: &IrysBlockHeader,
        consensus: &crate::ConsensusConfig,
    ) -> (bool, u64) {
        crate::reset_ingress_proof_group_hash_count();
        let admitted = header.is_signature_and_poa_chunk_valid(consensus);
        (admitted, crate::ingress_proof_group_hash_count())
    }

    /// The mining hash reads path bytes and checkpoint lists. Signing does too,
    /// so the count starts after the signature assert.
    fn mining_hashes_by_admission(
        header: &IrysBlockHeader,
        consensus: &crate::ConsensusConfig,
    ) -> (bool, u64) {
        crate::reset_mining_hash_count();
        let admitted = header.is_signature_and_poa_chunk_valid(consensus);
        (admitted, crate::mining_hash_count())
    }

    /// Each bound uses the same limit full validation uses. A header at that
    /// limit passes admission. One step past it is [`V2AdmissionError::Bound`],
    /// which is not a validation error.
    #[test]
    fn admission_accepts_a_header_at_each_validation_bound() {
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let consensus = &config.consensus;

        let base = unbound_v2(|_| {});
        base.check_v2_admission_bounds(consensus)
            .expect("the base header is inside every validation bound");
        IrysBlockHeader::V1(mock_header())
            .check_v2_admission_bounds(consensus)
            .expect("version 1 does not use these bounds");

        let max_tx = max_tx_path_len();
        assert_bound(
            consensus,
            unbound_v2(|inner| inner.poa.tx_path = Some(Base64(vec![1; max_tx]))),
            unbound_v2(|inner| inner.poa.tx_path = Some(Base64(vec![1; max_tx + 1]))),
            "transaction path",
        );
        let max_data = irys_data_tree::max_chunk_path_len();
        assert_bound(
            consensus,
            unbound_v2(|inner| inner.poa.data_path = Some(Base64(vec![1; max_data]))),
            unbound_v2(|inner| inner.poa.data_path = Some(Base64(vec![1; max_data + 1]))),
            "data path",
        );

        let checkpoints = consensus.vdf.num_checkpoints_in_vdf_step;
        assert_bound(
            consensus,
            unbound_v2(|inner| {
                inner.vdf_limiter_info.last_step_checkpoints =
                    H256List(vec![H256::zero(); checkpoints]);
            }),
            unbound_v2(|inner| {
                inner.vdf_limiter_info.last_step_checkpoints =
                    H256List(vec![H256::zero(); checkpoints + 1]);
            }),
            "last step checkpoints",
        );

        assert_bound(
            consensus,
            unbound_v2(|inner| {
                inner.vdf_limiter_info.global_step_number = 2;
                inner.vdf_limiter_info.steps = H256List(vec![H256::zero(); 2]);
            }),
            unbound_v2(|inner| {
                inner.vdf_limiter_info.global_step_number = 2;
                inner.vdf_limiter_info.steps = H256List(vec![H256::zero(); 3]);
            }),
            "vdf steps",
        );
        let empty_steps = unbound_v2(|inner| {
            inner.vdf_limiter_info.global_step_number = 1;
            inner.vdf_limiter_info.steps = H256List(vec![]);
        });
        assert_eq!(
            empty_steps.check_v2_admission_bounds(consensus),
            Err(V2AdmissionError::Bound("vdf steps"))
        );

        let per_block = consensus.mempool.max_commitment_txs_per_block;
        assert_bound(
            consensus,
            unbound_v2(|inner| {
                inner.height = 1;
                inner.system_ledgers = vec![commitment_ledger(per_block)];
            }),
            unbound_v2(|inner| {
                inner.height = 1;
                inner.system_ledgers = vec![commitment_ledger(per_block + 1)];
            }),
            "commitment transactions",
        );
        let epoch_len = consensus.epoch.num_blocks_in_epoch;
        let ceiling = per_block.saturating_mul(epoch_len.saturating_sub(1));
        assert_bound(
            consensus,
            unbound_v2(|inner| {
                inner.height = epoch_len;
                inner.system_ledgers = vec![commitment_ledger(ceiling)];
            }),
            unbound_v2(|inner| {
                inner.height = epoch_len;
                inner.system_ledgers = vec![commitment_ledger(ceiling + 1)];
            }),
            "commitment transactions",
        );

        let pre_cascade = unbound_v2(|_| {});
        pre_cascade
            .check_v2_admission_bounds(consensus)
            .expect("Publish then Submit is a validation shape");
        let post_cascade = unbound_v2(|inner| {
            for ledger_id in [DataLedger::OneYear, DataLedger::ThirtyDay] {
                let mut ledger = inner.data_ledgers[1].clone();
                ledger.ledger_id = ledger_id.get_id();
                inner.data_ledgers.push(ledger);
            }
        });
        post_cascade
            .check_v2_admission_bounds(consensus)
            .expect("the four-ledger list is a validation shape");
        let wrong_order = unbound_v2(|inner| inner.data_ledgers.swap(0, 1));
        assert_eq!(
            wrong_order.check_v2_admission_bounds(consensus),
            Err(V2AdmissionError::Bound("data ledgers"))
        );

        let max_publish = consensus.mempool.max_publish_txs_per_block;
        assert_bound(
            consensus,
            unbound_v2(|inner| {
                inner.data_ledgers[0].tx_ids = ids(max_publish);
                inner.data_ledgers[0].proofs = proof_groups(&vec![1; max_publish as usize]);
            }),
            unbound_v2(|inner| {
                inner.data_ledgers[0].tx_ids = ids(max_publish + 1);
                inner.data_ledgers[0].proofs = proof_groups(&vec![1; max_publish as usize + 1]);
            }),
            "publish transactions",
        );

        let max_term = consensus.mempool.max_data_txs_per_block;
        assert_bound(
            consensus,
            unbound_v2(|inner| inner.data_ledgers[1].tx_ids = ids(max_term)),
            unbound_v2(|inner| inner.data_ledgers[1].tx_ids = ids(max_term + 1)),
            "term transactions",
        );

        let max_per_tx = usize::from(
            consensus
                .hardforks
                .max_ingress_proofs_per_tx_at(base.timestamp_secs()),
        );
        assert_bound(
            consensus,
            unbound_v2(|inner| {
                inner.data_ledgers[0].tx_ids = ids(1);
                inner.data_ledgers[0].proofs = proof_groups(&[max_per_tx]);
            }),
            unbound_v2(|inner| {
                inner.data_ledgers[0].tx_ids = ids(1);
                inner.data_ledgers[0].proofs = proof_groups(&[max_per_tx + 1]);
            }),
            "publish proofs",
        );
    }

    fn unbound_v2(build: impl FnOnce(&mut IrysBlockHeaderV1)) -> IrysBlockHeader {
        let mut inner = mock_header();
        inner.height = 1;
        inner.vdf_limiter_info.global_step_number = 1;
        inner.vdf_limiter_info.steps = H256List(vec![H256::zero()]);
        build(&mut inner);
        IrysBlockHeader::V2(inner)
    }

    fn commitment_ledger(count: u64) -> SystemTransactionLedger {
        SystemTransactionLedger {
            ledger_id: SystemLedger::Commitment.get_id(),
            tx_ids: ids(count),
        }
    }

    fn assert_bound(
        consensus: &crate::ConsensusConfig,
        at_limit: IrysBlockHeader,
        past_limit: IrysBlockHeader,
        bound: &'static str,
    ) {
        at_limit
            .check_v2_admission_bounds(consensus)
            .unwrap_or_else(|error| {
                panic!("{bound} at the validation maximum must be admitted, got {error}")
            });
        assert_eq!(
            past_limit.check_v2_admission_bounds(consensus),
            Err(V2AdmissionError::Bound(bound)),
            "{bound} one past the validation maximum"
        );
    }

    /// A noted transaction path is 40 bytes times 1 to 33 steps (1,320 bytes max).
    /// A data path stops at the chunk path of chunk 0 of the largest upload.
    /// The last-step checkpoint list stops at the configured count. One byte
    /// or one checkpoint past that maximum is rejected before the mining hash.
    /// A longer step list stays admitted when `global_step_number` covers it.
    /// Version 1 is unchanged.
    #[test]
    fn version_2_admission_bounds_paths_and_last_step_checkpoints() {
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let consensus = &config.consensus;
        let max_tx_path = max_tx_path_len();
        assert_eq!(max_tx_path, 1_320);
        let max_data_path = irys_data_tree::max_chunk_path_len();
        let checkpoints = consensus.vdf.num_checkpoints_in_vdf_step;

        let tx_depth_26 = signed_v2(&config, |inner| {
            inner.poa.tx_path = Some(Base64(vec![0_u8; 27 * 40]));
        });
        let (admitted, hashed) = mining_hashes_by_admission(&tx_depth_26, consensus);
        assert!(
            admitted,
            "a depth-26 noted transaction path at 1080 bytes must be admitted"
        );
        assert_eq!(hashed, 1, "admission hashes the mining fields once");

        let tx_exact = signed_v2(&config, |inner| {
            inner.poa.tx_path = Some(Base64(vec![0_u8; max_tx_path]));
        });
        let (admitted, hashed) = mining_hashes_by_admission(&tx_exact, consensus);
        assert!(
            admitted,
            "a transaction path at 1320 bytes must be admitted"
        );
        assert_eq!(hashed, 1, "admission hashes the mining fields once");

        let tx_over = signed_v2(&config, |inner| {
            inner.poa.tx_path = Some(Base64(vec![0_u8; max_tx_path + 1]));
        });
        let (admitted, hashed) = mining_hashes_by_admission(&tx_over, consensus);
        assert!(
            !admitted,
            "one byte over the transaction path maximum must be rejected"
        );
        assert_eq!(
            hashed, 0,
            "an oversized transaction path must not be hashed"
        );

        let data_exact = signed_v2(&config, |inner| {
            inner.poa.data_path = Some(Base64(vec![0_u8; max_data_path]));
        });
        let (admitted, hashed) = mining_hashes_by_admission(&data_exact, consensus);
        assert!(
            admitted,
            "the longest data path validation allows must be admitted"
        );
        assert_eq!(hashed, 1);

        let data_over = signed_v2(&config, |inner| {
            inner.poa.data_path = Some(Base64(vec![0_u8; max_data_path + 1]));
        });
        let (admitted, hashed) = mining_hashes_by_admission(&data_over, consensus);
        assert!(
            !admitted,
            "one byte over the data path maximum must be rejected"
        );
        assert_eq!(hashed, 0, "an oversized data path must not be hashed");

        let step_count = checkpoints + 8;
        let checkpoints_exact = signed_v2(&config, |inner| {
            inner.vdf_limiter_info.global_step_number = u64::try_from(step_count).unwrap();
            inner.vdf_limiter_info.last_step_checkpoints =
                H256List(vec![H256::zero(); checkpoints]);
            inner.vdf_limiter_info.steps = H256List(vec![H256::zero(); step_count]);
        });
        let (admitted, hashed) = mining_hashes_by_admission(&checkpoints_exact, consensus);
        assert!(
            admitted,
            "the configured checkpoint count must be admitted, and a longer step list stays admitted when it fits global_step_number"
        );
        assert_eq!(hashed, 1);

        let checkpoints_over = signed_v2(&config, |inner| {
            inner.vdf_limiter_info.last_step_checkpoints =
                H256List(vec![H256::zero(); checkpoints + 1]);
        });
        let (admitted, hashed) = mining_hashes_by_admission(&checkpoints_over, consensus);
        assert!(
            !admitted,
            "one checkpoint over the configured count must be rejected"
        );
        assert_eq!(hashed, 0, "an oversized checkpoint list must not be hashed");

        let mut version_1 = mock_header();
        version_1.poa.tx_path = Some(Base64(vec![0_u8; max_tx_path + 1]));
        version_1.vdf_limiter_info.last_step_checkpoints =
            H256List(vec![H256::zero(); checkpoints + 1]);
        let mut version_1 = IrysBlockHeader::V1(version_1);
        config
            .irys_signer()
            .sign_block_header(&mut version_1)
            .unwrap();
        let (admitted, hashed) = mining_hashes_by_admission(&version_1, consensus);
        assert!(
            admitted,
            "version 1 admission does not use the version 2 bounds"
        );
        assert_eq!(hashed, 0, "a version 1 id is the hash of the signature");
    }

    /// Version 2 JSON stores recovery byte 27 or 28. Bytes 0, 1 and 35 are
    /// refused on the header signature and on an ingress proof inside the header.
    /// Version 1 still accepts byte 0.
    #[test]
    fn version_2_json_accepts_only_recovery_bytes_27_and_28() {
        use crate::ToBase58 as _;

        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let header = signed_v2(&config, |inner| {
            inner.data_ledgers[0].proofs = proof_groups(&[1]);
        });
        let canonical = header.signature.as_bytes();
        let json = serde_json::to_value(&header).unwrap();

        let with_recovery = |value: &serde_json::Value, recovery: u8| {
            let mut bytes = canonical;
            bytes[64] = recovery;
            let mut updated = value.clone();
            updated["signature"] = serde_json::Value::String(bytes.as_slice().to_base58());
            updated
        };
        for recovery in [27_u8, 28] {
            serde_json::from_value::<IrysBlockHeader>(with_recovery(&json, recovery))
                .unwrap_or_else(|err| panic!("recovery {recovery} must decode: {err}"));
        }
        for recovery in [0_u8, 1, 35] {
            let err = serde_json::from_value::<IrysBlockHeader>(with_recovery(&json, recovery))
                .expect_err("a version 2 header must refuse this recovery byte");
            assert!(
                err.to_string().contains("27 or 28"),
                "recovery {recovery}: {err}"
            );
        }

        let mut proof_json = json;
        let proof_signature = header.data_ledgers[0].proofs.as_ref().unwrap().0[0][0]
            .signature
            .as_bytes();
        let mut proof_bytes = proof_signature;
        proof_bytes[64] = 0;
        proof_json["dataLedgers"][0]["proofs"][0][0]["signature"] =
            serde_json::Value::String(proof_bytes.as_slice().to_base58());
        let err = serde_json::from_value::<IrysBlockHeader>(proof_json)
            .expect_err("a version 2 ingress proof must refuse recovery byte 0");
        assert!(err.to_string().contains("27 or 28"), "{err}");

        let mut version_1 = IrysBlockHeader::V1((*header).clone());
        config
            .irys_signer()
            .sign_block_header(&mut version_1)
            .unwrap();
        let mut version_1_json = serde_json::to_value(&version_1).unwrap();
        let mut version_1_bytes = version_1.signature.as_bytes();
        version_1_bytes[64] = 0;
        version_1_json["signature"] =
            serde_json::Value::String(version_1_bytes.as_slice().to_base58());
        serde_json::from_value::<IrysBlockHeader>(version_1_json)
            .expect("version 1 still accepts recovery byte 0");
    }

    /// A version 2 ledger may arrive as a positional array. Proofs are index 5.
    /// Recovery bytes 0, 1 and 35 are refused. Bytes 27 and 28 decode.
    /// Version 1 keeps the same array.
    #[test]
    fn version_2_positional_ledger_checks_proof_recovery_bytes() {
        use crate::ToBase58 as _;

        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let header = signed_v2(&config, |inner| {
            inner.data_ledgers[0].proofs = proof_groups(&[1]);
        });
        let proof_signature = header.data_ledgers[0].proofs.as_ref().unwrap().0[0][0]
            .signature
            .as_bytes();
        let json = serde_json::to_value(&header).unwrap();
        let keys = [
            "ledgerId",
            "txRoot",
            "txIds",
            "totalChunks",
            "expires",
            "proofs",
            "requiredProofCount",
        ];

        let positional = |recovery: u8| {
            let mut value = json.clone();
            let ledger = value["dataLedgers"][0].take();
            let mut fields: Vec<serde_json::Value> = keys
                .iter()
                .map(|key| ledger.get(*key).cloned().unwrap_or(serde_json::Value::Null))
                .collect();
            let mut bytes = proof_signature;
            bytes[64] = recovery;
            fields[5][0][0]["signature"] = serde_json::Value::String(bytes.as_slice().to_base58());
            value["dataLedgers"][0] = serde_json::Value::Array(fields);
            value
        };

        for recovery in [27_u8, 28] {
            serde_json::from_value::<IrysBlockHeader>(positional(recovery))
                .unwrap_or_else(|err| panic!("positional recovery {recovery} must decode: {err}"));
        }
        for recovery in [0_u8, 1, 35] {
            let err = serde_json::from_value::<IrysBlockHeader>(positional(recovery))
                .expect_err("a positional version 2 proof must refuse this recovery byte");
            assert!(
                err.to_string().contains("27 or 28"),
                "positional recovery {recovery}: {err}"
            );
        }

        let mut version_1 = IrysBlockHeader::V1((*header).clone());
        config
            .irys_signer()
            .sign_block_header(&mut version_1)
            .unwrap();
        let mut version_1_json = serde_json::to_value(&version_1).unwrap();
        let ledger = version_1_json["dataLedgers"][0].take();
        version_1_json["dataLedgers"][0] = serde_json::Value::Array(
            keys.iter()
                .map(|key| ledger.get(*key).cloned().unwrap_or(serde_json::Value::Null))
                .collect(),
        );
        serde_json::from_value::<IrysBlockHeader>(version_1_json)
            .expect("version 1 still accepts a positional ledger");
    }

    /// Version 2 compact stores parity as 0 or 1. A larger byte is refused on
    /// the header signature and on an ingress proof. Version 1 still decodes it.
    #[test]
    fn version_2_compact_accepts_only_recovery_byte_0_or_1() {
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let mut header = signed_v2(&config, |inner| {
            inner.data_ledgers[0].proofs = proof_groups(&[1]);
        });
        header.data_ledgers[0].proofs.as_mut().unwrap().0[0][0].signature =
            IrysSignature::new(Signature::new(
                U256::from_be_bytes([0x11; 32]).into(),
                U256::from_be_bytes([0x22; 32]).into(),
                false,
            ));
        let mut buf = Vec::new();
        let _ = header.to_compact(&mut buf);
        v2_compact_recovery_is_strict(&buf[1..]).expect("a produced version 2 header is strict");

        let header_r = header.signature.reth_signature().r().to_le_bytes::<32>();
        let header_at = find_compact_r(&buf, header_r);
        let mut bad_header = buf.clone();
        bad_header[header_at + 64] = 2;
        assert!(
            v2_compact_recovery_is_strict(&bad_header[1..]).is_err(),
            "compact recovery byte 2 must be refused"
        );

        let proof_r = header.data_ledgers[0].proofs.as_ref().unwrap().0[0][0]
            .signature
            .reth_signature()
            .r()
            .to_le_bytes::<32>();
        let proof_at = find_compact_r(&buf, proof_r);
        let mut bad_proof = buf.clone();
        bad_proof[proof_at + 64] = 27;
        assert!(
            v2_compact_recovery_is_strict(&bad_proof[1..]).is_err(),
            "compact recovery byte 27 must be refused"
        );
        bad_proof[proof_at + 64] = 1;
        v2_compact_recovery_is_strict(&bad_proof[1..])
            .expect("compact parity 1 stays inside the accepted set");

        let mut version_1 = IrysBlockHeader::V1((*header).clone());
        config
            .irys_signer()
            .sign_block_header(&mut version_1)
            .unwrap();
        let mut version_1_buf = Vec::new();
        let _ = version_1.to_compact(&mut version_1_buf);
        let version_1_r = version_1.signature.reth_signature().r().to_le_bytes::<32>();
        let version_1_at = find_compact_r(&version_1_buf, version_1_r);
        version_1_buf[version_1_at + 64] = 35;
        let _ = IrysBlockHeader::from_compact(&version_1_buf, version_1_buf.len());
    }

    fn find_compact_r(buf: &[u8], r: impl AsRef<[u8]>) -> usize {
        let r = r.as_ref();
        buf.windows(r.len())
            .position(|window| window == r)
            .expect("signature r is present in the compact bytes")
    }

    /// A step list as long as `global_step_number` is admitted and hashed once.
    /// One more step, or an empty list, is refused before any commitment hash.
    /// A missing chunk, or a chunk one byte over the configured size, is also
    /// refused before that hash. The chunk bytes are checked after the signature.
    #[test]
    fn version_2_admission_bounds_vdf_steps_and_chunk_length_before_the_hash() {
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let consensus = &config.consensus;
        let step_count = 64_usize;

        let consistent = signed_v2(&config, |inner| {
            inner.vdf_limiter_info.global_step_number = step_count as u64;
            inner.vdf_limiter_info.steps = H256List(vec![H256::repeat_byte(1); step_count]);
        });
        let (admitted, hashed) = mining_hashes_by_admission(&consistent, consensus);
        assert!(
            admitted,
            "a step list as long as global_step_number must be admitted"
        );
        assert_eq!(hashed, 1, "a consistent step list is hashed once");

        let one_over = signed_v2(&config, |inner| {
            inner.vdf_limiter_info.global_step_number = step_count as u64;
            inner.vdf_limiter_info.steps = H256List(vec![H256::repeat_byte(1); step_count + 1]);
        });
        let (admitted, hashed) = mining_hashes_by_admission(&one_over, consensus);
        assert!(
            !admitted,
            "one step over global_step_number must be rejected"
        );
        assert_eq!(hashed, 0, "one step too many must not be hashed");

        let empty = signed_v2(&config, |inner| {
            inner.vdf_limiter_info.global_step_number = step_count as u64;
            inner.vdf_limiter_info.steps = H256List::new();
        });
        let (admitted, hashed) = mining_hashes_by_admission(&empty, consensus);
        assert!(!admitted, "an empty step list must be rejected");
        assert_eq!(hashed, 0, "an empty step list must not be hashed");

        let missing_chunk = signed_v2(&config, |inner| {
            inner.vdf_limiter_info.global_step_number = 1;
            inner.vdf_limiter_info.steps = H256List(vec![H256::zero()]);
            inner.poa.ledger_id = Some(DataLedger::Publish.into());
            inner.poa.tx_path = Some(Base64(vec![1; 16]));
            inner.poa.data_path = Some(Base64(vec![2; 16]));
            inner.poa.chunk = None;
        });
        let (admitted, hashed) = mining_hashes_by_admission(&missing_chunk, consensus);
        assert!(
            !admitted,
            "a version 2 data header with no chunk must be rejected"
        );
        assert_eq!(hashed, 0, "a missing data chunk must not be hashed");

        let chunk_limit = usize::try_from(consensus.chunk_size).unwrap();
        let too_long = signed_v2(&config, |inner| {
            inner.vdf_limiter_info.global_step_number = 1;
            inner.vdf_limiter_info.steps = H256List(vec![H256::zero()]);
            inner.poa.ledger_id = Some(DataLedger::Publish.into());
            inner.poa.tx_path = Some(Base64(vec![1; 16]));
            inner.poa.data_path = Some(Base64(vec![2; 16]));
            let bytes = vec![0_u8; chunk_limit + 1];
            inner.chunk_hash = H256::from(crate::hash_sha256(&bytes));
            inner.poa.chunk = Some(Base64(bytes));
        });
        let (admitted, hashed) = mining_hashes_by_admission(&too_long, consensus);
        assert!(
            !admitted,
            "a chunk one byte over the configured size must be rejected"
        );
        assert_eq!(
            hashed, 0,
            "a chunk one byte over the configured size must not be hashed"
        );
    }

    fn consensus_with_caps(
        config: &Config,
        per_tx: u16,
        per_block: u16,
        publish: u64,
        data: u64,
        commitment: u64,
    ) -> crate::ConsensusConfig {
        let mut consensus = config.consensus.clone();
        consensus.hardforks.frontier.max_ingress_proofs_per_tx = per_tx;
        consensus.hardforks.frontier.max_ingress_proofs_per_block = per_block;
        consensus.mempool.max_publish_txs_per_block = publish;
        consensus.mempool.max_data_txs_per_block = data;
        consensus.mempool.max_commitment_txs_per_block = commitment;
        consensus
    }

    /// A header at the configured proof caps is admitted and its groups are hashed.
    /// One proof past either cap is rejected with no group hash.
    #[test]
    fn version_2_admission_uses_the_configured_proof_caps() {
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let mut consensus = consensus_with_caps(&config, 2, 4, 10, 100, 100);
        // The per-signer cap cannot exceed the per-transaction cap.
        consensus
            .hardforks
            .frontier
            .max_ingress_proofs_per_signer_per_tx = 2;

        let exact = signed_v2(&config, |inner| {
            inner.data_ledgers[0].tx_ids = ids(2);
            inner.data_ledgers[0].proofs = proof_groups(&[2, 2]);
        });
        let (admitted, hashed) = groups_hashed_by_admission(&exact, &consensus);
        assert!(admitted, "a header at both proof caps must be admitted");
        assert_eq!(hashed, 2, "admission hashes each group once");

        let group_over = signed_v2(&config, |inner| {
            inner.data_ledgers[0].tx_ids = ids(1);
            inner.data_ledgers[0].proofs = proof_groups(&[3]);
        });
        let (admitted, hashed) = groups_hashed_by_admission(&group_over, &consensus);
        assert!(
            !admitted,
            "one proof over the per-transaction cap must be rejected"
        );
        assert_eq!(hashed, 0, "an over-limit group must not be hashed");

        let total_over = signed_v2(&config, |inner| {
            inner.data_ledgers[0].tx_ids = ids(3);
            inner.data_ledgers[0].proofs = proof_groups(&[2, 2, 1]);
        });
        let (admitted, hashed) = groups_hashed_by_admission(&total_over, &consensus);
        assert!(
            !admitted,
            "one proof over the per-block cap must be rejected"
        );
        assert_eq!(hashed, 0, "an over-limit block total must not hash a group");
    }

    /// Proof bytes belong only on Publish, and only when that ledger has transactions.
    #[test]
    fn version_2_admission_allows_proofs_only_on_a_non_empty_publish_ledger() {
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let consensus = &config.consensus;

        let on_submit = signed_v2(&config, |inner| {
            inner.data_ledgers[1].tx_ids = ids(1);
            inner.data_ledgers[1].proofs = proof_groups(&[1]);
        });
        let (admitted, hashed) = groups_hashed_by_admission(&on_submit, consensus);
        assert!(!admitted, "a Submit proof list must be rejected");
        assert_eq!(hashed, 0, "a Submit proof list must not be hashed");

        let count_on_submit = signed_v2(&config, |inner| {
            inner.data_ledgers[0].tx_ids = ids(1);
            inner.data_ledgers[0].proofs = proof_groups(&[1]);
            inner.data_ledgers[1].required_proof_count = Some(1);
        });
        let (admitted, hashed) = groups_hashed_by_admission(&count_on_submit, consensus);
        assert!(!admitted, "required_proof_count belongs only on Publish");
        assert_eq!(hashed, 0);

        let empty_list = signed_v2(&config, |inner| {
            inner.data_ledgers[0].tx_ids = H256List::new();
            inner.data_ledgers[0].proofs = Some(IngressProofsList::default());
        });
        let (admitted, hashed) = groups_hashed_by_admission(&empty_list, consensus);
        assert!(
            !admitted,
            "an empty Publish ledger has proofs absent, not an empty list"
        );
        assert_eq!(hashed, 0);

        let missing = signed_v2(&config, |inner| {
            inner.data_ledgers[0].tx_ids = ids(1);
            inner.data_ledgers[0].proofs = None;
        });
        let (admitted, _) = groups_hashed_by_admission(&missing, consensus);
        assert!(!admitted, "a Publish transaction requires its proof group");
    }

    /// Ledger and id caps match full validation. A short epoch commitment list
    /// stays under the rollup ceiling. Both data-ledger shapes stay admissible:
    /// the parent epoch that picks one is not here.
    #[test]
    fn version_2_admission_bounds_ledger_and_id_counts() {
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let consensus = consensus_with_caps(&config, 80, 2_200, 2, 1, 1);

        let too_many_ledgers = signed_v2(&config, |inner| {
            inner.data_ledgers[0].tx_ids = ids(1);
            inner.data_ledgers[0].proofs = proof_groups(&[1]);
            inner.data_ledgers.push(inner.data_ledgers[1].clone());
            inner.data_ledgers.push(inner.data_ledgers[1].clone());
            inner.data_ledgers.push(inner.data_ledgers[1].clone());
        });
        let (admitted, hashed) = groups_hashed_by_admission(&too_many_ledgers, &consensus);
        assert!(!admitted, "five data ledgers cannot pass validation");
        assert_eq!(hashed, 0);

        let post_cascade_shape = signed_v2(&config, |inner| {
            inner.data_ledgers[0].tx_ids = ids(1);
            inner.data_ledgers[0].proofs = proof_groups(&[1]);
            for ledger_id in [DataLedger::OneYear, DataLedger::ThirtyDay] {
                let mut ledger = inner.data_ledgers[1].clone();
                ledger.ledger_id = ledger_id.get_id();
                ledger.proofs = None;
                ledger.required_proof_count = None;
                inner.data_ledgers.push(ledger);
            }
        });
        let (admitted, hashed) = groups_hashed_by_admission(&post_cascade_shape, &consensus);
        assert!(
            admitted,
            "the four-ledger shape must stay admissible without the parent epoch"
        );
        assert_eq!(hashed, 1);

        let publish_over = signed_v2(&config, |inner| {
            inner.data_ledgers[0].tx_ids = ids(3);
            inner.data_ledgers[0].proofs = proof_groups(&[1, 1, 1]);
        });
        let (admitted, hashed) = groups_hashed_by_admission(&publish_over, &consensus);
        assert!(
            !admitted,
            "publish ids over max_publish_txs_per_block must be rejected"
        );
        assert_eq!(hashed, 0);

        let publish_exact = signed_v2(&config, |inner| {
            inner.data_ledgers[0].tx_ids = ids(2);
            inner.data_ledgers[0].proofs = proof_groups(&[1, 1]);
        });
        let (admitted, _) = groups_hashed_by_admission(&publish_exact, &consensus);
        assert!(admitted, "publish ids at the cap must be admitted");

        let term_over = signed_v2(&config, |inner| {
            inner.data_ledgers[1].tx_ids = ids(2);
        });
        let (admitted, _) = groups_hashed_by_admission(&term_over, &consensus);
        assert!(
            !admitted,
            "term ids over max_data_txs_per_block must be rejected"
        );

        let commitment_over = signed_v2(&config, |inner| {
            inner.height = 1;
            inner.system_ledgers = vec![SystemTransactionLedger {
                ledger_id: SystemLedger::Commitment.get_id(),
                tx_ids: ids(2),
            }];
        });
        let (admitted, _) = groups_hashed_by_admission(&commitment_over, &consensus);
        assert!(
            !admitted,
            "a non-epoch commitment list over the cap must be rejected"
        );

        let epoch_height = consensus.epoch.num_blocks_in_epoch;
        let epoch_rollup = signed_v2(&config, |inner| {
            inner.height = epoch_height;
            inner.system_ledgers = vec![SystemTransactionLedger {
                ledger_id: SystemLedger::Commitment.get_id(),
                tx_ids: ids(2),
            }];
        });
        let (admitted, _) = groups_hashed_by_admission(&epoch_rollup, &consensus);
        assert!(
            admitted,
            "an epoch list under the rollup ceiling must be admitted"
        );
    }

    /// Term transaction ids share `max_data_txs_per_block`. One Submit id is the
    /// exact limit. One Submit id and one OneYear id are one over that shared
    /// cap, so the header is refused before the publish group is hashed.
    #[test]
    fn version_2_admission_sums_term_ids_across_ledgers() {
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let consensus = consensus_with_caps(&config, 80, 2_200, 2, 1, 1);

        let exact = signed_v2(&config, |inner| {
            inner.data_ledgers[0].tx_ids = ids(1);
            inner.data_ledgers[0].proofs = proof_groups(&[1]);
            inner.data_ledgers[1].tx_ids = ids(1);
        });
        let (admitted, hashed) = groups_hashed_by_admission(&exact, &consensus);
        assert!(admitted, "one term id at the shared cap must be admitted");
        assert_eq!(hashed, 1, "the exact term header hashes its publish group");

        let split = signed_v2(&config, |inner| {
            inner.data_ledgers[0].tx_ids = ids(1);
            inner.data_ledgers[0].proofs = proof_groups(&[1]);
            for ledger_id in [DataLedger::OneYear, DataLedger::ThirtyDay] {
                let mut ledger = inner.data_ledgers[1].clone();
                ledger.ledger_id = ledger_id.get_id();
                ledger.proofs = None;
                ledger.required_proof_count = None;
                inner.data_ledgers.push(ledger);
            }
            inner.data_ledgers[1].tx_ids = ids(1);
            inner.data_ledgers[2].tx_ids = ids(1);
        });
        let (admitted, hashed) = groups_hashed_by_admission(&split, &consensus);
        assert!(
            !admitted,
            "one id on Submit and one on OneYear must be rejected"
        );
        assert_eq!(
            hashed, 0,
            "a split over the shared term cap must not be hashed"
        );
    }

    /// An epoch boundary can carry one capped commitment list from each
    /// ordinary block since the previous epoch. That largest list is admitted
    /// and hashed. One more id is refused before the hash. Height 0 is an
    /// epoch boundary for a version 2 header, so it uses the same ceiling.
    /// A version 1 header at height 0 stays uncapped.
    #[test]
    fn version_2_admission_caps_an_epoch_commitment_list() {
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let mut consensus = consensus_with_caps(&config, 80, 2_200, 2, 100, 3);
        consensus.epoch.num_blocks_in_epoch = 4;
        let epoch_len = consensus.epoch.num_blocks_in_epoch;
        assert_eq!(epoch_len, 4, "four blocks per epoch");
        let per_block = consensus.mempool.max_commitment_txs_per_block;
        assert_eq!(per_block, 3, "three commitment ids per ordinary block");
        // Plain arithmetic, so this expected count is not the implementation.
        // Nine is three ids times three ordinary blocks. Ten is one past that.
        let ceiling = per_block * (epoch_len - 1);
        assert_eq!(ceiling, 9);

        let at_ceiling = signed_v2(&config, |inner| {
            inner.height = epoch_len;
            inner.data_ledgers[0].tx_ids = ids(1);
            inner.data_ledgers[0].proofs = proof_groups(&[1]);
            inner.system_ledgers = vec![SystemTransactionLedger {
                ledger_id: SystemLedger::Commitment.get_id(),
                tx_ids: ids(ceiling),
            }];
        });
        let (admitted, hashed) = groups_hashed_by_admission(&at_ceiling, &consensus);
        assert!(
            admitted,
            "the largest epoch commitment list validation can accept must be admitted"
        );
        assert_eq!(hashed, 1, "admission hashes the publish group once");

        let over = signed_v2(&config, |inner| {
            inner.height = epoch_len;
            inner.data_ledgers[0].tx_ids = ids(1);
            inner.data_ledgers[0].proofs = proof_groups(&[1]);
            inner.system_ledgers = vec![SystemTransactionLedger {
                ledger_id: SystemLedger::Commitment.get_id(),
                tx_ids: ids(ceiling + 1),
            }];
        });
        let (admitted, hashed) = groups_hashed_by_admission(&over, &consensus);
        assert!(
            !admitted,
            "one id over the epoch commitment ceiling must be rejected"
        );
        assert_eq!(
            hashed, 0,
            "one id over the epoch ceiling must not be hashed"
        );

        let height_zero_at_ceiling = signed_v2(&config, |inner| {
            inner.height = 0;
            inner.data_ledgers[0].tx_ids = ids(1);
            inner.data_ledgers[0].proofs = proof_groups(&[1]);
            inner.system_ledgers = vec![SystemTransactionLedger {
                ledger_id: SystemLedger::Commitment.get_id(),
                tx_ids: ids(ceiling),
            }];
        });
        let (admitted, hashed) = groups_hashed_by_admission(&height_zero_at_ceiling, &consensus);
        assert!(
            admitted,
            "a version 2 header at height 0 must admit the epoch commitment ceiling"
        );
        assert_eq!(
            hashed, 1,
            "a height 0 header at the ceiling hashes its publish group"
        );

        let height_zero = signed_v2(&config, |inner| {
            inner.height = 0;
            inner.data_ledgers[0].tx_ids = ids(1);
            inner.data_ledgers[0].proofs = proof_groups(&[1]);
            inner.system_ledgers = vec![SystemTransactionLedger {
                ledger_id: SystemLedger::Commitment.get_id(),
                tx_ids: ids(ceiling + 1),
            }];
        });
        let (admitted, hashed) = groups_hashed_by_admission(&height_zero, &consensus);
        assert!(
            !admitted,
            "one id over the epoch ceiling at height 0 must be rejected"
        );
        assert_eq!(
            hashed, 0,
            "an oversized version 2 header at height 0 must not be hashed"
        );

        let mut version_1 = mock_header();
        version_1.height = 0;
        version_1.system_ledgers = vec![SystemTransactionLedger {
            ledger_id: SystemLedger::Commitment.get_id(),
            tx_ids: ids(ceiling + 1),
        }];
        let mut version_1 = IrysBlockHeader::V1(version_1);
        config
            .irys_signer()
            .sign_block_header(&mut version_1)
            .unwrap();
        assert!(
            version_1.is_signature_and_poa_chunk_valid(&consensus),
            "version 1 genesis admission does not use the epoch ceiling"
        );
    }

    /// Version 1 admission does not use the version 2 proof-group shape.
    #[test]
    fn version_1_full_header_keeps_a_mismatched_proof_list() {
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let mut inner = mock_header();
        inner.data_ledgers[0].tx_ids = H256List(vec![H256::from([1_u8; 32])]);
        inner.data_ledgers[0].proofs = Some(IngressProofsList(vec![
            vec![IngressProof::default().to_block_proof()],
            vec![],
        ]));
        let mut header = IrysBlockHeader::V1(inner);
        config.irys_signer().sign_block_header(&mut header).unwrap();

        assert!(header.is_signature_valid(config.consensus.chain_id));
        assert!(header.is_signature_and_poa_chunk_valid(&config.consensus));
    }

    /// The chain id and the chunk size are both `u64`. This header is valid
    /// only when the signature uses the chain id and the chunk limit uses the
    /// chunk size.
    #[test]
    fn chain_id_and_chunk_size_are_not_interchangeable() {
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let consensus = &config.consensus;
        assert_ne!(consensus.chain_id, consensus.chunk_size);

        let chunk_len = usize::try_from(consensus.chunk_size).unwrap();
        let chunk = vec![0xA5; chunk_len];
        let mut header = IrysBlockHeader::V2(mock_header());
        header.vdf_limiter_info.global_step_number = 1;
        header.vdf_limiter_info.steps = H256List(vec![H256::zero()]);
        header.poa.ledger_id = Some(DataLedger::Publish.into());
        header.poa.tx_path = Some(Base64(vec![1; 16]));
        header.poa.data_path = Some(Base64(vec![2; 16]));
        header.chunk_hash = H256::from(crate::hash_sha256(&chunk));
        header.poa.chunk = Some(Base64(chunk));
        config.irys_signer().sign_block_header(&mut header).unwrap();

        assert!(header.is_signature_valid(consensus.chain_id));
        assert!(!header.is_signature_valid(consensus.chunk_size));
        assert!(header.is_signature_and_poa_chunk_valid(consensus));
    }

    /// A failed version 2 sign must put the header back to the one already
    /// signed by A. Clearing the miner and the id would not match that header,
    /// and A's signature must still verify. A later successful sign of one
    /// publish group hashes that group once.
    #[test]
    fn failed_version_2_sign_restores_the_miner_address() {
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let mut inner = mock_header();
        inner.data_ledgers[0].tx_ids = ids(1);
        inner.data_ledgers[0].proofs = proof_groups(&[1]);
        let mut header = IrysBlockHeader::V2(inner);
        config
            .irys_signer()
            .sign_block_header(&mut header)
            .expect("sign with A");
        assert!(
            header.is_signature_valid(config.consensus.chain_id),
            "A's signature verifies before the failed sign"
        );
        let signed_by_a = header.clone();

        let other = crate::irys::IrysSigner::random_signer(&config.consensus);
        assert_ne!(
            other.address(),
            signed_by_a.miner_address,
            "the injected signer must differ from A's miner"
        );
        crate::irys::fail_next_block_signature();
        let err = other
            .sign_block_header(&mut header)
            .expect_err("the injected signature failure");
        assert!(
            err.to_string().contains("injected block signature failure"),
            "{err}"
        );
        assert_eq!(header, signed_by_a);
        assert!(
            header.is_signature_valid(config.consensus.chain_id),
            "A's signature still verifies"
        );

        crate::reset_ingress_proof_group_hash_count();
        config
            .irys_signer()
            .sign_block_header(&mut header)
            .expect("a later sign succeeds");
        assert_eq!(
            crate::ingress_proof_group_hash_count(),
            1,
            "signing hashes the one publish group once"
        );
        assert!(header.is_signature_valid(config.consensus.chain_id));
        assert_eq!(header.miner_address, config.irys_signer().address());
    }

    /// The high-s form `(r, n - s, !v)` of a valid version 2 block signature
    /// must be rejected. The block hash does not cover the signature.
    #[test]
    fn version_2_high_s_signature_is_rejected() {
        const SECP256K1N: alloy_primitives::U256 = alloy_primitives::uint!(
            0xFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFEBAAEDCE6AF48A03BBFD25E8CD0364141_U256
        );

        let mut header = IrysBlockHeader::V2(mock_header());
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        config.irys_signer().sign_block_header(&mut header).unwrap();
        assert!(header.is_signature_valid(CHAIN_ID));

        let low_s = header.signature.reth_signature();
        let high_s = Signature::new(low_s.r(), SECP256K1N - low_s.s(), !low_s.v());
        header.signature = IrysSignature::new(high_s);

        assert_eq!(header.compute_block_hash(CHAIN_ID), header.block_hash);
        assert!(!header.is_signature_valid(CHAIN_ID));
    }

    #[test]
    fn block_signature_covers_ingress_proof_signatures() {
        let mut header = IrysBlockHeader::V1(mock_header());
        let mut proof = IngressProof::default();
        proof.signature = IrysSignature::new(Signature::test_signature());
        header.data_ledgers[DataLedger::Publish].proofs =
            Some(IngressProofsList(vec![vec![proof.to_block_proof()]]));
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        config.irys_signer().sign_block_header(&mut header).unwrap();
        assert!(header.is_signature_valid(CHAIN_ID));

        header.data_ledgers[DataLedger::Publish]
            .proofs
            .as_mut()
            .unwrap()
            .0[0][0]
            .signature = IrysSignature::default();

        assert!(!header.is_signature_valid(CHAIN_ID));
    }

    /// A version 2 seal requires `sha256(poa.chunk) == chunk_hash` when the
    /// header carries a chunk. Version 1 signs the chunk bytes. A version 2
    /// header with no chunk stays valid.
    #[test]
    fn version_2_seal_binds_a_carried_chunk_to_chunk_hash() {
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let chain_id = config.consensus.chain_id;

        let mut matched = IrysBlockHeader::V2(mock_header());
        let chunk = b"chunk-bytes".to_vec();
        matched.chunk_hash = H256(crate::hash_sha256(&chunk));
        matched.poa.chunk = Some(Base64(chunk));
        matched.poa.tx_path = Some(Base64(vec![1; 8]));
        matched.poa.data_path = Some(Base64(vec![2; 8]));
        matched.poa.ledger_id = Some(DataLedger::Publish.into());
        config
            .irys_signer()
            .sign_block_header(&mut matched)
            .unwrap();
        let matched_body = BlockBody {
            block_hash: matched.block_hash,
            ..BlockBody::default()
        };
        SealedBlock::new(matched.clone(), matched_body, chain_id).expect("a matching chunk seals");

        let mut mismatched = matched.clone();
        mismatched.poa.chunk = Some(Base64(b"other-bytes".to_vec()));
        assert!(mismatched.is_signature_valid(chain_id));
        let mismatched_body = BlockBody {
            block_hash: mismatched.block_hash,
            ..BlockBody::default()
        };
        let err = SealedBlock::new(mismatched, mismatched_body, chain_id).unwrap_err();
        assert!(err.to_string().contains("chunk hash"), "{err}");

        let mut absent = matched;
        absent.poa.chunk = None;
        assert!(absent.is_signature_valid(chain_id));
        let absent_body = BlockBody {
            block_hash: absent.block_hash,
            ..BlockBody::default()
        };
        SealedBlock::new(absent, absent_body, chain_id).expect("no chunk still seals");

        let mut version_1 = IrysBlockHeader::V1(mock_header());
        version_1.poa.chunk = Some(Base64(b"v1-chunk".to_vec()));
        version_1.chunk_hash = H256::repeat_byte(0x44);
        config
            .irys_signer()
            .sign_block_header(&mut version_1)
            .unwrap();
        assert!(version_1.is_signature_valid(chain_id));
        let version_1_body = BlockBody {
            block_hash: version_1.block_hash,
            ..BlockBody::default()
        };
        SealedBlock::new(version_1, version_1_body, chain_id)
            .expect("version 1 does not bind the chunk to chunk_hash");

        let mut capacity = IrysBlockHeader::V2(mock_header());
        let capacity_chunk = capacity
            .poa
            .chunk
            .clone()
            .expect("the mock carries a chunk");
        capacity.chunk_hash = H256(crate::hash_sha256(capacity_chunk.as_ref()));
        assert!(capacity.poa.tx_path.is_none() && capacity.poa.data_path.is_none());
        capacity.signature = IrysSignature::default();
        let capacity_body = BlockBody {
            block_hash: capacity.block_hash,
            ..BlockBody::default()
        };
        let capacity_err = SealedBlock::new(capacity, capacity_body, chain_id).unwrap_err();
        assert!(
            capacity_err.to_string().contains("capacity"),
            "a matching capacity chunk is refused before the signature check: {capacity_err}"
        );
    }

    /// The stored id and the signer are checked on their own. The body id stays
    /// equal to the header id, so a later transaction mismatch cannot hide a
    /// skipped signature check. The header is a data header. A capacity header
    /// that carries a chunk is refused before the signature check.
    #[test]
    fn version_2_seal_rejects_a_changed_stored_id_or_a_different_signer() {
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let mut header = IrysBlockHeader::V2(mock_header());
        header.poa.tx_path = Some(Base64(vec![1; 8]));
        header.poa.data_path = Some(Base64(vec![2; 8]));
        header.poa.ledger_id = Some(DataLedger::Publish.into());
        config.irys_signer().sign_block_header(&mut header).unwrap();
        let chain_id = config.consensus.chain_id;
        let valid_body = BlockBody {
            block_hash: header.block_hash,
            ..BlockBody::default()
        };
        SealedBlock::new(header.clone(), valid_body, chain_id)
            .expect("a signed version 2 header seals");

        let mut changed_id = header.clone();
        changed_id.block_hash = H256::repeat_byte(0x11);
        assert_ne!(changed_id.block_hash, header.block_hash);
        assert!(!changed_id.is_signature_valid(chain_id));
        let changed_body = BlockBody {
            block_hash: changed_id.block_hash,
            ..BlockBody::default()
        };
        let changed_err = SealedBlock::new(changed_id, changed_body, chain_id).unwrap_err();
        assert!(
            changed_err.to_string().contains("Invalid block signature"),
            "{changed_err}"
        );

        let other = crate::irys::IrysSigner::random_signer(&config.consensus);
        let digest = header.signing_digest(chain_id);
        let signature: Signature = other
            .signer
            .sign_prehash_recoverable(&digest)
            .expect("a second key signs the same digest")
            .into();
        let mut wrong_signer = header;
        wrong_signer.signature = IrysSignature::new(signature);
        assert!(!wrong_signer.is_signature_valid(chain_id));
        let wrong_body = BlockBody {
            block_hash: wrong_signer.block_hash,
            ..BlockBody::default()
        };
        let wrong_err = SealedBlock::new(wrong_signer, wrong_body, chain_id).unwrap_err();
        assert!(
            wrong_err.to_string().contains("Invalid block signature"),
            "{wrong_err}"
        );
    }

    fn mock_header() -> IrysBlockHeaderV1 {
        IrysBlockHeaderV1::new_mock_header()
    }

    #[test]
    fn test_block_header_serialization() {
        let header = IrysBlockHeaderV1 {
            height: u64::MAX,
            ..Default::default()
        };

        let json = serde_json::to_string(&header).unwrap();
        assert!(json.contains(&format!("\"height\":\"{}\"", u64::MAX)));

        let deserialized: IrysBlockHeaderV1 = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.height, u64::MAX);
    }

    #[test]
    fn test_vdf_limiter_info_serialization() {
        let vdf_info = VDFLimiterInfo {
            global_step_number: u64::MAX,
            ..Default::default()
        };

        let json = serde_json::to_string(&vdf_info).unwrap();
        assert!(json.contains(&format!("\"globalStepNumber\":\"{}\"", u64::MAX)));

        let deserialized: VDFLimiterInfo = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.global_step_number, u64::MAX);
    }

    #[test]
    fn test_ledger_index_item_serialization() {
        let ledger_item = LedgerIndexItem {
            total_chunks: u64::MAX,
            ..Default::default()
        };

        let json = serde_json::to_string(&ledger_item).unwrap();
        assert!(json.contains(&format!("\"total_chunks\":\"{}\"", u64::MAX)));

        let deserialized: LedgerIndexItem = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.total_chunks, u64::MAX);
    }

    fn receipt_tx(data_root: H256, data_size: u64) -> DataTransactionHeader {
        let tx = DataTransactionHeaderV1 {
            id: H256::from([0x55; 32]),
            data_root: DataRoot(data_root),
            prefix_size: 7,
            data_size,
            metadata_format: 3,
            ..Default::default()
        };
        DataTransactionHeader::V1(crate::DataTransactionHeaderV1WithMetadata {
            tx,
            metadata: crate::DataTransactionMetadata::new(),
        })
    }

    fn independent_tx_root_message(ledger_id: u32, tx: &DataTransactionHeader) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(85);
        bytes.extend_from_slice(&ledger_id.to_be_bytes());
        bytes.extend_from_slice(tx.id.as_bytes());
        bytes.extend_from_slice(tx.data_root.0.as_bytes());
        bytes.extend_from_slice(&tx.data_size.to_be_bytes());
        bytes.extend_from_slice(&tx.prefix_size.to_be_bytes());
        bytes.push(tx.metadata_format);
        assert_eq!(bytes.len(), 85);
        bytes
    }

    fn independent_tagged_hash(name: &str, message: &[u8]) -> H256 {
        let tag_hash = crate::hash_sha256(name.as_bytes());
        let mut preimage = Vec::with_capacity(64 + message.len());
        preimage.extend_from_slice(&tag_hash);
        preimage.extend_from_slice(&tag_hash);
        preimage.extend_from_slice(message);
        H256(crate::hash_sha256(&preimage))
    }

    #[test]
    fn tx_entry_matches_independent_tagged_hash() {
        let tx = receipt_tx(H256::from([1; 32]), 0x0102_0304_0506_0708);
        let ledger_id = 0x1122_3344;
        let message = independent_tx_root_message(ledger_id, &tx);
        assert_eq!(&message[0..4], &[0x11, 0x22, 0x33, 0x44]);
        assert_eq!(
            DataTransactionLedger::tx_entry_hash(ledger_id, &tx),
            independent_tagged_hash(irys_data_tree::TreeDomainTag::TxEntry.name(), &message)
        );
    }

    #[test]
    fn merklize_tx_root_empty_is_zero() {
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
    }

    #[test]
    fn merklize_tx_root_commits_all_leaf_fields() {
        let a = receipt_tx(H256::from([1_u8; 32]), 256);
        let b = receipt_tx(H256::from([2_u8; 32]), 512);

        let root = DataTransactionLedger::merklize_tx_root(
            0,
            &[a.clone(), b.clone()],
            TX_ROOT_TEST_CHUNK_SIZE,
        )
        .unwrap()
        .0;

        let mut b_with_other_prefix_size = b.clone();
        b_with_other_prefix_size.prefix_size += 1;
        let root_with_other_prefix_size = DataTransactionLedger::merklize_tx_root(
            0,
            &[a.clone(), b_with_other_prefix_size],
            TX_ROOT_TEST_CHUNK_SIZE,
        )
        .unwrap()
        .0;
        assert_ne!(root, root_with_other_prefix_size);

        let mut b_with_other_metadata_format = b.clone();
        b_with_other_metadata_format.metadata_format += 1;
        let root_with_other_metadata_format = DataTransactionLedger::merklize_tx_root(
            0,
            &[a.clone(), b_with_other_metadata_format],
            TX_ROOT_TEST_CHUNK_SIZE,
        )
        .unwrap()
        .0;
        assert_ne!(root, root_with_other_metadata_format);

        // A data-tree root change must change the ledger root.
        let a_diff_data = receipt_tx(H256::from([9_u8; 32]), 256);
        let root_diff_data =
            DataTransactionLedger::merklize_tx_root(0, &[a_diff_data, b], TX_ROOT_TEST_CHUNK_SIZE)
                .unwrap()
                .0;
        assert_ne!(root, root_diff_data);

        let publish = DataTransactionLedger::merklize_tx_root(
            0,
            std::slice::from_ref(&a),
            TX_ROOT_TEST_CHUNK_SIZE,
        )
        .unwrap()
        .0;
        let submit = DataTransactionLedger::merklize_tx_root(
            1,
            std::slice::from_ref(&a),
            TX_ROOT_TEST_CHUNK_SIZE,
        )
        .unwrap()
        .0;
        assert_ne!(publish, submit);
    }

    #[test]
    fn compute_tx_root_matches_merklize_root() {
        // Block validation and block production must compute the same root.
        let txs = vec![
            receipt_tx(H256::from([1_u8; 32]), 100),
            receipt_tx(H256::from([2_u8; 32]), 200),
            receipt_tx(H256::from([3_u8; 32]), 300),
        ];
        for n in 0..=txs.len() {
            let slice = &txs[..n];
            assert_eq!(
                DataTransactionLedger::compute_tx_root(1, slice, TX_ROOT_TEST_CHUNK_SIZE).unwrap(),
                DataTransactionLedger::merklize_tx_root(1, slice, TX_ROOT_TEST_CHUNK_SIZE)
                    .unwrap()
                    .0,
                "compute_tx_root must equal merklize_tx_root().0 for {n} txs",
            );
        }
    }

    #[test]
    fn receipt_can_reconstruct_tx_root_from_headers() {
        let signed_txs = vec![
            receipt_tx(H256::from([7_u8; 32]), 1024),
            receipt_tx(H256::from([8_u8; 32]), 2048),
        ];
        let sealed_tx_root =
            DataTransactionLedger::merklize_tx_root(1, &signed_txs, TX_ROOT_TEST_CHUNK_SIZE)
                .unwrap()
                .0;
        assert_eq!(
            DataTransactionLedger::compute_tx_root(1, &signed_txs, TX_ROOT_TEST_CHUNK_SIZE)
                .unwrap(),
            sealed_tx_root
        );
    }

    #[test]
    fn merklize_tx_root_rejects_zero_size() {
        let tx = receipt_tx(H256::from([1; 32]), 0);
        assert!(matches!(
            DataTransactionLedger::merklize_tx_root(0, &[tx], TX_ROOT_TEST_CHUNK_SIZE),
            Err(NotedError::DataSizeZero)
        ));
    }

    #[test]
    fn tx_root_builders_preserve_chunk_range_overflow_diagnostic() {
        let txs = [
            receipt_tx(H256::from([1; 32]), u64::MAX),
            receipt_tx(H256::from([2; 32]), 1),
        ];
        let expected = NotedError::ChunkRangeOverflow {
            start: u64::MAX,
            width: 1,
        };
        assert_eq!(
            DataTransactionLedger::merklize_tx_root(0, &txs, 1).unwrap_err(),
            expected
        );
        assert_eq!(
            DataTransactionLedger::compute_tx_root(0, &txs, 1).unwrap_err(),
            expected
        );
    }

    #[test]
    fn test_data_transaction_ledger_expires_serialization() {
        use serde_json;

        let ledger = DataTransactionLedger {
            expires: Some(u64::MAX),
            ..Default::default()
        };

        let json = serde_json::to_string(&ledger).unwrap();
        assert!(json.contains(&format!("\"expires\":\"{}\"", u64::MAX)));

        let deserialized: DataTransactionLedger = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.expires, Some(u64::MAX));
    }

    #[test]
    fn test_order_transactions_rejects_extra_data_txs() {
        // Header references one data tx
        let referenced_id = H256::random();
        let extra_id = H256::random();

        let mut header = IrysBlockHeader::default();
        let v1 = &mut *header;
        v1.data_ledgers = vec![DataTransactionLedger {
            ledger_id: DataLedger::Publish.into(),
            tx_ids: H256List(vec![referenced_id]),
            ..Default::default()
        }];
        v1.system_ledgers = vec![];

        // Body has the referenced tx plus an extra one not in the header
        let mut referenced_tx = DataTransactionHeader::default();
        referenced_tx.id = referenced_id;
        let mut extra_tx = DataTransactionHeader::default();
        extra_tx.id = extra_id;

        let result =
            SealedBlock::order_transactions(&header, vec![referenced_tx, extra_tx], vec![]);

        assert!(
            result.is_err(),
            "Should reject body with extra data transactions not referenced by header"
        );
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains(&format!("{extra_id:?}")),
            "Error should mention the extra tx id, got: {err_msg}"
        );
    }

    #[test]
    fn test_order_transactions_rejects_extra_commitment_txs() {
        // Header references one commitment tx
        let referenced_id = H256::random();
        let extra_id = H256::random();

        let mut header = IrysBlockHeader::default();
        let v1 = &mut *header;
        v1.data_ledgers = vec![];
        v1.system_ledgers = vec![SystemTransactionLedger {
            ledger_id: SystemLedger::Commitment.into(),
            tx_ids: H256List(vec![referenced_id]),
        }];

        // Body has the referenced commitment tx plus an extra one
        let mut referenced_tx = CommitmentTransaction::default();
        referenced_tx.set_id(referenced_id);
        let mut extra_tx = CommitmentTransaction::default();
        extra_tx.set_id(extra_id);

        let result =
            SealedBlock::order_transactions(&header, vec![], vec![referenced_tx, extra_tx]);

        assert!(
            result.is_err(),
            "Should reject body with extra commitment transactions not referenced by header"
        );
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains(&format!("{extra_id:?}")),
            "Error should mention the extra commitment tx id, got: {err_msg}"
        );
    }

    #[test]
    fn test_order_transactions_rejects_duplicate_data_ledger() {
        // A long Publish entry followed by an empty one. Without the check, the
        // empty entry would replace the long one in the ordered txs.
        let publish_id = H256::random();
        let mut header = IrysBlockHeader::default();
        let v1 = &mut *header;
        v1.data_ledgers = vec![
            DataTransactionLedger {
                ledger_id: DataLedger::Publish.into(),
                tx_ids: H256List(vec![publish_id]),
                ..Default::default()
            },
            DataTransactionLedger {
                ledger_id: DataLedger::Publish.into(),
                ..Default::default()
            },
        ];
        v1.system_ledgers = vec![];

        let mut publish_tx = DataTransactionHeader::default();
        publish_tx.id = publish_id;

        let err = SealedBlock::order_transactions(&header, vec![publish_tx], vec![])
            .expect_err("duplicate Publish ledger must be rejected");
        assert!(
            err.to_string().contains("duplicate Publish data ledger"),
            "unexpected error: {err}"
        );
    }

    fn header_with_ledgers(publish: Vec<H256>, submit: Vec<H256>) -> IrysBlockHeader {
        let mut header = IrysBlockHeader::default();
        let v1 = &mut *header;
        v1.data_ledgers = vec![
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
        v1.system_ledgers = vec![];
        header
    }

    fn data_tx_with_id(id: H256) -> DataTransactionHeader {
        let mut tx = DataTransactionHeader::default();
        tx.id = id;
        tx
    }

    #[test]
    fn test_order_transactions_rejects_tx_repeated_within_ledger() {
        let id = H256::random();
        // Publish [A] + Submit [A, A]
        let header = header_with_ledgers(vec![id], vec![id, id]);
        let err = SealedBlock::order_transactions(&header, vec![data_tx_with_id(id)], vec![])
            .expect_err("repeat within Submit must be rejected");
        assert!(err.to_string().contains("repeats tx"), "unexpected: {err}");

        // Submit [A, A] alone
        let header = header_with_ledgers(vec![], vec![id, id]);
        let err = SealedBlock::order_transactions(&header, vec![data_tx_with_id(id)], vec![])
            .expect_err("repeat within Submit must be rejected");
        assert!(err.to_string().contains("repeats tx"), "unexpected: {err}");
    }

    #[test]
    fn test_order_transactions_allows_tx_in_two_ledgers() {
        let id = H256::random();
        let header = header_with_ledgers(vec![id], vec![id]);
        let txs = SealedBlock::order_transactions(&header, vec![data_tx_with_id(id)], vec![])
            .expect("one entry per ledger is valid");
        assert_eq!(txs.get_ledger_txs(DataLedger::Publish).len(), 1);
        assert_eq!(txs.get_ledger_txs(DataLedger::Submit).len(), 1);
    }

    #[test]
    fn test_get_data_ledger_tx_ids_rejects_unknown_and_duplicate_ledger_ids() {
        let mut header = IrysBlockHeader::default();
        let v1 = &mut *header;
        v1.data_ledgers = vec![DataTransactionLedger {
            ledger_id: DataLedger::Publish.into(),
            tx_ids: H256List(vec![H256::random()]),
            ..Default::default()
        }];
        let ids = header.get_data_ledger_tx_ids().expect("valid ledgers");
        assert_eq!(ids.len(), 1);

        let v1 = &mut *header;
        v1.data_ledgers.push(DataTransactionLedger {
            ledger_id: 99,
            ..Default::default()
        });
        let err = header.get_data_ledger_tx_ids().expect_err("unknown id");
        assert!(err.to_string().contains("unknown data ledger id 99"));

        let v1 = &mut *header;
        v1.data_ledgers[1].ledger_id = DataLedger::Publish.into();
        let err = header.get_data_ledger_tx_ids().expect_err("duplicate id");
        assert!(err.to_string().contains("duplicate Publish data ledger"));
    }

    #[test]
    fn test_order_transactions_rejects_duplicate_system_ledger() {
        let mut header = IrysBlockHeader::default();
        let v1 = &mut *header;
        v1.data_ledgers = vec![];
        v1.system_ledgers = vec![
            SystemTransactionLedger {
                ledger_id: SystemLedger::Commitment.into(),
                tx_ids: H256List(vec![]),
            },
            SystemTransactionLedger {
                ledger_id: SystemLedger::Commitment.into(),
                tx_ids: H256List(vec![]),
            },
        ];

        let err = SealedBlock::order_transactions(&header, vec![], vec![])
            .expect_err("duplicate Commitment ledger must be rejected");
        assert!(
            err.to_string()
                .contains("duplicate Commitment system ledger"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_vec_data_transaction_ledger_index_non_contiguous_discriminants() {
        let ledgers = vec![
            DataTransactionLedger {
                ledger_id: DataLedger::Publish.into(),
                total_chunks: 100,
                ..Default::default()
            },
            DataTransactionLedger {
                ledger_id: DataLedger::Submit.into(),
                total_chunks: 200,
                ..Default::default()
            },
            DataTransactionLedger {
                ledger_id: DataLedger::OneYear.into(),
                total_chunks: 300,
                ..Default::default()
            },
            DataTransactionLedger {
                ledger_id: DataLedger::ThirtyDay.into(),
                total_chunks: 400,
                ..Default::default()
            },
        ];
        assert_eq!(ledgers[DataLedger::Publish].total_chunks, 100);
        assert_eq!(ledgers[DataLedger::Submit].total_chunks, 200);
        assert_eq!(ledgers[DataLedger::OneYear].total_chunks, 300);
        assert_eq!(ledgers[DataLedger::ThirtyDay].total_chunks, 400);
    }

    #[test]
    #[should_panic(expected = "No transaction ledger found")]
    fn test_vec_data_transaction_ledger_index_missing_ledger_panics() {
        let ledgers = vec![
            DataTransactionLedger {
                ledger_id: DataLedger::Publish.into(),
                ..Default::default()
            },
            DataTransactionLedger {
                ledger_id: DataLedger::Submit.into(),
                ..Default::default()
            },
        ];
        let _ = &ledgers[DataLedger::OneYear];
    }

    #[test]
    fn test_vec_data_transaction_ledger_index_mut_non_contiguous() {
        let mut ledgers = vec![
            DataTransactionLedger {
                ledger_id: DataLedger::Publish.into(),
                total_chunks: 100,
                ..Default::default()
            },
            DataTransactionLedger {
                ledger_id: DataLedger::Submit.into(),
                total_chunks: 200,
                ..Default::default()
            },
            DataTransactionLedger {
                ledger_id: DataLedger::OneYear.into(),
                total_chunks: 300,
                ..Default::default()
            },
            DataTransactionLedger {
                ledger_id: DataLedger::ThirtyDay.into(),
                total_chunks: 400,
                ..Default::default()
            },
        ];
        ledgers[DataLedger::OneYear].total_chunks = 999;
        assert_eq!(ledgers[DataLedger::OneYear].total_chunks, 999);
    }

    #[test]
    fn test_vec_ledger_index_item_index_non_contiguous_discriminants() {
        let items = vec![
            LedgerIndexItem {
                ledger: DataLedger::Publish,
                total_chunks: 10,
                tx_root: H256::random(),
            },
            LedgerIndexItem {
                ledger: DataLedger::Submit,
                total_chunks: 20,
                tx_root: H256::random(),
            },
            LedgerIndexItem {
                ledger: DataLedger::OneYear,
                total_chunks: 30,
                tx_root: H256::random(),
            },
            LedgerIndexItem {
                ledger: DataLedger::ThirtyDay,
                total_chunks: 40,
                tx_root: H256::random(),
            },
        ];
        assert_eq!(items[DataLedger::Publish].total_chunks, 10);
        assert_eq!(items[DataLedger::Submit].total_chunks, 20);
        assert_eq!(items[DataLedger::OneYear].total_chunks, 30);
        assert_eq!(items[DataLedger::ThirtyDay].total_chunks, 40);
    }

    #[test]
    #[should_panic(expected = "No ledger index item found")]
    fn test_vec_ledger_index_item_missing_ledger_panics() {
        let items = vec![
            LedgerIndexItem {
                ledger: DataLedger::Publish,
                total_chunks: 10,
                tx_root: H256::zero(),
            },
            LedgerIndexItem {
                ledger: DataLedger::Submit,
                total_chunks: 20,
                tx_root: H256::zero(),
            },
        ];
        let _ = &items[DataLedger::OneYear];
    }

    #[test]
    fn test_block_index_item_roundtrip_with_four_ledgers() {
        let item = BlockIndexItem {
            block_hash: H256::random(),
            num_ledgers: 4,
            ledgers: vec![
                LedgerIndexItem {
                    total_chunks: 100,
                    tx_root: H256::random(),
                    ledger: DataLedger::Publish,
                },
                LedgerIndexItem {
                    total_chunks: 200,
                    tx_root: H256::random(),
                    ledger: DataLedger::Submit,
                },
                LedgerIndexItem {
                    total_chunks: 300,
                    tx_root: H256::random(),
                    ledger: DataLedger::OneYear,
                },
                LedgerIndexItem {
                    total_chunks: 400,
                    tx_root: H256::random(),
                    ledger: DataLedger::ThirtyDay,
                },
            ],
        };
        let bytes = item.to_bytes();
        let restored = BlockIndexItem::from_bytes(&bytes);
        assert_eq!(restored.num_ledgers, 4);
        assert_eq!(restored.block_hash, item.block_hash);
        assert_eq!(restored.ledgers.len(), 4);
        assert_eq!(restored.ledgers[0].total_chunks, 100);
        assert_eq!(restored.ledgers[0].tx_root, item.ledgers[0].tx_root);
        assert_eq!(restored.ledgers[1].total_chunks, 200);
        assert_eq!(restored.ledgers[2].total_chunks, 300);
        assert_eq!(restored.ledgers[3].total_chunks, 400);
        assert_eq!(restored.ledgers[3].tx_root, item.ledgers[3].tx_root);
    }

    #[test]
    fn test_block_index_item_roundtrip_with_two_ledgers() {
        let item = BlockIndexItem {
            block_hash: H256::random(),
            num_ledgers: 2,
            ledgers: vec![
                LedgerIndexItem {
                    total_chunks: 100,
                    tx_root: H256::random(),
                    ledger: DataLedger::Publish,
                },
                LedgerIndexItem {
                    total_chunks: 200,
                    tx_root: H256::random(),
                    ledger: DataLedger::Submit,
                },
            ],
        };
        let bytes = item.to_bytes();
        let restored = BlockIndexItem::from_bytes(&bytes);
        assert_eq!(restored.num_ledgers, 2);
        assert_eq!(restored.ledgers.len(), 2);
        assert_eq!(restored.ledgers[0].total_chunks, 100);
        assert_eq!(restored.ledgers[1].total_chunks, 200);
    }

    #[test]
    fn test_mock_header_has_exactly_two_ledgers() {
        let header = IrysBlockHeader::new_mock_header();
        assert_eq!(header.data_ledgers.len(), 2);
        assert_eq!(header.data_ledgers[0].ledger_id, DataLedger::Publish as u32);
        assert_eq!(header.data_ledgers[1].ledger_id, DataLedger::Submit as u32);
    }
}
