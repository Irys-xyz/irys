//! A cold header read from a store that holds release rows and a new row.

use std::sync::{Arc, RwLock};

use irys_actors::block_tree_service::get_block_header;
use irys_database::db::IrysDatabaseExt as _;
use irys_database::mainnet_502_rows::put_v4_rows;
use irys_database::reth_db::mdbx::DatabaseArguments;
use irys_database::tables::{CacheTables, ConsensusTables};
use irys_database::{
    DatabaseProvider, DatabaseProviderTestExt as _, IrysDatabaseArgs as _, commitment_tx_by_txid,
    insert_block_header, open_or_create_db,
};
use irys_domain::{BlockTree, BlockTreeReadGuard};
use irys_testing_utils::IrysBlockHeaderTestExt as _;
use irys_testing_utils::utils::TempDirBuilder;
use irys_types::{
    Base64, ConsensusConfig, H256, IrysBlockHeader, IrysTransactionCommon as _, hash_sha256,
};
use serde_json::Value;

fn capture() -> Value {
    serde_json::from_str(irys_database::mainnet_502_rows::json()).expect("release rows")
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
    H256(unhex(text).try_into().expect("32 bytes"))
}

#[test]
fn compact_db_mainnet_502_cold_gossip_read_sees_legacy_and_new_rows() -> eyre::Result<()> {
    let doc = capture();
    let chain_id = doc["chain_id"].as_u64().expect("chain id");
    let headers: Vec<(Vec<u8>, Vec<u8>, Vec<u8>)> = doc["headers"]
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
        .collect();
    let commitments: Vec<(Vec<u8>, Vec<u8>)> = doc["commitments"]
        .as_array()
        .expect("commitments")
        .iter()
        .map(|commitment| {
            (
                unhex(commitment["key_hex"].as_str().expect("key")),
                unhex(commitment["value_hex"].as_str().expect("value")),
            )
        })
        .collect();

    let consensus_dir = TempDirBuilder::new().build();
    let cache_dir = TempDirBuilder::new().build();
    {
        let consensus = open_or_create_db(
            consensus_dir.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing()?,
        )?;
        let cache = open_or_create_db(
            cache_dir.path(),
            CacheTables::ALL,
            DatabaseArguments::irys_testing()?,
        )?;
        put_v4_rows(&consensus, &cache, &headers, &commitments)?;
    }

    let db = DatabaseProvider::for_testing(consensus_dir.path(), cache_dir.path())?;
    let mut memory = IrysBlockHeader::new_mock_header();
    memory.height = 1;
    memory.test_sign();
    let tree = BlockTreeReadGuard::new(Arc::new(RwLock::new(BlockTree::new(
        &memory,
        ConsensusConfig::testing(),
    ))));

    for record in doc["headers"].as_array().expect("headers") {
        let hash = hash32(record["block_hash"].as_str().expect("hash"));
        assert!(tree.read().get_block(&hash).is_none());
        let header = get_block_header(&tree, &db, hash, true)?.expect("cold header");
        assert_eq!(header.block_hash, hash);
        assert_eq!(
            hex(&header.poa.chunk.as_ref().expect("chunk").0),
            record["chunk_hex"].as_str().unwrap()
        );
        assert_eq!(
            hex(&header.signing_digest(chain_id)),
            record["signing_digest"].as_str().unwrap()
        );
        assert!(header.is_signature_valid(chain_id));
    }

    let commitment_id = hash32(doc["commitments"][0]["id"].as_str().expect("id"));
    let commitment = db
        .view_eyre(|tx| commitment_tx_by_txid(tx, &commitment_id))?
        .expect("commitment");
    assert!(commitment.is_signature_valid());
    assert_eq!(commitment.id(), commitment_id);

    let chunk = b"v8 mixed store chunk".to_vec();
    let mut fresh = IrysBlockHeader::new_mock_header();
    fresh.height = 9;
    fresh.chunk_hash = H256(hash_sha256(&chunk));
    fresh.poa.chunk = Some(Base64(chunk.clone()));
    fresh.test_sign();
    assert!(tree.read().get_block(&fresh.block_hash).is_none());
    db.update_eyre(|tx| insert_block_header(tx, &fresh))?;
    let read = get_block_header(&tree, &db, fresh.block_hash, true)?.expect("new header");
    assert_eq!(read.block_hash, fresh.block_hash);
    assert_eq!(read.poa.chunk.as_ref().expect("new chunk").0, chunk);
    assert!(read.is_signature_valid(chain_id));

    let legacy_hash = hash32(doc["headers"][0]["block_hash"].as_str().expect("hash"));
    let legacy = get_block_header(&tree, &db, legacy_hash, true)?.expect("legacy still present");
    assert_eq!(
        hex(&legacy.poa.chunk.as_ref().expect("legacy chunk").0),
        doc["headers"][0]["chunk_hex"].as_str().unwrap()
    );
    Ok(())
}
