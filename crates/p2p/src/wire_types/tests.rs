//! Wire type JSON roundtrip tests.
//!
//! Verifies JSON roundtrips for sovereign V2 wire types (`NodeInfoV2`,
//! `BlockIndexItemV2`) and canonical V2 gossip DTOs used directly on the wire.

use std::sync::Arc;

use irys_types::{
    commitment_common::CommitmentTransaction,
    gossip,
    ingress::IngressProof,
    serialization::H256List,
    transaction::{
        DataTransactionHeader, DataTransactionHeaderV1, DataTransactionHeaderV1WithMetadata,
        DataTransactionMetadata, IrysTransactionResponse,
    },
};

use super::test_helpers::*;
use crate::wire_types as wire;

#[test]
fn test_unpacked_chunk_roundtrip() {
    let canonical = canonical_unpacked_chunk();
    let json = serde_json::to_string(&canonical).unwrap();
    let roundtrip: wire::UnpackedChunk = serde_json::from_str(&json).unwrap();
    assert_eq!(canonical, roundtrip);
}

#[test]
fn test_ingress_proof_roundtrip() {
    let canonical = canonical_ingress_proof();
    let json = serde_json::to_string(&canonical).unwrap();
    let roundtrip: IngressProof = serde_json::from_str(&json).unwrap();
    assert_eq!(canonical, roundtrip);
}

#[rstest::rstest]
#[case::v1_stake(canonical_commitment_v1_stake())]
#[case::v1_pledge(canonical_commitment_v1_pledge())]
#[case::v1_unpledge(canonical_commitment_v1_unpledge())]
#[case::v1_unstake(canonical_commitment_v1_unstake())]
#[case::v2_stake(canonical_commitment_v2_stake())]
#[case::v2_pledge(canonical_commitment_v2_pledge())]
#[case::v2_unpledge(canonical_commitment_v2_unpledge())]
#[case::v2_unstake(canonical_commitment_v2_unstake())]
#[case::v2_update_reward_address(canonical_commitment_v2_update_reward_address())]
fn test_commitment_roundtrip(#[case] canonical: CommitmentTransaction) {
    let json = serde_json::to_string(&canonical).unwrap();
    let roundtrip: CommitmentTransaction = serde_json::from_str(&json).unwrap();
    assert_eq!(canonical, roundtrip);
}

#[test]
fn test_data_transaction_header_roundtrip() {
    let canonical = canonical_data_tx_header();
    let json = serde_json::to_string(&canonical).unwrap();
    let roundtrip: DataTransactionHeader = serde_json::from_str(&json).unwrap();
    assert!(canonical.eq_tx(&roundtrip));
}

#[test]
fn test_block_header_roundtrip() {
    let canonical = canonical_block_header();
    let json = serde_json::to_string(&canonical).unwrap();
    let roundtrip: irys_types::IrysBlockHeader = serde_json::from_str(&json).unwrap();
    assert_eq!(canonical, roundtrip);
}

#[test]
fn test_version_tagged_unknown_version() {
    let mut obj = serde_json::to_value(canonical_block_header()).unwrap();
    obj.as_object_mut()
        .unwrap()
        .insert("version".to_string(), serde_json::json!(255));
    let result = serde_json::from_value::<wire::IrysBlockHeader>(obj);
    assert!(result.is_err());
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("unknown"),
        "Error should mention unknown version: {err}"
    );
}

#[test]
fn test_version_tagged_missing_version() {
    let mut obj = serde_json::to_value(canonical_block_header()).unwrap();
    obj.as_object_mut().unwrap().remove("version");
    let result = serde_json::from_value::<wire::IrysBlockHeader>(obj);
    assert!(result.is_err());
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("version"),
        "Error should mention missing version field: {err}"
    );
}

#[test]
fn test_version_tagged_non_object_input() {
    let json_array = serde_json::json!([1, 2, 3]);
    let result = serde_json::from_value::<wire::IrysBlockHeader>(json_array);
    assert!(result.is_err());
}

#[test]
fn test_block_body_roundtrip() {
    let canonical = canonical_block_body();
    let json = serde_json::to_string(&canonical).unwrap();
    let roundtrip: irys_types::BlockBody = serde_json::from_str(&json).unwrap();
    assert!(irys_types::cmp_block_body(&canonical, &roundtrip));
}

