//! Wire type JSON roundtrip tests.
//!
//! Verifies that every sovereign wire type can survive a full roundtrip:
//! canonical → wire → JSON → wire → canonical. This ensures the `From` impls
//! and serde attributes are correct.

use std::sync::Arc;

use irys_types::{
    ConsensusConfig, VersionDiscriminant as _,
    commitment_common::CommitmentTransaction,
    gossip,
    ingress::IngressProof,
    irys::IrysSigner,
    serialization::H256List,
    transaction::{
        DataTransactionHeader, DataTransactionHeaderV1, DataTransactionHeaderV1WithMetadata,
        DataTransactionMetadata, IrysTransactionResponse,
    },
};

use super::test_helpers::*;
use crate::wire_types as wire;

// =============================================================================
// UnpackedChunk roundtrip
// =============================================================================

#[test]
fn test_unpacked_chunk_roundtrip() {
    let canonical = canonical_unpacked_chunk();
    let wire_type: wire::UnpackedChunk = canonical.clone().into();

    let wire_json = serde_json::to_string(&wire_type).unwrap();
    let deserialized: wire::UnpackedChunk = serde_json::from_str(&wire_json).unwrap();
    let roundtrip: irys_types::UnpackedChunk = deserialized.into();
    assert_eq!(canonical, roundtrip);
}

// =============================================================================
// IngressProof roundtrip
// =============================================================================

#[test]
fn test_ingress_proof_roundtrip() {
    let canonical = canonical_ingress_proof();
    let wire_type: wire::IngressProof = canonical.clone().into();

    let wire_json = serde_json::to_string(&wire_type).unwrap();
    let deserialized: wire::IngressProof = serde_json::from_str(&wire_json).unwrap();
    let roundtrip: IngressProof = deserialized.into();
    assert_eq!(canonical, roundtrip);
}

// =============================================================================
// CommitmentTransaction roundtrip
// =============================================================================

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
    let wire_type: wire::CommitmentTransaction = canonical.clone().into();

    let wire_json = serde_json::to_string(&wire_type).unwrap();
    let deserialized: wire::CommitmentTransaction = serde_json::from_str(&wire_json).unwrap();
    let roundtrip: CommitmentTransaction = deserialized.into();
    assert_eq!(canonical, roundtrip);
}

// =============================================================================
// DataTransactionHeader roundtrip
// =============================================================================

#[test]
fn test_data_transaction_header_roundtrip() {
    let canonical = canonical_data_tx_header();
    let wire_type: wire::DataTransactionHeader = canonical.clone().into();

    let wire_json = serde_json::to_string(&wire_type).unwrap();
    let deserialized: wire::DataTransactionHeader = serde_json::from_str(&wire_json).unwrap();
    let roundtrip: DataTransactionHeader = deserialized.into();
    assert!(canonical.eq_tx(&roundtrip));
}

// =============================================================================
// IrysBlockHeader roundtrip
// =============================================================================

#[test]
fn test_block_header_roundtrip() {
    let canonical = canonical_block_header();
    let wire_type: wire::IrysBlockHeader = canonical.clone().into();

    let wire_json = serde_json::to_string(&wire_type).unwrap();
    let deserialized: wire::IrysBlockHeader = serde_json::from_str(&wire_json).unwrap();
    let roundtrip: irys_types::IrysBlockHeader = deserialized.into();
    assert_eq!(canonical, roundtrip);
}

#[test]
fn test_signed_version_2_block_header_roundtrip() {
    let inner = match canonical_block_header() {
        irys_types::IrysBlockHeader::V1(inner) => inner,
        irys_types::IrysBlockHeader::V2(_) => unreachable!("the version 1 fixture changed"),
    };
    let mut canonical = irys_types::IrysBlockHeader::V2(inner);
    let signer = IrysSigner::random_signer(&ConsensusConfig::testing());
    signer.sign_block_header(&mut canonical).unwrap();

    let wire_type: wire::IrysBlockHeader = canonical.clone().into();
    let wire_json = serde_json::to_string(&wire_type).unwrap();
    let deserialized: wire::IrysBlockHeader = serde_json::from_str(&wire_json).unwrap();
    let roundtrip: irys_types::IrysBlockHeader = deserialized.into();

    assert_eq!(roundtrip.version(), 2);
    assert!(roundtrip.is_signature_valid(irys_types::ConsensusConfig::testing().chain_id));
    assert_eq!(roundtrip, canonical);
}

