//! The version 2 block header commitment.
//!
//! The block hash of a version 2 header is a small tree of tagged hashes over
//! the header fields. A reader that trusts a block hash can open one part of
//! the header and supply only the hashes of the other parts. The miner signs
//! the block hash, so the hash does not depend on the signature.
//!
//! `docs/20-datachain/05-header-commitment.md` defines every message.
//! Integers are big-endian. Each struct is destructured with no `..`, so a new
//! header field does not compile until it has a place in the commitment.

use crate::ingress::{BlockIngressProof, BlockIngressProofV2};
use crate::{
    Base64, DataTransactionLedger, H256, H256List, IngressProofsList, IrysAddress,
    IrysBlockHeaderV1, IrysSignature, IrysTokenPrice, PoaData, SystemTransactionLedger, U256,
    UnixTimestampMs, VDFLimiterInfo, VersionDiscriminant as _,
};
use alloy_primitives::ChainId;
use irys_data_tree::TaggedHashDomain;
#[cfg(feature = "test-utils")]
use std::cell::Cell;

static BLOCK_HASH: TaggedHashDomain = TaggedHashDomain::new("irys/l1/header/v2");
static SIGNATURE: TaggedHashDomain = TaggedHashDomain::new("irys/l1/header/v2/signature");
static BYTES: TaggedHashDomain = TaggedHashDomain::new("irys/l1/header/v2/bytes");
static CHAIN: TaggedHashDomain = TaggedHashDomain::new("irys/l1/header/v2/chain");
static STATE: TaggedHashDomain = TaggedHashDomain::new("irys/l1/header/v2/state");
static MINING: TaggedHashDomain = TaggedHashDomain::new("irys/l1/header/v2/mining");
static DETAIL: TaggedHashDomain = TaggedHashDomain::new("irys/l1/header/v2/detail");
static SYSTEM_LEDGER: TaggedHashDomain = TaggedHashDomain::new("irys/l1/header/v2/system-ledger");
static SYSTEM_LEDGERS: TaggedHashDomain = TaggedHashDomain::new("irys/l1/header/v2/system-ledgers");
static DATA_LEDGER_DETAIL: TaggedHashDomain =
    TaggedHashDomain::new("irys/l1/header/v2/data-ledger-detail");
static DATA_LEDGER: TaggedHashDomain = TaggedHashDomain::new("irys/l1/header/v2/data-ledger");
static DATA_LEDGERS: TaggedHashDomain = TaggedHashDomain::new("irys/l1/header/v2/data-ledgers");
static INGRESS_PROOF_GROUP: TaggedHashDomain =
    TaggedHashDomain::new("irys/l1/header/v2/ingress-proof-group");
static INGRESS_PROOFS: TaggedHashDomain = TaggedHashDomain::new("irys/l1/header/v2/ingress-proofs");

/// The four hashes under a version 2 block hash, with the data ledger hashes
/// still separate so that a receipt can open one of them.
pub(crate) struct HeaderCommitment {
    pub(crate) chain: H256,
    pub(crate) detail: H256,
    pub(crate) system_ledgers: H256,
    /// One hash for each data ledger, in header order.
    pub(crate) data_ledger_hashes: Vec<H256>,
    /// The detail hash already computed for each data ledger, in header order.
    pub(crate) data_ledger_detail_hashes: Vec<H256>,
}

