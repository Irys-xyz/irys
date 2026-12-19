//! Frozen bytes from the public Compact writer.
//!
//! These rows are the legacy layout. The database codec must read them.
//! Do not build these bytes with the new storage codec.

use crate::db_cache::CachedDataRoot;
use crate::tables::{CompactBase64, CompactCommitment, CompactIrysBlockHeader, CompactTxHeader};
use irys_types::ingress::{BlockIngressProof, BlockIngressProofV2, IngressProof, IngressProofV2};
use irys_types::{
    Base64, BoundedFee, CommitmentTransaction, CommitmentTransactionMetadata,
    CommitmentTransactionV1, CommitmentTransactionV2, CommitmentTypeV1, CommitmentTypeV2,
    CommitmentV1WithMetadata, CommitmentV2WithMetadata, DataRoot, DataTransactionHeader,
    DataTransactionHeaderV1, DataTransactionHeaderV1WithMetadata, DataTransactionLedger,
    DataTransactionMetadata, H256, H256List, IngressProofsList, IngressRoot, IrysAddress,
    IrysBlockHeader, IrysBlockHeaderV1, IrysSignature, IrysTokenPrice, PoaData, Signature,
    SystemTransactionLedger, U256, UnixTimestamp, UnixTimestampMs, VDFLimiterInfo, Versioned as _,
};
use reth_codecs::Compact;
use reth_db_api::table::{Compress as _, Decompress as _};
use std::collections::HashMap;

pub(crate) fn hash32(byte: u8) -> H256 {
    H256::from([byte; 32])
}

fn fixed_signature() -> IrysSignature {
    IrysSignature::new(Signature::new(
        alloy_primitives::U256::from(0x11_u64),
        alloy_primitives::U256::from(0x22_u64),
        false,
    ))
}

fn compact_bytes<T: Compact>(value: &T) -> Vec<u8> {
    let mut buf = Vec::new();
    // `to_compact` returns a parent flag length for some types. `Vec` returns 0
    // and still writes the bytes. The buffer is the row.
    let _wrote = Compact::to_compact(value, &mut buf);
    buf
}

pub(crate) fn ordinary_body() -> IrysBlockHeaderV1 {
    IrysBlockHeaderV1 {
        block_hash: hash32(0x10),
        signature: fixed_signature(),
        height: 42,
        diff: U256::from(1000_u64),
        cumulative_diff: U256::from(5000_u64),
        solution_hash: hash32(0x11),
        last_diff_timestamp: UnixTimestampMs::from_millis(1_622_543_200),
        previous_solution_hash: hash32(0x12),
        last_epoch_hash: hash32(0x13),
        chunk_hash: hash32(0x14),
        previous_block_hash: hash32(0x15),
        previous_cumulative_diff: U256::from(4000_u64),
        poa: PoaData {
            partition_chunk_offset: 7,
            partition_hash: hash32(0x16),
            chunk: None,
            ledger_id: None,
            tx_path: None,
            data_path: None,
        },
        reward_address: IrysAddress::repeat_byte(0x21),
        reward_amount: U256::from(9_u64),
        miner_address: IrysAddress::repeat_byte(0x22),
        timestamp: UnixTimestampMs::from_millis(1_700_000_000_000),
        system_ledgers: vec![SystemTransactionLedger {
            ledger_id: 0,
            tx_ids: H256List(vec![hash32(0x31), hash32(0x32), hash32(0x33)]),
        }],
        data_ledgers: vec![
            DataTransactionLedger {
                ledger_id: 0,
                tx_root: hash32(0x41),
                tx_ids: H256List(vec![hash32(0x42)]),
                total_chunks: 3,
                expires: Some(10),
                proofs: None,
                required_proof_count: None,
            },
            DataTransactionLedger {
                ledger_id: 1,
                tx_root: hash32(0x43),
                tx_ids: H256List(vec![hash32(0x44), hash32(0x45)]),
                total_chunks: 8,
                expires: None,
                proofs: Some(IngressProofsList(vec![vec![one_block_proof()], vec![]])),
                required_proof_count: Some(1),
            },
        ],
        evm_block_hash: alloy_primitives::B256::repeat_byte(0x51),
        vdf_limiter_info: VDFLimiterInfo {
            output: hash32(0x61),
            global_step_number: 4,
            seed: hash32(0x62),
            next_seed: hash32(0x63),
            prev_output: hash32(0x64),
            last_step_checkpoints: H256List(vec![hash32(0x65), hash32(0x66)]),
            steps: H256List(vec![hash32(0x67)]),
            vdf_difficulty: Some(25),
            next_vdf_difficulty: None,
        },
        oracle_irys_price: IrysTokenPrice::new(U256::from(0x0102_0304_u64)),
        ema_irys_price: IrysTokenPrice::new(U256::MAX),
        treasury: U256::from(0x0A_u64),
    }
}

