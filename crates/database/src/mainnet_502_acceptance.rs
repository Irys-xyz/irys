//! A V4 store seeded with release writer bytes upgrades to V8 without rewriting them.

use crate::db::IrysDatabaseExt as _;
use crate::mainnet_502_rows::{json, put_v4_rows};
use crate::migration::{DatabaseMigrationError, ensure_db_version_compatible};
use crate::reth_db::mdbx::DatabaseArguments;
use crate::reth_db::transaction::DbTx as _;
use crate::reth_db::{Database as _, DatabaseEnv};
use crate::tables::{
    CacheTables, ConsensusTables, IrysBlockHeaders, IrysCommitments, IrysPoAChunks,
};
use crate::{
    IrysDatabaseArgs as _, block_header_by_hash, commitment_tx_by_txid, insert_block_header,
    open_or_create_db,
};
use irys_testing_utils::utils::TempDirBuilder;
use irys_types::{
    CommitmentTransaction, Compact, DatabaseVersion, H256, IrysBlockHeader,
    IrysTransactionCommon as _, Signable as _, VersionDiscriminant as _,
};
use reth_db_api::tables::{RawKey, RawTable};
use serde_json::Value;

const SOURCE_COMMIT: &str = "63b235f2b64ac5a60774e27702b72538f96c385f";

fn capture() -> Value {
    serde_json::from_str(json()).expect("release rows")
}

fn unhex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(&text[index..index + 2], 16).expect("hex"))
        .collect()
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    out
}

fn hash32(text: &str) -> H256 {
    let bytes = unhex(text);
    H256(bytes.try_into().expect("32 bytes"))
}

fn open_pair(
    consensus_dir: &std::path::Path,
    cache_dir: &std::path::Path,
) -> (DatabaseEnv, DatabaseEnv) {
    let consensus = open_or_create_db(
        consensus_dir,
        ConsensusTables::ALL,
        DatabaseArguments::irys_testing().expect("testing args"),
    )
    .expect("consensus");
    let cache = open_or_create_db(
        cache_dir,
        CacheTables::ALL,
        DatabaseArguments::irys_testing().expect("testing args"),
    )
    .expect("cache");
    (consensus, cache)
}

fn raw_value<T: reth_db_api::table::Table<Key = H256>>(db: &DatabaseEnv, key: H256) -> Vec<u8> {
    db.view_eyre(|tx| {
        Ok(tx
            .get::<RawTable<T>>(RawKey::new(key))?
            .expect("row")
            .into_value())
    })
    .expect("read row")
}

fn raw_value_by_bytes<T: reth_db_api::table::Table<Key = H256>>(
    db: &DatabaseEnv,
    key: &[u8],
) -> Vec<u8> {
    db.view_eyre(|tx| {
        Ok(tx
            .get::<RawTable<T>>(RawKey::from_vec(key.to_vec()))?
            .expect("row")
            .into_value())
    })
    .expect("read row")
}

fn stamp(db: &DatabaseEnv) -> Option<u32> {
    let mut tx = db.tx().expect("tx");
    crate::database_schema_version(&mut tx).expect("stamp")
}

fn header_rows(doc: &Value) -> Vec<(Vec<u8>, Vec<u8>, Vec<u8>)> {
    doc["headers"]
        .as_array()
        .expect("headers")
        .iter()
        .map(|header| {
            (
                unhex(header["key_hex"].as_str().expect("key")),
                unhex(header["value_hex"].as_str().expect("value")),
                unhex(header["chunk_hex"].as_str().expect("chunk")),
            )
        })
        .collect()
}

fn commitment_rows(doc: &Value) -> Vec<(Vec<u8>, Vec<u8>)> {
    doc["commitments"]
        .as_array()
        .expect("commitments")
        .iter()
        .map(|commitment| {
            (
                unhex(commitment["key_hex"].as_str().expect("key")),
                unhex(commitment["value_hex"].as_str().expect("value")),
            )
        })
        .collect()
}

fn assert_release_bytes(consensus: &DatabaseEnv, doc: &Value) {
    for header in doc["headers"].as_array().expect("headers") {
        let key = unhex(header["key_hex"].as_str().expect("key"));
        let value = unhex(header["value_hex"].as_str().expect("value"));
        let chunk = unhex(header["chunk_hex"].as_str().expect("chunk"));
        assert_eq!(value.first().map(|byte| byte & 0x80), Some(0));
        assert_eq!(
            raw_value_by_bytes::<IrysBlockHeaders>(consensus, &key),
            value
        );
        assert_eq!(raw_value_by_bytes::<IrysPoAChunks>(consensus, &key), chunk);
    }
    for commitment in doc["commitments"].as_array().expect("commitments") {
        let key = unhex(commitment["key_hex"].as_str().expect("key"));
        let value = unhex(commitment["value_hex"].as_str().expect("value"));
        assert_eq!(value.first().map(|byte| byte & 0x80), Some(0));
        assert_eq!(
            raw_value_by_bytes::<IrysCommitments>(consensus, &key),
            value
        );
    }
}