impl HeaderCommitment {
    /// `chain_id` comes from the consensus config. The header has no such field.
    pub(crate) fn new(header: &IrysBlockHeaderV1, chain_id: ChainId) -> Self {
        let IrysBlockHeaderV1 {
            // The hash cannot cover itself, and the signature is over the hash.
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

        let chain = CHAIN.digest(&[
            &chain_id.to_be_bytes(),
            &height.to_be_bytes(),
            &previous_block_hash.0,
            &timestamp.as_millis().to_be_bytes(),
            &cumulative_diff.to_be_bytes(),
            evm_block_hash.as_slice(),
            miner_address.as_slice(),
        ]);
        let state = state_hash(
            diff,
            previous_cumulative_diff,
            last_diff_timestamp,
            last_epoch_hash,
            reward_address,
            reward_amount,
            oracle_irys_price,
            ema_irys_price,
            treasury,
        );
        let mining = mining_hash(
            solution_hash,
            previous_solution_hash,
            chunk_hash,
            poa,
            vdf_limiter_info,
        );
        let system_ledgers_hash = SYSTEM_LEDGERS.digest_chunks(
            system_ledgers
                .iter()
                .map(|ledger| system_ledger_hash(ledger).0),
        );

        let mut data_ledger_detail_hashes = Vec::with_capacity(data_ledgers.len());
        let data_ledger_hashes = data_ledgers
            .iter()
            .map(|ledger| {
                let detail = data_ledger_detail_hash(ledger);
                data_ledger_detail_hashes.push(detail);
                data_ledger_hash(
                    ledger.ledger_id,
                    &ledger.tx_root,
                    ledger.total_chunks,
                    ledger.block_chunks,
                    &detail,
                )
            })
            .collect();

        Self {
            chain: H256(chain),
            detail: H256(DETAIL.digest(&[&state, &mining.0])),
            system_ledgers: H256(system_ledgers_hash),
            data_ledger_hashes,
            data_ledger_detail_hashes,
        }
    }

    pub(crate) fn block_hash(&self) -> H256 {
        block_hash_from_parts(
            &self.chain,
            &self.detail,
            &self.system_ledgers,
            &self.data_ledger_hashes,
        )
    }
}

pub(crate) fn block_hash_from_parts(
    chain: &H256,
    detail: &H256,
    system_ledgers: &H256,
    data_ledger_hashes: &[H256],
) -> H256 {
    let data_ledgers = digest_hash_list(&DATA_LEDGERS, data_ledger_hashes);
    H256(BLOCK_HASH.digest(&[&chain.0, &detail.0, &system_ledgers.0, &data_ledgers]))
}

/// The digest that the miner of a version 2 block signs.
pub(crate) fn block_signature_digest(block_hash: &H256) -> [u8; 32] {
    SIGNATURE.digest(&[&block_hash.0])
}

/// A receipt opens `tx_root`, `total_chunks`, and `block_chunks` at this
/// level. The other fields stay behind one hash.
///
/// `block_chunks` uses the presence-byte [`optional`] encoding so `None` and
/// `Some(0)` never produce the same block hash.
pub(crate) fn data_ledger_hash(
    ledger_id: u32,
    tx_root: &H256,
    total_chunks: u64,
    block_chunks: Option<u64>,
    detail: &H256,
) -> H256 {
    H256(DATA_LEDGER.digest(&[
        &ledger_id.to_be_bytes(),
        &tx_root.0,
        &total_chunks.to_be_bytes(),
        &optional(block_chunks.map(u64::to_be_bytes)),
        &detail.0,
    ]))
}

pub(crate) fn data_ledger_detail_hash(ledger: &DataTransactionLedger) -> H256 {
    let DataTransactionLedger {
        // `data_ledger_hash` covers these four.
        ledger_id: _,
        tx_root: _,
        total_chunks: _,
        block_chunks: _,
        tx_ids,
        expires,
        proofs,
        required_proof_count,
    } = ledger;
    H256(DATA_LEDGER_DETAIL.digest(&[
        &optional(expires.map(u64::to_be_bytes)),
        &optional(required_proof_count.map(u8::to_be_bytes)),
        &hash_list_bytes(tx_ids),
        &optional(proofs.as_ref().map(ingress_proofs_hash)),
    ]))
}

#[expect(
    clippy::too_many_arguments,
    reason = "one argument per field in the state commitment"
)]
fn state_hash(
    diff: &U256,
    previous_cumulative_diff: &U256,
    last_diff_timestamp: &UnixTimestampMs,
    last_epoch_hash: &H256,
    reward_address: &IrysAddress,
    reward_amount: &U256,
    oracle_irys_price: &IrysTokenPrice,
    ema_irys_price: &IrysTokenPrice,
    treasury: &U256,
) -> [u8; 32] {
    STATE.digest(&[
        &diff.to_be_bytes(),
        &previous_cumulative_diff.to_be_bytes(),
        &last_diff_timestamp.as_millis().to_be_bytes(),
        &last_epoch_hash.0,
        reward_address.as_slice(),
        &reward_amount.to_be_bytes(),
        &oracle_irys_price.amount.to_be_bytes(),
        &ema_irys_price.amount.to_be_bytes(),
        &treasury.to_be_bytes(),
    ])
}

fn mining_hash(
    solution_hash: &H256,
    previous_solution_hash: &H256,
    chunk_hash: &H256,
    poa: &PoaData,
    vdf: &VDFLimiterInfo,
) -> H256 {
    // Admission tests read this count. A path or checkpoint list past the
    // validation maximum must stay at zero.
    #[cfg(feature = "test-utils")]
    note_mining_hash();
    let PoaData {
        partition_chunk_offset,
        partition_hash,
        // `chunk_hash` and `solution_hash` commit to the chunk, so a header
        // stays verifiable after its chunk is pruned.
        chunk: _,
        ledger_id,
        tx_path,
        data_path,
    } = poa;
    let VDFLimiterInfo {
        output,
        global_step_number,
        seed,
        next_seed,
        prev_output,
        last_step_checkpoints,
        steps,
        vdf_difficulty,
        next_vdf_difficulty,
    } = vdf;
    let path_bytes = |path: &Base64| BYTES.digest(&[&path.0]);
    H256(MINING.digest(&[
        &solution_hash.0,
        &previous_solution_hash.0,
        &chunk_hash.0,
        &partition_chunk_offset.to_be_bytes(),
        &partition_hash.0,
        &optional(ledger_id.map(u32::to_be_bytes)),
        &optional(tx_path.as_ref().map(path_bytes)),
        &optional(data_path.as_ref().map(path_bytes)),
        &output.0,
        &global_step_number.to_be_bytes(),
        &seed.0,
        &next_seed.0,
        &prev_output.0,
        &hash_list_bytes(last_step_checkpoints),
        &hash_list_bytes(steps),
        &optional(vdf_difficulty.map(u64::to_be_bytes)),
        &optional(next_vdf_difficulty.map(u64::to_be_bytes)),
    ]))
}

fn system_ledger_hash(ledger: &SystemTransactionLedger) -> H256 {
    let SystemTransactionLedger { ledger_id, tx_ids } = ledger;
    H256(SYSTEM_LEDGER.digest(&[&ledger_id.to_be_bytes(), &hash_list_bytes(tx_ids)]))
}

/// One hash for each Publish transaction, then one hash over the groups. The
/// omitted proof fields are equal to values that other parts commit to.
fn ingress_proofs_hash(proofs: &IngressProofsList) -> [u8; 32] {
    INGRESS_PROOFS.digest_chunks(proofs.0.iter().map(|group| {
        // Admission tests read this count. A malformed list must stay at zero.
        #[cfg(feature = "test-utils")]
        note_ingress_proof_group_hash();
        let mut encoded = Vec::with_capacity(group.len().saturating_mul(INGRESS_PROOF_ENCODED_LEN));
        for proof in group {
            encoded.extend_from_slice(&encode_ingress_proof(proof));
        }
        INGRESS_PROOF_GROUP.digest(&[&encoded])
    }))
}