pub(crate) fn one_block_proof() -> BlockIngressProof {
    BlockIngressProof::V2(BlockIngressProofV2 {
        signature: fixed_signature(),
        chunk_start: 1,
        chunk_end: 4,
        ingress_root: IngressRoot(hash32(0x71)),
        anchor: hash32(0x72),
    })
}

fn one_flat_proof() -> IngressProof {
    IngressProof::V2(IngressProofV2 {
        signature: fixed_signature(),
        tx_id: hash32(0x81),
        data_root: DataRoot(hash32(0x82)),
        data_size: 256,
        chunk_start: 1,
        chunk_end: 4,
        ingress_root: IngressRoot(hash32(0x71)),
        chain_id: 1,
        anchor: hash32(0x72),
    })
}

pub(crate) fn header_with_proofs(proofs: Option<IngressProofsList>) -> IrysBlockHeader {
    IrysBlockHeader::V1(IrysBlockHeaderV1 {
        block_hash: hash32(0xA0),
        data_ledgers: vec![DataTransactionLedger {
            ledger_id: 2,
            tx_root: hash32(0xA1),
            tx_ids: H256List::new(),
            total_chunks: 0,
            expires: None,
            proofs,
            required_proof_count: None,
        }],
        ..Default::default()
    })
}

pub(crate) fn data_tx(perm_fee: Option<BoundedFee>, term_fee: BoundedFee) -> DataTransactionHeader {
    DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
        tx: DataTransactionHeaderV1 {
            id: hash32(0xB0),
            anchor: hash32(0xB1),
            signer: IrysAddress::repeat_byte(0xB2),
            data_root: DataRoot(hash32(0xB3)),
            data_size: 1024,
            prefix_size: 16,
            term_fee,
            ledger_id: 0,
            chain_id: 1,
            signature: fixed_signature(),
            metadata_format: 0,
            perm_fee,
        },
        metadata: DataTransactionMetadata::new(),
    })
}

pub(crate) fn commitment_v1(kind: CommitmentTypeV1, value: U256) -> CommitmentTransaction {
    CommitmentTransaction::V1(CommitmentV1WithMetadata {
        tx: CommitmentTransactionV1 {
            id: hash32(0xC0),
            anchor: hash32(0xC1),
            signer: IrysAddress::repeat_byte(0xC2),
            commitment_type: kind,
            chain_id: 1,
            fee: 7,
            value,
            signature: fixed_signature(),
        },
        metadata: CommitmentTransactionMetadata::new(),
    })
}

pub(crate) fn commitment_v2(kind: CommitmentTypeV2, value: U256) -> CommitmentTransaction {
    CommitmentTransaction::V2(CommitmentV2WithMetadata {
        tx: CommitmentTransactionV2 {
            id: hash32(0xC0),
            anchor: hash32(0xC1),
            signer: IrysAddress::repeat_byte(0xC2),
            commitment_type: kind,
            chain_id: 1,
            fee: 7,
            value,
            signature: fixed_signature(),
        },
        metadata: CommitmentTransactionMetadata::new(),
    })
}

pub(crate) fn cache_row(expiry: Option<u64>) -> CachedDataRoot {
    CachedDataRoot {
        data_size: 4096,
        data_root: DataRoot(hash32(0xD0)),
        txid_set: vec![hash32(0xD1), hash32(0xD2)],
        block_set: vec![hash32(0xD3)],
        expiry_height: expiry,
        cached_at: UnixTimestamp::from_secs(1_700_000_000),
    }
}

