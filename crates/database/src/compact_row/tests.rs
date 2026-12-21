//! The frozen file is the legacy oracle. These tests do not rebuild it.

use super::io::Layout;
use super::proof::{decode_proof_list, encode_proof_list};
use super::{
    bind_block, bind_commitment, bind_data_tx, decode_block, decode_cache, decode_commitment,
    decode_data_tx, encode_block, encode_cache, encode_commitment, encode_data_tx,
};
use crate::db_cache::CachedDataRoot;
use crate::legacy_row_fixtures::{
    cache_row, commitment_v1, commitment_v2, data_tx, frozen_rows, hash32, header_with_proofs,
    one_block_proof, ordinary_body,
};
use irys_types::{
    Base64, BoundedFee, CommitmentTransaction, CommitmentTypeV1, CommitmentTypeV2,
    DataTransactionHeader, H256, H256List, IngressProofsList, IrysAddress, IrysBlockHeader,
    IrysBlockHeaderV1, PoaData, SystemTransactionLedger, U256,
};
use reth_codecs::Compact;
use std::collections::HashMap;

fn rows() -> HashMap<&'static str, Vec<u8>> {
    frozen_rows()
}

fn row<'a>(rows: &'a HashMap<&'static str, Vec<u8>>, name: &str) -> &'a [u8] {
    rows.get(name).unwrap_or_else(|| panic!("missing {name}"))
}

fn assert_legacy_block(
    rows: &HashMap<&'static str, Vec<u8>>,
    name: &str,
    expected: IrysBlockHeader,
) {
    let decoded = decode_block(row(rows, name)).unwrap_or_else(|error| panic!("{name}: {error}"));
    assert_eq!(decoded.stored_hash, Some(expected.block_hash), "{name}");
    assert_eq!(decoded.header, expected, "{name}");
    let bound = bind_block(
        decode_block(row(rows, name)).expect(name),
        expected.block_hash,
    )
    .expect(name);
    assert_eq!(bound, expected, "{name}");
    let wrong = bind_block(decode_block(row(rows, name)).expect(name), hash32(0x01));
    assert_eq!(wrong.expect_err(name).reason, "id mismatch");
}

fn assert_new_block(header: &IrysBlockHeader, legacy_len: usize) {
    let bytes = encode_block(header).expect("encode");
    assert_eq!(bytes[0] & 0x80, 0x80);
    assert_eq!(bytes[0] & 0x7F, header.version_byte());
    assert!(bytes.len() < legacy_len, "{} >= {legacy_len}", bytes.len());
    let decoded = decode_block(&bytes).expect("decode new");
    assert_eq!(decoded.stored_hash, None);
    assert_eq!(decoded.header.block_hash, H256::zero());
    let bound = bind_block(decode_block(&bytes).expect("decode"), header.block_hash).expect("bind");
    assert_eq!(bound, *header);
    let zero = bind_block(decode_block(&bytes).expect("decode"), H256::zero()).expect("zero key");
    assert_eq!(zero.block_hash, H256::zero());
    assert_eq!(encode_block(&bound).expect("re-encode"), bytes);
}

trait VersionByte {
    fn version_byte(&self) -> u8;
}

impl VersionByte for IrysBlockHeader {
    fn version_byte(&self) -> u8 {
        match self {
            Self::V1(_) => 1,
            Self::V2(_) => 2,
        }
    }
}

fn assert_tx_eq(left: &DataTransactionHeader, right: &DataTransactionHeader, name: &str) {
    assert!(left.eq_tx(right), "{name}");
    assert_eq!(left.metadata(), right.metadata(), "{name}");
}

fn assert_legacy_tx(
    rows: &HashMap<&'static str, Vec<u8>>,
    name: &str,
    expected: DataTransactionHeader,
) {
    let decoded = decode_data_tx(row(rows, name)).unwrap_or_else(|error| panic!("{name}: {error}"));
    assert_eq!(decoded.stored_id, Some(expected.id), "{name}");
    assert_tx_eq(&decoded.tx, &expected, name);
    let bound =
        bind_data_tx(decode_data_tx(row(rows, name)).expect(name), expected.id).expect(name);
    assert_tx_eq(&bound, &expected, name);
}

fn assert_new_tx(tx: &DataTransactionHeader) {
    let bytes = encode_data_tx(tx).expect("encode");
    assert_eq!(bytes[0], 0x81);
    let decoded = decode_data_tx(&bytes).expect("decode");
    assert_eq!(decoded.stored_id, None);
    assert_eq!(decoded.tx.id, H256::zero());
    let bound = bind_data_tx(decode_data_tx(&bytes).expect("decode"), tx.id).expect("bind");
    assert_tx_eq(&bound, tx, "round trip");
    let zero = bind_data_tx(decode_data_tx(&bytes).expect("decode"), H256::zero()).expect("zero");
    assert_eq!(zero.id, H256::zero());
    assert_eq!(encode_data_tx(&bound).expect("re-encode"), bytes);
}

fn assert_legacy_commitment(
    rows: &HashMap<&'static str, Vec<u8>>,
    name: &str,
    expected: CommitmentTransaction,
) {
    let decoded =
        decode_commitment(row(rows, name)).unwrap_or_else(|error| panic!("{name}: {error}"));
    assert_eq!(decoded.stored_id, Some(expected.id()), "{name}");
    assert_eq!(decoded.tx, expected, "{name}");
    let bound = bind_commitment(
        decode_commitment(row(rows, name)).expect(name),
        expected.id(),
    )
    .expect(name);
    assert_eq!(bound, expected);
}

fn assert_new_commitment(tx: &CommitmentTransaction) {
    let bytes = encode_commitment(tx).expect("encode");
    assert_eq!(bytes[0] & 0x80, 0x80);
    let decoded = decode_commitment(&bytes).expect("decode");
    assert_eq!(decoded.stored_id, None);
    assert_eq!(decoded.tx.id(), H256::zero());
    let bound = bind_commitment(decode_commitment(&bytes).expect("decode"), tx.id()).expect("bind");
    assert_eq!(bound, *tx);
    assert_eq!(encode_commitment(&bound).expect("re-encode"), bytes);
}

fn assert_legacy_cache(
    rows: &HashMap<&'static str, Vec<u8>>,
    name: &str,
    expected: CachedDataRoot,
) {
    let bytes = row(rows, name);
    assert_eq!(bytes[1], 0x01, "{name}");
    let decoded = decode_cache(bytes).unwrap_or_else(|error| panic!("{name}: {error}"));
    assert_eq!(decoded, expected, "{name}");
}

#[test]
fn compact_db_new_header_starts_with_storage_tag() {
    let header = IrysBlockHeader::default();
    let mut legacy = Vec::new();
    let _ = Compact::to_compact(&header, &mut legacy);
    assert_eq!(legacy.first().copied(), Some(0x01));

    let bytes = encode_block(&header).expect("encode new header");
    assert_eq!(bytes.first().copied(), Some(0x81));
    assert_ne!(bytes, legacy);
}

#[test]
fn compact_db_legacy_rows_decode_to_frozen_objects() {
    let rows = rows();

    assert_legacy_block(
        &rows,
        "header_v1_default",
        IrysBlockHeader::V1(IrysBlockHeaderV1::default()),
    );
    let ordinary = ordinary_body();
    assert_legacy_block(
        &rows,
        "header_v1_ordinary",
        IrysBlockHeader::V1(ordinary.clone()),
    );
    assert_legacy_block(&rows, "header_v2_ordinary", IrysBlockHeader::V2(ordinary));

    assert_legacy_block(&rows, "header_v1_proofs_none", header_with_proofs(None));
    assert_legacy_block(
        &rows,
        "header_v1_proofs_empty_list",
        header_with_proofs(Some(IngressProofsList(vec![]))),
    );
    assert_legacy_block(
        &rows,
        "header_v1_proofs_empty_group",
        header_with_proofs(Some(IngressProofsList(vec![vec![]]))),
    );
    assert_legacy_block(
        &rows,
        "header_v1_proofs_one",
        header_with_proofs(Some(IngressProofsList(vec![vec![one_block_proof()]]))),
    );

    let with_chunk = IrysBlockHeaderV1 {
        block_hash: hash32(0xE0),
        poa: PoaData {
            chunk: Some(Base64(vec![0xAB, 0xCD, 0xEF, 0x01])),
            ..Default::default()
        },
        ..Default::default()
    };
    assert_legacy_block(
        &rows,
        "header_v1_poa_chunk",
        IrysBlockHeader::V1(with_chunk),
    );

    let capacity = IrysBlockHeaderV1 {
        block_hash: hash32(0xE1),
        ..Default::default()
    };
    assert_legacy_block(&rows, "header_v2_capacity", IrysBlockHeader::V2(capacity));

    assert_legacy_tx(
        &rows,
        "data_tx_perm_absent",
        data_tx(None, BoundedFee::from_u64(8)),
    );
    assert_legacy_tx(
        &rows,
        "data_tx_perm_zero",
        data_tx(Some(BoundedFee::zero()), BoundedFee::zero()),
    );
    assert_legacy_tx(
        &rows,
        "data_tx_perm_max",
        data_tx(Some(BoundedFee::max_value()), BoundedFee::max_value()),
    );
    assert!(decode_data_tx(row(&rows, "data_tx_mainnet_prefix_hash")).is_err());

    assert_legacy_commitment(
        &rows,
        "commitment_v1_stake",
        commitment_v1(CommitmentTypeV1::Stake, U256::from(10_u64)),
    );
    assert_legacy_commitment(
        &rows,
        "commitment_v1_pledge",
        commitment_v1(
            CommitmentTypeV1::Pledge {
                pledge_count_before_executing: 3,
            },
            U256::from(11_u64),
        ),
    );
    assert_legacy_commitment(
        &rows,
        "commitment_v1_unpledge",
        commitment_v1(
            CommitmentTypeV1::Unpledge {
                pledge_count_before_executing: 3,
                partition_hash: hash32(0xC3),
            },
            U256::from(12_u64),
        ),
    );
    assert_legacy_commitment(
        &rows,
        "commitment_v1_unstake",
        commitment_v1(CommitmentTypeV1::Unstake, U256::from(13_u64)),
    );
    assert_legacy_commitment(
        &rows,
        "commitment_v2_stake",
        commitment_v2(CommitmentTypeV2::Stake, U256::from(10_u64)),
    );
    assert_legacy_commitment(
        &rows,
        "commitment_v2_pledge",
        commitment_v2(
            CommitmentTypeV2::Pledge {
                pledge_count_before_executing: 3,
            },
            U256::from(11_u64),
        ),
    );
    assert_legacy_commitment(
        &rows,
        "commitment_v2_unpledge",
        commitment_v2(
            CommitmentTypeV2::Unpledge {
                pledge_count_before_executing: 3,
                partition_hash: hash32(0xC3),
            },
            U256::from(12_u64),
        ),
    );
    assert_legacy_commitment(
        &rows,
        "commitment_v2_unstake",
        commitment_v2(CommitmentTypeV2::Unstake, U256::from(13_u64)),
    );
    assert_legacy_commitment(
        &rows,
        "commitment_v2_update_reward",
        commitment_v2(
            CommitmentTypeV2::UpdateRewardAddress {
                new_reward_address: IrysAddress::repeat_byte(0xC4),
            },
            U256::from(0_u64),
        ),
    );

    assert_legacy_cache(&rows, "cache_default", CachedDataRoot::default());
    assert_legacy_cache(&rows, "cache_with_expiry", cache_row(Some(99)));
    assert_legacy_cache(&rows, "cache_no_expiry", cache_row(None));

    assert!(
        decode_proof_list(row(&rows, "flat_ingress_list"), Layout::Legacy).is_err(),
        "a flat proof list must not become an empty group"
    );
    assert_eq!(
        decode_proof_list(row(&rows, "flat_ingress_empty"), Layout::Legacy).expect("empty"),
        IngressProofsList(vec![])
    );
}

