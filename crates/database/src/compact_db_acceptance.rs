//! Acceptance checks for the V8 dual reader.

use crate::compact_row::{
    bind_block, bind_data_tx, decode_block, decode_data_tx, encode_block, encode_data_tx,
};
use crate::db::IrysDatabaseExt as _;
use crate::legacy_row_fixtures::{data_tx, frozen_rows, hash32};
use crate::migration::{
    DatabaseMigrationError, ensure_db_version_compatible, validate_v7_consensus_rows,
};
use crate::reth_db::mdbx::DatabaseArguments;
use crate::reth_db::transaction::{DbTx as _, DbTxMut as _};
use crate::reth_db::{Database as _, DatabaseEnv};
use crate::tables::{CacheTables, ConsensusTables, IrysBlockHeaders};
use crate::{IrysDatabaseArgs as _, insert_block_header, open_or_create_db};
use irys_testing_utils::utils::TempDirBuilder;
use irys_types::{
    BoundedFee, Compact, DataCommitment, DataTransactionLedger, DatabaseVersion, H256, H256List,
    IrysBlockHeader, IrysBlockHeaderV1, U256,
};
use reth_db_api::tables::{RawKey, RawTable, RawValue};

fn open_dbs() -> (
    irys_testing_utils::utils::tempfile::TempDir,
    DatabaseEnv,
    irys_testing_utils::utils::tempfile::TempDir,
    DatabaseEnv,
) {
    let consensus_dir = TempDirBuilder::new().build();
    let consensus = open_or_create_db(
        consensus_dir.path(),
        ConsensusTables::ALL,
        DatabaseArguments::irys_testing().expect("testing args"),
    )
    .expect("consensus");
    let cache_dir = TempDirBuilder::new().build();
    let cache = open_or_create_db(
        cache_dir.path(),
        CacheTables::ALL,
        DatabaseArguments::irys_testing().expect("testing args"),
    )
    .expect("cache");
    (consensus_dir, consensus, cache_dir, cache)
}

fn stamp(db: &DatabaseEnv, version: DatabaseVersion) {
    db.update_eyre(|tx| {
        crate::set_database_schema_version(tx, version)?;
        Ok(())
    })
    .expect("stamp consensus");
}

fn stamp_cache(db: &DatabaseEnv, version: DatabaseVersion) {
    db.update_eyre(|tx| {
        crate::set_cache_database_schema_version(tx, version)?;
        Ok(())
    })
    .expect("stamp cache");
}

fn put_raw_block(db: &DatabaseEnv, hash: H256, bytes: Vec<u8>) {
    db.update_eyre(|tx| {
        tx.put::<RawTable<IrysBlockHeaders>>(RawKey::new(hash), RawValue::from_vec(bytes))?;
        Ok(())
    })
    .expect("put raw block");
}

fn raw_block(db: &DatabaseEnv, hash: H256) -> Vec<u8> {
    db.view_eyre(|tx| {
        Ok(tx
            .get::<RawTable<IrysBlockHeaders>>(RawKey::new(hash))?
            .expect("block row")
            .into_value())
    })
    .expect("read raw block")
}

fn consensus_stamp(db: &DatabaseEnv) -> Option<u32> {
    let mut tx = db.tx().expect("tx");
    crate::database_schema_version(&mut tx).expect("stamp")
}

fn cache_stamp(db: &DatabaseEnv) -> Option<u32> {
    let mut tx = db.tx().expect("tx");
    crate::cache_database_schema_version(&mut tx).expect("cache stamp")
}

#[test]
fn compact_db_current_is_v8_and_a_future_stamp_is_unknown() {
    assert_eq!(DatabaseVersion::CURRENT, DatabaseVersion::V8);
    assert_eq!(u32::from(DatabaseVersion::CURRENT), 8);
    assert_eq!(DatabaseVersion::from_u32(8), Some(DatabaseVersion::V8));
    assert_eq!(DatabaseVersion::from_u32(9), None);
}

#[test]
fn compact_db_for_key_rejects_a_different_block_hash() {
    let header = IrysBlockHeader::default();
    let wrong = H256::repeat_byte(1);
    assert_ne!(header.block_hash, wrong);
    assert!(crate::tables::CompactIrysBlockHeader::for_key(header, wrong).is_err());
}