#[test]
fn compact_db_mainnet_502_rows_survive_v4_to_v8() -> eyre::Result<()> {
    let doc = capture();
    assert_eq!(doc["source_commit"].as_str(), Some(SOURCE_COMMIT));
    assert_eq!(doc["synthetic"].as_bool(), Some(true));
    let chain_id = doc["chain_id"].as_u64().expect("chain id");
    let headers = header_rows(&doc);
    let commitments = commitment_rows(&doc);
    assert_eq!(headers.len(), 3);
    assert_eq!(commitments.len(), 4);

    let consensus_dir = TempDirBuilder::new().build();
    let cache_dir = TempDirBuilder::new().build();
    {
        let (consensus, cache) = open_pair(consensus_dir.path(), cache_dir.path());
        put_v4_rows(&consensus, &cache, &headers, &commitments)?;
        ensure_db_version_compatible(&consensus, &cache)?;
        assert_eq!(stamp(&consensus), Some(u32::from(DatabaseVersion::CURRENT)));
        assert_release_bytes(&consensus, &doc);
    }

    let (consensus, cache) = open_pair(consensus_dir.path(), cache_dir.path());
    ensure_db_version_compatible(&consensus, &cache)?;
    assert_eq!(stamp(&consensus), Some(u32::from(DatabaseVersion::CURRENT)));
    assert_release_bytes(&consensus, &doc);

    for record in doc["headers"].as_array().expect("headers") {
        let hash = hash32(record["block_hash"].as_str().expect("hash"));
        let header = consensus
            .view_eyre(|tx| block_header_by_hash(tx, &hash, true))?
            .expect("header");
        assert_header(&header, record, chain_id);
        let mut stripped = header.clone();
        stripped.poa.chunk = None;
        let mut encoded = Vec::new();
        Compact::to_compact(&stripped, &mut encoded);
        assert_eq!(
            encoded,
            unhex(record["value_hex"].as_str().expect("value")),
            "{} public compact",
            record["name"]
        );
    }

    for record in doc["commitments"].as_array().expect("commitments") {
        let id = hash32(record["id"].as_str().expect("id"));
        let commitment = consensus
            .view_eyre(|tx| commitment_tx_by_txid(tx, &id))?
            .expect("commitment");
        assert_commitment(&commitment, record);
        let mut encoded = Vec::new();
        Compact::to_compact(&commitment, &mut encoded);
        assert_eq!(
            encoded,
            unhex(record["value_hex"].as_str().expect("value")),
            "commitment {} public compact",
            record["version"]
        );
    }

    let mut fresh = IrysBlockHeader::new_mock_header();
    fresh.block_hash = H256::repeat_byte(0x44);
    fresh.height = 3;
    consensus.update_eyre(|tx| insert_block_header(tx, &fresh))?;
    let fresh_bytes = raw_value::<IrysBlockHeaders>(&consensus, fresh.block_hash);
    assert_eq!(fresh_bytes[0] & 0x80, 0x80);
    assert_release_bytes(&consensus, &doc);
    Ok(())
}

fn assert_header(header: &IrysBlockHeader, record: &Value, chain_id: u64) {
    let name = record["name"].as_str().expect("name");
    assert_eq!(
        header.height,
        record["height"].as_u64().expect("height"),
        "{name}"
    );
    assert_eq!(
        hex(&header.block_hash.0),
        record["block_hash"].as_str().unwrap(),
        "{name}"
    );
    assert_eq!(
        hex(header.miner_address.0.as_slice()),
        record["miner_address"].as_str().unwrap(),
        "{name}"
    );
    assert_eq!(
        hex(header.reward_address.0.as_slice()),
        record["reward_address"].as_str().unwrap(),
        "{name}"
    );
    assert_eq!(
        hex(&header.previous_block_hash.0),
        record["previous_block_hash"].as_str().unwrap(),
        "{name}"
    );
    assert_eq!(
        hex(&header.last_epoch_hash.0),
        record["last_epoch_hash"].as_str().unwrap(),
        "{name}"
    );
    assert_eq!(
        header.diff.to_string(),
        record["diff"].as_str().unwrap(),
        "{name}"
    );
    assert_eq!(
        header.treasury.to_string(),
        record["treasury"].as_str().unwrap(),
        "{name}"
    );
    let system_ids: Vec<String> = header
        .system_ledgers
        .iter()
        .flat_map(|ledger| ledger.tx_ids.iter().map(|id| hex(&id.0)))
        .collect();
    let expected_ids: Vec<String> = record["system_tx_ids"]
        .as_array()
        .expect("system ids")
        .iter()
        .map(|id| id.as_str().expect("id").to_owned())
        .collect();
    assert_eq!(system_ids, expected_ids, "{name}");
    assert_header_ledgers(header, record, name);
    let chunk = header.poa.chunk.as_ref().expect("chunk");
    assert_eq!(
        hex(&chunk.0),
        record["chunk_hex"].as_str().unwrap(),
        "{name}"
    );
    assert_v1_signing(header, record, chain_id, name);
}

