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

/// A receipt opens `tx_root` and `total_chunks` at this level. The other
/// fields stay behind one hash.
pub(crate) fn data_ledger_hash(
    ledger_id: u32,
    tx_root: &H256,
    total_chunks: u64,
    detail: &H256,
) -> H256 {
    H256(DATA_LEDGER.digest(&[
        &ledger_id.to_be_bytes(),
        &tx_root.0,
        &total_chunks.to_be_bytes(),
        &detail.0,
    ]))
}

pub(crate) fn data_ledger_detail_hash(ledger: &DataTransactionLedger) -> H256 {
    let DataTransactionLedger {
        // `data_ledger_hash` covers these three.
        ledger_id: _,
        tx_root: _,
        total_chunks: _,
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

/// A presence byte, then the value, or zeros of the same width for `None`. The
/// width is fixed, so `None` and `Some(0)` have different bytes.
fn optional<const WIDTH: usize>(value: Option<[u8; WIDTH]>) -> Vec<u8> {
    let mut encoded = vec![u8::from(value.is_some())];
    encoded.extend_from_slice(&value.unwrap_or([0; WIDTH]));
    encoded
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
    use proptest::prelude::{BoxedStrategy, Strategy as _, any};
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

    #[test]
    fn version_2_header_reports_its_own_version() {
        let header = IrysBlockHeader::V2(IrysBlockHeaderV1::default());
        assert_eq!(header.version(), 2);
    }

    fn hash(header: &IrysBlockHeaderV1) -> H256 {
        HeaderCommitment::new(header, CHAIN_ID).block_hash()
    }

    fn proof(byte: u8) -> BlockIngressProof {
        BlockIngressProof::V2(BlockIngressProofV2 {
            signature: Signature::new(
                alloy_primitives::U256::from(byte),
                alloy_primitives::U256::from(byte) + alloy_primitives::U256::from(1),
                true,
            )
            .into(),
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

    macro_rules! flip_integer_bit {
        ($($integer:ty),*) => {$(
            impl FlipBit for $integer {
                fn bit_count(&self) -> usize {
                    <$integer>::BITS as usize
                }
                fn flip_bit(&mut self, bit: usize) {
                    *self ^= 1 << bit;
                }
            }
        )*};
    }
    flip_integer_bit!(u8, u32, u64);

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

    impl FlipBit for H256 {
        fn bit_count(&self) -> usize {
            256
        }
        fn flip_bit(&mut self, bit: usize) {
            self.0.flip_bit(bit);
        }
    }

    impl FlipBit for B256 {
        fn bit_count(&self) -> usize {
            256
        }
        fn flip_bit(&mut self, bit: usize) {
            self.0.flip_bit(bit);
        }
    }

    impl FlipBit for IrysAddress {
        fn bit_count(&self) -> usize {
            160
        }
        fn flip_bit(&mut self, bit: usize) {
            let mut bytes: [u8; 20] = self.as_slice().try_into().unwrap();
            bytes.flip_bit(bit);
            *self = Self::from(bytes);
        }
    }

    impl FlipBit for Base64 {
        fn bit_count(&self) -> usize {
            self.0.len() * 8
        }
        fn flip_bit(&mut self, bit: usize) {
            self.0.flip_bit(bit);
        }
    }

    /// The bits of `r` and `s`, then the parity.
    impl FlipBit for IrysSignature {
        fn bit_count(&self) -> usize {
            513
        }
        fn flip_bit(&mut self, bit: usize) {
            let signature = self.reth_signature();
            let mut values = [signature.r(), signature.s()];
            let mut parity = signature.v();
            if bit == 512 {
                parity = !parity;
            } else {
                values[bit / 256] ^= alloy_primitives::U256::from(1) << (bit % 256);
            }
            *self = Signature::new(values[0], values[1], parity).into();
        }
    }

    fn first_proof(header: &mut IrysBlockHeaderV1) -> &mut BlockIngressProofV2 {
        &mut header.data_ledgers[0].proofs.as_mut().unwrap().0[0][0]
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
    fn json_leaves(value: &Value, path: &str, leaves: &mut BTreeSet<(String, String)>) {
        match value {
            Value::Object(fields) => {
                for (name, field) in fields {
                    json_leaves(field, &format!("{path}/{name}"), leaves);
                }
            }
            Value::Array(items) => {
                for (index, item) in items.iter().enumerate() {
                    json_leaves(item, &format!("{path}/{index}"), leaves);
                }
            }
            leaf => {
                leaves.insert((path.to_owned(), leaf.to_string()));
            }
        }
    }

    fn header_leaves(header: &IrysBlockHeaderV1) -> BTreeSet<(String, String)> {
        let mut leaves = BTreeSet::new();
        json_leaves(&serde_json::to_value(header).unwrap(), "", &mut leaves);
        leaves
    }

    /// Flip every bit of each field. Return the JSON paths of the fields.
    fn flip_every_bit(fields: &[Field], expect_change: bool) -> BTreeSet<String> {
        let header = full_header();
        let expected = hash(&header);
        let leaves = header_leaves(&header);
        let mut paths = BTreeSet::new();
        for (index, field) in fields.iter().enumerate() {
            let bit_count = field(&mut header.clone()).bit_count();
            for bit in 0..bit_count {
                let mut changed = header.clone();
                field(&mut changed).flip_bit(bit);
                assert_eq!(
                    hash(&changed) != expected,
                    expect_change,
                    "field {index}, bit {bit}"
                );
                if bit == 0 {
                    let changed_leaves: Vec<_> = leaves
                        .difference(&header_leaves(&changed))
                        .cloned()
                        .collect();
                    assert_eq!(changed_leaves.len(), 1, "field {index}");
                    paths.insert(changed_leaves[0].0.clone());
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

        let all_paths: BTreeSet<String> = header_leaves(&full_header())
            .into_iter()
            .map(|(path, _)| path)
            .collect();
        assert_eq!(paths, all_paths);
    }

    #[test]
    fn chain_id_changes_the_hash() {
        let header = full_header();
        assert_ne!(
            HeaderCommitment::new(&header, CHAIN_ID).block_hash(),
            HeaderCommitment::new(&header, CHAIN_ID + 1).block_hash()
        );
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
            |h| h.data_ledgers[0].required_proof_count = None,
            |h| h.data_ledgers[0].required_proof_count = Some(0),
            |h| h.data_ledgers[0].proofs = None,
            |h| h.data_ledgers[0].proofs = Some(IngressProofsList(vec![])),
            |h| h.data_ledgers[0].proofs = Some(IngressProofsList(vec![vec![]])),
            |h| {
                h.data_ledgers[0].proofs = Some(IngressProofsList(vec![
                    vec![proof(1)],
                    vec![proof(2), proof(3)],
                ]));
            },
            |h| {
                h.data_ledgers[0].proofs = Some(IngressProofsList(vec![
                    vec![proof(2), proof(1)],
                    vec![proof(3)],
                ]));
            },
            |h| h.data_ledgers[0].tx_ids.0.swap(0, 1),
            |h| h.data_ledgers.swap(0, 1),
            |h| h.data_ledgers.truncate(1),
            |h| h.data_ledgers.clear(),
            |h| h.system_ledgers[0].tx_ids = H256List(vec![]),
            |h| h.system_ledgers.clear(),
        ];
        let hashes: BTreeSet<H256> = changes
            .iter()
            .map(|change| {
                let mut header = base.clone();
                change(&mut header);
                hash(&header)
            })
            .collect();
        assert_eq!(hashes.len(), changes.len());
    }

    fn assert_codecs_keep_the_hash(header: &IrysBlockHeader) {
        let expected = header.compute_block_hash(CHAIN_ID);

        let mut compact = Vec::new();
        header.to_compact(&mut compact);
        let (decoded, rest) = IrysBlockHeader::from_compact(&compact, compact.len());
        assert!(rest.is_empty());
        assert_eq!(&decoded, header);
        assert_eq!(decoded.compute_block_hash(CHAIN_ID), expected);

        let json = serde_json::to_string(header).unwrap();
        let decoded: IrysBlockHeader = serde_json::from_str(&json).unwrap();
        assert_eq!(&decoded, header);
        assert_eq!(decoded.compute_block_hash(CHAIN_ID), expected);
    }

    #[test]
    fn codecs_keep_zero_and_empty_optional_values() {
        let mut header = full_header();
        header.poa.ledger_id = Some(0);
        header.poa.tx_path = Some(Base64(vec![]));
        header.poa.data_path = Some(Base64(vec![]));
        header.vdf_limiter_info.vdf_difficulty = Some(0);
        header.vdf_limiter_info.next_vdf_difficulty = Some(0);
        header.data_ledgers[0].expires = Some(0);
        header.data_ledgers[0].required_proof_count = Some(0);
        header.data_ledgers[0].proofs = Some(IngressProofsList(vec![]));
        assert_codecs_keep_the_hash(&IrysBlockHeader::V2(header));
    }

    /// `tests/python/header_commitment_ref.py` writes the expected hashes from
    /// the design text. This test reads that file and compares it.
    #[derive(serde::Deserialize)]
    struct Case {
        name: String,
        chain_id: u64,
        header: VectorHeader,
        expected: Expected,
    }
    #[derive(serde::Deserialize)]
    struct VectorHeader {
        height: u64,
        diff_hex: String,
        cumulative_diff_hex: String,
        previous_cumulative_diff_hex: String,
        last_diff_timestamp_ms: u128,
        timestamp_ms: u128,
        solution_hash_hex: String,
        previous_solution_hash_hex: String,
        last_epoch_hash_hex: String,
        chunk_hash_hex: String,
        previous_block_hash_hex: String,
        evm_block_hash_hex: String,
        miner_address_hex: String,
        reward_address_hex: String,
        reward_amount_hex: String,
        oracle_irys_price_hex: String,
        ema_irys_price_hex: String,
        treasury_hex: String,
        poa: VectorPoa,
        vdf: VectorVdf,
        system_ledgers: Vec<VectorSystemLedger>,
        data_ledgers: Vec<VectorDataLedger>,
    }
    #[derive(serde::Deserialize)]
    struct VectorPoa {
        partition_chunk_offset: u32,
        partition_hash_hex: String,
        ledger_id: Option<u32>,
        tx_path_hex: Option<String>,
        data_path_hex: Option<String>,
    }
    #[derive(serde::Deserialize)]
    struct VectorVdf {
        output_hex: String,
        global_step_number: u64,
        seed_hex: String,
        next_seed_hex: String,
        prev_output_hex: String,
        last_step_checkpoints_hex: Vec<String>,
        steps_hex: Vec<String>,
        vdf_difficulty: Option<u64>,
        next_vdf_difficulty: Option<u64>,
    }
    #[derive(serde::Deserialize)]
    struct VectorSystemLedger {
        ledger_id: u32,
        tx_ids_hex: Vec<String>,
    }
    #[derive(serde::Deserialize)]
    struct VectorProof {
        version: u8,
        signature_hex: String,
        chunk_start: u32,
        chunk_end: u32,
        ingress_root_hex: String,
        anchor_hex: String,
    }
    #[derive(serde::Deserialize)]
    struct VectorDataLedger {
        ledger_id: u32,
        tx_root_hex: String,
        total_chunks: u64,
        expires: Option<u64>,
        required_proof_count: Option<u8>,
        tx_ids_hex: Vec<String>,
        proofs: Option<Vec<Vec<VectorProof>>>,
    }
    #[derive(serde::Deserialize)]
    struct Expected {
        chain: String,
        state: String,
        mining: String,
        detail: String,
        system_ledgers: String,
        data_ledger_hashes: Vec<String>,
        data_ledgers: String,
        block_hash: String,
        signature_digest: String,
    }

    #[test]
    fn independent_python_rebuild_matches_block_hash() {
        let path = std::path::PathBuf::from(
            std::env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"),
        )
        .join("vectors")
        .join("header-commitment.json");
        let cases: Vec<Case> =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("read vectors"))
                .expect("parse vectors");
        assert_eq!(cases.len(), 6);

        for case in cases {
            let built = vector_header(&case.header);
            let commitment = HeaderCommitment::new(&built, case.chain_id);
            let label = &case.name;
            assert_eq!(
                hex::encode(commitment.chain.0),
                case.expected.chain,
                "{label} chain"
            );
            assert_eq!(
                hex::encode(
                    mining_hash(
                        &built.solution_hash,
                        &built.previous_solution_hash,
                        &built.chunk_hash,
                        &built.poa,
                        &built.vdf_limiter_info,
                    )
                    .0
                ),
                case.expected.mining,
                "{label} mining"
            );
            assert_eq!(
                hex::encode(commitment.detail.0),
                case.expected.detail,
                "{label} detail"
            );
            assert_eq!(
                hex::encode(commitment.system_ledgers.0),
                case.expected.system_ledgers,
                "{label} system"
            );
            let data_hashes: Vec<String> = commitment
                .data_ledger_hashes
                .iter()
                .map(|hash| hex::encode(hash.0))
                .collect();
            assert_eq!(
                data_hashes, case.expected.data_ledger_hashes,
                "{label} data leaves"
            );
            assert_eq!(
                hex::encode(commitment.block_hash().0),
                case.expected.block_hash,
                "{label} block hash"
            );
            assert_eq!(
                hex::encode(block_signature_digest(&commitment.block_hash())),
                case.expected.signature_digest,
                "{label} signature digest"
            );
            let public_header = IrysBlockHeader::V2(built.clone());
            assert_eq!(
                hex::encode(public_header.compute_block_hash(case.chain_id).0),
                case.expected.block_hash,
                "{label} public block hash"
            );
            assert_eq!(
                hex::encode(public_header.signing_digest(case.chain_id)),
                case.expected.signature_digest,
                "{label} public signature digest"
            );
            assert_eq!(
                hex::encode(state_hash(
                    &built.diff,
                    &built.previous_cumulative_diff,
                    &built.last_diff_timestamp,
                    &built.last_epoch_hash,
                    &built.reward_address,
                    &built.reward_amount,
                    &built.oracle_irys_price,
                    &built.ema_irys_price,
                    &built.treasury,
                )),
                case.expected.state,
                "{label} state"
            );
            assert_eq!(
                hex::encode(digest_hash_list(
                    &DATA_LEDGERS,
                    &commitment.data_ledger_hashes
                )),
                case.expected.data_ledgers,
                "{label} data ledgers"
            );
        }
    }

    fn vector_header(header: &VectorHeader) -> IrysBlockHeaderV1 {
        IrysBlockHeaderV1 {
            block_hash: H256::zero(),
            signature: IrysSignature::default(),
            height: header.height,
            diff: vector_u256(&header.diff_hex),
            cumulative_diff: vector_u256(&header.cumulative_diff_hex),
            previous_cumulative_diff: vector_u256(&header.previous_cumulative_diff_hex),
            last_diff_timestamp: UnixTimestampMs::from_millis(header.last_diff_timestamp_ms),
            timestamp: UnixTimestampMs::from_millis(header.timestamp_ms),
            solution_hash: vector_h256(&header.solution_hash_hex),
            previous_solution_hash: vector_h256(&header.previous_solution_hash_hex),
            last_epoch_hash: vector_h256(&header.last_epoch_hash_hex),
            chunk_hash: vector_h256(&header.chunk_hash_hex),
            previous_block_hash: vector_h256(&header.previous_block_hash_hex),
            evm_block_hash: B256::from_slice(&hex::decode(&header.evm_block_hash_hex).unwrap()),
            miner_address: vector_address(&header.miner_address_hex),
            reward_address: vector_address(&header.reward_address_hex),
            reward_amount: vector_u256(&header.reward_amount_hex),
            oracle_irys_price: IrysTokenPrice::new(vector_u256(&header.oracle_irys_price_hex)),
            ema_irys_price: IrysTokenPrice::new(vector_u256(&header.ema_irys_price_hex)),
            treasury: vector_u256(&header.treasury_hex),
            poa: PoaData {
                partition_chunk_offset: header.poa.partition_chunk_offset,
                partition_hash: vector_h256(&header.poa.partition_hash_hex),
                chunk: None,
                ledger_id: header.poa.ledger_id,
                tx_path: header
                    .poa
                    .tx_path_hex
                    .as_ref()
                    .map(|path| Base64(hex::decode(path).unwrap())),
                data_path: header
                    .poa
                    .data_path_hex
                    .as_ref()
                    .map(|path| Base64(hex::decode(path).unwrap())),
            },
            vdf_limiter_info: VDFLimiterInfo {
                output: vector_h256(&header.vdf.output_hex),
                global_step_number: header.vdf.global_step_number,
                seed: vector_h256(&header.vdf.seed_hex),
                next_seed: vector_h256(&header.vdf.next_seed_hex),
                prev_output: vector_h256(&header.vdf.prev_output_hex),
                last_step_checkpoints: H256List(
                    header
                        .vdf
                        .last_step_checkpoints_hex
                        .iter()
                        .map(|item| vector_h256(item))
                        .collect(),
                ),
                steps: H256List(
                    header
                        .vdf
                        .steps_hex
                        .iter()
                        .map(|item| vector_h256(item))
                        .collect(),
                ),
                vdf_difficulty: header.vdf.vdf_difficulty,
                next_vdf_difficulty: header.vdf.next_vdf_difficulty,
            },
            system_ledgers: header
                .system_ledgers
                .iter()
                .map(|ledger| SystemTransactionLedger {
                    ledger_id: ledger.ledger_id,
                    tx_ids: H256List(
                        ledger
                            .tx_ids_hex
                            .iter()
                            .map(|item| vector_h256(item))
                            .collect(),
                    ),
                })
                .collect(),
            data_ledgers: header
                .data_ledgers
                .iter()
                .map(|ledger| DataTransactionLedger {
                    ledger_id: ledger.ledger_id,
                    tx_root: vector_h256(&ledger.tx_root_hex),
                    total_chunks: ledger.total_chunks,
                    expires: ledger.expires,
                    required_proof_count: ledger.required_proof_count,
                    tx_ids: H256List(
                        ledger
                            .tx_ids_hex
                            .iter()
                            .map(|item| vector_h256(item))
                            .collect(),
                    ),
                    proofs: ledger.proofs.as_ref().map(|groups| {
                        IngressProofsList(
                            groups
                                .iter()
                                .map(|group| group.iter().map(vector_proof).collect())
                                .collect(),
                        )
                    }),
                })
                .collect(),
        }
    }

    /// The commitment hashes `signature.as_bytes()`. Parsing stores parity as
    /// 27 or 28. Byte 2 is not a parity encoding.
    #[test]
    fn ingress_proof_hash_canonicalizes_the_recovery_byte() {
        let mut raw = [0_u8; 65];
        raw[..32].fill(0x11);
        raw[32..64].fill(0x22);
        let proof = |recovery: u8| {
            let mut bytes = raw;
            bytes[64] = recovery;
            let signature = IrysSignature::new(Signature::from_raw_array(&bytes).unwrap());
            encode_ingress_proof(&BlockIngressProof::V2(BlockIngressProofV2 {
                signature,
                chunk_start: 1,
                chunk_end: 2,
                ingress_root: crate::IngressRoot(H256::repeat_byte(0x33)),
                anchor: H256::repeat_byte(0x44),
            }))
        };
        // 0 and 27 are even. 1 and 28 are odd. 35 is the first EIP-155 byte
        // and is even: 27 + ((v - 35) % 2).
        for (recovery, canonical) in [(0_u8, 27_u8), (1, 28), (27, 27), (28, 28), (35, 27)] {
            let encoded = proof(recovery);
            assert_eq!(encoded, proof(canonical), "recovery {recovery}");
            assert_eq!(encoded[65], canonical, "recovery {recovery}");
        }

        raw[64] = 2;
        let err = Signature::from_raw_array(&raw).unwrap_err();
        assert!(
            matches!(err, alloy_primitives::SignatureError::InvalidParity(2)),
            "{err}"
        );
    }

    /// JSON decoding is the node path. Equivalent recovery bytes of a real
    /// signature must recover the same signer and the same group hash. The
    /// other parity's equivalents must agree with each other. Byte 2 is refused
    /// by that same decoder.
    #[test]
    fn ingress_proof_json_keeps_equivalent_recovery_bytes() {
        use crate::ToBase58 as _;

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
        let geometry = consensus.data_tree_geometry().unwrap();
        signer.sign_ingress_proof(&mut proof).unwrap();
        let expected_signer = proof.recover_signer(&geometry).unwrap();
        assert_eq!(expected_signer, signer.address());
        let expected_hash =
            ingress_proofs_hash(&IngressProofsList(vec![vec![proof.to_block_proof()]]));

        let json = serde_json::to_value(&proof).unwrap();
        assert_eq!(json["version"], 2);
        assert!(json["signature"].is_string());

        let canonical = proof.signature.as_bytes();
        let decode = |recovery: u8| -> crate::IngressProof {
            let mut bytes = canonical;
            bytes[64] = recovery;
            let mut value = json.clone();
            value["signature"] = serde_json::Value::String(bytes.as_slice().to_base58());
            serde_json::from_value(value).unwrap_or_else(|err| panic!("recovery {recovery}: {err}"))
        };
        let signer_and_hash = |decoded: &crate::IngressProof| {
            let signer = decoded.recover_signer(&geometry).unwrap();
            let hash =
                ingress_proofs_hash(&IngressProofsList(vec![vec![decoded.to_block_proof()]]));
            (signer, hash)
        };

        // 0 and 27 are even. 1 and 28 are odd. 35 is even and 36 is odd:
        // 27 + ((v - 35) % 2).
        let (same, other) = if canonical[64] == 27 {
            ([0_u8, 27, 35], [1_u8, 28, 36])
        } else {
            assert_eq!(canonical[64], 28);
            ([1_u8, 28, 36], [0_u8, 27, 35])
        };
        for recovery in same {
            let (recovered, hash) = signer_and_hash(&decode(recovery));
            assert_eq!(recovered, expected_signer, "recovery {recovery}");
            assert_eq!(hash, expected_hash, "recovery {recovery}");
        }
        let other_decoded: Vec<_> = other.into_iter().map(decode).collect();
        let first = signer_and_hash(&other_decoded[0]);
        assert_ne!(first.0, expected_signer);
        for decoded in &other_decoded[1..] {
            assert_eq!(signer_and_hash(decoded), first);
        }

        let mut bytes = canonical;
        bytes[64] = 2;
        let mut rejected = json;
        rejected["signature"] = serde_json::Value::String(bytes.as_slice().to_base58());
        let err = serde_json::from_value::<crate::IngressProof>(rejected).unwrap_err();
        assert!(err.to_string().contains("invalid parity: 2"), "{err}");
    }

    #[test]
    #[should_panic(expected = "recovery byte must be 27 or 28, got 0")]
    fn vector_reader_rejects_recovery_byte_zero() {
        let mut signature = vec![0x01_u8; 32];
        signature.extend(std::iter::repeat_n(0x02_u8, 32));
        signature.push(0);
        vector_proof(&VectorProof {
            version: 2,
            signature_hex: hex::encode(signature),
            chunk_start: 1,
            chunk_end: 2,
            ingress_root_hex: "00".repeat(32),
            anchor_hex: "11".repeat(32),
        });
    }

    fn vector_proof(proof: &VectorProof) -> BlockIngressProof {
        assert_eq!(proof.version, 2);
        let raw = hex::decode(&proof.signature_hex).unwrap();
        let raw: [u8; 65] = raw.try_into().unwrap();
        let recovery = raw[64];
        assert!(
            recovery == 27 || recovery == 28,
            "recovery byte must be 27 or 28, got {recovery}"
        );
        BlockIngressProof::V2(BlockIngressProofV2 {
            signature: IrysSignature::new(Signature::from_raw_array(&raw).unwrap()),
            chunk_start: proof.chunk_start,
            chunk_end: proof.chunk_end,
            ingress_root: IngressRoot(vector_h256(&proof.ingress_root_hex)),
            anchor: vector_h256(&proof.anchor_hex),
        })
    }

    fn vector_h256(hex_str: &str) -> H256 {
        H256::from_slice(&hex::decode(hex_str).unwrap())
    }

    fn vector_u256(hex_str: &str) -> U256 {
        let bytes: [u8; 32] = hex::decode(hex_str).unwrap().try_into().unwrap();
        U256::from_be_bytes(bytes)
    }

    fn vector_address(hex_str: &str) -> IrysAddress {
        let bytes = hex::decode(hex_str).unwrap();
        IrysAddress::from(<[u8; 20]>::try_from(bytes.as_slice()).unwrap())
    }

    // `Arbitrary` for `U256` and `H256` ignores its input and reads the thread
    // RNG. A failed case then cannot shrink or replay.
    fn arb_bytes32() -> BoxedStrategy<[u8; 32]> {
        proptest::array::uniform32(any::<u8>()).boxed()
    }

    fn arb_h256() -> BoxedStrategy<H256> {
        arb_bytes32().prop_map(H256).boxed()
    }

    fn arb_u256() -> BoxedStrategy<U256> {
        arb_bytes32().prop_map(U256::from_be_bytes).boxed()
    }

    fn arb_address() -> BoxedStrategy<IrysAddress> {
        proptest::array::uniform20(any::<u8>())
            .prop_map(IrysAddress::from)
            .boxed()
    }

    fn arb_timestamp() -> BoxedStrategy<UnixTimestampMs> {
        any::<u128>().prop_map(UnixTimestampMs::from_millis).boxed()
    }

    fn arb_signature() -> BoxedStrategy<IrysSignature> {
        (arb_bytes32(), arb_bytes32(), any::<bool>())
            .prop_map(|(r, s, parity)| {
                Signature::new(
                    alloy_primitives::U256::from_be_bytes(r),
                    alloy_primitives::U256::from_be_bytes(s),
                    parity,
                )
                .into()
            })
            .boxed()
    }

    fn arb_base64() -> BoxedStrategy<Base64> {
        proptest::collection::vec(any::<u8>(), 0..32)
            .prop_map(Base64)
            .boxed()
    }

    fn arb_h256_list() -> BoxedStrategy<H256List> {
        // Empty and a few entries cover the length prefix.
        proptest::collection::vec(arb_h256(), 0..4)
            .prop_map(H256List)
            .boxed()
    }

    fn arb_price() -> BoxedStrategy<IrysTokenPrice> {
        arb_u256().prop_map(IrysTokenPrice::new).boxed()
    }

    fn arb_proof() -> BoxedStrategy<BlockIngressProof> {
        (
            arb_signature(),
            any::<u32>(),
            any::<u32>(),
            arb_h256(),
            arb_h256(),
        )
            .prop_map(
                |(signature, chunk_start, chunk_end, ingress_root, anchor)| {
                    BlockIngressProof::V2(BlockIngressProofV2 {
                        signature,
                        chunk_start,
                        chunk_end,
                        ingress_root: IngressRoot(ingress_root),
                        anchor,
                    })
                },
            )
            .boxed()
    }

    fn arb_proof_groups() -> BoxedStrategy<IngressProofsList> {
        proptest::collection::vec(proptest::collection::vec(arb_proof(), 0..3), 0..3)
            .prop_map(IngressProofsList)
            .boxed()
    }

    fn arb_poa() -> BoxedStrategy<PoaData> {
        (
            any::<u32>(),
            arb_h256(),
            proptest::option::of(arb_base64()),
            any::<Option<u32>>(),
            proptest::option::of(arb_base64()),
            proptest::option::of(arb_base64()),
        )
            .prop_map(
                |(partition_chunk_offset, partition_hash, chunk, ledger_id, tx_path, data_path)| {
                    PoaData {
                        partition_chunk_offset,
                        partition_hash,
                        chunk,
                        ledger_id,
                        tx_path,
                        data_path,
                    }
                },
            )
            .boxed()
    }

    fn arb_vdf() -> BoxedStrategy<VDFLimiterInfo> {
        (
            arb_h256(),
            any::<u64>(),
            arb_h256(),
            arb_h256(),
            arb_h256(),
            arb_h256_list(),
            arb_h256_list(),
            any::<Option<u64>>(),
            any::<Option<u64>>(),
        )
            .prop_map(
                |(
                    output,
                    global_step_number,
                    seed,
                    next_seed,
                    prev_output,
                    last_step_checkpoints,
                    steps,
                    vdf_difficulty,
                    next_vdf_difficulty,
                )| {
                    VDFLimiterInfo {
                        output,
                        global_step_number,
                        seed,
                        next_seed,
                        prev_output,
                        last_step_checkpoints,
                        steps,
                        vdf_difficulty,
                        next_vdf_difficulty,
                    }
                },
            )
            .boxed()
    }

    fn arb_system_ledger() -> BoxedStrategy<SystemTransactionLedger> {
        (any::<u32>(), arb_h256_list())
            .prop_map(|(ledger_id, tx_ids)| SystemTransactionLedger { ledger_id, tx_ids })
            .boxed()
    }

    fn arb_data_ledger() -> BoxedStrategy<DataTransactionLedger> {
        (
            any::<u32>(),
            arb_h256(),
            arb_h256_list(),
            any::<u64>(),
            any::<Option<u64>>(),
            proptest::option::of(arb_proof_groups()),
            any::<Option<u8>>(),
        )
            .prop_map(
                |(
                    ledger_id,
                    tx_root,
                    tx_ids,
                    total_chunks,
                    expires,
                    proofs,
                    required_proof_count,
                )| {
                    DataTransactionLedger {
                        ledger_id,
                        tx_root,
                        tx_ids,
                        total_chunks,
                        expires,
                        proofs,
                        required_proof_count,
                    }
                },
            )
            .boxed()
    }

    fn arb_header() -> BoxedStrategy<IrysBlockHeaderV1> {
        let identity = (
            arb_h256(),
            arb_signature(),
            any::<u64>(),
            arb_u256(),
            arb_u256(),
            arb_h256(),
            arb_timestamp(),
            arb_h256(),
            arb_h256(),
            arb_h256(),
        );
        let links = (
            arb_h256(),
            arb_u256(),
            arb_poa(),
            arb_address(),
            arb_u256(),
            arb_address(),
            arb_timestamp(),
            proptest::collection::vec(arb_system_ledger(), 0..3),
            proptest::collection::vec(arb_data_ledger(), 0..3),
            arb_bytes32().prop_map(B256::from),
        );
        let state = (arb_vdf(), arb_price(), arb_price(), arb_u256());
        (identity, links, state)
            .prop_map(
                |(
                    (
                        block_hash,
                        signature,
                        height,
                        diff,
                        cumulative_diff,
                        solution_hash,
                        last_diff_timestamp,
                        previous_solution_hash,
                        last_epoch_hash,
                        chunk_hash,
                    ),
                    (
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
                    ),
                    (vdf_limiter_info, oracle_irys_price, ema_irys_price, treasury),
                )| {
                    IrysBlockHeaderV1 {
                        block_hash,
                        signature,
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
                },
            )
            .boxed()
    }

    proptest::proptest! {
        #[test]
        fn codecs_keep_every_field(header in arb_header()) {
            assert_codecs_keep_the_hash(&IrysBlockHeader::V2(header));
        }
    }
}