#[test]
fn compact_db_v7_legacy_bytes_stay_and_a_new_row_uses_the_tag() -> eyre::Result<()> {
    let (_consensus_dir, consensus, _cache_dir, cache) = open_dbs();
    let mut legacy = IrysBlockHeader::new_mock_header();
    legacy.block_hash = H256::repeat_byte(0x11);
    let mut legacy_bytes = Vec::new();
    Compact::to_compact(&legacy, &mut legacy_bytes);
    assert_eq!(legacy_bytes[0] & 0x80, 0);
    put_raw_block(&consensus, legacy.block_hash, legacy_bytes.clone());
    stamp(&consensus, DatabaseVersion::V7);
    stamp_cache(&cache, DatabaseVersion::V7);

    ensure_db_version_compatible(&consensus, &cache)?;
    assert_eq!(raw_block(&consensus, legacy.block_hash), legacy_bytes);
    assert_eq!(
        consensus_stamp(&consensus),
        Some(u32::from(DatabaseVersion::CURRENT))
    );
    assert_eq!(
        cache_stamp(&cache),
        Some(u32::from(DatabaseVersion::CURRENT))
    );

    ensure_db_version_compatible(&consensus, &cache)?;
    assert_eq!(raw_block(&consensus, legacy.block_hash), legacy_bytes);
    assert_eq!(
        consensus
            .view_eyre(|tx| { crate::block_header_by_hash(tx, &legacy.block_hash, false) })?
            .as_ref()
            .map(|header| header.block_hash),
        Some(legacy.block_hash)
    );

    let mut fresh = IrysBlockHeader::new_mock_header();
    fresh.block_hash = H256::repeat_byte(0x22);
    consensus.update_eyre(|tx| insert_block_header(tx, &fresh))?;
    let fresh_bytes = raw_block(&consensus, fresh.block_hash);
    assert_eq!(fresh_bytes[0] & 0x80, 0x80);
    assert_eq!(raw_block(&consensus, legacy.block_hash), legacy_bytes);
    let read = consensus.view_eyre(|tx| {
        Ok((
            crate::block_header_by_hash(tx, &legacy.block_hash, false)?.expect("legacy"),
            crate::block_header_by_hash(tx, &fresh.block_hash, false)?.expect("fresh"),
        ))
    })?;
    assert_eq!(read.0.block_hash, legacy.block_hash);
    assert_eq!(read.1.block_hash, fresh.block_hash);
    Ok(())
}

#[test]
fn compact_db_v7_new_tag_keeps_the_stamp_and_the_bytes() {
    let (_consensus_dir, consensus, _cache_dir, cache) = open_dbs();
    let mut header = IrysBlockHeader::new_mock_header();
    header.block_hash = H256::repeat_byte(0x31);
    let bytes = encode_block(&header).expect("encode");
    assert_eq!(bytes[0] & 0x80, 0x80);
    put_raw_block(&consensus, header.block_hash, bytes.clone());
    stamp(&consensus, DatabaseVersion::V7);
    stamp_cache(&cache, DatabaseVersion::V7);

    let error = ensure_db_version_compatible(&consensus, &cache).expect_err("new tag");
    assert_eq!(
        error.downcast_ref::<DatabaseMigrationError>(),
        Some(&DatabaseMigrationError::StoredRowRejected {
            table: "IrysBlockHeaders",
            key: header.block_hash,
            reason: "new storage tag",
        })
    );
    assert_eq!(raw_block(&consensus, header.block_hash), bytes);
    assert_eq!(
        consensus_stamp(&consensus),
        Some(u32::from(DatabaseVersion::V7))
    );
    assert_eq!(cache_stamp(&cache), Some(u32::from(DatabaseVersion::V7)));
}