/// A version 2 ledger may arrive as a positional array. Proofs are index 5.
/// Recovery bytes 0, 1 and 35 are refused. Bytes 27 and 28 decode.
/// Version 1 keeps the same array.
#[test]
fn version_2_positional_ledger_checks_proof_recovery_bytes() {
    use irys_types::ToBase58 as _;

    let inner = match canonical_block_header() {
        irys_types::IrysBlockHeader::V1(inner) => inner,
        irys_types::IrysBlockHeader::V2(_) => unreachable!("the version 1 fixture changed"),
    };
    let mut canonical = irys_types::IrysBlockHeader::V2(inner);
    IrysSigner::random_signer(&ConsensusConfig::testing())
        .sign_block_header(&mut canonical)
        .unwrap();
    let proof_signature = canonical.data_ledgers[0].proofs.as_ref().unwrap().0[0][0]
        .signature
        .as_bytes();
    let wire_type: wire::IrysBlockHeader = canonical.clone().into();
    let json = serde_json::to_value(&wire_type).unwrap();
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
        serde_json::from_value::<wire::IrysBlockHeader>(positional(recovery))
            .unwrap_or_else(|err| panic!("positional recovery {recovery} must decode: {err}"));
    }
    for recovery in [0_u8, 1, 35] {
        let err = serde_json::from_value::<wire::IrysBlockHeader>(positional(recovery))
            .expect_err("a positional version 2 proof must refuse this recovery byte");
        assert!(
            err.to_string().contains("27 or 28"),
            "positional recovery {recovery}: {err}"
        );
    }

    let version_1: wire::IrysBlockHeader = canonical_block_header().into();
    let mut version_1_json = serde_json::to_value(&version_1).unwrap();
    let ledger = version_1_json["dataLedgers"][0].take();
    version_1_json["dataLedgers"][0] = serde_json::Value::Array(
        keys.iter()
            .map(|key| ledger.get(*key).cloned().unwrap_or(serde_json::Value::Null))
            .collect(),
    );
    serde_json::from_value::<wire::IrysBlockHeader>(version_1_json)
        .expect("version 1 still accepts a positional ledger");
}

/// The version 2 block hash tells `None`, `Some(0)` and `Some(empty)` apart, so
/// the gossip JSON must keep them apart: a lost form changes the hash.
#[rstest::rstest]
#[case::absent(None)]
#[case::zero(Some(0))]
fn version_2_gossip_json_keeps_optional_field_forms(#[case] zero: Option<u8>) {
    let chain_id = ConsensusConfig::testing().chain_id;
    let mut inner = match canonical_block_header() {
        irys_types::IrysBlockHeader::V1(inner) => inner,
        irys_types::IrysBlockHeader::V2(_) => unreachable!("the version 1 fixture changed"),
    };
    inner.poa.ledger_id = zero.map(u32::from);
    inner.poa.tx_path = zero.map(|_| irys_types::Base64(vec![]));
    inner.poa.data_path = zero.map(|_| irys_types::Base64(vec![]));
    inner.poa.chunk = zero.map(|_| irys_types::Base64(vec![]));
    inner.vdf_limiter_info.vdf_difficulty = zero.map(u64::from);
    inner.vdf_limiter_info.next_vdf_difficulty = zero.map(u64::from);
    for ledger in &mut inner.data_ledgers {
        ledger.expires = zero.map(u64::from);
        ledger.required_proof_count = zero;
        ledger.proofs = zero.map(|_| irys_types::IngressProofsList(vec![]));
    }
    let mut canonical = irys_types::IrysBlockHeader::V2(inner);
    IrysSigner::random_signer(&ConsensusConfig::testing())
        .sign_block_header(&mut canonical)
        .unwrap();

    let wire_type: wire::IrysBlockHeader = canonical.clone().into();
    let wire_json = serde_json::to_string(&wire_type).unwrap();
    let wire_value: serde_json::Value = serde_json::from_str(&wire_json).unwrap();
    if zero.is_none() {
        assert!(
            wire_value.pointer("/poa/chunk").is_none(),
            "capacity JSON omits chunk: {wire_json}"
        );
    } else {
        assert!(wire_value.pointer("/poa/chunk").is_some());
    }
    let deserialized: wire::IrysBlockHeader = serde_json::from_str(&wire_json).unwrap();
    let roundtrip: irys_types::IrysBlockHeader = deserialized.into();

    assert_eq!(roundtrip, canonical);
    assert_eq!(roundtrip.compute_block_hash(chain_id), canonical.block_hash);
    assert!(roundtrip.is_signature_valid(chain_id));
}