#[test]
fn compact_db_new_rows_round_trip_and_are_shorter() {
    let rows = rows();
    let ordinary = ordinary_body();
    assert_new_block(
        &IrysBlockHeader::V1(IrysBlockHeaderV1::default()),
        row(&rows, "header_v1_default").len(),
    );
    assert_new_block(
        &IrysBlockHeader::V1(ordinary.clone()),
        row(&rows, "header_v1_ordinary").len(),
    );
    assert_new_block(
        &IrysBlockHeader::V2(ordinary),
        row(&rows, "header_v2_ordinary").len(),
    );
    for (proofs, name) in [
        (None, "header_v1_proofs_none"),
        (
            Some(IngressProofsList(vec![])),
            "header_v1_proofs_empty_list",
        ),
        (
            Some(IngressProofsList(vec![vec![]])),
            "header_v1_proofs_empty_group",
        ),
        (
            Some(IngressProofsList(vec![vec![one_block_proof()]])),
            "header_v1_proofs_one",
        ),
    ] {
        assert_new_block(&header_with_proofs(proofs), row(&rows, name).len());
    }

    let absent = data_tx(None, BoundedFee::from_u64(8));
    let absent_new = encode_data_tx(&absent).expect("encode");
    assert!(absent_new.len() < row(&rows, "data_tx_perm_absent").len());
    assert_new_tx(&absent);
    assert_new_tx(&data_tx(Some(BoundedFee::zero()), BoundedFee::zero()));
    assert_new_tx(&data_tx(
        Some(BoundedFee::max_value()),
        BoundedFee::max_value(),
    ));

    let stake = commitment_v1(CommitmentTypeV1::Stake, U256::from(10_u64));
    assert!(
        encode_commitment(&stake).expect("encode").len() < row(&rows, "commitment_v1_stake").len()
    );
    assert_new_commitment(&stake);
    assert_new_commitment(&commitment_v1(
        CommitmentTypeV1::Unpledge {
            pledge_count_before_executing: 3,
            partition_hash: hash32(0xC3),
        },
        U256::from(12_u64),
    ));
    assert_new_commitment(&commitment_v2(
        CommitmentTypeV2::UpdateRewardAddress {
            new_reward_address: IrysAddress::repeat_byte(0xC4),
        },
        U256::from(0_u64),
    ));

    let cache = cache_row(Some(99));
    let cache_bytes = encode_cache(&cache).expect("encode");
    assert_eq!(cache_bytes[1] & 0x80, 0x80);
    assert_eq!(decode_cache(&cache_bytes).expect("decode"), cache);
    assert!(cache_bytes.len() < row(&rows, "cache_with_expiry").len());
    assert_eq!(
        encode_cache(&decode_cache(&cache_bytes).expect("decode")).expect("re"),
        cache_bytes
    );
}

#[test]
fn compact_db_rejects_bad_selectors_and_broken_rows() {
    let header = encode_block(&IrysBlockHeader::default()).expect("encode");
    for bad in [0x00_u8, 0x03, 0x7F, 0x83, 0xFF] {
        let mut bytes = header.clone();
        bytes[0] = bad;
        assert!(decode_block(&bytes).is_err(), "{bad:#x}");
    }
    assert!(decode_block(&header[..header.len() - 1]).is_err());
    let mut trailing = header.clone();
    trailing.push(0);
    assert_eq!(
        decode_block(&trailing).expect_err("trail").reason,
        "trailing bytes"
    );

    let mut parity = header;
    // Selector, six flag bytes, then the 65-byte signature. Byte 64 is `v`.
    let v_index = 1 + 6 + 64;
    parity[v_index] = 2;
    assert_eq!(
        decode_block(&parity).expect_err("parity").reason,
        "signature parity"
    );

    let mut tx = encode_data_tx(&data_tx(None, BoundedFee::from_u64(8))).expect("encode");
    tx[0] = 0x02;
    assert!(decode_data_tx(&tx).is_err());
    tx[0] = 0x82;
    assert!(decode_data_tx(&tx).is_err());

    let empty_wide = [0x01_u8, 0x00, 0x01];
    assert!(decode_proof_list(&empty_wide, Layout::New).is_err());
}

#[test]
fn compact_db_new_hash_list_keeps_a_length_sized_first_byte() {
    let body = IrysBlockHeaderV1 {
        system_ledgers: vec![SystemTransactionLedger {
            ledger_id: 0,
            tx_ids: H256List(vec![H256([0x20; 32])]),
        }],
        ..Default::default()
    };
    let header = IrysBlockHeader::V1(body);
    let bytes = encode_block(&header).expect("encode");
    let decoded = decode_block(&bytes).expect("decode");
    assert_eq!(
        decoded.header.system_ledgers[0].tx_ids.0,
        vec![H256([0x20; 32])]
    );
    assert!(bytes.windows(32).any(|window| window == [0x20; 32]));
}

#[test]
fn compact_db_mixed_width_proof_group_round_trips() {
    let mut wide = one_block_proof();
    wide.chunk_start = 300;
    wide.chunk_end = 4;
    let list = IngressProofsList(vec![vec![one_block_proof(), wide]]);
    let bytes = encode_proof_list(&list).expect("encode");
    assert_eq!(
        decode_proof_list(&bytes, Layout::New).expect("decode"),
        list
    );
    let again = encode_proof_list(&decode_proof_list(&bytes, Layout::New).expect("decode"))
        .expect("re-encode");
    assert_eq!(again, bytes);
}

#[test]
fn compact_db_proof_forms_stay_distinct() {
    let none = encode_block(&header_with_proofs(None)).expect("none");
    let empty = encode_block(&header_with_proofs(Some(IngressProofsList(vec![])))).expect("empty");
    let group =
        encode_block(&header_with_proofs(Some(IngressProofsList(vec![vec![]])))).expect("group");
    assert_ne!(none, empty);
    assert_ne!(empty, group);
    assert_ne!(none, group);
}