/// Mainnet data transaction body. Field order matches tag `mainnet-5.0.2`
/// commit `63b235f2b`. `prefix_hash` is the field this branch removed.
/// The Compact derive and the Reth pin match that tag. This is a synthetic
/// mainnet-format row, not a capture from the mainnet binary.
#[derive(Compact)]
struct MainnetDataTxBody {
    id: H256,
    anchor: H256,
    signer: IrysAddress,
    data_root: H256,
    data_size: u64,
    prefix_size: u64,
    prefix_hash: H256,
    term_fee: BoundedFee,
    ledger_id: u32,
    chain_id: u64,
    signature: IrysSignature,
    metadata_format: u8,
    perm_fee: Option<BoundedFee>,
}

fn mainnet_data_tx_bytes() -> Vec<u8> {
    let body = MainnetDataTxBody {
        id: hash32(0xB0),
        anchor: hash32(0xB1),
        signer: IrysAddress::repeat_byte(0xB2),
        data_root: hash32(0xB3),
        data_size: 1024,
        prefix_size: 16,
        prefix_hash: hash32(0xB4),
        term_fee: BoundedFee::from_u64(8),
        ledger_id: 0,
        chain_id: 1,
        signature: fixed_signature(),
        metadata_format: 0,
        perm_fee: None,
    };
    let mut buf = Vec::new();
    buf.push(1);
    let _ = Compact::to_compact(&body, &mut buf);
    buf
}

struct NamedRow {
    name: &'static str,
    bytes: Vec<u8>,
}

fn push_row(rows: &mut Vec<NamedRow>, name: &'static str, bytes: Vec<u8>) {
    rows.push(NamedRow { name, bytes });
}

pub(crate) fn frozen_rows() -> HashMap<&'static str, Vec<u8>> {
    let mut rows = HashMap::new();
    let mut name: Option<&str> = None;
    for line in include_str!("testdata/legacy_rows.txt").lines() {
        if let Some(rest) = line.strip_prefix("## ") {
            name = Some(rest.split_whitespace().next().expect("row name"));
            continue;
        }
        let Some(row_name) = name.take() else {
            continue;
        };
        if line.is_empty() {
            continue;
        }
        rows.insert(row_name, hex_decode(line));
    }
    rows
}

fn hex_decode(text: &str) -> Vec<u8> {
    assert!(text.len().is_multiple_of(2), "odd hex length");
    (0..text.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(&text[index..index + 2], 16).expect("hex digit"))
        .collect()
}