// =============================================================================
// Error-path tests for version-tagged serde
// =============================================================================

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
    let wire_type: wire::IrysBlockHeader = canonical_block_header().into();
    let mut obj = serde_json::to_value(&wire_type).unwrap();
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
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("expected object"),
        "Error should mention expected object: {err}"
    );
}

// =============================================================================
// BlockBody roundtrip
// =============================================================================

#[test]
fn test_block_body_roundtrip() {
    let canonical = canonical_block_body();
    let wire_type: wire::BlockBody = canonical.clone().into();

    let wire_json = serde_json::to_string(&wire_type).unwrap();
    let deserialized: wire::BlockBody = serde_json::from_str(&wire_json).unwrap();
    let roundtrip: irys_types::BlockBody = deserialized.into();
    assert!(irys_types::cmp_block_body(&canonical, &roundtrip));
}

// =============================================================================
// None/empty edge case tests
// =============================================================================

/// Gossip `termFee` and `permFee` reject an empty string. `"0"` still parses.
#[test]
fn empty_fee_strings_are_rejected() {
    let wire_type: wire::DataTransactionHeader = canonical_data_tx_header().into();
    let json = serde_json::to_value(&wire_type).unwrap();

    for key in ["termFee", "permFee"] {
        let mut zero = json.clone();
        zero[key] = serde_json::json!("0");
        let parsed: wire::DataTransactionHeader =
            serde_json::from_value(zero).expect("explicit zero fee parses");
        let roundtrip: DataTransactionHeader = parsed.into();
        if key == "termFee" {
            assert_eq!(roundtrip.term_fee, irys_types::BoundedFee::zero());
        } else {
            assert_eq!(roundtrip.perm_fee, Some(irys_types::BoundedFee::zero()));
        }

        let mut blank = json.clone();
        blank[key] = serde_json::json!("");
        let err = serde_json::from_value::<wire::DataTransactionHeader>(blank)
            .expect_err("empty fee string must not become zero");
        assert!(
            err.to_string().contains("empty"),
            "error should say the fee string is empty, got {err}"
        );
    }
}

/// Repeated keys are rejected on the raw gossip JSON. A later value must not
/// hide an earlier one. `version` and a signed field (`termFee`) both count.
#[test]
fn duplicate_json_keys_are_rejected() {
    let wire_type: wire::DataTransactionHeader = canonical_data_tx_header().into();
    let json = serde_json::to_string(&wire_type).unwrap();
    serde_json::from_str::<wire::DataTransactionHeader>(&json).expect("base header parses");

    for key in ["version", "termFee"] {
        let duplicated = duplicate_json_field(&json, key);
        let err = serde_json::from_str::<wire::DataTransactionHeader>(&duplicated)
            .expect_err("duplicate key must be an error");
        assert!(
            err.to_string().contains("duplicate"),
            "error should name the duplicate, got {err} from {duplicated}"
        );
    }
}