#[test]
fn compact_db_v7_id_mismatch_keeps_the_stamp_and_the_bytes() {
    let (_consensus_dir, consensus, _cache_dir, cache) = open_dbs();
    let rows = frozen_rows();
    let bytes = rows["header_v1_default"].clone();
    let key = H256::repeat_byte(0x41);
    put_raw_block(&consensus, key, bytes.clone());
    stamp(&consensus, DatabaseVersion::V7);
    stamp_cache(&cache, DatabaseVersion::V7);

    let error = ensure_db_version_compatible(&consensus, &cache).expect_err("id mismatch");
    assert_eq!(
        error.downcast_ref::<DatabaseMigrationError>(),
        Some(&DatabaseMigrationError::StoredRowRejected {
            table: "IrysBlockHeaders",
            key,
            reason: "id mismatch",
        })
    );
    assert_eq!(raw_block(&consensus, key), bytes);
    assert_eq!(
        consensus_stamp(&consensus),
        Some(u32::from(DatabaseVersion::V7))
    );
}

#[test]
fn compact_db_v7_version_one_proof_header_does_not_decode() {
    let fixture = include_bytes!("../fixtures/v5_publish_v1_proof_header.bin");
    assert!(
        decode_block(fixture).is_err(),
        "a version-1 proof header must not decode"
    );
    let (_consensus_dir, consensus, _cache_dir, cache) = open_dbs();
    let key = H256::repeat_byte(0x51);
    put_raw_block(&consensus, key, fixture.to_vec());
    stamp(&consensus, DatabaseVersion::V7);
    stamp_cache(&cache, DatabaseVersion::V7);
    let reason = decode_block(fixture).expect_err("fixture").reason;
    let error = ensure_db_version_compatible(&consensus, &cache).expect_err("v1 proof header");
    assert_eq!(
        error.downcast_ref::<DatabaseMigrationError>(),
        Some(&DatabaseMigrationError::StoredRowRejected {
            table: "IrysBlockHeaders",
            key,
            reason,
        })
    );
    assert_eq!(raw_block(&consensus, key), fixture);
    assert_eq!(
        consensus_stamp(&consensus),
        Some(u32::from(DatabaseVersion::V7))
    );
    // The direct check reports the same refusal.
    let direct = validate_v7_consensus_rows(&consensus).expect_err("direct");
    assert_eq!(
        direct.downcast_ref::<DatabaseMigrationError>(),
        Some(&DatabaseMigrationError::StoredRowRejected {
            table: "IrysBlockHeaders",
            key,
            reason,
        })
    );
}

#[test]
fn compact_db_future_stamp_on_an_empty_table_is_refused() {
    let (_consensus_dir, consensus, _cache_dir, cache) = open_dbs();
    consensus
        .update_eyre(|tx| {
            tx.put::<crate::tables::Metadata>(
                crate::metadata::MetadataKey::DBSchemaVersion,
                9_u32.to_le_bytes().to_vec(),
            )?;
            Ok(())
        })
        .expect("stamp 9");
    let error = ensure_db_version_compatible(&consensus, &cache).expect_err("stamp 9");
    assert!(
        error.to_string().contains("newer than this binary"),
        "{error}"
    );
    assert_eq!(consensus_stamp(&consensus), Some(9));
}