#[test]
fn test_data_tx_header_with_none_optional_fields() {
    let canonical = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
        tx: DataTransactionHeaderV1 {
            perm_fee: None,
            metadata_format: 0,
            ..canonical_data_tx_header_v1_inner()
        },
        metadata: DataTransactionMetadata::new(),
    });
    let json = serde_json::to_string(&canonical).unwrap();
    let roundtrip: DataTransactionHeader = serde_json::from_str(&json).unwrap();
    assert!(canonical.eq_tx(&roundtrip));
}

#[test]
fn test_block_header_empty_ledgers() {
    let irys_types::IrysBlockHeader::V1(mut header) = canonical_block_header();
    header.system_ledgers = vec![];
    header.data_ledgers = vec![];
    header.vdf_limiter_info.last_step_checkpoints = H256List(vec![]);
    header.vdf_limiter_info.steps = H256List(vec![]);
    let canonical = irys_types::IrysBlockHeader::V1(header);

    let json = serde_json::to_string(&canonical).unwrap();
    let roundtrip: irys_types::IrysBlockHeader = serde_json::from_str(&json).unwrap();
    assert!(roundtrip.system_ledgers.is_empty());
    assert!(roundtrip.data_ledgers.is_empty());
    assert!(
        roundtrip
            .vdf_limiter_info
            .last_step_checkpoints
            .0
            .is_empty()
    );
    assert!(roundtrip.vdf_limiter_info.steps.0.is_empty());
}

#[test]
fn test_handshake_request_v2_roundtrip() {
    let canonical = canonical_handshake_request_v2();
    let wire_type: wire::HandshakeRequestV2 = canonical.clone().into();
    let json = serde_json::to_string(&wire_type).unwrap();
    let deserialized: wire::HandshakeRequestV2 = serde_json::from_str(&json).unwrap();
    let roundtrip: irys_types::HandshakeRequestV2 = deserialized.into();
    assert_eq!(canonical, roundtrip);
}

#[test]
fn test_handshake_response_v2_roundtrip() {
    let canonical = canonical_handshake_response_v2();
    let wire_type: wire::HandshakeResponseV2 = canonical.clone().into();
    let json = serde_json::to_string(&wire_type).unwrap();
    let deserialized: wire::HandshakeResponseV2 = serde_json::from_str(&json).unwrap();
    let roundtrip: irys_types::HandshakeResponseV2 = deserialized.into();
    assert_eq!(canonical, roundtrip);
}

#[test]
fn test_handshake_request_v2_ignores_unknown_fields_in_address_and_execution() {
    let canonical = canonical_handshake_request_v2();
    let wire_type: wire::HandshakeRequestV2 = canonical.clone().into();
    let mut value = serde_json::to_value(&wire_type).unwrap();
    let root = value.as_object_mut().unwrap();
    root.insert("future_request_field".into(), serde_json::json!(true));
    let address = root.get_mut("address").unwrap().as_object_mut().unwrap();
    address.insert("future_address_field".into(), serde_json::json!("v3"));
    let execution = address
        .get_mut("execution")
        .unwrap()
        .as_object_mut()
        .unwrap();
    execution.insert("future_execution_field".into(), serde_json::json!(42));

    let deserialized: wire::HandshakeRequestV2 = serde_json::from_value(value.clone()).unwrap();
    let roundtrip: irys_types::HandshakeRequestV2 = deserialized.into();
    assert_eq!(canonical, roundtrip);

    // Canonical config types keep strict unknown-field rejection for TOML safety.
    assert!(serde_json::from_value::<irys_types::HandshakeRequestV2>(value).is_err());
}