fn duplicate_json_field(json: &str, key: &str) -> String {
    let needle = format!("\"{key}\":");
    let at = json
        .find(&needle)
        .unwrap_or_else(|| panic!("missing {key} in {json}"));
    let value_at = at + needle.len();
    let end = value_at + json_value_len(&json[value_at..]);
    let mut out = String::with_capacity(json.len() + (end - at) + 1);
    out.push_str(&json[..end]);
    out.push(',');
    out.push_str(&json[at..end]);
    out.push_str(&json[end..]);
    out
}

fn json_value_len(input: &str) -> usize {
    let bytes = input.as_bytes();
    match bytes.first().copied() {
        Some(b'"') => {
            let mut index = 1;
            while index < bytes.len() {
                if bytes[index] == b'\\' {
                    index += 2;
                    continue;
                }
                if bytes[index] == b'"' {
                    return index + 1;
                }
                index += 1;
            }
            panic!("unterminated string in {input}");
        }
        Some(b'-' | b'0'..=b'9') => bytes
            .iter()
            .position(|byte| !matches!(byte, b'-' | b'0'..=b'9'))
            .unwrap_or(bytes.len()),
        other => panic!("unsupported JSON value {other:?} in {input}"),
    }
}

/// Gossip must reject a storage header that omits `metadataFormat`.
/// An explicit 0 still parses.
#[test]
fn omitted_metadata_format_is_an_error_and_explicit_zero_parses() {
    let mut canonical = canonical_data_tx_header();
    let DataTransactionHeader::V1(inner) = &mut canonical;
    inner.tx.metadata_format = 0;
    let wire_type: wire::DataTransactionHeader = canonical.into();

    let mut json = serde_json::to_value(&wire_type).unwrap();
    assert_eq!(json["metadataFormat"], 0);
    let parsed: wire::DataTransactionHeader = serde_json::from_value(json.clone()).unwrap();
    let roundtrip: DataTransactionHeader = parsed.into();
    assert_eq!(roundtrip.metadata_format, 0);

    json.as_object_mut().unwrap().remove("metadataFormat");
    let err = serde_json::from_value::<wire::DataTransactionHeader>(json)
        .expect_err("omitted metadataFormat must not default to 0");
    assert!(
        err.to_string().contains("metadataFormat"),
        "error should name metadataFormat, got {err}"
    );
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
    let wire_type: wire::DataTransactionHeader = canonical.clone().into();

    let wire_json = serde_json::to_string(&wire_type).unwrap();
    let deserialized: wire::DataTransactionHeader = serde_json::from_str(&wire_json).unwrap();
    let roundtrip: DataTransactionHeader = deserialized.into();
    assert!(canonical.eq_tx(&roundtrip));
}

#[test]
fn test_poa_data_all_none_fields() {
    use irys_types::block::PoaData;
    let poa = PoaData {
        partition_chunk_offset: 0,
        partition_hash: test_h256(0x00),
        chunk: None,
        ledger_id: None,
        tx_path: None,
        data_path: None,
    };
    let wire_poa: wire::PoaData = poa.clone().into();

    let wire_json = serde_json::to_string(&wire_poa).unwrap();
    let deserialized: wire::PoaData = serde_json::from_str(&wire_json).unwrap();
    let roundtrip: PoaData = deserialized.into();
    assert_eq!(poa, roundtrip);
}