#[test]
fn compact_db_consensus_v8_clears_a_pre_v7_cache_and_keeps_a_v7_cache() -> eyre::Result<()> {
    use crate::db_cache::CachedDataRoot;
    use crate::metadata::MetadataKey;
    use crate::tables::{CacheMetadata, CachedDataRoots};

    for version in [DatabaseVersion::V5, DatabaseVersion::V6] {
        let (_consensus_dir, consensus, _cache_dir, cache) = open_dbs();
        stamp(&consensus, DatabaseVersion::CURRENT);
        let cursor = vec![0xAB_u8; 16];
        let key = DataCommitment(hash32(0x61));
        cache.update_eyre(|tx| {
            crate::set_cache_database_schema_version(tx, version)?;
            tx.put::<CachedDataRoots>(key, CachedDataRoot::default())?;
            tx.put::<CacheMetadata>(MetadataKey::IngressProofSweepCursor, cursor.clone())?;
            Ok(())
        })?;
        ensure_db_version_compatible(&consensus, &cache)?;
        assert_eq!(cache.tx()?.entries::<CachedDataRoots>()?, 0, "{version:?}");
        assert_eq!(
            cache
                .tx()?
                .get::<CacheMetadata>(MetadataKey::IngressProofSweepCursor)?,
            None,
            "{version:?}"
        );
        assert_eq!(
            cache_stamp(&cache),
            Some(u32::from(DatabaseVersion::CURRENT))
        );
    }

    let (_consensus_dir, consensus, _cache_dir, cache) = open_dbs();
    stamp(&consensus, DatabaseVersion::CURRENT);
    let root = crate::legacy_row_fixtures::cache_row(Some(99));
    let key = DataCommitment(hash32(0x62));
    let mut bytes = Vec::new();
    Compact::to_compact(&root, &mut bytes);
    assert_eq!(bytes[1] & 0x80, 0);
    let cursor = vec![0xCD_u8; 12];
    cache.update_eyre(|tx| {
        crate::set_cache_database_schema_version(tx, DatabaseVersion::V7)?;
        tx.put::<RawTable<CachedDataRoots>>(RawKey::new(key), RawValue::from_vec(bytes.clone()))?;
        tx.put::<CacheMetadata>(MetadataKey::IngressProofSweepCursor, cursor.clone())?;
        Ok(())
    })?;
    ensure_db_version_compatible(&consensus, &cache)?;
    let stored = cache.view_eyre(|tx| {
        Ok(tx
            .get::<RawTable<CachedDataRoots>>(RawKey::new(key))?
            .expect("cache row")
            .into_value())
    })?;
    assert_eq!(stored, bytes);
    assert_eq!(
        cache
            .tx()?
            .get::<CacheMetadata>(MetadataKey::IngressProofSweepCursor)?,
        Some(cursor)
    );
    assert_eq!(
        cache.view_eyre(|tx| Ok(tx.get::<CachedDataRoots>(key)?))?,
        Some(root)
    );
    assert_eq!(
        cache_stamp(&cache),
        Some(u32::from(DatabaseVersion::CURRENT))
    );
    ensure_db_version_compatible(&consensus, &cache)?;
    assert_eq!(
        cache.view_eyre(|tx| {
            Ok(tx
                .get::<RawTable<CachedDataRoots>>(RawKey::new(key))?
                .expect("cache row")
                .into_value())
        })?,
        bytes
    );
    Ok(())
}

#[test]
fn compact_db_term_fee_word_lengths_round_trip() {
    // 0 through 32 is every width the new word codec accepts.
    for len in 0..=32 {
        let mut be = [0_u8; 32];
        if len > 0 {
            be[32 - len] = 0x01;
            if len > 1 {
                be[31] = 0x7F;
            }
        }
        let tx = data_tx(None, BoundedFee::from(U256::from_be_bytes(be)));
        let bytes = encode_data_tx(&tx).expect("encode");
        let bound = bind_data_tx(decode_data_tx(&bytes).expect("decode"), tx.id).expect("bind");
        assert!(bound.eq_tx(&tx), "len {len}");
        assert_eq!(
            encode_data_tx(&bound).expect("re-encode"),
            bytes,
            "len {len}"
        );
    }
}

#[test]
fn compact_db_hash_list_boundaries_round_trip() {
    for count in [127_usize, 128, 16_383, 16_384, 719_900] {
        let ids = (0..count)
            .map(|index| {
                let mut bytes = [0_u8; 32];
                bytes[24..]
                    .copy_from_slice(&u64::try_from(index).unwrap_or(u64::MAX).to_be_bytes());
                H256::from(bytes)
            })
            .collect();
        let body = IrysBlockHeaderV1 {
            block_hash: hash32(0xA0),
            data_ledgers: vec![DataTransactionLedger {
                ledger_id: 1,
                tx_root: hash32(0xA1),
                tx_ids: H256List(ids),
                total_chunks: 0,
                expires: None,
                proofs: None,
                required_proof_count: None,
            }],
            ..Default::default()
        };
        let header = IrysBlockHeader::V1(body);
        let bytes = encode_block(&header).unwrap_or_else(|error| panic!("{count}: {error}"));
        let decoded = decode_block(&bytes).unwrap_or_else(|error| panic!("{count}: {error}"));
        let bound = bind_block(decoded, header.block_hash)
            .unwrap_or_else(|error| panic!("{count}: {error}"));
        assert_eq!(bound, header, "{count}");
        assert_eq!(encode_block(&bound).expect("re-encode"), bytes, "{count}");
    }
}