// Group hashes on this thread. Signing also hashes, so a test resets the
// count after it signs and before it admits the header.
#[cfg(feature = "test-utils")]
thread_local! {
    static INGRESS_PROOF_GROUP_HASHES: Cell<u64> = const { Cell::new(0) };
}

#[cfg(feature = "test-utils")]
fn note_ingress_proof_group_hash() {
    INGRESS_PROOF_GROUP_HASHES.with(|count| count.set(count.get().saturating_add(1)));
}

#[cfg(feature = "test-utils")]
pub fn reset_ingress_proof_group_hash_count() {
    INGRESS_PROOF_GROUP_HASHES.with(|count| count.set(0));
}

#[cfg(feature = "test-utils")]
pub fn ingress_proof_group_hash_count() -> u64 {
    INGRESS_PROOF_GROUP_HASHES.with(Cell::get)
}

#[cfg(feature = "test-utils")]
thread_local! {
    static MINING_HASHES: Cell<u64> = const { Cell::new(0) };
}

#[cfg(feature = "test-utils")]
fn note_mining_hash() {
    MINING_HASHES.with(|count| count.set(count.get().saturating_add(1)));
}

#[cfg(feature = "test-utils")]
pub fn reset_mining_hash_count() {
    MINING_HASHES.with(|count| count.set(0));
}

#[cfg(feature = "test-utils")]
pub fn mining_hash_count() -> u64 {
    MINING_HASHES.with(Cell::get)
}

/// One proof is 138 bytes: version, signature, two `u32` bounds, root, anchor.
const INGRESS_PROOF_ENCODED_LEN: usize = 1 + 65 + 4 + 4 + 32 + 32;

/// The version byte comes first because it fixes the width of the rest.
fn encode_ingress_proof(proof: &BlockIngressProof) -> [u8; INGRESS_PROOF_ENCODED_LEN] {
    let mut encoded = [0_u8; INGRESS_PROOF_ENCODED_LEN];
    let mut offset = 0;
    let version = proof.version();
    match proof {
        BlockIngressProof::V2(BlockIngressProofV2 {
            signature,
            chunk_start,
            chunk_end,
            ingress_root,
            anchor,
        }) => {
            copy_at(&mut encoded, &mut offset, &[version]);
            copy_at(&mut encoded, &mut offset, &signature_bytes(signature));
            copy_at(&mut encoded, &mut offset, &chunk_start.to_be_bytes());
            copy_at(&mut encoded, &mut offset, &chunk_end.to_be_bytes());
            copy_at(&mut encoded, &mut offset, &ingress_root.0.0);
            copy_at(&mut encoded, &mut offset, &anchor.0);
        }
    }
    debug_assert_eq!(offset, INGRESS_PROOF_ENCODED_LEN);
    encoded
}

fn copy_at(buf: &mut [u8], offset: &mut usize, bytes: &[u8]) {
    let end = *offset + bytes.len();
    buf[*offset..end].copy_from_slice(bytes);
    *offset = end;
}

/// `be256(r) || be256(s) || u8(27 or 28)`.
fn signature_bytes(signature: &IrysSignature) -> [u8; 65] {
    signature.as_bytes()
}

/// Fixed-capacity stack buffer for an optional field (`1 + WIDTH` bytes).
struct OptionalBuf<const MAX: usize> {
    buf: [u8; MAX],
    len: usize,
}

impl<const MAX: usize> std::ops::Deref for OptionalBuf<MAX> {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}

/// A presence byte, then the value, or zeros of the same width for `None`. The
/// width is fixed, so `None` and `Some(0)` have different bytes.
fn optional<const WIDTH: usize>(value: Option<[u8; WIDTH]>) -> OptionalBuf<33> {
    const { assert!(WIDTH < 33) };
    let mut buf = [0_u8; 33];
    if let Some(bytes) = value {
        buf[0] = 1;
        buf[1..1 + WIDTH].copy_from_slice(&bytes);
    }
    OptionalBuf {
        buf,
        len: 1 + WIDTH,
    }
}

fn hash_list_bytes(list: &H256List) -> [u8; 32] {
    digest_hash_list(&BYTES, &list.0)
}