#[test]
fn test_block_header_empty_ledgers() {
    let mut canonical = canonical_block_header();
    let header = &mut *canonical;
    header.system_ledgers = vec![];
    header.data_ledgers = vec![];
    header.vdf_limiter_info.last_step_checkpoints = H256List(vec![]);
    header.vdf_limiter_info.steps = H256List(vec![]);

    let wire_type: wire::IrysBlockHeader = canonical.into();

    let wire_json = serde_json::to_string(&wire_type).unwrap();
    let deserialized: wire::IrysBlockHeader = serde_json::from_str(&wire_json).unwrap();
    let roundtrip: irys_types::IrysBlockHeader = deserialized.into();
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

// =============================================================================
// HandshakeRequest/Response roundtrip
// =============================================================================

#[test]
fn test_handshake_request_v1_roundtrip() {
    let canonical = canonical_handshake_request_v1();
    let wire: wire::HandshakeRequestV1 = canonical.clone().into();

    let wire_json = serde_json::to_string(&wire).unwrap();
    let deserialized: wire::HandshakeRequestV1 = serde_json::from_str(&wire_json).unwrap();
    let roundtrip: irys_types::HandshakeRequestV1 = deserialized.into();
    assert_eq!(canonical, roundtrip);
}

#[test]
fn test_handshake_request_v2_roundtrip() {
    let canonical = canonical_handshake_request_v2();
    let wire: wire::HandshakeRequestV2 = canonical.clone().into();

    let wire_json = serde_json::to_string(&wire).unwrap();
    let deserialized: wire::HandshakeRequestV2 = serde_json::from_str(&wire_json).unwrap();
    let roundtrip: irys_types::HandshakeRequestV2 = deserialized.into();
    assert_eq!(canonical, roundtrip);
}

#[test]
fn test_handshake_response_v1_roundtrip() {
    let canonical = canonical_handshake_response_v1();
    let wire: wire::HandshakeResponseV1 = canonical.clone().into();

    let wire_json = serde_json::to_string(&wire).unwrap();
    let deserialized: wire::HandshakeResponseV1 = serde_json::from_str(&wire_json).unwrap();
    let roundtrip: irys_types::HandshakeResponseV1 = deserialized.into();
    assert_eq!(canonical, roundtrip);
}

#[test]
fn test_handshake_response_v2_roundtrip() {
    let canonical = canonical_handshake_response_v2();
    let wire: wire::HandshakeResponseV2 = canonical.clone().into();

    let wire_json = serde_json::to_string(&wire).unwrap();
    let deserialized: wire::HandshakeResponseV2 = serde_json::from_str(&wire_json).unwrap();
    let roundtrip: irys_types::HandshakeResponseV2 = deserialized.into();
    assert_eq!(canonical, roundtrip);
}

// =============================================================================
// GossipDataV1 roundtrip
// =============================================================================

#[test]
fn test_gossip_data_v1_roundtrip() {
    fn assert_roundtrip(canonical: gossip::v1::GossipDataV1) {
        let wire: wire::GossipDataV1 = canonical.clone().into();
        let json = serde_json::to_string(&wire).unwrap();
        let deserialized: wire::GossipDataV1 = serde_json::from_str(&json).unwrap();
        let roundtrip: gossip::v1::GossipDataV1 = deserialized.into();
        assert!(gossip::v1::cmp_gossip_data_v1(&canonical, &roundtrip));
    }

    assert_roundtrip(gossip::v1::GossipDataV1::Chunk(canonical_unpacked_chunk()));
    assert_roundtrip(gossip::v1::GossipDataV1::Transaction(
        canonical_data_tx_header(),
    ));
    assert_roundtrip(gossip::v1::GossipDataV1::CommitmentTransaction(
        canonical_commitment_v2_stake(),
    ));
    assert_roundtrip(gossip::v1::GossipDataV1::Block(Arc::new(
        canonical_block_header(),
    )));
    assert_roundtrip(gossip::v1::GossipDataV1::ExecutionPayload(
        canonical_execution_payload(),
    ));
    assert_roundtrip(gossip::v1::GossipDataV1::IngressProof(
        canonical_ingress_proof(),
    ));
}

// =============================================================================
// GossipDataV2 roundtrip
// =============================================================================

#[test]
fn test_gossip_data_v2_roundtrip() {
    fn assert_roundtrip(canonical: gossip::v2::GossipDataV2) {
        let wire: wire::GossipDataV2 = canonical.clone().into();
        let json = serde_json::to_string(&wire).unwrap();
        let deserialized: wire::GossipDataV2 = serde_json::from_str(&json).unwrap();
        let roundtrip: gossip::v2::GossipDataV2 = deserialized.into();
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

// =============================================================================
// NodeInfo roundtrip
// =============================================================================

fn assert_gossip_node_info_roundtrip(roundtrip: irys_types::version::NodeInfo) {
    let canonical = canonical_node_info();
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
fn test_node_info_roundtrip() {
    let wire_type: wire::NodeInfoV1 = canonical_node_info().into();

    let wire_json = serde_json::to_string(&wire_type).unwrap();
    let deserialized: wire::NodeInfoV1 = serde_json::from_str(&wire_json).unwrap();
    let roundtrip: irys_types::version::NodeInfo = deserialized.into();
    assert_gossip_node_info_roundtrip(roundtrip);
}

#[test]
fn test_node_info_v2_roundtrip() {
    let wire_type: wire::NodeInfoV2 = canonical_node_info().into();

    let wire_json = serde_json::to_string(&wire_type).unwrap();
    // V2 serializes peer_count as a string
    assert!(
        wire_json.contains(r#""peerCount":"5""#),
        "V2 must serialize peerCount as a string"
    );
    let deserialized: wire::NodeInfoV2 = serde_json::from_str(&wire_json).unwrap();
    let roundtrip: irys_types::version::NodeInfo = deserialized.into();
    assert_gossip_node_info_roundtrip(roundtrip);
}

// =============================================================================
// BlockIndexItem roundtrip (V1 — with num_ledgers)
// =============================================================================

#[test]
fn test_block_index_item_v1_roundtrip() {
    let canonical = canonical_block_index_item();
    let wire_type: wire::BlockIndexItemV1 = canonical.clone().into();

    let wire_json = serde_json::to_string(&wire_type).unwrap();
    let deserialized: wire::BlockIndexItemV1 = serde_json::from_str(&wire_json).unwrap();
    let roundtrip: irys_types::block::BlockIndexItem = deserialized.into();
    assert_eq!(canonical, roundtrip);
}

// =============================================================================
// BlockIndexItem roundtrip (V2 — without num_ledgers)
// =============================================================================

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

// =============================================================================
// IrysTransactionResponse roundtrip
// =============================================================================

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
    let wire_type: wire::IrysTransactionResponse = canonical.clone().into();

    let wire_json = serde_json::to_string(&wire_type).unwrap();
    let deserialized: wire::IrysTransactionResponse = serde_json::from_str(&wire_json).unwrap();
    let roundtrip: IrysTransactionResponse = deserialized.into();
    assert_eq!(canonical, roundtrip);
}

/// Asserts that a canonical type and its wire counterpart produce identical JSON (#1208).
macro_rules! assert_serde_parity {
    ($name:ident, $canonical_fn:ident, $wire_ty:ty) => {
        #[test]
        fn $name() {
            let canonical = $canonical_fn();
            let wire: $wire_ty = canonical.clone().into();
            assert_eq!(
                serde_json::to_value(&canonical).unwrap(),
                serde_json::to_value(&wire).unwrap(),
            );
        }
    };
}

assert_serde_parity!(
    canonical_and_wire_serde_match_for_unpacked_chunk,
    canonical_unpacked_chunk,
    wire::UnpackedChunk
);
assert_serde_parity!(
    canonical_and_wire_serde_match_for_block_header,
    canonical_block_header,
    wire::IrysBlockHeader
);
assert_serde_parity!(
    canonical_and_wire_serde_match_for_block_body,
    canonical_block_body,
    wire::BlockBody
);
assert_serde_parity!(
    canonical_and_wire_serde_match_for_data_tx_header,
    canonical_data_tx_header,
    wire::DataTransactionHeader
);
assert_serde_parity!(
    canonical_and_wire_serde_match_for_ingress_proof,
    canonical_ingress_proof,
    wire::IngressProof
);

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
fn canonical_and_wire_serde_match_for_commitment_transaction(
    #[case] canonical: CommitmentTransaction,
) {
    let wire: wire::CommitmentTransaction = canonical.clone().into();
    let canonical_json = serde_json::to_value(&canonical).unwrap();
    let wire_json = serde_json::to_value(&wire).unwrap();
    assert_eq!(canonical_json, wire_json);
}