fn assert_header_ledgers(header: &IrysBlockHeader, record: &Value, name: &str) {
    let ledgers = record["data_ledgers"].as_array().expect("ledgers");
    assert_eq!(header.data_ledgers.len(), ledgers.len(), "{name}");
    for (ledger, expected) in header.data_ledgers.iter().zip(ledgers) {
        assert_eq!(
            u64::from(ledger.ledger_id),
            expected["ledger_id"].as_u64().unwrap()
        );
        assert_eq!(ledger.expires, expected["expires"].as_u64());
        assert_eq!(
            ledger.required_proof_count.map(u64::from),
            expected["required_proof_count"].as_u64()
        );
        assert_eq!(
            ledger.proofs.is_some(),
            expected["proofs_present"].as_bool().unwrap()
        );
        assert_eq!(
            ledger.tx_ids.len(),
            usize::try_from(expected["tx_count"].as_u64().unwrap()).unwrap()
        );
    }
}

fn assert_v1_signing(header: &IrysBlockHeader, record: &Value, chain_id: u64, name: &str) {
    let IrysBlockHeader::V1(body) = header else {
        panic!("{name} is not version 1");
    };
    assert_eq!(
        hex(&body.signing_preimage()),
        record["signing_preimage_hex"].as_str().unwrap(),
        "{name} signing bytes"
    );
    assert_eq!(
        hex(&header.signing_digest(chain_id)),
        record["signing_digest"].as_str().unwrap(),
        "{name} digest"
    );
    assert!(header.is_signature_valid(chain_id), "{name} signature");
    let json = serde_json::to_string(header).expect("json");
    assert_eq!(
        hex(&irys_types::hash_sha256(json.as_bytes())),
        record["json_sha256"].as_str().unwrap(),
        "{name} json"
    );
}

fn assert_commitment(commitment: &CommitmentTransaction, record: &Value) {
    assert_eq!(
        u64::from(commitment.version()),
        record["version"].as_u64().unwrap()
    );
    assert_eq!(hex(&commitment.id().0), record["id"].as_str().unwrap());
    assert_eq!(
        hex(commitment.signer().0.as_slice()),
        record["signer"].as_str().unwrap()
    );
    assert_eq!(commitment.fee(), record["fee"].as_u64().unwrap());
    assert_eq!(
        commitment.value().to_string(),
        record["value"].as_str().unwrap()
    );
    let (kind, anchor) = match commitment {
        CommitmentTransaction::V1(inner) => (
            format!("{:?}", inner.tx.commitment_type),
            hex(&inner.tx.anchor.0),
        ),
        CommitmentTransaction::V2(inner) => (
            format!("{:?}", inner.tx.commitment_type),
            hex(&inner.tx.anchor.0),
        ),
    };
    assert_eq!(kind, record["kind"].as_str().unwrap());
    assert_eq!(anchor, record["anchor"].as_str().unwrap());
    let mut preimage = Vec::new();
    commitment.encode_for_signing(&mut preimage);
    assert_eq!(
        hex(&preimage),
        record["signing_preimage_hex"].as_str().unwrap()
    );
    assert_eq!(
        hex(&commitment.signature_hash()),
        record["signing_digest"].as_str().unwrap()
    );
    assert!(commitment.is_signature_valid());
    let json = serde_json::to_string(commitment).expect("json");
    assert_eq!(
        hex(&irys_types::hash_sha256(json.as_bytes())),
        record["json_sha256"].as_str().unwrap()
    );
}

#[test]
fn compact_db_mainnet_502_flat_proof_row_is_refused() -> eyre::Result<()> {
    let doc = capture();
    let flat = &doc["flat_proof_not_seeded"];
    let hash = hash32(flat["block_hash"].as_str().expect("hash"));
    let value = unhex(flat["value_hex"].as_str().expect("value"));
    let chunk = unhex(flat["chunk_hex"].as_str().expect("chunk"));
    assert!(crate::compact_row::legacy_header_has_ingress_proofs(
        &value
    )?);
    let decode_error = crate::compact_row::decode_block(&value).expect_err("grouped reader");
    assert_eq!(decode_error.reason, "trailing bytes");

    let key = unhex(flat["key_hex"].as_str().expect("key"));
    let consensus_dir = TempDirBuilder::new().build();
    let cache_dir = TempDirBuilder::new().build();
    let (consensus, cache) = open_pair(consensus_dir.path(), cache_dir.path());
    put_v4_rows(
        &consensus,
        &cache,
        &[(key.clone(), value.clone(), chunk)],
        &[],
    )?;
    let error = ensure_db_version_compatible(&consensus, &cache).expect_err("flat proof");
    assert_eq!(
        error.downcast_ref::<DatabaseMigrationError>(),
        Some(&DatabaseMigrationError::BlockHeadersWithIngressProofV1)
    );
    assert_eq!(stamp(&consensus), Some(u32::from(DatabaseVersion::V4)));
    assert_eq!(
        raw_value_by_bytes::<IrysBlockHeaders>(&consensus, &key),
        value
    );
    Ok(())
}