#[test]
fn test_handshake_response_v2_ignores_unknown_fields_in_peers() {
    let canonical = canonical_handshake_response_v2();
    let wire_type: wire::HandshakeResponseV2 = canonical.clone().into();
    let mut value = serde_json::to_value(&wire_type).unwrap();
    let root = value.as_object_mut().unwrap();
    root.insert("future_response_field".into(), serde_json::json!("ok"));
    let peer = root["peers"][0].as_object_mut().unwrap();
    peer.insert("future_peer_field".into(), serde_json::json!(123));
    let execution = peer.get_mut("execution").unwrap().as_object_mut().unwrap();
    execution.insert("future_execution_field".into(), serde_json::json!("enode"));

    let deserialized: wire::HandshakeResponseV2 = serde_json::from_value(value.clone()).unwrap();
    let roundtrip: irys_types::HandshakeResponseV2 = deserialized.into();
    assert_eq!(canonical, roundtrip);

    assert!(serde_json::from_value::<irys_types::HandshakeResponseV2>(value).is_err());
}

#[test]
fn test_peer_address_and_reth_peer_info_ignore_unknown_fields() {
    let canonical = test_peer_address(0x09);
    let wire_peer: wire::PeerAddress = canonical.into();
    let mut value = serde_json::to_value(&wire_peer).unwrap();
    let obj = value.as_object_mut().unwrap();
    obj.insert("future_addr_field".into(), serde_json::json!("extra"));
    let exec = obj.get_mut("execution").unwrap().as_object_mut().unwrap();
    exec.insert("future_exec_field".into(), serde_json::json!(999));

    let deserialized_exec: wire::RethPeerInfo =
        serde_json::from_value(obj.get("execution").unwrap().clone()).unwrap();
    assert_eq!(
        irys_types::RethPeerInfo::from(deserialized_exec),
        canonical.execution
    );

    let deserialized_peer: wire::PeerAddress = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(irys_types::PeerAddress::from(deserialized_peer), canonical);

    // Canonical types remain strict for TOML config parsing.
    assert!(serde_json::from_value::<irys_types::PeerAddress>(value).is_err());
}

#[test]
fn test_gossip_data_v2_roundtrip() {
    fn assert_roundtrip(canonical: gossip::v2::GossipDataV2) {
        let json = serde_json::to_string(&canonical).unwrap();
        let roundtrip: gossip::v2::GossipDataV2 = serde_json::from_str(&json).unwrap();
        assert!(gossip::v2::cmp_gossip_data_v2(&canonical, &roundtrip));
    }

    assert_roundtrip(gossip::v2::GossipDataV2::Chunk(Arc::new(
        canonical_unpacked_chunk(),
    )));
    assert_roundtrip(gossip::v2::GossipDataV2::Transaction(
        canonical_data_tx_header(),
    ));
    assert_roundtrip(gossip::v2::GossipDataV2::CommitmentTransaction(
        canonical_commitment_v2_stake(),
    ));
    assert_roundtrip(gossip::v2::GossipDataV2::BlockHeader(Arc::new(
        canonical_block_header(),
    )));
    assert_roundtrip(gossip::v2::GossipDataV2::BlockBody(Arc::new(
        canonical_block_body(),
    )));
    assert_roundtrip(gossip::v2::GossipDataV2::ExecutionPayload(
        canonical_execution_payload(),
    ));
    assert_roundtrip(gossip::v2::GossipDataV2::IngressProof(
        canonical_ingress_proof(),
    ));
}