#[test]
fn impossible_list_counts_that_fit_one_byte_are_rejected() {
    use super::io::Reader;
    use super::ledger::{decode_data_ledgers, decode_system_ledgers};

    let groups = decode_proof_list(&[3, 0, 0, 0], Layout::Legacy).expect_err("groups");
    assert_eq!(groups.reason, "list count");

    let mut proofs = vec![1_u8, 11, 2];
    proofs.extend(std::iter::repeat_n(0, 10));
    let inner = decode_proof_list(&proofs, Layout::Legacy).expect_err("proofs");
    assert_eq!(inner.reason, "list count");

    let new_groups = decode_proof_list(&[2, 0, 0, 0], Layout::New).expect_err("new groups");
    assert_eq!(new_groups.reason, "proof count");

    let mut data = Reader::new(&[2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    let ledgers = decode_data_ledgers(&mut data, Layout::Legacy, false).expect_err("ledgers");
    assert_eq!(ledgers.reason, "list count");

    let mut system = Reader::new(&[4, 0, 0, 0, 0]);
    let rows = decode_system_ledgers(&mut system, Layout::Legacy).expect_err("system");
    assert_eq!(rows.reason, "list count");
}

/// One declared proof and 132 bytes left cannot hold a proof. The count check
/// reports that before a proof decode. A 133-byte frame still decodes.
#[test]
fn one_proof_with_132_bytes_remaining_is_a_count_error() {
    let short = legacy_group_list(1, &[0_u8; 132]);
    let error = decode_proof_list(&short, Layout::Legacy).expect_err("132 bytes left");
    assert_eq!(error.reason, "list count");

    let mut payload = vec![2_u8, 0];
    payload.extend(std::iter::repeat_n(0, 65 + 32 + 32));
    assert_eq!(payload.len(), 131);
    let mut frame = Vec::new();
    super::io::write_varint(&mut frame, payload.len());
    assert_eq!(frame, vec![0x83, 0x01]);
    frame.extend(payload);
    assert_eq!(frame.len(), 133);
    let valid = legacy_group_list(1, &frame);
    let list = decode_proof_list(&valid, Layout::Legacy).expect("133-byte frame");
    assert_eq!(list.0.len(), 1);
    assert_eq!(list.0[0].len(), 1);
}

fn legacy_group_list(proof_count: u8, proof_body: &[u8]) -> Vec<u8> {
    let mut group = vec![proof_count];
    group.extend_from_slice(proof_body);
    let mut list = vec![1_u8];
    super::io::write_varint(&mut list, group.len());
    list.extend(group);
    list
}

/// `r = 0x11`, `s = 0x22`, both little-endian. The next byte is the parity.
fn fixed_signature_parity_indexes(bytes: &[u8]) -> Vec<usize> {
    let mut pattern = [0_u8; 64];
    pattern[0] = 0x11;
    pattern[32] = 0x22;
    bytes
        .windows(64)
        .enumerate()
        .filter(|(_, window)| *window == pattern)
        .map(|(start, _)| start + 64)
        .filter(|index| *index < bytes.len())
        .collect()
}

fn legacy_row_error(name: &str, bytes: &[u8]) -> Option<&'static str> {
    let error = match name {
        "header_v1_ordinary" | "header_v1_proofs_one" => decode_block(bytes).err(),
        "data_tx_perm_absent" => decode_data_tx(bytes).err(),
        "commitment_v1_stake" | "commitment_v2_stake" => decode_commitment(bytes).err(),
        other => panic!("unknown row {other}"),
    };
    error.map(|error| error.reason)
}

#[test]
fn legacy_rows_reject_signature_parity_above_one() {
    let rows = rows();
    // Ordinary header: block signature, then one proof signature.
    // Proof-only header: the block signature is zeros, so the match is the proof.
    let cases = [
        ("header_v1_ordinary", 2_usize),
        ("header_v1_proofs_one", 1),
        ("data_tx_perm_absent", 1),
        ("commitment_v1_stake", 1),
        ("commitment_v2_stake", 1),
    ];
    for (name, signatures) in cases {
        let bytes = row(&rows, name);
        let indexes = fixed_signature_parity_indexes(bytes);
        assert_eq!(indexes.len(), signatures, "{name}");
        for (nth, index) in indexes.into_iter().enumerate() {
            let mut odd = bytes.to_vec();
            odd[index] = 1;
            assert!(
                legacy_row_error(name, &odd).is_none(),
                "{name} signature {nth} keeps parity 1"
            );
            for parity in [2_u8, 35] {
                let mut broken = bytes.to_vec();
                broken[index] = parity;
                assert_eq!(
                    legacy_row_error(name, &broken),
                    Some("signature parity"),
                    "{name} signature {nth} parity {parity}"
                );
            }
        }
    }
}

mod prop_tests {
    use super::super::error::RowError;
    use super::super::io::Layout;
    use super::super::proof::{decode_proof_list, encode_proof_list};
    use super::super::{
        bind_block, bind_commitment, bind_data_tx, decode_block, decode_cache, decode_commitment,
        decode_data_tx, encode_block, encode_cache, encode_commitment, encode_data_tx,
        legacy_header_has_ingress_proofs,
    };
    use crate::db_cache::CachedDataRoot;
    use crate::legacy_row_fixtures::{
        cache_row, commitment_v1, commitment_v2, data_tx, hash32, ordinary_body,
    };
    use crate::row_value::{CompactCommitment, CompactIrysBlockHeader, CompactTxHeader};
    use alloy_primitives::B256;
    use arbitrary::{Arbitrary as _, Unstructured};
    use irys_types::ingress::{BlockIngressProof, BlockIngressProofV2};
    use irys_types::{
        Base64, BoundedFee, CommitmentTransaction, CommitmentTransactionMetadata,
        CommitmentTransactionV1, CommitmentTransactionV2, CommitmentTypeV1, CommitmentTypeV2,
        CommitmentV1WithMetadata, CommitmentV2WithMetadata, DataRoot, DataTransactionHeader,
        DataTransactionHeaderV1, DataTransactionHeaderV1WithMetadata, DataTransactionLedger,
        DataTransactionMetadata, H256, H256List, IngressProofsList, IngressRoot, IrysAddress,
        IrysBlockHeader, IrysBlockHeaderV1, IrysSignature, IrysTokenPrice, PoaData, Signature,
        SystemTransactionLedger, U256, UnixTimestamp, UnixTimestampMs, VDFLimiterInfo,
    };
    use proptest::prelude::*;
    use rand::rngs::SmallRng;
    use rand::{RngCore as _, SeedableRng as _};
    use reth_codecs::Compact;
    use reth_db_api::table::{Compress as _, Decompress as _};

    fn to_compact_bytes<T: Compact>(value: &T) -> Vec<u8> {
        let mut buf = Vec::new();
        let _ = Compact::to_compact(value, &mut buf);
        buf
    }

    fn commitment_metadata(tx: &CommitmentTransaction) -> CommitmentTransactionMetadata {
        match tx {
            CommitmentTransaction::V1(wrapper) => wrapper.metadata,
            CommitmentTransaction::V2(wrapper) => wrapper.metadata,
        }
    }

    fn header_has_non_empty_proofs(header: &IrysBlockHeader) -> bool {
        header.data_ledgers.iter().any(|ledger| {
            ledger
                .proofs
                .as_ref()
                .is_some_and(|list| !list.0.is_empty())
        })
    }

    fn verify_block_roundtrip(header: &IrysBlockHeader, alt_key: H256) {
        let bytes = encode_block(header).expect("encode_block");
        let expected_selector = match header {
            IrysBlockHeader::V1(_) => 0x81_u8,
            IrysBlockHeader::V2(_) => 0x82_u8,
        };
        assert_eq!(bytes[0], expected_selector);

        let decoded = decode_block(&bytes).expect("decode_block");
        assert_eq!(decoded.stored_hash, None);
        assert_eq!(decoded.header.block_hash, H256::zero());

        let bound = bind_block(decoded, header.block_hash).expect("bind original key");
        assert_eq!(bound, *header);
        assert_eq!(encode_block(&bound).expect("re-encode"), bytes);

        let alt = bind_block(decode_block(&bytes).expect("decode"), alt_key).expect("bind alt key");
        let mut expected_alt = header.clone();
        expected_alt.block_hash = alt_key;
        assert_eq!(alt, expected_alt);
        // The row key is not stored, so re-encoding with a different key is byte-identical.
        assert_eq!(encode_block(&alt).expect("re-encode alt"), bytes);

        let zero = bind_block(decode_block(&bytes).expect("decode"), H256::zero()).expect("zero");
        assert_eq!(zero.block_hash, H256::zero());

        // New-layout headers are always rejected by the legacy ingress-proof probe.
        assert_eq!(
            legacy_header_has_ingress_proofs(&bytes),
            Err(RowError {
                reason: "bad selector",
            })
        );

        // Table wrapper Compress/Decompress round-trip.
        let wrapped =
            CompactIrysBlockHeader::for_key(header.clone(), header.block_hash).expect("for_key");
        if alt_key != header.block_hash {
            assert!(CompactIrysBlockHeader::for_key(header.clone(), alt_key).is_err());
        }
        let compressed: Vec<u8> = wrapped.compress();
        assert_eq!(compressed, bytes);
        let decompressed = CompactIrysBlockHeader::decompress(&compressed).expect("decompress");
        assert_eq!(
            decompressed
                .clone()
                .into_value(header.block_hash)
                .expect("into_value"),
            *header
        );
        assert_eq!(decompressed.into_value(alt_key).expect("alt"), expected_alt);

        // Legacy Compact format round-trip and key binding check.
        let legacy = to_compact_bytes(header);
        assert_eq!(legacy[0], expected_selector & 0x7F);
        let legacy_decoded = decode_block(&legacy).expect("decode legacy block");
        assert_eq!(legacy_decoded.stored_hash, Some(header.block_hash));
        assert_eq!(legacy_decoded.header, *header);
        assert_eq!(
            bind_block(legacy_decoded, header.block_hash).expect("bind legacy"),
            *header
        );
        if alt_key != header.block_hash {
            assert_eq!(
                bind_block(decode_block(&legacy).expect("decode legacy"), alt_key),
                Err(RowError {
                    reason: "id mismatch",
                })
            );
        }
        match header {
            IrysBlockHeader::V1(_) => {
                assert_eq!(
                    legacy_header_has_ingress_proofs(&legacy),
                    Ok(header_has_non_empty_proofs(header))
                );
            }
            IrysBlockHeader::V2(_) => {
                assert_eq!(
                    legacy_header_has_ingress_proofs(&legacy),
                    Err(RowError {
                        reason: "bad selector",
                    })
                );
            }
        }
        let legacy_wrapper =
            CompactIrysBlockHeader::decompress(&legacy).expect("decompress legacy");
        assert_eq!(
            legacy_wrapper
                .clone()
                .into_value(header.block_hash)
                .expect("bind legacy wrapper"),
            *header
        );
        if alt_key != header.block_hash {
            assert!(legacy_wrapper.into_value(alt_key).is_err());
        }
    }

    fn verify_data_tx_roundtrip(tx: &DataTransactionHeader, alt_key: H256) {
        let bytes = encode_data_tx(tx).expect("encode_data_tx");
        assert_eq!(bytes[0], 0x81);

        let decoded = decode_data_tx(&bytes).expect("decode_data_tx");
        assert_eq!(decoded.stored_id, None);
        assert_eq!(decoded.tx.id, H256::zero());
        assert_eq!(decoded.tx.metadata(), &DataTransactionMetadata::new());

        let bound = bind_data_tx(decoded, tx.id).expect("bind original id");
        assert!(bound.eq_tx(tx));
        assert_eq!(bound.metadata(), &DataTransactionMetadata::new());
        assert_eq!(encode_data_tx(&bound).expect("re-encode"), bytes);

        let alt = bind_data_tx(decode_data_tx(&bytes).expect("decode"), alt_key).expect("bind alt");
        let mut expected_alt = tx.clone();
        expected_alt.id = alt_key;
        assert!(alt.eq_tx(&expected_alt));
        assert_eq!(alt.metadata(), &DataTransactionMetadata::new());
        assert_eq!(encode_data_tx(&alt).expect("re-encode alt"), bytes);

        let zero =
            bind_data_tx(decode_data_tx(&bytes).expect("decode"), H256::zero()).expect("bind zero");
        assert_eq!(zero.id, H256::zero());

        // Table wrapper Compress/Decompress round-trip.
        let wrapped = CompactTxHeader::for_key(tx.clone(), tx.id).expect("for_key");
        if alt_key != tx.id {
            assert!(CompactTxHeader::for_key(tx.clone(), alt_key).is_err());
        }
        let compressed: Vec<u8> = wrapped.compress();
        assert_eq!(compressed, bytes);
        let decompressed = CompactTxHeader::decompress(&compressed).expect("decompress");
        let restored = decompressed.clone().into_value(tx.id).expect("into_value");
        assert!(restored.eq_tx(tx));
        assert_eq!(restored.metadata(), &DataTransactionMetadata::new());
        let restored_alt = decompressed.into_value(alt_key).expect("into_value alt");
        assert!(restored_alt.eq_tx(&expected_alt));

        // Legacy Compact format round-trip and key binding check.
        let legacy = to_compact_bytes(tx);
        assert_eq!(legacy[0], 0x01);
        let legacy_decoded = decode_data_tx(&legacy).expect("decode legacy data_tx");
        assert_eq!(legacy_decoded.stored_id, Some(tx.id));
        assert!(legacy_decoded.tx.eq_tx(tx));
        assert_eq!(
            legacy_decoded.tx.metadata(),
            &DataTransactionMetadata::new()
        );
        let legacy_bound = bind_data_tx(legacy_decoded, tx.id).expect("bind legacy");
        assert!(legacy_bound.eq_tx(tx));
        if alt_key != tx.id {
            assert_eq!(
                bind_data_tx(decode_data_tx(&legacy).expect("decode legacy"), alt_key).err(),
                Some(RowError {
                    reason: "id mismatch",
                })
            );
        }
        let legacy_wrapper = CompactTxHeader::decompress(&legacy).expect("decompress legacy");
        assert!(
            legacy_wrapper
                .clone()
                .into_value(tx.id)
                .expect("bind legacy wrapper")
                .eq_tx(tx)
        );
        if alt_key != tx.id {
            assert!(legacy_wrapper.into_value(alt_key).is_err());
        }
    }

    fn verify_commitment_roundtrip(tx: &CommitmentTransaction, alt_key: H256) {
        let bytes = encode_commitment(tx).expect("encode_commitment");
        let expected_selector = match tx {
            CommitmentTransaction::V1(_) => 0x81_u8,
            CommitmentTransaction::V2(_) => 0x82_u8,
        };
        assert_eq!(bytes[0], expected_selector);

        let decoded = decode_commitment(&bytes).expect("decode_commitment");
        assert_eq!(decoded.stored_id, None);
        assert_eq!(decoded.tx.id(), H256::zero());
        assert_eq!(
            commitment_metadata(&decoded.tx),
            CommitmentTransactionMetadata::new()
        );

        let bound = bind_commitment(decoded, tx.id()).expect("bind original id");
        assert_eq!(bound, *tx);
        assert_eq!(
            commitment_metadata(&bound),
            CommitmentTransactionMetadata::new()
        );
        assert_eq!(encode_commitment(&bound).expect("re-encode"), bytes);

        let alt =
            bind_commitment(decode_commitment(&bytes).expect("decode"), alt_key).expect("bind alt");
        let mut expected_alt = tx.clone();
        expected_alt.set_id(alt_key);
        assert_eq!(alt, expected_alt);
        assert_eq!(encode_commitment(&alt).expect("re-encode alt"), bytes);

        let zero = bind_commitment(decode_commitment(&bytes).expect("decode"), H256::zero())
            .expect("bind zero");
        assert_eq!(zero.id(), H256::zero());

        // Table wrapper Compress/Decompress round-trip.
        let wrapped = CompactCommitment::for_key(tx.clone(), tx.id()).expect("for_key");
        if alt_key != tx.id() {
            assert!(CompactCommitment::for_key(tx.clone(), alt_key).is_err());
        }
        let compressed: Vec<u8> = wrapped.compress();
        assert_eq!(compressed, bytes);
        let decompressed = CompactCommitment::decompress(&compressed).expect("decompress");
        assert_eq!(
            decompressed
                .clone()
                .into_value(tx.id())
                .expect("into_value"),
            *tx
        );
        assert_eq!(decompressed.into_value(alt_key).expect("alt"), expected_alt);

        // Legacy Compact format round-trip and key binding check.
        let legacy = to_compact_bytes(tx);
        assert_eq!(legacy[0], expected_selector & 0x7F);
        let legacy_decoded = decode_commitment(&legacy).expect("decode legacy commitment");
        assert_eq!(legacy_decoded.stored_id, Some(tx.id()));
        assert_eq!(legacy_decoded.tx, *tx);
        match &legacy_decoded.tx {
            CommitmentTransaction::V1(w) => {
                assert_eq!(w.metadata, CommitmentTransactionMetadata::new());
            }
            CommitmentTransaction::V2(w) => {
                assert_eq!(w.metadata, CommitmentTransactionMetadata::new());
            }
        }
        assert_eq!(
            bind_commitment(legacy_decoded, tx.id()).expect("bind legacy"),
            *tx
        );
        if alt_key != tx.id() {
            assert_eq!(
                bind_commitment(decode_commitment(&legacy).expect("decode legacy"), alt_key),
                Err(RowError {
                    reason: "id mismatch",
                })
            );
        }
        let legacy_wrapper = CompactCommitment::decompress(&legacy).expect("decompress legacy");
        assert_eq!(
            legacy_wrapper
                .clone()
                .into_value(tx.id())
                .expect("bind legacy wrapper"),
            *tx
        );
        if alt_key != tx.id() {
            assert!(legacy_wrapper.into_value(alt_key).is_err());
        }
    }

    fn verify_cache_roundtrip(row: &CachedDataRoot) {
        let bytes = encode_cache(row).expect("encode_cache");
        assert!(bytes.len() >= 2);
        assert_eq!(bytes[1] & 0x80, 0x80);

        let decoded = decode_cache(&bytes).expect("decode_cache");
        assert_eq!(decoded, *row);
        assert_eq!(encode_cache(&decoded).expect("re-encode"), bytes);

        let compressed: Vec<u8> = row.clone().compress();
        assert_eq!(compressed, bytes);
        assert_eq!(
            CachedDataRoot::decompress(&compressed).expect("decompress"),
            *row
        );

        let legacy = to_compact_bytes(row);
        assert_eq!(legacy[1] & 0x80, 0);
        assert_eq!(decode_cache(&legacy).expect("decode legacy cache"), *row);
        assert_eq!(
            CachedDataRoot::decompress(&legacy).expect("decompress legacy"),
            *row
        );
    }

    fn assert_block_bytes_consistent(bytes: &[u8]) {
        let res = decode_block(bytes);
        let wrapper_res = CompactIrysBlockHeader::decompress(bytes);
        assert_eq!(res.is_ok(), wrapper_res.is_ok());

        let probe_res = legacy_header_has_ingress_proofs(bytes);
        if bytes.first().copied() != Some(0x01) {
            assert!(probe_res.is_err());
        }

        if let Ok(decoded) = res {
            let re = encode_block(&decoded.header).expect("re-encode decoded block");
            if let Some(stored) = decoded.stored_hash {
                let re_dec = decode_block(&re).expect("re-decode");
                assert_eq!(re_dec.stored_hash, None);
                let bound = bind_block(re_dec, stored).expect("bind");
                assert_eq!(bound, decoded.header);
                assert_eq!(encode_block(&bound).expect("re-encode twice"), re);
                match decoded.header {
                    IrysBlockHeader::V1(_) => {
                        assert_eq!(probe_res, Ok(header_has_non_empty_proofs(&decoded.header)));
                    }
                    IrysBlockHeader::V2(_) => {
                        assert_eq!(
                            probe_res,
                            Err(RowError {
                                reason: "bad selector",
                            })
                        );
                    }
                }
            } else {
                // New-layout encodings are strictly canonical: decoding then re-encoding must
                // reproduce the exact input bytes.
                assert_eq!(re, bytes);
                let re_dec = decode_block(&re).expect("re-decode");
                assert_eq!(re_dec.stored_hash, None);
                assert_eq!(re_dec.header, decoded.header);
            }
        }
    }

    fn assert_data_tx_bytes_consistent(bytes: &[u8]) {
        let res = decode_data_tx(bytes);
        let wrapper_res = CompactTxHeader::decompress(bytes);
        assert_eq!(res.is_ok(), wrapper_res.is_ok());

        if let Ok(decoded) = res {
            let re = encode_data_tx(&decoded.tx).expect("re-encode decoded data_tx");
            if let Some(stored) = decoded.stored_id {
                let re_dec = decode_data_tx(&re).expect("re-decode");
                assert_eq!(re_dec.stored_id, None);
                let bound = bind_data_tx(re_dec, stored).expect("bind");
                assert!(bound.eq_tx(&decoded.tx));
                assert_eq!(encode_data_tx(&bound).expect("re-encode twice"), re);
            } else {
                assert_eq!(re, bytes);
                let re_dec = decode_data_tx(&re).expect("re-decode");
                assert_eq!(re_dec.stored_id, None);
                assert!(re_dec.tx.eq_tx(&decoded.tx));
            }
        }
    }

    fn assert_commitment_bytes_consistent(bytes: &[u8]) {
        let res = decode_commitment(bytes);
        let wrapper_res = CompactCommitment::decompress(bytes);
        assert_eq!(res.is_ok(), wrapper_res.is_ok());

        if let Ok(decoded) = res {
            let re = encode_commitment(&decoded.tx).expect("re-encode decoded commitment");
            if let Some(stored) = decoded.stored_id {
                let re_dec = decode_commitment(&re).expect("re-decode");
                assert_eq!(re_dec.stored_id, None);
                let bound = bind_commitment(re_dec, stored).expect("bind");
                assert_eq!(bound, decoded.tx);
                assert_eq!(encode_commitment(&bound).expect("re-encode twice"), re);
            } else {
                assert_eq!(re, bytes);
                let re_dec = decode_commitment(&re).expect("re-decode");
                assert_eq!(re_dec.stored_id, None);
                assert_eq!(re_dec.tx, decoded.tx);
            }
        }
    }

    fn assert_cache_bytes_consistent(bytes: &[u8]) {
        let res = decode_cache(bytes);
        let wrapper_res = CachedDataRoot::decompress(bytes);
        assert_eq!(res.is_ok(), wrapper_res.is_ok());

        if let Ok(row) = res {
            let re = encode_cache(&row).expect("re-encode decoded cache");
            if bytes.get(1).is_some_and(|&b| b & 0x80 != 0) {
                assert_eq!(re, bytes);
            }
            let re_dec = decode_cache(&re).expect("re-decode");
            assert_eq!(re_dec, row);
            assert_eq!(encode_cache(&re_dec).expect("re-encode twice"), re);
        }
    }

    fn assert_proof_list_bytes_consistent(bytes: &[u8], layout: Layout) {
        if let Ok(list) = decode_proof_list(bytes, layout) {
            let re = encode_proof_list(&list).expect("re-encode proof list");
            if layout.is_new() {
                assert_eq!(re, bytes);
            }
            assert_eq!(
                decode_proof_list(&re, Layout::New).expect("re-decode"),
                list
            );
        }
    }

    // ---- Shrinking proptest strategies covering minimal-width integer boundaries ----

    fn arb_bytes32() -> BoxedStrategy<[u8; 32]> {
        prop_oneof![
            1 => Just([0_u8; 32]),
            1 => any::<u8>().prop_map(|b| [b; 32]),
            6 => prop::array::uniform32(any::<u8>()),
        ]
        .boxed()
    }

    fn arb_h256() -> BoxedStrategy<H256> {
        arb_bytes32().prop_map(H256).boxed()
    }

    /// Generates `U256` values covering every minimal big-endian byte width `0..=32`.
    fn arb_u256_varied() -> BoxedStrategy<U256> {
        (0_usize..=32, prop::array::uniform32(any::<u8>()))
            .prop_map(|(width, mut bytes)| {
                if width == 0 {
                    return U256::zero();
                }
                let start = 32 - width;
                for slot in &mut bytes[..start] {
                    *slot = 0;
                }
                if bytes[start] == 0 {
                    bytes[start] = 1;
                }
                U256::from_be_bytes(bytes)
            })
            .boxed()
    }

    fn arb_u32_varied() -> BoxedStrategy<u32> {
        prop_oneof![
            1 => Just(0_u32),
            1 => Just(1_u32),
            1 => Just(u32::from(u8::MAX)),
            1 => Just(u32::from(u16::MAX)),
            1 => Just(0x00FF_FFFF_u32),
            1 => Just(u32::MAX),
            4 => any::<u32>(),
        ]
        .boxed()
    }

    fn arb_u64_varied() -> BoxedStrategy<u64> {
        (0_usize..=8, prop::array::uniform8(any::<u8>()))
            .prop_map(|(width, mut bytes)| {
                if width == 0 {
                    return 0;
                }
                let start = 8 - width;
                for slot in &mut bytes[..start] {
                    *slot = 0;
                }
                if bytes[start] == 0 {
                    bytes[start] = 1;
                }
                u64::from_be_bytes(bytes)
            })
            .boxed()
    }

    fn arb_u128_varied() -> BoxedStrategy<u128> {
        (0_usize..=16, prop::array::uniform16(any::<u8>()))
            .prop_map(|(width, mut bytes)| {
                if width == 0 {
                    return 0;
                }
                let start = 16 - width;
                for slot in &mut bytes[..start] {
                    *slot = 0;
                }
                if bytes[start] == 0 {
                    bytes[start] = 1;
                }
                u128::from_be_bytes(bytes)
            })
            .boxed()
    }

    fn arb_address() -> BoxedStrategy<IrysAddress> {
        prop::array::uniform20(any::<u8>())
            .prop_map(IrysAddress::from)
            .boxed()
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
        prop::collection::vec(any::<u8>(), 0..32)
            .prop_map(Base64)
            .boxed()
    }

    fn arb_h256_list() -> BoxedStrategy<H256List> {
        prop::collection::vec(arb_h256(), 0..4)
            .prop_map(H256List)
            .boxed()
    }

    fn arb_proof() -> BoxedStrategy<BlockIngressProof> {
        (
            arb_signature(),
            arb_u32_varied(),
            arb_u32_varied(),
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

    fn arb_proof_list() -> BoxedStrategy<IngressProofsList> {
        prop::collection::vec(prop::collection::vec(arb_proof(), 0..4), 0..4)
            .prop_map(IngressProofsList)
            .boxed()
    }

    fn arb_poa() -> BoxedStrategy<PoaData> {
        (
            arb_u32_varied(),
            arb_h256(),
            prop::option::of(arb_base64()),
            prop::option::of(arb_u32_varied()),
            prop::option::of(arb_base64()),
            prop::option::of(arb_base64()),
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
            arb_u64_varied(),
            arb_h256(),
            arb_h256(),
            arb_h256(),
            arb_h256_list(),
            arb_h256_list(),
            prop::option::of(arb_u64_varied()),
            prop::option::of(arb_u64_varied()),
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
        (arb_u32_varied(), arb_h256_list())
            .prop_map(|(ledger_id, tx_ids)| SystemTransactionLedger { ledger_id, tx_ids })
            .boxed()
    }

    fn arb_data_ledger() -> BoxedStrategy<DataTransactionLedger> {
        (
            arb_u32_varied(),
            arb_h256(),
            arb_h256_list(),
            arb_u64_varied(),
            prop::option::of(arb_u64_varied()),
            prop::option::of(arb_proof_list()),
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

    fn arb_block_header() -> BoxedStrategy<IrysBlockHeader> {
        let identity = (
            arb_h256(),
            arb_signature(),
            arb_u64_varied(),
            arb_u256_varied(),
            arb_u256_varied(),
            arb_h256(),
            arb_u128_varied().prop_map(UnixTimestampMs::from_millis),
            arb_h256(),
            arb_h256(),
            arb_h256(),
        );
        let links = (
            arb_h256(),
            arb_u256_varied(),
            arb_poa(),
            arb_address(),
            arb_u256_varied(),
            arb_address(),
            arb_u128_varied().prop_map(UnixTimestampMs::from_millis),
            prop::collection::vec(arb_system_ledger(), 0..3),
            prop::collection::vec(arb_data_ledger(), 0..3),
            arb_bytes32().prop_map(B256::from),
        );
        let state = (
            arb_vdf(),
            arb_u256_varied().prop_map(IrysTokenPrice::new),
            arb_u256_varied().prop_map(IrysTokenPrice::new),
            arb_u256_varied(),
            any::<bool>(),
        );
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
                    (vdf_limiter_info, oracle_irys_price, ema_irys_price, treasury, is_v2),
                )| {
                    let body = IrysBlockHeaderV1 {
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
                    };
                    if is_v2 {
                        IrysBlockHeader::V2(body)
                    } else {
                        IrysBlockHeader::V1(body)
                    }
                },
            )
            .boxed()
    }

    fn arb_data_tx() -> BoxedStrategy<DataTransactionHeader> {
        let fields_a = (
            arb_h256(),
            arb_h256(),
            arb_address(),
            arb_h256().prop_map(DataRoot),
            arb_u64_varied(),
            arb_u64_varied(),
        );
        let fields_b = (
            arb_u256_varied().prop_map(BoundedFee::new),
            arb_u32_varied(),
            arb_u64_varied(),
            arb_signature(),
            any::<u8>(),
            prop::option::of(arb_u256_varied().prop_map(BoundedFee::new)),
            (any::<Option<u64>>(), any::<Option<u64>>()),
        );
        (fields_a, fields_b)
            .prop_map(
                |(
                    (id, anchor, signer, data_root, data_size, prefix_size),
                    (
                        term_fee,
                        ledger_id,
                        chain_id,
                        signature,
                        metadata_format,
                        perm_fee,
                        (included_height, promoted_height),
                    ),
                )| {
                    DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
                        tx: DataTransactionHeaderV1 {
                            id,
                            anchor,
                            signer,
                            data_root,
                            data_size,
                            prefix_size,
                            term_fee,
                            ledger_id,
                            chain_id,
                            signature,
                            metadata_format,
                            perm_fee,
                        },
                        metadata: DataTransactionMetadata {
                            included_height,
                            promoted_height,
                        },
                    })
                },
            )
            .boxed()
    }

    fn arb_commitment_type_v1() -> BoxedStrategy<CommitmentTypeV1> {
        prop_oneof![
            Just(CommitmentTypeV1::Stake),
            arb_u64_varied().prop_map(|pledge_count_before_executing| {
                CommitmentTypeV1::Pledge {
                    pledge_count_before_executing,
                }
            }),
            (arb_u64_varied(), arb_h256()).prop_map(
                |(pledge_count_before_executing, partition_hash)| CommitmentTypeV1::Unpledge {
                    pledge_count_before_executing,
                    partition_hash,
                }
            ),
            Just(CommitmentTypeV1::Unstake),
        ]
        .boxed()
    }

    fn arb_commitment_type_v2() -> BoxedStrategy<CommitmentTypeV2> {
        prop_oneof![
            Just(CommitmentTypeV2::Stake),
            arb_u64_varied().prop_map(|pledge_count_before_executing| {
                CommitmentTypeV2::Pledge {
                    pledge_count_before_executing,
                }
            }),
            (arb_u64_varied(), arb_h256()).prop_map(
                |(pledge_count_before_executing, partition_hash)| CommitmentTypeV2::Unpledge {
                    pledge_count_before_executing,
                    partition_hash,
                }
            ),
            Just(CommitmentTypeV2::Unstake),
            arb_address().prop_map(|new_reward_address| CommitmentTypeV2::UpdateRewardAddress {
                new_reward_address,
            }),
        ]
        .boxed()
    }

    fn arb_commitment() -> BoxedStrategy<CommitmentTransaction> {
        let common = (
            arb_h256(),
            arb_h256(),
            arb_address(),
            arb_u64_varied(),
            arb_u64_varied(),
            arb_u256_varied(),
            arb_signature(),
            any::<Option<u64>>(),
        );
        prop_oneof![
            (common.clone(), arb_commitment_type_v1()).prop_map(
                |(
                    (id, anchor, signer, chain_id, fee, value, signature, included_height),
                    commitment_type,
                )| {
                    CommitmentTransaction::V1(CommitmentV1WithMetadata {
                        tx: CommitmentTransactionV1 {
                            id,
                            anchor,
                            signer,
                            commitment_type,
                            chain_id,
                            fee,
                            value,
                            signature,
                        },
                        metadata: CommitmentTransactionMetadata { included_height },
                    })
                }
            ),
            (common, arb_commitment_type_v2()).prop_map(
                |(
                    (id, anchor, signer, chain_id, fee, value, signature, included_height),
                    commitment_type,
                )| {
                    CommitmentTransaction::V2(CommitmentV2WithMetadata {
                        tx: CommitmentTransactionV2 {
                            id,
                            anchor,
                            signer,
                            commitment_type,
                            chain_id,
                            fee,
                            value,
                            signature,
                        },
                        metadata: CommitmentTransactionMetadata { included_height },
                    })
                }
            ),
        ]
        .boxed()
    }

    fn arb_cache_row() -> BoxedStrategy<CachedDataRoot> {
        (
            arb_u64_varied(),
            arb_h256().prop_map(DataRoot),
            prop::collection::vec(arb_h256(), 0..6),
            prop::collection::vec(arb_h256(), 0..6),
            prop::option::of(arb_u64_varied()),
            arb_u64_varied().prop_map(UnixTimestamp::from_secs),
        )
            .prop_map(
                |(data_size, data_root, txid_set, block_set, expiry_height, cached_at)| {
                    CachedDataRoot {
                        data_size,
                        data_root,
                        txid_set,
                        block_set,
                        expiry_height,
                        cached_at,
                    }
                },
            )
            .boxed()
    }

    #[derive(Clone, Debug)]
    enum ByteMutation {
        BitFlip { pos: usize, bit: u8 },
        Overwrite { pos: usize, value: u8 },
        Xor { pos: usize, mask: u8 },
        Insert { pos: usize, value: u8 },
        Delete { pos: usize },
    }

    fn arb_mutation() -> BoxedStrategy<ByteMutation> {
        prop_oneof![
            (any::<usize>(), 0_u8..8).prop_map(|(pos, bit)| ByteMutation::BitFlip { pos, bit }),
            (any::<usize>(), any::<u8>())
                .prop_map(|(pos, value)| ByteMutation::Overwrite { pos, value }),
            (any::<usize>(), 1_u8..=u8::MAX)
                .prop_map(|(pos, mask)| ByteMutation::Xor { pos, mask }),
            (any::<usize>(), any::<u8>())
                .prop_map(|(pos, value)| ByteMutation::Insert { pos, value }),
            any::<usize>().prop_map(|pos| ByteMutation::Delete { pos }),
        ]
        .boxed()
    }

    fn apply_mutations(original: &[u8], mutations: &[ByteMutation]) -> Vec<u8> {
        let mut out = original.to_vec();
        for mutation in mutations {
            match *mutation {
                ByteMutation::BitFlip { pos, bit } if !out.is_empty() => {
                    let idx = pos % out.len();
                    out[idx] ^= 1_u8 << bit;
                }
                ByteMutation::Overwrite { pos, value } if !out.is_empty() => {
                    let idx = pos % out.len();
                    out[idx] = value;
                }
                ByteMutation::Xor { pos, mask } if !out.is_empty() => {
                    let idx = pos % out.len();
                    out[idx] ^= mask;
                }
                ByteMutation::Insert { pos, value } => {
                    let idx = pos % (out.len() + 1);
                    out.insert(idx, value);
                }
                ByteMutation::Delete { pos } if !out.is_empty() => {
                    let idx = pos % out.len();
                    out.remove(idx);
                }
                _ => {}
            }
        }
        out
    }

    // ---- Deterministic coverage & yield test for `arbitrary::Arbitrary` ----

    /// Verifies that `arbitrary::Arbitrary` generates valid structs at a high rate across all
    /// row types and wrapper types, exercises V1/V2 and nested variants, and never produces a
    /// struct rejected by `encode_*`.
    #[test]
    fn arbitrary_generators_have_high_yield_and_cover_all_variants() {
        const SAMPLES: usize = 256;
        let mut rng = SmallRng::seed_from_u64(0xC0DE_5EED_0000_0008);

        let mut block_ok = 0_usize;
        let mut block_v1 = 0_usize;
        let mut block_v2 = 0_usize;
        let mut block_with_system_ledgers = 0_usize;
        let mut block_with_data_ledgers = 0_usize;
        let mut block_with_proofs_some = 0_usize;
        let mut block_with_proofs_none = 0_usize;
        let mut block_wrapper_ok = 0_usize;

        let mut tx_ok = 0_usize;
        let mut tx_perm_some = 0_usize;
        let mut tx_perm_none = 0_usize;
        let mut tx_wrapper_ok = 0_usize;

        let mut comm_ok = 0_usize;
        let mut comm_v1_kinds = [false; 4];
        let mut comm_v2_kinds = [false; 5];
        let mut comm_wrapper_ok = 0_usize;

        let mut cache_ok = 0_usize;
        let mut cache_expiry_some = 0_usize;
        let mut cache_expiry_none = 0_usize;
        let mut cache_non_empty_sets = 0_usize;

        let mut seed = vec![0_u8; 8192];
        for i in 0..SAMPLES {
            let alt_key = hash32((i as u8).wrapping_add(1));

            rng.fill_bytes(&mut seed);
            if let Ok(header) = IrysBlockHeader::arbitrary(&mut Unstructured::new(&seed)) {
                let replay = IrysBlockHeader::arbitrary(&mut Unstructured::new(&seed))
                    .expect("deterministic replay");
                assert_eq!(
                    header, replay,
                    "IrysBlockHeader::arbitrary must be deterministic"
                );
                block_ok += 1;
                match &header {
                    IrysBlockHeader::V1(_) => block_v1 += 1,
                    IrysBlockHeader::V2(_) => block_v2 += 1,
                }
                if !header.system_ledgers.is_empty() {
                    block_with_system_ledgers += 1;
                }
                if !header.data_ledgers.is_empty() {
                    block_with_data_ledgers += 1;
                }
                for ledger in &header.data_ledgers {
                    if ledger.proofs.is_some() {
                        block_with_proofs_some += 1;
                    } else {
                        block_with_proofs_none += 1;
                    }
                }
                verify_block_roundtrip(&header, alt_key);
            }

            rng.fill_bytes(&mut seed);
            if let Ok(wrapper) = CompactIrysBlockHeader::arbitrary(&mut Unstructured::new(&seed)) {
                block_wrapper_ok += 1;
                let encoded: Vec<u8> = wrapper.compress();
                let decoded = CompactIrysBlockHeader::decompress(&encoded).expect("decompress");
                let bound = decoded.into_value(alt_key).expect("bind");
                assert_eq!(bound.block_hash, alt_key);
            }

            rng.fill_bytes(&mut seed[..512]);
            if let Ok(tx) = DataTransactionHeader::arbitrary(&mut Unstructured::new(&seed[..512])) {
                tx_ok += 1;
                if tx.perm_fee.is_some() {
                    tx_perm_some += 1;
                } else {
                    tx_perm_none += 1;
                }
                verify_data_tx_roundtrip(&tx, alt_key);
            }

            rng.fill_bytes(&mut seed[..512]);
            if let Ok(wrapper) = CompactTxHeader::arbitrary(&mut Unstructured::new(&seed[..512])) {
                tx_wrapper_ok += 1;
                let encoded: Vec<u8> = wrapper.compress();
                let decoded = CompactTxHeader::decompress(&encoded).expect("decompress");
                let bound = decoded.into_value(alt_key).expect("bind");
                assert_eq!(bound.id, alt_key);
            }

            rng.fill_bytes(&mut seed[..512]);
            if let Ok(tx) = CommitmentTransaction::arbitrary(&mut Unstructured::new(&seed[..512])) {
                comm_ok += 1;
                match &tx {
                    CommitmentTransaction::V1(w) => match w.tx.commitment_type {
                        CommitmentTypeV1::Stake => comm_v1_kinds[0] = true,
                        CommitmentTypeV1::Pledge { .. } => comm_v1_kinds[1] = true,
                        CommitmentTypeV1::Unpledge { .. } => comm_v1_kinds[2] = true,
                        CommitmentTypeV1::Unstake => comm_v1_kinds[3] = true,
                    },
                    CommitmentTransaction::V2(w) => match w.tx.commitment_type {
                        CommitmentTypeV2::Stake => comm_v2_kinds[0] = true,
                        CommitmentTypeV2::Pledge { .. } => comm_v2_kinds[1] = true,
                        CommitmentTypeV2::Unpledge { .. } => comm_v2_kinds[2] = true,
                        CommitmentTypeV2::Unstake => comm_v2_kinds[3] = true,
                        CommitmentTypeV2::UpdateRewardAddress { .. } => comm_v2_kinds[4] = true,
                    },
                }
                verify_commitment_roundtrip(&tx, alt_key);
            }

            rng.fill_bytes(&mut seed[..512]);
            if let Ok(wrapper) = CompactCommitment::arbitrary(&mut Unstructured::new(&seed[..512]))
            {
                comm_wrapper_ok += 1;
                let encoded: Vec<u8> = wrapper.compress();
                let decoded = CompactCommitment::decompress(&encoded).expect("decompress");
                let bound = decoded.into_value(alt_key).expect("bind");
                assert_eq!(bound.id(), alt_key);
            }

            rng.fill_bytes(&mut seed[..512]);
            if let Ok(row) = CachedDataRoot::arbitrary(&mut Unstructured::new(&seed[..512])) {
                cache_ok += 1;
                if row.expiry_height.is_some() {
                    cache_expiry_some += 1;
                } else {
                    cache_expiry_none += 1;
                }
                if !row.txid_set.is_empty() || !row.block_set.is_empty() {
                    cache_non_empty_sets += 1;
                }
                verify_cache_roundtrip(&row);
            }
        }

        assert!(
            block_ok >= SAMPLES * 95 / 100,
            "low IrysBlockHeader yield: {block_ok}/{SAMPLES}"
        );
        assert!(
            block_wrapper_ok >= SAMPLES * 95 / 100,
            "low CompactIrysBlockHeader yield: {block_wrapper_ok}/{SAMPLES}"
        );
        assert!(block_v1 > 0 && block_v2 > 0, "expected both V1 and V2");
        assert!(block_with_system_ledgers > 0 && block_with_data_ledgers > 0);
        assert!(block_with_proofs_some > 0 && block_with_proofs_none > 0);

        assert_eq!(tx_ok, SAMPLES);
        assert_eq!(tx_wrapper_ok, SAMPLES);
        assert!(tx_perm_some > 0 && tx_perm_none > 0);

        assert_eq!(comm_ok, SAMPLES);
        assert_eq!(comm_wrapper_ok, SAMPLES);
        assert!(comm_v1_kinds.iter().all(|&seen| seen), "{comm_v1_kinds:?}");
        assert!(comm_v2_kinds.iter().all(|&seen| seen), "{comm_v2_kinds:?}");

        assert_eq!(cache_ok, SAMPLES);
        assert!(cache_expiry_some > 0 && cache_expiry_none > 0);
        assert!(cache_non_empty_sets > 0);
    }

    // ---- Exhaustive single-bit-flip sweep across representative complex rows ----

    #[test]
    fn exhaustive_single_bit_flips_on_representative_rows_stay_consistent() {
        let v1_block = IrysBlockHeader::V1(ordinary_body());
        let v2_block = IrysBlockHeader::V2(ordinary_body());
        for header in [&v1_block, &v2_block] {
            for encoded in [
                encode_block(header).expect("encode"),
                to_compact_bytes(header),
            ] {
                for byte_idx in 0..encoded.len() {
                    for bit in 0_u8..8 {
                        let mut mutated = encoded.clone();
                        mutated[byte_idx] ^= 1_u8 << bit;
                        assert_block_bytes_consistent(&mutated);
                    }
                }
            }
        }

        for tx in [
            data_tx(None, BoundedFee::from_u64(8)),
            data_tx(Some(BoundedFee::from_u64(1234)), BoundedFee::max_value()),
        ] {
            for encoded in [encode_data_tx(&tx).expect("encode"), to_compact_bytes(&tx)] {
                for byte_idx in 0..encoded.len() {
                    for bit in 0_u8..8 {
                        let mut mutated = encoded.clone();
                        mutated[byte_idx] ^= 1_u8 << bit;
                        assert_data_tx_bytes_consistent(&mutated);
                    }
                }
            }
        }

        for tx in [
            commitment_v1(
                CommitmentTypeV1::Unpledge {
                    pledge_count_before_executing: 3,
                    partition_hash: hash32(0xC3),
                },
                U256::from(12_u64),
            ),
            commitment_v2(
                CommitmentTypeV2::UpdateRewardAddress {
                    new_reward_address: IrysAddress::repeat_byte(0xC4),
                },
                U256::from(0x0102_0304_u64),
            ),
        ] {
            for encoded in [
                encode_commitment(&tx).expect("encode"),
                to_compact_bytes(&tx),
            ] {
                for byte_idx in 0..encoded.len() {
                    for bit in 0_u8..8 {
                        let mut mutated = encoded.clone();
                        mutated[byte_idx] ^= 1_u8 << bit;
                        assert_commitment_bytes_consistent(&mutated);
                    }
                }
            }
        }

        for row in [cache_row(Some(99)), cache_row(None)] {
            for encoded in [encode_cache(&row).expect("encode"), to_compact_bytes(&row)] {
                for byte_idx in 0..encoded.len() {
                    for bit in 0_u8..8 {
                        let mut mutated = encoded.clone();
                        mutated[byte_idx] ^= 1_u8 << bit;
                        assert_cache_bytes_consistent(&mutated);
                    }
                }
            }
        }
    }

    // ---- Proptest: arbitrary::Arbitrary round-trips ----

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(128))]

        #[test]
        fn proptest_arbitrary_block_header_roundtrip(
            seed in prop::collection::vec(any::<u8>(), 4096..=8192),
            alt_key in arb_h256(),
        ) {
            let header = IrysBlockHeader::arbitrary(&mut Unstructured::new(&seed));
            prop_assume!(header.is_ok());
            verify_block_roundtrip(&header.expect("checked"), alt_key);
        }

        #[test]
        fn proptest_arbitrary_data_tx_roundtrip(
            seed in prop::collection::vec(any::<u8>(), 512..=1024),
            alt_key in arb_h256(),
        ) {
            let tx = DataTransactionHeader::arbitrary(&mut Unstructured::new(&seed))
                .expect("512+ bytes always yields DataTransactionHeader");
            verify_data_tx_roundtrip(&tx, alt_key);
        }

        #[test]
        fn proptest_arbitrary_commitment_roundtrip(
            seed in prop::collection::vec(any::<u8>(), 512..=1024),
            alt_key in arb_h256(),
        ) {
            let tx = CommitmentTransaction::arbitrary(&mut Unstructured::new(&seed))
                .expect("512+ bytes always yields CommitmentTransaction");
            verify_commitment_roundtrip(&tx, alt_key);
        }

        #[test]
        fn proptest_arbitrary_cache_roundtrip(
            seed in prop::collection::vec(any::<u8>(), 512..=1024),
        ) {
            let row = CachedDataRoot::arbitrary(&mut Unstructured::new(&seed))
                .expect("512+ bytes always yields CachedDataRoot");
            verify_cache_roundtrip(&row);
        }

        #[test]
        fn proptest_arbitrary_compact_wrappers_roundtrip(
            block_seed in prop::collection::vec(any::<u8>(), 4096..=8192),
            tx_seed in prop::collection::vec(any::<u8>(), 512..=1024),
            comm_seed in prop::collection::vec(any::<u8>(), 512..=1024),
            alt_key in arb_h256(),
        ) {
            let block = CompactIrysBlockHeader::arbitrary(&mut Unstructured::new(&block_seed));
            prop_assume!(block.is_ok());
            let block = block.expect("checked");
            let block_bytes: Vec<u8> = block.compress();
            let block_out = CompactIrysBlockHeader::decompress(&block_bytes)
                .expect("decompress block")
                .into_value(alt_key)
                .expect("bind block");
            prop_assert_eq!(block_out.block_hash, alt_key);
            prop_assert_eq!(
                CompactIrysBlockHeader::for_key(block_out, alt_key)
                    .expect("for_key")
                    .compress(),
                block_bytes
            );

            let tx = CompactTxHeader::arbitrary(&mut Unstructured::new(&tx_seed))
                .expect("512+ bytes always yields CompactTxHeader");
            let tx_bytes: Vec<u8> = tx.compress();
            let tx_out = CompactTxHeader::decompress(&tx_bytes)
                .expect("decompress tx")
                .into_value(alt_key)
                .expect("bind tx");
            prop_assert_eq!(tx_out.id, alt_key);
            prop_assert_eq!(
                CompactTxHeader::for_key(tx_out, alt_key)
                    .expect("for_key")
                    .compress(),
                tx_bytes
            );

            let comm = CompactCommitment::arbitrary(&mut Unstructured::new(&comm_seed))
                .expect("512+ bytes always yields CompactCommitment");
            let comm_bytes: Vec<u8> = comm.compress();
            let comm_out = CompactCommitment::decompress(&comm_bytes)
                .expect("decompress commitment")
                .into_value(alt_key)
                .expect("bind commitment");
            prop_assert_eq!(comm_out.id(), alt_key);
            prop_assert_eq!(
                CompactCommitment::for_key(comm_out, alt_key)
                    .expect("for_key")
                    .compress(),
                comm_bytes
            );
        }
    }

    // ---- Proptest: shrinking structured round-trips (all integer widths & variants) ----

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]

        #[test]
        fn proptest_structured_block_header_roundtrip(
            header in arb_block_header(),
            alt_key in arb_h256(),
        ) {
            verify_block_roundtrip(&header, alt_key);
        }

        #[test]
        fn proptest_structured_data_tx_roundtrip(
            tx in arb_data_tx(),
            alt_key in arb_h256(),
        ) {
            verify_data_tx_roundtrip(&tx, alt_key);
        }

        #[test]
        fn proptest_structured_commitment_roundtrip(
            tx in arb_commitment(),
            alt_key in arb_h256(),
        ) {
            verify_commitment_roundtrip(&tx, alt_key);
        }

        #[test]
        fn proptest_structured_cache_roundtrip(row in arb_cache_row()) {
            verify_cache_roundtrip(&row);
        }

        #[test]
        fn proptest_proof_list_roundtrip(list in arb_proof_list()) {
            let new_bytes = encode_proof_list(&list).expect("encode new");
            assert_eq!(decode_proof_list(&new_bytes, Layout::New).expect("decode new"), list);
            assert_eq!(encode_proof_list(&decode_proof_list(&new_bytes, Layout::New).expect("decode")).expect("re"), new_bytes);

            let legacy_bytes = to_compact_bytes(&list);
            assert_eq!(decode_proof_list(&legacy_bytes, Layout::Legacy).expect("decode legacy"), list);
        }
    }

    // ---- Proptest: random bytes, selector prefixes, flag words, adversarial counts ----

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(512))]

        #[test]
        fn proptest_random_bytes_never_panic_all_decoders(
            bytes in prop::collection::vec(any::<u8>(), 0..512),
        ) {
            assert_block_bytes_consistent(&bytes);
            assert_data_tx_bytes_consistent(&bytes);
            assert_commitment_bytes_consistent(&bytes);
            assert_cache_bytes_consistent(&bytes);
            assert_proof_list_bytes_consistent(&bytes, Layout::Legacy);
            assert_proof_list_bytes_consistent(&bytes, Layout::New);
        }

        #[test]
        fn proptest_selector_prefixed_bytes_never_panic(
            selector in prop_oneof![
                2 => Just(0x01_u8),
                2 => Just(0x02_u8),
                2 => Just(0x81_u8),
                2 => Just(0x82_u8),
                2 => any::<u8>(),
            ],
            rest in prop::collection::vec(any::<u8>(), 0..512),
        ) {
            let mut bytes = Vec::with_capacity(1 + rest.len());
            bytes.push(selector);
            bytes.extend_from_slice(&rest);

            assert_block_bytes_consistent(&bytes);
            assert_data_tx_bytes_consistent(&bytes);
            assert_commitment_bytes_consistent(&bytes);
        }

        #[test]
        fn proptest_cache_flag_word_prefixed_bytes_never_panic(
            flag0 in any::<u8>(),
            flag1 in prop_oneof![
                2 => Just(0x01_u8),
                2 => Just(0x81_u8),
                2 => Just(0x00_u8),
                2 => Just(0x80_u8),
                4 => any::<u8>(),
            ],
            rest in prop::collection::vec(any::<u8>(), 0..512),
        ) {
            let mut bytes = Vec::with_capacity(2 + rest.len());
            bytes.push(flag0);
            bytes.push(flag1);
            bytes.extend_from_slice(&rest);

            assert_cache_bytes_consistent(&bytes);
        }

        #[test]
        fn proptest_adversarial_varint_counts_never_oom(
            selector in prop_oneof![
                Just(0x01_u8),
                Just(0x02_u8),
                Just(0x81_u8),
                Just(0x82_u8),
            ],
            prefix in prop::collection::vec(any::<u8>(), 0..16),
            varint_len in 1_usize..=12,
            tail in prop::collection::vec(any::<u8>(), 0..64),
        ) {
            let mut bytes = Vec::with_capacity(1 + prefix.len() + varint_len + tail.len());
            bytes.push(selector);
            bytes.extend_from_slice(&prefix);
            // High-bit continuation bytes trying to declare huge list/string lengths.
            bytes.extend(std::iter::repeat_n(0xFF_u8, varint_len.saturating_sub(1)));
            bytes.push(0x01);
            bytes.extend_from_slice(&tail);

            assert_block_bytes_consistent(&bytes);
            assert_data_tx_bytes_consistent(&bytes);
            assert_commitment_bytes_consistent(&bytes);
            assert_cache_bytes_consistent(&bytes);
            assert_proof_list_bytes_consistent(&bytes, Layout::Legacy);
            assert_proof_list_bytes_consistent(&bytes, Layout::New);
        }
    }

    fn encode_varint_u64(mut value: u64) -> Vec<u8> {
        let mut out = Vec::new();
        while value >= 0x80 {
            out.push((value as u8 & 0x7F) | 0x80);
            value >>= 7;
        }
        out.push(value as u8);
        out
    }

    #[test]
    fn adversarial_count_fields_hit_allocation_guards() {
        use crate::compact_row::proof::decode_proof_list;

        let max_varint = encode_varint_u64(u64::MAX);
        let nonminimal_zero = vec![0x80_u8, 0x00];
        let overflow_varint = vec![
            0xFF_u8, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x01,
        ];

        // 1. Cache row: valid V8 prefix through 2-byte flag word (tag=1, data_size_len=0,
        //    expiry=0, cached_at_len=0) + 32-byte data_root -> next byte is txid_set hash count.
        let mut cache_prefix = vec![0x00_u8, 0x80];
        cache_prefix.extend_from_slice(&[0x11_u8; 32]);
        for (label, count_bytes, payload_tail, expected_reason) in [
            (
                "one hash too many",
                encode_varint_u64(2),
                vec![0_u8; 32],
                "hash count",
            ),
            (
                "max usize hashes",
                max_varint.clone(),
                vec![0_u8; 32],
                "hash count",
            ),
            (
                "nonminimal varint",
                nonminimal_zero.clone(),
                vec![0_u8; 32],
                "nonminimal varint",
            ),
            (
                "overflow varint",
                overflow_varint.clone(),
                vec![0_u8; 32],
                "varint overflow",
            ),
        ] {
            let mut buf = cache_prefix.clone();
            buf.extend_from_slice(&count_bytes);
            buf.extend_from_slice(&payload_tail);
            let err = decode_cache(&buf).expect_err(label);
            assert_eq!(err.reason, expected_reason, "cache {label}");
        }

        // 2. Proof list outer group count (byte 0) and inner proof count (after group_count=1).
        for layout in [Layout::Legacy, Layout::New] {
            let count_reason = match layout {
                Layout::Legacy => "list count",
                Layout::New => "proof count",
            };
            for (label, count_bytes, payload_tail, expected_reason) in [
                (
                    "outer one group too many",
                    encode_varint_u64(3),
                    vec![0_u8; 2],
                    count_reason,
                ),
                (
                    "outer max groups",
                    max_varint.clone(),
                    vec![0_u8; 2],
                    count_reason,
                ),
                (
                    "outer nonminimal",
                    nonminimal_zero.clone(),
                    vec![0_u8; 2],
                    "nonminimal varint",
                ),
                (
                    "outer overflow",
                    overflow_varint.clone(),
                    vec![0_u8; 2],
                    "varint overflow",
                ),
            ] {
                let mut buf = count_bytes;
                buf.extend_from_slice(&payload_tail);
                let err = decode_proof_list(&buf, layout).expect_err(label);
                assert_eq!(
                    err.reason, expected_reason,
                    "proof outer {layout:?} {label}"
                );
            }

            // Inner proof count: 1 group, then inner count.
            // Legacy groups are length-framed (`framed(133, ...)`).
            // New groups store `inner_count` + width byte (0x00 -> stride 130).
            for (label, count_bytes, expected_reason) in [
                (
                    "inner one proof too many",
                    encode_varint_u64(2),
                    count_reason,
                ),
                ("inner max proofs", max_varint.clone(), count_reason),
                (
                    "inner nonminimal",
                    nonminimal_zero.clone(),
                    "nonminimal varint",
                ),
                ("inner overflow", overflow_varint.clone(), "varint overflow"),
            ] {
                let mut buf = vec![0x01_u8];
                match layout {
                    Layout::Legacy => {
                        let mut frame = count_bytes;
                        frame.extend(std::iter::repeat_n(0_u8, 133));
                        buf.extend_from_slice(&encode_varint_u64(frame.len() as u64));
                        buf.extend_from_slice(&frame);
                    }
                    Layout::New => {
                        buf.extend_from_slice(&count_bytes);
                        buf.push(0x00); // start_width=0, end_width=0 (stride=130)
                        buf.extend(std::iter::repeat_n(0_u8, 130));
                    }
                }
                let err = decode_proof_list(&buf, layout).expect_err(label);
                assert_eq!(
                    err.reason, expected_reason,
                    "proof inner {layout:?} {label}"
                );
            }
        }

        // 3. Block header PoA chunk blob length: valid V2 header prefix up to PoA chunk length varint.
        //    Selector 0x82 + 6 zero flag bytes + 65-byte signature + 5*32-byte hashes
        //    + PoA flag byte (0x08 = chunk_present, offset_len=0) + 32-byte partition_hash.
        let mut poa_chunk_prefix = vec![0x82_u8];
        poa_chunk_prefix.extend_from_slice(&[0_u8; 6]); // flags (all scalar lengths 0)
        poa_chunk_prefix.extend_from_slice(&[0_u8; 65]); // signature (parity 0)
        poa_chunk_prefix.extend_from_slice(&[0_u8; 5 * 32]); // 5 hashes
        poa_chunk_prefix.push(0x08); // PoA flags: offset_len=0, chunk_present=1
        poa_chunk_prefix.extend_from_slice(&[0_u8; 32]); // partition_hash
        for (label, len_bytes, payload_tail, expected_reason) in [
            (
                "blob one byte too long",
                encode_varint_u64(5),
                vec![0_u8; 4],
                "truncated",
            ),
            (
                "blob max usize",
                max_varint.clone(),
                vec![0_u8; 4],
                "truncated",
            ),
            (
                "blob nonminimal",
                nonminimal_zero.clone(),
                vec![0_u8; 4],
                "nonminimal varint",
            ),
            (
                "blob overflow",
                overflow_varint.clone(),
                vec![0_u8; 4],
                "varint overflow",
            ),
        ] {
            let mut buf = poa_chunk_prefix.clone();
            buf.extend_from_slice(&len_bytes);
            buf.extend_from_slice(&payload_tail);
            let err = decode_block(&buf).expect_err(label);
            assert_eq!(err.reason, expected_reason, "header poa {label}");
        }

        // 4. Block header system_ledgers count: valid V2 header prefix through miner_address.
        //    Same header prefix + PoA (flags=0, 32-byte partition_hash) + 20-byte reward_addr
        //    + 20-byte miner_addr -> next byte is system_ledgers count.
        let mut sys_ledger_prefix = vec![0x82_u8];
        sys_ledger_prefix.extend_from_slice(&[0_u8; 6]);
        sys_ledger_prefix.extend_from_slice(&[0_u8; 65]);
        sys_ledger_prefix.extend_from_slice(&[0_u8; 5 * 32]);
        sys_ledger_prefix.push(0x00); // PoA flags: all absent, offset_len=0
        sys_ledger_prefix.extend_from_slice(&[0_u8; 32]); // partition_hash
        sys_ledger_prefix.extend_from_slice(&[0_u8; 20]); // reward_address
        sys_ledger_prefix.extend_from_slice(&[0_u8; 20]); // miner_address
        for (label, count_bytes, payload_tail, expected_reason) in [
            (
                "sys_ledgers one too many",
                encode_varint_u64(4),
                vec![0_u8; 3],
                "list count",
            ),
            (
                "sys_ledgers max usize",
                max_varint,
                vec![0_u8; 3],
                "list count",
            ),
            (
                "sys_ledgers nonminimal",
                nonminimal_zero,
                vec![0_u8; 3],
                "nonminimal varint",
            ),
            (
                "sys_ledgers overflow",
                overflow_varint,
                vec![0_u8; 3],
                "varint overflow",
            ),
        ] {
            let mut buf = sys_ledger_prefix.clone();
            buf.extend_from_slice(&count_bytes);
            buf.extend_from_slice(&payload_tail);
            let err = decode_block(&buf).expect_err(label);
            assert_eq!(err.reason, expected_reason, "header sys_ledgers {label}");
        }
    }

    #[test]
    fn varint_127_128_boundary_round_trips() {
        use crate::compact_row::proof::{decode_proof_list, encode_proof_list};
        use irys_types::ingress::{BlockIngressProof, BlockIngressProofV2};
        use irys_types::{
            Base64, DataRoot, IngressProofsList, IngressRoot, IrysBlockHeaderV1, UnixTimestamp,
        };

        // 1. PoA blob lengths at 127 (1-byte varint) and 128 (2-byte varint).
        for len in [127_usize, 128_usize] {
            let mut inner = IrysBlockHeaderV1::default();
            inner.poa.chunk = Some(Base64(vec![0xAB; len]));
            inner.poa.tx_path = Some(Base64(vec![0xCD; len]));
            inner.poa.data_path = Some(Base64(vec![0xEF; len]));
            verify_block_roundtrip(&IrysBlockHeader::V2(inner), hash32(0x42));
        }

        // 2. Cache row hash list counts at 127 and 128.
        for count in [127_usize, 128_usize] {
            let row = CachedDataRoot {
                data_size: 1024,
                data_root: DataRoot(hash32(0x11)),
                txid_set: (0..count)
                    .map(|i| H256::from_low_u64_be(i as u64))
                    .collect(),
                block_set: (0..count)
                    .map(|i| H256::from_low_u64_be((i + 1000) as u64))
                    .collect(),
                expiry_height: Some(500),
                cached_at: UnixTimestamp::from_secs(12345),
            };
            verify_cache_roundtrip(&row);
        }

        // 3. Proof list outer group count and inner proof count at 127 and 128.
        let sample_proof = BlockIngressProof::V2(BlockIngressProofV2 {
            signature: Default::default(),
            chunk_start: 0,
            chunk_end: 1,
            ingress_root: IngressRoot(hash32(0x33)),
            anchor: hash32(0x44),
        });
        for count in [127_usize, 128_usize] {
            let outer = IngressProofsList(vec![Vec::new(); count]);
            let encoded = encode_proof_list(&outer).expect("encode outer");
            let decoded = decode_proof_list(&encoded, Layout::New).expect("decode outer");
            assert_eq!(decoded, outer);

            let inner = IngressProofsList(vec![vec![sample_proof.clone(); count]]);
            let encoded = encode_proof_list(&inner).expect("encode inner");
            let decoded = decode_proof_list(&encoded, Layout::New).expect("decode inner");
            assert_eq!(decoded, inner);
        }
    }

    // ---- Proptest: truncation (every cut point) & trailing bytes rejection ----

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        #[test]
        fn proptest_block_truncation_and_trailing_bytes_rejected(
            header in arb_block_header(),
            trailing in prop::collection::vec(any::<u8>(), 1..=32),
        ) {
            let new_bytes = encode_block(&header).expect("encode");
            for cut in 0..new_bytes.len() {
                prop_assert!(decode_block(&new_bytes[..cut]).is_err());
            }
            let mut extended = new_bytes;
            extended.extend_from_slice(&trailing);
            prop_assert_eq!(
                decode_block(&extended).expect_err("trailing").reason,
                "trailing bytes"
            );

            let legacy = to_compact_bytes(&header);
            for cut in 0..legacy.len() {
                prop_assert!(decode_block(&legacy[..cut]).is_err());
                if matches!(header, IrysBlockHeader::V1(_)) {
                    prop_assert!(legacy_header_has_ingress_proofs(&legacy[..cut]).is_err());
                }
            }
            let mut extended_legacy = legacy;
            extended_legacy.extend_from_slice(&trailing);
            prop_assert_eq!(
                decode_block(&extended_legacy).expect_err("trailing").reason,
                "trailing bytes"
            );
            if matches!(header, IrysBlockHeader::V1(_)) {
                prop_assert_eq!(
                    legacy_header_has_ingress_proofs(&extended_legacy)
                        .expect_err("trailing")
                        .reason,
                    "trailing bytes"
                );
            }
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(128))]

        #[test]
        fn proptest_data_tx_truncation_and_trailing_bytes_rejected(
            tx in arb_data_tx(),
            trailing in prop::collection::vec(any::<u8>(), 1..=32),
        ) {
            for encoded in [encode_data_tx(&tx).expect("encode"), to_compact_bytes(&tx)] {
                for cut in 0..encoded.len() {
                    prop_assert!(decode_data_tx(&encoded[..cut]).is_err());
                }
                let mut extended = encoded;
                extended.extend_from_slice(&trailing);
                prop_assert_eq!(
                    decode_data_tx(&extended).err().expect("trailing").reason,
                    "trailing bytes"
                );
            }
        }

        #[test]
        fn proptest_commitment_truncation_and_trailing_bytes_rejected(
            tx in arb_commitment(),
            trailing in prop::collection::vec(any::<u8>(), 1..=32),
        ) {
            for encoded in [
                encode_commitment(&tx).expect("encode"),
                to_compact_bytes(&tx),
            ] {
                for cut in 0..encoded.len() {
                    prop_assert!(decode_commitment(&encoded[..cut]).is_err());
                }
                let mut extended = encoded;
                extended.extend_from_slice(&trailing);
                prop_assert_eq!(
                    decode_commitment(&extended).err().expect("trailing").reason,
                    "trailing bytes"
                );
            }
        }

        #[test]
        fn proptest_cache_truncation_and_trailing_bytes_rejected(
            row in arb_cache_row(),
            trailing in prop::collection::vec(any::<u8>(), 1..=32),
        ) {
            for encoded in [encode_cache(&row).expect("encode"), to_compact_bytes(&row)] {
                for cut in 0..encoded.len() {
                    prop_assert!(decode_cache(&encoded[..cut]).is_err());
                }
                let mut extended = encoded;
                extended.extend_from_slice(&trailing);
                prop_assert_eq!(
                    decode_cache(&extended).expect_err("trailing").reason,
                    "trailing bytes"
                );
            }
        }

        #[test]
        fn proptest_proof_list_truncation_and_trailing_bytes_rejected(
            list in arb_proof_list(),
            trailing in prop::collection::vec(any::<u8>(), 1..=32),
        ) {
            let new_bytes = encode_proof_list(&list).expect("encode");
            for cut in 0..new_bytes.len() {
                prop_assert!(decode_proof_list(&new_bytes[..cut], Layout::New).is_err());
            }
            let mut extended = new_bytes;
            extended.extend_from_slice(&trailing);
            prop_assert_eq!(
                decode_proof_list(&extended, Layout::New)
                    .expect_err("trailing")
                    .reason,
                "trailing bytes"
            );

            let legacy_bytes = to_compact_bytes(&list);
            for cut in 0..legacy_bytes.len() {
                prop_assert!(decode_proof_list(&legacy_bytes[..cut], Layout::Legacy).is_err());
            }
            let mut extended_legacy = legacy_bytes;
            extended_legacy.extend_from_slice(&trailing);
            prop_assert_eq!(
                decode_proof_list(&extended_legacy, Layout::Legacy)
                    .expect_err("trailing")
                    .reason,
                "trailing bytes"
            );
        }
    }

    // ---- Proptest: random mutations (bit flips, overwrites, XOR, insert, delete) ----

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]

        #[test]
        fn proptest_block_mutations_never_panic_and_stay_consistent(
            header in arb_block_header(),
            mutations in prop::collection::vec(arb_mutation(), 1..=8),
        ) {
            let new_bytes = encode_block(&header).expect("encode");
            let mutated_new = apply_mutations(&new_bytes, &mutations);
            assert_block_bytes_consistent(&mutated_new);

            let legacy = to_compact_bytes(&header);
            let mutated_legacy = apply_mutations(&legacy, &mutations);
            assert_block_bytes_consistent(&mutated_legacy);
        }

        #[test]
        fn proptest_data_tx_mutations_never_panic_and_stay_consistent(
            tx in arb_data_tx(),
            mutations in prop::collection::vec(arb_mutation(), 1..=8),
        ) {
            let new_bytes = encode_data_tx(&tx).expect("encode");
            assert_data_tx_bytes_consistent(&apply_mutations(&new_bytes, &mutations));

            let legacy = to_compact_bytes(&tx);
            assert_data_tx_bytes_consistent(&apply_mutations(&legacy, &mutations));
        }

        #[test]
        fn proptest_commitment_mutations_never_panic_and_stay_consistent(
            tx in arb_commitment(),
            mutations in prop::collection::vec(arb_mutation(), 1..=8),
        ) {
            let new_bytes = encode_commitment(&tx).expect("encode");
            assert_commitment_bytes_consistent(&apply_mutations(&new_bytes, &mutations));

            let legacy = to_compact_bytes(&tx);
            assert_commitment_bytes_consistent(&apply_mutations(&legacy, &mutations));
        }

        #[test]
        fn proptest_cache_mutations_never_panic_and_stay_consistent(
            row in arb_cache_row(),
            mutations in prop::collection::vec(arb_mutation(), 1..=8),
        ) {
            let new_bytes = encode_cache(&row).expect("encode");
            assert_cache_bytes_consistent(&apply_mutations(&new_bytes, &mutations));

            let legacy = to_compact_bytes(&row);
            assert_cache_bytes_consistent(&apply_mutations(&legacy, &mutations));
        }
    }
}