#[test]
fn compact_db_legacy_writer_bytes_match_predicted_flags() {
    assert_eq!(IrysBlockHeaderV1::bitflag_encoded_bytes(), 6);
    assert_eq!(PoaData::bitflag_encoded_bytes(), 1);
    assert_eq!(VDFLimiterInfo::bitflag_encoded_bytes(), 1);
    assert_eq!(DataTransactionLedger::bitflag_encoded_bytes(), 2);
    assert_eq!(DataTransactionHeaderV1::bitflag_encoded_bytes(), 3);
    assert_eq!(CommitmentTransactionV1::bitflag_encoded_bytes(), 2);
    assert_eq!(CommitmentTransactionV2::bitflag_encoded_bytes(), 2);
    assert_eq!(CachedDataRoot::bitflag_encoded_bytes(), 2);
    assert_eq!(MainnetDataTxBody::bitflag_encoded_bytes(), 3);

    let mut rows = Vec::new();
    let v1_default = compact_bytes(&IrysBlockHeader::V1(IrysBlockHeaderV1::default()));
    let ordinary = ordinary_body();
    let v1_ordinary = compact_bytes(&IrysBlockHeader::V1(ordinary.clone()));
    let v2_ordinary = compact_bytes(&IrysBlockHeader::V2(ordinary));
    push_row(&mut rows, "header_v1_default", v1_default);
    push_row(&mut rows, "header_v1_ordinary", v1_ordinary.clone());
    push_row(&mut rows, "header_v2_ordinary", v2_ordinary.clone());

    push_row(
        &mut rows,
        "header_v1_proofs_none",
        compact_bytes(&header_with_proofs(None)),
    );
    push_row(
        &mut rows,
        "header_v1_proofs_empty_list",
        compact_bytes(&header_with_proofs(Some(IngressProofsList(vec![])))),
    );
    push_row(
        &mut rows,
        "header_v1_proofs_empty_group",
        compact_bytes(&header_with_proofs(Some(IngressProofsList(vec![vec![]])))),
    );
    push_row(
        &mut rows,
        "header_v1_proofs_one",
        compact_bytes(&header_with_proofs(Some(IngressProofsList(vec![vec![
            one_block_proof(),
        ]])))),
    );

    let with_chunk = IrysBlockHeaderV1 {
        block_hash: hash32(0xE0),
        poa: PoaData {
            chunk: Some(Base64(vec![0xAB, 0xCD, 0xEF, 0x01])),
            ..Default::default()
        },
        ..Default::default()
    };
    let chunk_header = compact_bytes(&IrysBlockHeader::V1(with_chunk));
    push_row(&mut rows, "header_v1_poa_chunk", chunk_header);
    let chunk_value = CompactBase64(Base64(vec![0xAB, 0xCD, 0xEF, 0x01])).compress();
    push_row(&mut rows, "poa_chunk_value", chunk_value);

    let capacity = IrysBlockHeaderV1 {
        block_hash: hash32(0xE1),
        poa: PoaData {
            chunk: None,
            tx_path: None,
            data_path: None,
            ..Default::default()
        },
        ..Default::default()
    };
    push_row(
        &mut rows,
        "header_v2_capacity",
        compact_bytes(&IrysBlockHeader::V2(capacity)),
    );

    let tx_no_perm = data_tx(None, BoundedFee::from_u64(8));
    let tx_zero_perm = data_tx(Some(BoundedFee::zero()), BoundedFee::zero());
    let tx_full_perm = data_tx(Some(BoundedFee::max_value()), BoundedFee::max_value());
    let tx_no_perm_bytes = compact_bytes(&tx_no_perm);
    push_row(&mut rows, "data_tx_perm_absent", tx_no_perm_bytes.clone());
    push_row(&mut rows, "data_tx_perm_zero", compact_bytes(&tx_zero_perm));
    push_row(&mut rows, "data_tx_perm_max", compact_bytes(&tx_full_perm));
    push_row(
        &mut rows,
        "data_tx_mainnet_prefix_hash",
        mainnet_data_tx_bytes(),
    );

    let stake = commitment_v1(CommitmentTypeV1::Stake, U256::from(10_u64));
    let stake_bytes = compact_bytes(&stake);
    push_row(&mut rows, "commitment_v1_stake", stake_bytes.clone());
    push_row(
        &mut rows,
        "commitment_v1_pledge",
        compact_bytes(&commitment_v1(
            CommitmentTypeV1::Pledge {
                pledge_count_before_executing: 3,
            },
            U256::from(11_u64),
        )),
    );
    push_row(
        &mut rows,
        "commitment_v1_unpledge",
        compact_bytes(&commitment_v1(
            CommitmentTypeV1::Unpledge {
                pledge_count_before_executing: 3,
                partition_hash: hash32(0xC3),
            },
            U256::from(12_u64),
        )),
    );
    push_row(
        &mut rows,
        "commitment_v1_unstake",
        compact_bytes(&commitment_v1(
            CommitmentTypeV1::Unstake,
            U256::from(13_u64),
        )),
    );
    push_row(
        &mut rows,
        "commitment_v2_stake",
        compact_bytes(&commitment_v2(CommitmentTypeV2::Stake, U256::from(10_u64))),
    );
    push_row(
        &mut rows,
        "commitment_v2_pledge",
        compact_bytes(&commitment_v2(
            CommitmentTypeV2::Pledge {
                pledge_count_before_executing: 3,
            },
            U256::from(11_u64),
        )),
    );
    push_row(
        &mut rows,
        "commitment_v2_unpledge",
        compact_bytes(&commitment_v2(
            CommitmentTypeV2::Unpledge {
                pledge_count_before_executing: 3,
                partition_hash: hash32(0xC3),
            },
            U256::from(12_u64),
        )),
    );
    push_row(
        &mut rows,
        "commitment_v2_unstake",
        compact_bytes(&commitment_v2(
            CommitmentTypeV2::Unstake,
            U256::from(13_u64),
        )),
    );
    push_row(
        &mut rows,
        "commitment_v2_update_reward",
        compact_bytes(&commitment_v2(
            CommitmentTypeV2::UpdateRewardAddress {
                new_reward_address: IrysAddress::repeat_byte(0xC4),
            },
            U256::from(0_u64),
        )),
    );

    let cache_expiry = cache_row(Some(99));
    let cache_no_expiry = cache_row(None);
    let cache_default = compact_bytes(&CachedDataRoot::default());
    let cache_expiry_bytes = compact_bytes(&cache_expiry);
    let cache_no_expiry_bytes = compact_bytes(&cache_no_expiry);
    push_row(&mut rows, "cache_default", cache_default.clone());
    push_row(&mut rows, "cache_with_expiry", cache_expiry_bytes.clone());
    push_row(&mut rows, "cache_no_expiry", cache_no_expiry_bytes.clone());

    let flat = vec![one_flat_proof()];
    push_row(&mut rows, "flat_ingress_list", compact_bytes(&flat));
    push_row(
        &mut rows,
        "flat_ingress_empty",
        compact_bytes(&Vec::<IngressProof>::new()),
    );

    let frozen = frozen_rows();
    assert_eq!(rows.len(), frozen.len());
    for row in &rows {
        let Some(expected) = frozen.get(row.name) else {
            panic!("missing frozen row {}", row.name);
        };
        assert_eq!(&row.bytes, expected, "{}", row.name);
    }

    assert_eq!(v1_ordinary[0], 0x01, "legacy header selector");
    assert_eq!(v2_ordinary[0], 0x02, "legacy v2 header selector");
    assert_eq!(tx_no_perm_bytes[0], 0x01, "legacy data tx selector");
    assert_eq!(stake_bytes[0], CommitmentTransactionV1::VERSION);

    for (name, bytes) in [
        ("default", cache_default.as_slice()),
        ("expiry", cache_expiry_bytes.as_slice()),
        ("no_expiry", cache_no_expiry_bytes.as_slice()),
    ] {
        assert!(
            bytes.len() >= 2,
            "{name} cache row is shorter than two flag bytes"
        );
        assert_eq!(
            bytes[1], 0x01,
            "{name} cache second flag byte is {bytes:02x?}"
        );
        assert_eq!(bytes[1] & 0x80, 0, "{name} cache bit 15 is set");
    }

    let header = IrysBlockHeader::V1(ordinary_body());
    let stored_header = CompactIrysBlockHeader::for_key(header.clone(), header.block_hash)
        .expect("header key")
        .compress();
    assert_eq!(stored_header[0], 0x81);
    assert_ne!(stored_header, v1_ordinary);
    assert_eq!(
        CompactIrysBlockHeader::decompress(&stored_header)
            .expect("decode header")
            .into_value(header.block_hash)
            .expect("bind header"),
        header
    );

    let stored_tx = CompactTxHeader::for_key(tx_no_perm.clone(), tx_no_perm.id)
        .expect("tx key")
        .compress();
    assert_eq!(stored_tx[0], 0x81);
    assert_ne!(stored_tx, tx_no_perm_bytes);
    assert!(
        CompactTxHeader::decompress(&stored_tx)
            .expect("decode tx")
            .into_value(tx_no_perm.id)
            .expect("bind tx")
            .eq_tx(&tx_no_perm)
    );

    let stored_stake = CompactCommitment::for_key(stake.clone(), stake.id())
        .expect("commitment key")
        .compress();
    assert_eq!(stored_stake[0], 0x81);
    assert_ne!(stored_stake, stake_bytes);
    assert_eq!(
        CompactCommitment::decompress(&stored_stake)
            .expect("decode commitment")
            .into_value(stake.id())
            .expect("bind commitment"),
        stake
    );

    let stored_cache = cache_expiry.clone().compress();
    assert_eq!(stored_cache[1] & 0x80, 0x80);
    assert_ne!(stored_cache, cache_expiry_bytes);
    assert_eq!(
        CachedDataRoot::decompress(&stored_cache).expect("decode cache"),
        cache_expiry
    );
    assert_eq!(
        CachedDataRoot::decompress(&cache_expiry_bytes).expect("legacy cache"),
        cache_expiry
    );
}