fn digest_hash_list(domain: &TaggedHashDomain, hashes: &[H256]) -> [u8; 32] {
    domain.digest_chunks(hashes.iter().map(|hash| hash.0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        IngressRoot, IrysAddress, IrysBlockHeader, Signable, U256, UnixTimestampMs,
        partition::PartitionHash,
    };
    use alloy_primitives::{B256, Signature};
    use pretty_assertions::assert_eq;
    use proptest::prelude::any;
    use reth_codecs::Compact as _;
    use serde_json::Value;
    use static_assertions::assert_not_impl_any;
    use std::collections::BTreeSet;

    const CHAIN_ID: ChainId = 1270;

    // The header dereferences to its fields, so both types need this.
    assert_not_impl_any!(IrysBlockHeader: Signable, alloy_rlp::Encodable, alloy_rlp::Decodable);
    assert_not_impl_any!(IrysBlockHeaderV1: Signable, alloy_rlp::Encodable, alloy_rlp::Decodable);
    // A version 2 header dereferences to `IrysBlockHeaderV1`. That type must
    // not report version 1 through `Versioned`.
    assert_not_impl_any!(IrysBlockHeaderV1: crate::Versioned);

    fn hash(h: &IrysBlockHeaderV1) -> H256 {
        HeaderCommitment::new(h, CHAIN_ID).block_hash()
    }

    fn proof(byte: u8) -> BlockIngressProof {
        let b = alloy_primitives::U256::from(byte);
        BlockIngressProof::V2(BlockIngressProofV2 {
            signature: Signature::new(b, b + alloy_primitives::U256::from(1), true).into(),
            chunk_start: 1,
            chunk_end: 2,
            ingress_root: IngressRoot(H256::repeat_byte(byte)),
            anchor: H256::repeat_byte(byte + 1),
        })
    }

    /// Every optional field is present and every list has an entry.
    fn full_header() -> IrysBlockHeaderV1 {
        IrysBlockHeaderV1 {
            block_hash: H256::repeat_byte(1),
            signature: Signature::test_signature().into(),
            height: 2,
            diff: U256::from(3),
            cumulative_diff: U256::from(4),
            solution_hash: H256::repeat_byte(5),
            last_diff_timestamp: UnixTimestampMs::from_millis(6),
            previous_solution_hash: H256::repeat_byte(7),
            last_epoch_hash: H256::repeat_byte(8),
            chunk_hash: H256::repeat_byte(9),
            previous_block_hash: H256::repeat_byte(10),
            previous_cumulative_diff: U256::from(11),
            poa: PoaData {
                partition_chunk_offset: 12,
                partition_hash: PartitionHash::repeat_byte(13),
                chunk: Some(Base64(vec![14])),
                ledger_id: Some(15),
                tx_path: Some(Base64(vec![16])),
                data_path: Some(Base64(vec![17])),
            },
            reward_address: IrysAddress::repeat_byte(18),
            reward_amount: U256::from(19),
            miner_address: IrysAddress::repeat_byte(20),
            timestamp: UnixTimestampMs::from_millis(21),
            system_ledgers: vec![SystemTransactionLedger {
                ledger_id: 22,
                tx_ids: H256List(vec![H256::repeat_byte(23)]),
            }],
            data_ledgers: vec![DataTransactionLedger {
                ledger_id: 24,
                tx_root: H256::repeat_byte(25),
                tx_ids: H256List(vec![H256::repeat_byte(26)]),
                total_chunks: 27,
                expires: Some(28),
                proofs: Some(IngressProofsList(vec![vec![proof(29)]])),
                required_proof_count: Some(30),
                block_chunks: Some(44),
            }],
            evm_block_hash: B256::repeat_byte(31),
            vdf_limiter_info: VDFLimiterInfo {
                output: H256::repeat_byte(32),
                global_step_number: 33,
                seed: H256::repeat_byte(34),
                next_seed: H256::repeat_byte(35),
                prev_output: H256::repeat_byte(36),
                last_step_checkpoints: H256List(vec![H256::repeat_byte(37)]),
                steps: H256List(vec![H256::repeat_byte(38)]),
                vdf_difficulty: Some(39),
                next_vdf_difficulty: Some(40),
            },
            oracle_irys_price: crate::Amount::new(U256::from(41)),
            ema_irys_price: crate::Amount::new(U256::from(42)),
            treasury: U256::from(43),
        }
    }

    trait FlipBit {
        fn bit_count(&self) -> usize;
        fn flip_bit(&mut self, bit: usize);
    }

    impl FlipBit for [u8] {
        fn bit_count(&self) -> usize {
            self.len() * 8
        }
        fn flip_bit(&mut self, bit: usize) {
            self[bit / 8] ^= 1 << (bit % 8);
        }
    }

    macro_rules! impl_flip_int {
        ($($t:ty),*) => {$(impl FlipBit for $t {
            fn bit_count(&self) -> usize { <$t>::BITS as usize }
            fn flip_bit(&mut self, bit: usize) { *self ^= 1 << bit; }
        })*};
    }
    impl_flip_int!(u8, u32, u64);

    macro_rules! impl_flip_bytes {
        ($($t:ty),*) => {$(impl FlipBit for $t {
            fn bit_count(&self) -> usize { self.0.len() * 8 }
            fn flip_bit(&mut self, bit: usize) { self.0.flip_bit(bit); }
        })*};
    }
    impl_flip_bytes!(H256, B256, Base64);

    impl FlipBit for UnixTimestampMs {
        fn bit_count(&self) -> usize {
            u128::BITS as usize
        }
        fn flip_bit(&mut self, bit: usize) {
            *self = Self::from_millis(self.as_millis() ^ (1 << bit));
        }
    }

    impl FlipBit for U256 {
        fn bit_count(&self) -> usize {
            256
        }
        fn flip_bit(&mut self, bit: usize) {
            self.0[bit / 64] ^= 1 << (bit % 64);
        }
    }

    impl FlipBit for IrysAddress {
        fn bit_count(&self) -> usize {
            160
        }
        fn flip_bit(&mut self, bit: usize) {
            let mut b: [u8; 20] = self.as_slice().try_into().unwrap();
            b.flip_bit(bit);
            *self = Self::from(b);
        }
    }

    /// The bits of `r` and `s`, then the parity.
    impl FlipBit for IrysSignature {
        fn bit_count(&self) -> usize {
            513
        }
        fn flip_bit(&mut self, bit: usize) {
            let s = self.reth_signature();
            let (mut vals, mut parity) = ([s.r(), s.s()], s.v());
            if bit == 512 {
                parity = !parity;
            } else {
                vals[bit / 256] ^= alloy_primitives::U256::from(1) << (bit % 256);
            }
            *self = Signature::new(vals[0], vals[1], parity).into();
        }
    }

    fn first_proof(h: &mut IrysBlockHeaderV1) -> &mut BlockIngressProofV2 {
        &mut h.data_ledgers[0].proofs.as_mut().unwrap().0[0][0]
    }

    type Field = fn(&mut IrysBlockHeaderV1) -> &mut dyn FlipBit;

    const COVERED_FIELDS: &[Field] = &[
        |h| &mut h.height,
        |h| &mut h.diff,
        |h| &mut h.cumulative_diff,
        |h| &mut h.solution_hash,
        |h| &mut h.last_diff_timestamp,
        |h| &mut h.previous_solution_hash,
        |h| &mut h.last_epoch_hash,
        |h| &mut h.chunk_hash,
        |h| &mut h.previous_block_hash,
        |h| &mut h.previous_cumulative_diff,
        |h| &mut h.poa.partition_chunk_offset,
        |h| &mut h.poa.partition_hash,
        |h| h.poa.ledger_id.as_mut().unwrap(),
        |h| h.poa.tx_path.as_mut().unwrap(),
        |h| h.poa.data_path.as_mut().unwrap(),
        |h| &mut h.reward_address,
        |h| &mut h.reward_amount,
        |h| &mut h.miner_address,
        |h| &mut h.timestamp,
        |h| &mut h.system_ledgers[0].ledger_id,
        |h| &mut h.system_ledgers[0].tx_ids.0[0],
        |h| &mut h.data_ledgers[0].ledger_id,
        |h| &mut h.data_ledgers[0].tx_root,
        |h| &mut h.data_ledgers[0].tx_ids.0[0],
        |h| &mut h.data_ledgers[0].total_chunks,
        |h| h.data_ledgers[0].block_chunks.as_mut().unwrap(),
        |h| h.data_ledgers[0].expires.as_mut().unwrap(),
        |h| h.data_ledgers[0].required_proof_count.as_mut().unwrap(),
        |h| &mut first_proof(h).signature,
        |h| &mut first_proof(h).chunk_start,
        |h| &mut first_proof(h).chunk_end,
        |h| &mut first_proof(h).ingress_root.0,
        |h| &mut first_proof(h).anchor,
        |h| &mut h.evm_block_hash,
        |h| &mut h.vdf_limiter_info.output,
        |h| &mut h.vdf_limiter_info.global_step_number,
        |h| &mut h.vdf_limiter_info.seed,
        |h| &mut h.vdf_limiter_info.next_seed,
        |h| &mut h.vdf_limiter_info.prev_output,
        |h| &mut h.vdf_limiter_info.last_step_checkpoints.0[0],
        |h| &mut h.vdf_limiter_info.steps.0[0],
        |h| h.vdf_limiter_info.vdf_difficulty.as_mut().unwrap(),
        |h| h.vdf_limiter_info.next_vdf_difficulty.as_mut().unwrap(),
        |h| &mut h.oracle_irys_price.amount,
        |h| &mut h.ema_irys_price.amount,
        |h| &mut h.treasury,
    ];

    const UNCOVERED_FIELDS: &[Field] = &[
        |h| &mut h.block_hash,
        |h| &mut h.signature,
        |h| h.poa.chunk.as_mut().unwrap(),
    ];

    /// The path of every scalar in the JSON form, with its value.
    fn json_leaves(val: &Value, path: &str, out: &mut BTreeSet<(String, String)>) {
        match val {
            Value::Object(m) => m
                .iter()
                .for_each(|(k, v)| json_leaves(v, &format!("{path}/{k}"), out)),
            Value::Array(a) => a
                .iter()
                .enumerate()
                .for_each(|(i, v)| json_leaves(v, &format!("{path}/{i}"), out)),
            leaf => {
                out.insert((path.to_owned(), leaf.to_string()));
            }
        }
    }

    fn header_leaves(h: &IrysBlockHeaderV1) -> BTreeSet<(String, String)> {
        let mut out = BTreeSet::new();
        json_leaves(&serde_json::to_value(h).unwrap(), "", &mut out);
        out
    }

    /// Flip every bit of each field. Return the JSON paths of the fields.
    fn flip_every_bit(fields: &[Field], expect_change: bool) -> BTreeSet<String> {
        let header = full_header();
        let (expected, leaves) = (hash(&header), header_leaves(&header));
        let mut paths = BTreeSet::new();
        for (i, field) in fields.iter().enumerate() {
            for bit in 0..field(&mut header.clone()).bit_count() {
                let mut changed = header.clone();
                field(&mut changed).flip_bit(bit);
                assert_eq!(
                    hash(&changed) != expected,
                    expect_change,
                    "field {i}, bit {bit}"
                );
                if bit == 0 {
                    let next = header_leaves(&changed);
                    let diff: Vec<_> = leaves.difference(&next).collect();
                    assert_eq!(diff.len(), 1, "field {i}");
                    paths.insert(diff[0].0.clone());
                }
            }
        }
        paths
    }

    /// The JSON form lists every field, so a field that is missing from both
    /// tables fails here.
    #[test]
    fn every_bit_changes_the_hash_except_in_the_three_uncovered_fields() {
        let mut paths = flip_every_bit(COVERED_FIELDS, true);
        paths.append(&mut flip_every_bit(UNCOVERED_FIELDS, false));
        // The proof version has one valid value, so no bit of it can change.
        paths.insert("/dataLedgers/0/proofs/0/0/version".to_owned());
        let all: BTreeSet<_> = header_leaves(&full_header())
            .into_iter()
            .map(|(p, _)| p)
            .collect();
        assert_eq!(paths, all);
    }

    /// `None`, zero and empty values, and the order and grouping of lists, are
    /// different headers, so each one has its own hash.
    #[test]
    fn presence_order_and_grouping_change_the_hash() {
        let mut base = full_header();
        base.data_ledgers.push(DataTransactionLedger {
            ledger_id: 50,
            ..Default::default()
        });
        base.data_ledgers[0].tx_ids = H256List(vec![H256::repeat_byte(1), H256::repeat_byte(2)]);
        base.data_ledgers[0].proofs = Some(IngressProofsList(vec![
            vec![proof(1), proof(2)],
            vec![proof(3)],
        ]));

        let changes: &[fn(&mut IrysBlockHeaderV1)] = &[
            |_| {},
            |h| h.poa.ledger_id = None,
            |h| h.poa.ledger_id = Some(0),
            |h| h.poa.tx_path = None,
            |h| h.poa.tx_path = Some(Base64(vec![])),
            |h| h.poa.data_path = None,
            |h| h.poa.data_path = Some(Base64(vec![])),
            |h| h.vdf_limiter_info.vdf_difficulty = None,
            |h| h.vdf_limiter_info.vdf_difficulty = Some(0),
            |h| h.vdf_limiter_info.next_vdf_difficulty = None,
            |h| h.vdf_limiter_info.next_vdf_difficulty = Some(0),
            |h| h.vdf_limiter_info.steps = H256List(vec![]),
            |h| h.vdf_limiter_info.last_step_checkpoints = H256List(vec![]),
            |h| h.data_ledgers[0].expires = None,
            |h| h.data_ledgers[0].expires = Some(0),
            |h| h.data_ledgers[0].block_chunks = None,
            |h| h.data_ledgers[0].block_chunks = Some(0),
            |h| h.data_ledgers[0].required_proof_count = None,
            |h| h.data_ledgers[0].required_proof_count = Some(0),
            |h| h.data_ledgers[0].proofs = None,
            |h| h.data_ledgers[0].proofs = Some(IngressProofsList(vec![])),
            |h| h.data_ledgers[0].proofs = Some(IngressProofsList(vec![vec![]])),
            |h| {
                h.data_ledgers[0].proofs = Some(IngressProofsList(vec![
                    vec![proof(1)],
                    vec![proof(2), proof(3)],
                ]))
            },
            |h| {
                h.data_ledgers[0].proofs = Some(IngressProofsList(vec![
                    vec![proof(2), proof(1)],
                    vec![proof(3)],
                ]))
            },
            |h| h.data_ledgers[0].tx_ids.0.swap(0, 1),
            |h| h.data_ledgers.swap(0, 1),
            |h| h.data_ledgers.truncate(1),
            |h| h.data_ledgers.clear(),
            |h| h.system_ledgers[0].tx_ids = H256List(vec![]),
            |h| h.system_ledgers.clear(),
        ];
        let hashes: BTreeSet<_> = changes
            .iter()
            .map(|c| {
                let mut h = base.clone();
                c(&mut h);
                hash(&h)
            })
            .collect();
        assert_eq!(hashes.len(), changes.len());
    }

    fn assert_codecs_keep_the_hash(header: &IrysBlockHeader) {
        let expected = header.compute_block_hash(CHAIN_ID);
        let mut compact = Vec::new();
        header.to_compact(&mut compact);
        let (dec, rest) = IrysBlockHeader::from_compact(&compact, compact.len());
        assert!(rest.is_empty());
        assert_eq!((&dec, dec.compute_block_hash(CHAIN_ID)), (header, expected));
        let j = serde_json::to_string(header).unwrap();
        let dec: IrysBlockHeader = serde_json::from_str(&j).unwrap();
        assert_eq!((&dec, dec.compute_block_hash(CHAIN_ID)), (header, expected));
    }

    #[test]
    fn codecs_keep_zero_and_empty_optional_values() {
        let mut h = full_header();
        h.poa.ledger_id = Some(0);
        h.poa.tx_path = Some(Base64(vec![]));
        h.poa.data_path = Some(Base64(vec![]));
        h.vdf_limiter_info.vdf_difficulty = Some(0);
        h.vdf_limiter_info.next_vdf_difficulty = Some(0);
        h.data_ledgers[0].expires = Some(0);
        h.data_ledgers[0].block_chunks = Some(0);
        h.data_ledgers[0].required_proof_count = Some(0);
        h.data_ledgers[0].proofs = Some(IngressProofsList(vec![]));
        assert_codecs_keep_the_hash(&IrysBlockHeader::V2(h));
    }

    /// `tests/python/header_commitment_ref.py` writes the expected hashes from
    /// the design text. This test reads that file and compares it.
    #[test]
    fn independent_python_rebuild_matches_block_hash() {
        let dir = std::env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR");
        let raw = std::fs::read_to_string(
            std::path::PathBuf::from(dir).join("vectors/header-commitment.json"),
        )
        .unwrap();
        let cases: Vec<Value> = serde_json::from_str(&raw).unwrap();
        assert_eq!(cases.len(), 4);

        for case in &cases {
            let (label, cid) = (
                case["name"].as_str().unwrap(),
                case["chain_id"].as_u64().unwrap(),
            );
            let b = parse_vector_header(&case["header"]);
            let c = HeaderCommitment::new(&b, cid);
            let pub_h = IrysBlockHeader::V2(b.clone());
            let bh = c.block_hash();
            let st = state_hash(
                &b.diff,
                &b.previous_cumulative_diff,
                &b.last_diff_timestamp,
                &b.last_epoch_hash,
                &b.reward_address,
                &b.reward_amount,
                &b.oracle_irys_price,
                &b.ema_irys_price,
                &b.treasury,
            );
            let mn = mining_hash(
                &b.solution_hash,
                &b.previous_solution_hash,
                &b.chunk_hash,
                &b.poa,
                &b.vdf_limiter_info,
            );
            let dl = digest_hash_list(&DATA_LEDGERS, &c.data_ledger_hashes);
            let exp = &case["expected"];

            for (field, actual) in [
                ("chain", c.chain.0),
                ("state", st),
                ("mining", mn.0),
                ("detail", c.detail.0),
                ("system_ledgers", c.system_ledgers.0),
                ("data_ledgers", dl),
                ("block_hash", bh.0),
                ("signature_digest", block_signature_digest(&bh)),
                ("block_hash", pub_h.compute_block_hash(cid).0),
                ("signature_digest", pub_h.signing_digest(cid)),
            ] {
                assert_eq!(
                    hex::encode(actual),
                    exp[field].as_str().unwrap(),
                    "{label} {field}"
                );
            }
            let got: Vec<_> = c
                .data_ledger_hashes
                .iter()
                .map(|h| hex::encode(h.0))
                .collect();
            let want: Vec<_> = exp["data_ledger_hashes"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap())
                .collect();
            assert_eq!(got, want, "{label} data leaves");
        }
    }

    fn v_hex(v: &Value) -> Vec<u8> {
        hex::decode(v.as_str().unwrap()).unwrap()
    }
    fn v_h256(v: &Value) -> H256 {
        H256::from_slice(&v_hex(v))
    }
    fn v_u256(v: &Value) -> U256 {
        U256::from_be_bytes(v_hex(v).try_into().unwrap())
    }
    fn v_h256s(v: &Value) -> H256List {
        H256List(v.as_array().unwrap().iter().map(v_h256).collect())
    }

    fn parse_vector_proof(p: &Value) -> BlockIngressProof {
        assert_eq!(p["version"].as_u64().unwrap(), 2);
        let raw: [u8; 65] = v_hex(&p["signature_hex"]).try_into().unwrap();
        assert!(
            raw[64] == 27 || raw[64] == 28,
            "recovery byte must be 27 or 28, got {}",
            raw[64]
        );
        BlockIngressProof::V2(BlockIngressProofV2 {
            signature: IrysSignature::new(Signature::from_raw_array(&raw).unwrap()),
            chunk_start: p["chunk_start"].as_u64().unwrap() as u32,
            chunk_end: p["chunk_end"].as_u64().unwrap() as u32,
            ingress_root: IngressRoot(v_h256(&p["ingress_root_hex"])),
            anchor: v_h256(&p["anchor_hex"]),
        })
    }

    fn parse_vector_header(h: &Value) -> IrysBlockHeaderV1 {
        let addr = |v: &Value| IrysAddress::from(<[u8; 20]>::try_from(v_hex(v)).unwrap());
        let opt_b64 = |v: &Value| v.as_str().map(|s| Base64(hex::decode(s).unwrap()));
        let u = |v: &Value| v.as_u64().unwrap();
        let ts =
            |v: &Value| UnixTimestampMs::from_millis(serde_json::from_value(v.clone()).unwrap());
        let (poa, vdf) = (&h["poa"], &h["vdf"]);

        IrysBlockHeaderV1 {
            block_hash: H256::zero(),
            signature: IrysSignature::default(),
            height: u(&h["height"]),
            diff: v_u256(&h["diff_hex"]),
            cumulative_diff: v_u256(&h["cumulative_diff_hex"]),
            previous_cumulative_diff: v_u256(&h["previous_cumulative_diff_hex"]),
            last_diff_timestamp: ts(&h["last_diff_timestamp_ms"]),
            timestamp: ts(&h["timestamp_ms"]),
            solution_hash: v_h256(&h["solution_hash_hex"]),
            previous_solution_hash: v_h256(&h["previous_solution_hash_hex"]),
            last_epoch_hash: v_h256(&h["last_epoch_hash_hex"]),
            chunk_hash: v_h256(&h["chunk_hash_hex"]),
            previous_block_hash: v_h256(&h["previous_block_hash_hex"]),
            evm_block_hash: B256::from_slice(&v_hex(&h["evm_block_hash_hex"])),
            miner_address: addr(&h["miner_address_hex"]),
            reward_address: addr(&h["reward_address_hex"]),
            reward_amount: v_u256(&h["reward_amount_hex"]),
            oracle_irys_price: IrysTokenPrice::new(v_u256(&h["oracle_irys_price_hex"])),
            ema_irys_price: IrysTokenPrice::new(v_u256(&h["ema_irys_price_hex"])),
            treasury: v_u256(&h["treasury_hex"]),
            poa: PoaData {
                partition_chunk_offset: u(&poa["partition_chunk_offset"]) as u32,
                partition_hash: v_h256(&poa["partition_hash_hex"]),
                chunk: None,
                ledger_id: poa["ledger_id"].as_u64().map(|n| n as u32),
                tx_path: opt_b64(&poa["tx_path_hex"]),
                data_path: opt_b64(&poa["data_path_hex"]),
            },
            vdf_limiter_info: VDFLimiterInfo {
                output: v_h256(&vdf["output_hex"]),
                global_step_number: u(&vdf["global_step_number"]),
                seed: v_h256(&vdf["seed_hex"]),
                next_seed: v_h256(&vdf["next_seed_hex"]),
                prev_output: v_h256(&vdf["prev_output_hex"]),
                last_step_checkpoints: v_h256s(&vdf["last_step_checkpoints_hex"]),
                steps: v_h256s(&vdf["steps_hex"]),
                vdf_difficulty: vdf["vdf_difficulty"].as_u64(),
                next_vdf_difficulty: vdf["next_vdf_difficulty"].as_u64(),
            },
            system_ledgers: h["system_ledgers"]
                .as_array()
                .unwrap()
                .iter()
                .map(|l| SystemTransactionLedger {
                    ledger_id: u(&l["ledger_id"]) as u32,
                    tx_ids: v_h256s(&l["tx_ids_hex"]),
                })
                .collect(),
            data_ledgers: h["data_ledgers"]
                .as_array()
                .unwrap()
                .iter()
                .map(|l| DataTransactionLedger {
                    ledger_id: u(&l["ledger_id"]) as u32,
                    tx_root: v_h256(&l["tx_root_hex"]),
                    total_chunks: u(&l["total_chunks"]),
                    block_chunks: l["block_chunks"].as_u64(),
                    expires: l["expires"].as_u64(),
                    required_proof_count: l["required_proof_count"].as_u64().map(|n| n as u8),
                    tx_ids: v_h256s(&l["tx_ids_hex"]),
                    proofs: l["proofs"].as_array().map(|gs| {
                        IngressProofsList(
                            gs.iter()
                                .map(|g| {
                                    g.as_array()
                                        .unwrap()
                                        .iter()
                                        .map(parse_vector_proof)
                                        .collect()
                                })
                                .collect(),
                        )
                    }),
                })
                .collect(),
        }
    }

    /// The commitment hashes `signature.as_bytes()` where parity is canonicalized
    /// to 27 or 28. Both raw parsing and JSON decoding must map equivalent
    /// recovery bytes (0/27/35 even, 1/28/36 odd) to the same signer and group
    /// hash, and reject byte 2.
    #[test]
    fn ingress_proof_recovery_byte_canonicalization_and_json_decoding() {
        use crate::ToBase58 as _;

        // 1. Raw signature parsing and encoding canonicalization.
        let mut raw = [0_u8; 65];
        raw[..32].fill(0x11);
        raw[32..64].fill(0x22);
        let encode_with = |rec: u8| {
            let mut b = raw;
            b[64] = rec;
            encode_ingress_proof(&BlockIngressProof::V2(BlockIngressProofV2 {
                signature: IrysSignature::new(Signature::from_raw_array(&b).unwrap()),
                chunk_start: 1,
                chunk_end: 2,
                ingress_root: IngressRoot(H256::repeat_byte(0x33)),
                anchor: H256::repeat_byte(0x44),
            }))
        };
        // 0 and 27 are even; 1 and 28 are odd; 35 is the first EIP-155 byte: 27 + ((v - 35) % 2).
        for (rec, canonical) in [(0_u8, 27_u8), (1, 28), (27, 27), (28, 28), (35, 27)] {
            let enc = encode_with(rec);
            assert_eq!(
                (enc, enc[65]),
                (encode_with(canonical), canonical),
                "recovery {rec}"
            );
        }
        raw[64] = 2;
        assert!(matches!(
            Signature::from_raw_array(&raw).unwrap_err(),
            alloy_primitives::SignatureError::InvalidParity(2)
        ));

        // 2. JSON decoding path on a real signed IngressProof::V2.
        let consensus = crate::ConsensusConfig::testing();
        let signer = crate::irys::IrysSigner::random_signer(&consensus);
        let mut proof = crate::IngressProof::V2(crate::ingress::IngressProofV2 {
            signature: Default::default(),
            tx_id: H256::repeat_byte(1),
            data_root: crate::DataRoot(H256::repeat_byte(2)),
            data_size: 32,
            chunk_start: 0,
            chunk_end: 1,
            ingress_root: IngressRoot(H256::repeat_byte(3)),
            chain_id: consensus.chain_id,
            anchor: H256::repeat_byte(4),
        });
        let geo = consensus.data_tree_geometry().unwrap();
        signer.sign_ingress_proof(&mut proof).unwrap();
        let eval = |p: &crate::IngressProof| {
            let g = IngressProofsList(vec![vec![p.to_block_proof()]]);
            (p.recover_signer(&geo).unwrap(), ingress_proofs_hash(&g))
        };
        let expected = eval(&proof);
        assert_eq!(expected.0, signer.address());

        let json = serde_json::to_value(&proof).unwrap();
        assert!(json["version"] == 2 && json["signature"].is_string());
        let canonical = proof.signature.as_bytes();
        let decode = |rec: u8| {
            let mut b = canonical;
            b[64] = rec;
            let mut v = json.clone();
            v["signature"] = Value::String(b.as_slice().to_base58());
            serde_json::from_value::<crate::IngressProof>(v)
        };
        let (same, other) = if canonical[64] == 27 {
            ([0_u8, 27, 35], [1_u8, 28, 36])
        } else {
            assert_eq!(canonical[64], 28);
            ([1_u8, 28, 36], [0_u8, 27, 35])
        };
        for rec in same {
            assert_eq!(eval(&decode(rec).unwrap()), expected, "recovery {rec}");
        }
        let other_res: Vec<_> = other
            .into_iter()
            .map(|r| eval(&decode(r).unwrap()))
            .collect();
        assert_ne!(other_res[0].0, expected.0);
        for res in &other_res[1..] {
            assert_eq!(*res, other_res[0]);
        }
        assert!(
            decode(2)
                .unwrap_err()
                .to_string()
                .contains("invalid parity: 2")
        );
    }

    proptest::proptest! {
        #[test]
        fn codecs_keep_every_field(seed in proptest::collection::vec(any::<u8>(), 4096..=8192)) {
            use arbitrary::{Arbitrary as _, Unstructured};
            let header = IrysBlockHeaderV1::arbitrary(&mut Unstructured::new(&seed));
            proptest::prop_assume!(header.is_ok());
            assert_codecs_keep_the_hash(&IrysBlockHeader::V2(header.expect("checked")));
        }
    }
}