#[test]
fn test_node_info_v2_roundtrip() {
    let canonical = canonical_node_info();
    let wire_type: wire::NodeInfoV2 = canonical_node_info().into();

    let wire_json = serde_json::to_string(&wire_type).unwrap();
    // V2 serializes peer_count as a string
    assert!(
        wire_json.contains(r#""peerCount":"5""#),
        "V2 must serialize peerCount as a string"
    );
    let deserialized: wire::NodeInfoV2 = serde_json::from_str(&wire_json).unwrap();
    let roundtrip: irys_types::version::NodeInfo = deserialized.into();
    assert_eq!(roundtrip.version, canonical.version);
    assert_eq!(roundtrip.peer_count, canonical.peer_count);
    assert_eq!(roundtrip.chain_id, canonical.chain_id);
    assert_eq!(roundtrip.height, canonical.height);
    assert_eq!(roundtrip.block_hash, canonical.block_hash);
    assert_eq!(roundtrip.block_index_height, canonical.block_index_height);
    assert_eq!(roundtrip.block_index_hash, canonical.block_index_hash);
    assert_eq!(roundtrip.pending_blocks, canonical.pending_blocks);
    assert_eq!(roundtrip.is_syncing, canonical.is_syncing);
    assert_eq!(roundtrip.current_sync_height, canonical.current_sync_height);
    assert_eq!(roundtrip.uptime_secs, canonical.uptime_secs);
    assert_eq!(roundtrip.mining_address, canonical.mining_address);
    assert_eq!(
        roundtrip.cumulative_difficulty,
        canonical.cumulative_difficulty
    );
    assert_eq!(roundtrip.protocol_version, 0);
    assert!(roundtrip.supported_protocol_versions.is_empty());
    assert_eq!(roundtrip.db_schema_version, 0);
    assert_eq!(roundtrip.consensus_config_hash, None);
}

#[test]
fn test_block_index_item_roundtrip() {
    let canonical = canonical_block_index_item();
    let wire_type: wire::BlockIndexItemV2 = canonical.clone().into();

    let wire_json = serde_json::to_string(&wire_type).unwrap();
    assert!(
        !wire_json.contains("num_ledgers"),
        "V2 wire format must not contain num_ledgers"
    );
    let deserialized: wire::BlockIndexItemV2 = serde_json::from_str(&wire_json).unwrap();
    let roundtrip: irys_types::block::BlockIndexItem = deserialized.try_into().unwrap();
    assert_eq!(canonical, roundtrip);
}

#[test]
fn test_block_index_item_v2_rejects_oversized_ledger_list() {
    let make_ledgers = |count: usize| -> Vec<wire::LedgerIndexItem> {
        (0..count)
            .map(|i| wire::LedgerIndexItem {
                total_chunks: i as u64,
                tx_root: test_h256((i & 0xFF) as u8),
                ledger: irys_types::block::DataLedger::Publish,
            })
            .collect()
    };

    // 256 ledgers must be rejected with the specific size-bound error
    let wire_type = wire::BlockIndexItemV2 {
        block_hash: test_h256(0xBB),
        ledgers: make_ledgers(256),
    };
    let result: Result<irys_types::block::BlockIndexItem, _> = wire_type.try_into();
    match result {
        Err(wire::BlockIndexItemV2ConversionError { ledger_count }) => {
            assert_eq!(ledger_count, 256);
        }
        Ok(_) => panic!("expected BlockIndexItemV2ConversionError for 256 ledgers, got Ok"),
    }

    // 255 ledgers (u8::MAX) must succeed — boundary check
    let wire_type = wire::BlockIndexItemV2 {
        block_hash: test_h256(0xBB),
        ledgers: make_ledgers(255),
    };
    let result: Result<irys_types::block::BlockIndexItem, _> = wire_type.try_into();
    assert!(result.is_ok(), "255 ledgers should be accepted (u8::MAX)");
}

#[test]
fn chunk_announcement_round_trips_and_matches_chunk() {
    let chunk = irys_types::UnpackedChunk {
        data_root: irys_types::DataRoot(irys_types::H256::random()),
        data_size: 64,
        data_path: vec![1, 2, 3].into(),
        bytes: vec![4, 5].into(),
        tx_offset: irys_types::TxChunkOffset::from(1),
    };
    let a = wire::ChunkAnnouncement::from(&chunk);
    assert_eq!(a.data_root, chunk.data_root);
    assert_eq!(a.data_size, chunk.data_size);
    assert_eq!(a.tx_offset, chunk.tx_offset);
    assert_eq!(a.chunk_path_hash, chunk.chunk_path_hash());
    let json = serde_json::to_string(&a).expect("ser");
    assert!(json.contains("\"dataRoot\":"), "{json}");
    assert!(json.contains("\"dataSize\":\"64\""), "{json}");
    assert!(json.contains("\"chunkPathHash\":"), "{json}");
    let back: wire::ChunkAnnouncement = serde_json::from_str(&json).expect("de");
    assert_eq!(back, a);
}

#[rstest::rstest]
#[case::storage(canonical_irys_tx_response_storage())]
#[case::commitment(canonical_irys_tx_response_commitment())]
fn test_irys_transaction_response_roundtrip(#[case] canonical: IrysTransactionResponse) {
    let json = serde_json::to_string(&canonical).unwrap();
    let roundtrip: IrysTransactionResponse = serde_json::from_str(&json).unwrap();
    assert_eq!(canonical, roundtrip);
}
