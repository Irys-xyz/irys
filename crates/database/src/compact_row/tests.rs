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
