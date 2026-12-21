//! Frozen bytes from the public Compact writer.
//!
//! These rows are the legacy layout. The database codec must read them.
//! Do not build these bytes with the new storage codec.

use crate::db_cache::CachedDataRoot;
use crate::tables::CompactBase64;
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
use reth_db_api::table::Compress as _;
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

pub(crate) fn legacy_block_cases() -> Vec<(&'static str, IrysBlockHeader)> {
    let ordinary = ordinary_body();
    let with_chunk = IrysBlockHeaderV1 {
        block_hash: hash32(0xE0),
        poa: PoaData {
            chunk: Some(Base64(vec![0xAB, 0xCD, 0xEF, 0x01])),
            ..Default::default()
        },
        ..Default::default()
    };
    let capacity = IrysBlockHeaderV1 {
        block_hash: hash32(0xE1),
        ..Default::default()
    };
    vec![
        (
            "header_v1_default",
            IrysBlockHeader::V1(IrysBlockHeaderV1::default()),
        ),
        ("header_v1_ordinary", IrysBlockHeader::V1(ordinary.clone())),
        ("header_v2_ordinary", IrysBlockHeader::V2(ordinary)),
        ("header_v1_proofs_none", header_with_proofs(None)),
        (
            "header_v1_proofs_empty_list",
            header_with_proofs(Some(IngressProofsList(vec![]))),
        ),
        (
            "header_v1_proofs_empty_group",
            header_with_proofs(Some(IngressProofsList(vec![vec![]]))),
        ),
        (
            "header_v1_proofs_one",
            header_with_proofs(Some(IngressProofsList(vec![vec![one_block_proof()]]))),
        ),
        ("header_v1_poa_chunk", IrysBlockHeader::V1(with_chunk)),
        ("header_v2_capacity", IrysBlockHeader::V2(capacity)),
    ]
}

pub(crate) fn legacy_data_tx_cases() -> Vec<(&'static str, DataTransactionHeader)> {
    vec![
        (
            "data_tx_perm_absent",
            data_tx(None, BoundedFee::from_u64(8)),
        ),
        (
            "data_tx_perm_zero",
            data_tx(Some(BoundedFee::zero()), BoundedFee::zero()),
        ),
        (
            "data_tx_perm_max",
            data_tx(Some(BoundedFee::max_value()), BoundedFee::max_value()),
        ),
    ]
}

pub(crate) fn legacy_commitment_cases() -> Vec<(&'static str, CommitmentTransaction)> {
    vec![
        (
            "commitment_v1_stake",
            commitment_v1(CommitmentTypeV1::Stake, U256::from(10_u64)),
        ),
        (
            "commitment_v1_pledge",
            commitment_v1(
                CommitmentTypeV1::Pledge {
                    pledge_count_before_executing: 3,
                },
                U256::from(11_u64),
            ),
        ),
        (
            "commitment_v1_unpledge",
            commitment_v1(
                CommitmentTypeV1::Unpledge {
                    pledge_count_before_executing: 3,
                    partition_hash: hash32(0xC3),
                },
                U256::from(12_u64),
            ),
        ),
        (
            "commitment_v1_unstake",
            commitment_v1(CommitmentTypeV1::Unstake, U256::from(13_u64)),
        ),
        (
            "commitment_v2_stake",
            commitment_v2(CommitmentTypeV2::Stake, U256::from(10_u64)),
        ),
        (
            "commitment_v2_pledge",
            commitment_v2(
                CommitmentTypeV2::Pledge {
                    pledge_count_before_executing: 3,
                },
                U256::from(11_u64),
            ),
        ),
        (
            "commitment_v2_unpledge",
            commitment_v2(
                CommitmentTypeV2::Unpledge {
                    pledge_count_before_executing: 3,
                    partition_hash: hash32(0xC3),
                },
                U256::from(12_u64),
            ),
        ),
        (
            "commitment_v2_unstake",
            commitment_v2(CommitmentTypeV2::Unstake, U256::from(13_u64)),
        ),
        (
            "commitment_v2_update_reward",
            commitment_v2(
                CommitmentTypeV2::UpdateRewardAddress {
                    new_reward_address: IrysAddress::repeat_byte(0xC4),
                },
                U256::from(0_u64),
            ),
        ),
    ]
}

pub(crate) fn legacy_cache_cases() -> Vec<(&'static str, CachedDataRoot)> {
    vec![
        ("cache_default", CachedDataRoot::default()),
        ("cache_with_expiry", cache_row(Some(99))),
        ("cache_no_expiry", cache_row(None)),
    ]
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
        rows.insert(row_name, alloy_primitives::hex::decode(line).expect("hex"));
    }
    rows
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

    let mut rows: HashMap<&'static str, Vec<u8>> = HashMap::new();
    for (name, header) in legacy_block_cases() {
        rows.insert(name, compact_bytes(&header));
    }
    rows.insert(
        "poa_chunk_value",
        CompactBase64(Base64(vec![0xAB, 0xCD, 0xEF, 0x01])).compress(),
    );
    for (name, tx) in legacy_data_tx_cases() {
        rows.insert(name, compact_bytes(&tx));
    }
    rows.insert("data_tx_mainnet_prefix_hash", mainnet_data_tx_bytes());
    for (name, tx) in legacy_commitment_cases() {
        rows.insert(name, compact_bytes(&tx));
    }
    for (name, row) in legacy_cache_cases() {
        rows.insert(name, compact_bytes(&row));
    }
    rows.insert("flat_ingress_list", compact_bytes(&vec![one_flat_proof()]));
    rows.insert(
        "flat_ingress_empty",
        compact_bytes(&Vec::<IngressProof>::new()),
    );

    let frozen = frozen_rows();
    assert_eq!(rows.len(), frozen.len());
    for (name, bytes) in &rows {
        let expected = frozen
            .get(name)
            .unwrap_or_else(|| panic!("missing frozen row {name}"));
        assert_eq!(bytes, expected, "{name}");
    }

    assert_eq!(
        rows["header_v1_ordinary"][0], 0x01,
        "legacy header selector"
    );
    assert_eq!(
        rows["header_v2_ordinary"][0], 0x02,
        "legacy v2 header selector"
    );
    assert_eq!(
        rows["data_tx_perm_absent"][0], 0x01,
        "legacy data tx selector"
    );
    assert_eq!(
        rows["commitment_v1_stake"][0],
        CommitmentTransactionV1::VERSION
    );

    for name in ["cache_default", "cache_with_expiry", "cache_no_expiry"] {
        let bytes = &rows[name];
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
}
