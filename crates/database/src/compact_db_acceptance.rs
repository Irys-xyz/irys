//! Acceptance checks for the V8 dual reader.

use crate::compact_row::{
    bind_block, bind_data_tx, decode_block, decode_data_tx, encode_block, encode_data_tx,
};
use crate::db::IrysDatabaseExt as _;
use crate::db_cache::CachedDataRoot;
use crate::legacy_row_fixtures::{cache_row, data_tx, frozen_rows, hash32};
use crate::metadata::MetadataKey;
use crate::migration::{
    DatabaseMigrationError, ensure_db_version_compatible, validate_v7_consensus_rows,
};
use crate::reth_db::mdbx::DatabaseArguments;
use crate::reth_db::transaction::{DbTx as _, DbTxMut as _};
use crate::reth_db::{Database as _, DatabaseEnv};
use crate::tables::{
    CacheMetadata, CacheTables, CachedDataRoots, CompactIrysBlockHeader, ConsensusTables,
    IrysBlockHeaders, Metadata,
};
use crate::{IrysDatabaseArgs as _, insert_block_header, open_or_create_db};
use irys_testing_utils::utils::TempDirBuilder;
use irys_types::{
    BoundedFee, Compact, DataCommitment, DataTransactionLedger, DatabaseVersion, H256, H256List,
    IrysBlockHeader, IrysBlockHeaderV1, U256,
};
use reth_db_api::tables::{RawKey, RawTable, RawValue};
use rstest::rstest;

struct DbPair {
    consensus: DatabaseEnv,
    cache: DatabaseEnv,
    _dirs: (
        irys_testing_utils::utils::tempfile::TempDir,
        irys_testing_utils::utils::tempfile::TempDir,
    ),
}

impl DbPair {
    fn open() -> Self {
        let (c_dir, k_dir) = (TempDirBuilder::new().build(), TempDirBuilder::new().build());
        let args = || DatabaseArguments::irys_testing().expect("testing args");
        Self {
            consensus: open_or_create_db(c_dir.path(), ConsensusTables::ALL, args()).unwrap(),
            cache: open_or_create_db(k_dir.path(), CacheTables::ALL, args()).unwrap(),
            _dirs: (c_dir, k_dir),
        }
    }

    fn stamp(&self, c: DatabaseVersion, k: DatabaseVersion) {
        self.consensus
            .update_eyre(|tx| Ok(crate::set_database_schema_version(tx, c)?))
            .unwrap();
        self.cache
            .update_eyre(|tx| Ok(crate::set_cache_database_schema_version(tx, k)?))
            .unwrap();
    }

    fn stamps(&self) -> (Option<u32>, Option<u32>) {
        (
            crate::database_schema_version(&mut self.consensus.tx().unwrap()).unwrap(),
            crate::cache_database_schema_version(&mut self.cache.tx().unwrap()).unwrap(),
        )
    }
}

fn put_raw<T: reth_db::table::Table<Key: Clone>>(db: &DatabaseEnv, key: T::Key, bytes: Vec<u8>) {
    db.update_eyre(|tx| Ok(tx.put::<RawTable<T>>(RawKey::new(key), RawValue::from_vec(bytes))?))
        .unwrap();
}

fn get_raw<T: reth_db::table::Table<Key: Clone>>(db: &DatabaseEnv, key: T::Key) -> Vec<u8> {
    db.view_eyre(|tx| {
        Ok(tx
            .get::<RawTable<T>>(RawKey::new(key))?
            .expect("raw row")
            .into_value())
    })
    .unwrap()
}

#[test]
fn compact_db_version_constants_key_binding_and_future_stamp() {
    assert_eq!(
        (
            DatabaseVersion::CURRENT,
            u32::from(DatabaseVersion::CURRENT)
        ),
        (DatabaseVersion::V8, 8)
    );
    assert_eq!(
        (DatabaseVersion::from_u32(8), DatabaseVersion::from_u32(9)),
        (Some(DatabaseVersion::V8), None)
    );

    let header = IrysBlockHeader::default();
    let wrong = H256::repeat_byte(1);
    assert_ne!(header.block_hash, wrong);
    assert!(CompactIrysBlockHeader::for_key(header, wrong).is_err());

    let pair = DbPair::open();
    pair.consensus
        .update_eyre(|tx| {
            Ok(tx.put::<Metadata>(MetadataKey::DBSchemaVersion, 9_u32.to_le_bytes().to_vec())?)
        })
        .unwrap();
    let err = ensure_db_version_compatible(&pair.consensus, &pair.cache).expect_err("stamp 9");
    assert!(err.to_string().contains("newer than this binary"), "{err}");
    assert_eq!(pair.stamps().0, Some(9));
}

#[test]
fn compact_db_v7_legacy_bytes_stay_and_a_new_row_uses_the_tag() -> eyre::Result<()> {
    let pair = DbPair::open();
    let mut legacy = IrysBlockHeader::new_mock_header();
    legacy.block_hash = H256::repeat_byte(0x11);
    let mut legacy_bytes = Vec::new();
    Compact::to_compact(&legacy, &mut legacy_bytes);
    assert_eq!(legacy_bytes[0] & 0x80, 0);
    put_raw::<IrysBlockHeaders>(&pair.consensus, legacy.block_hash, legacy_bytes.clone());
    pair.stamp(DatabaseVersion::V7, DatabaseVersion::V7);

    let current = Some(u32::from(DatabaseVersion::CURRENT));
    for _ in 0..2 {
        ensure_db_version_compatible(&pair.consensus, &pair.cache)?;
        assert_eq!(
            get_raw::<IrysBlockHeaders>(&pair.consensus, legacy.block_hash),
            legacy_bytes
        );
        assert_eq!(pair.stamps(), (current, current));
    }

    let mut fresh = IrysBlockHeader::new_mock_header();
    fresh.block_hash = H256::repeat_byte(0x22);
    pair.consensus
        .update_eyre(|tx| insert_block_header(tx, &fresh))?;
    assert_eq!(
        get_raw::<IrysBlockHeaders>(&pair.consensus, fresh.block_hash)[0] & 0x80,
        0x80
    );
    assert_eq!(
        get_raw::<IrysBlockHeaders>(&pair.consensus, legacy.block_hash),
        legacy_bytes
    );
    let read = pair.consensus.view_eyre(|tx| {
        Ok((
            crate::block_header_by_hash(tx, &legacy.block_hash, false)?
                .expect("legacy")
                .block_hash,
            crate::block_header_by_hash(tx, &fresh.block_hash, false)?
                .expect("fresh")
                .block_hash,
        ))
    })?;
    assert_eq!(read, (legacy.block_hash, fresh.block_hash));
    Ok(())
}

#[rstest]
#[case::new_tag(0)]
#[case::id_mismatch(1)]
#[case::v1_proof_header(2)]
fn compact_db_v7_invalid_blocks_keep_stamps_and_bytes(#[case] kind: u8) {
    let (key, bytes, reason, check_direct) = match kind {
        0 => {
            let mut h = IrysBlockHeader::new_mock_header();
            h.block_hash = H256::repeat_byte(0x31);
            let bytes = encode_block(&h);
            assert_eq!(bytes[0] & 0x80, 0x80);
            (h.block_hash, bytes, "new storage tag", false)
        }
        1 => (
            H256::repeat_byte(0x41),
            frozen_rows()["header_v1_default"].clone(),
            "id mismatch",
            false,
        ),
        _ => {
            let fixture = include_bytes!("../fixtures/v5_publish_v1_proof_header.bin");
            let reason = decode_block(fixture)
                .expect_err("version-1 proof header must not decode")
                .reason;
            (H256::repeat_byte(0x51), fixture.to_vec(), reason, true)
        }
    };

    let pair = DbPair::open();
    put_raw::<IrysBlockHeaders>(&pair.consensus, key, bytes.clone());
    pair.stamp(DatabaseVersion::V7, DatabaseVersion::V7);

    let expected = DatabaseMigrationError::StoredRowRejected {
        table: "IrysBlockHeaders",
        key,
        reason,
    };
    let err = ensure_db_version_compatible(&pair.consensus, &pair.cache).expect_err(reason);
    assert_eq!(
        err.downcast_ref::<DatabaseMigrationError>(),
        Some(&expected)
    );
    assert_eq!(get_raw::<IrysBlockHeaders>(&pair.consensus, key), bytes);
    let v7 = Some(u32::from(DatabaseVersion::V7));
    assert_eq!(pair.stamps(), (v7, v7));
    if check_direct {
        assert_eq!(
            validate_v7_consensus_rows(&pair.consensus)
                .expect_err("direct")
                .downcast_ref::<DatabaseMigrationError>(),
            Some(&expected)
        );
    }
}

#[test]
fn compact_db_consensus_v8_clears_a_pre_v7_cache_and_keeps_a_v7_cache() -> eyre::Result<()> {
    let current = Some(u32::from(DatabaseVersion::CURRENT));
    for version in [DatabaseVersion::V5, DatabaseVersion::V6] {
        let pair = DbPair::open();
        pair.stamp(DatabaseVersion::CURRENT, version);
        pair.cache.update_eyre(|tx| {
            tx.put::<CachedDataRoots>(DataCommitment(hash32(0x61)), CachedDataRoot::default())?;
            tx.put::<CacheMetadata>(MetadataKey::IngressProofSweepCursor, vec![0xAB_u8; 16])?;
            Ok(())
        })?;
        ensure_db_version_compatible(&pair.consensus, &pair.cache)?;
        assert_eq!(
            pair.cache.tx()?.entries::<CachedDataRoots>()?,
            0,
            "{version:?}"
        );
        assert_eq!(
            pair.cache
                .tx()?
                .get::<CacheMetadata>(MetadataKey::IngressProofSweepCursor)?,
            None,
            "{version:?}"
        );
        assert_eq!(pair.stamps().1, current);
    }

    let pair = DbPair::open();
    pair.stamp(DatabaseVersion::CURRENT, DatabaseVersion::V7);
    let root = cache_row(Some(99));
    let key = DataCommitment(hash32(0x62));
    let mut bytes = Vec::new();
    Compact::to_compact(&root, &mut bytes);
    assert_eq!(bytes[1] & 0x80, 0);
    put_raw::<CachedDataRoots>(&pair.cache, key, bytes.clone());
    pair.cache.update_eyre(|tx| {
        Ok(tx.put::<CacheMetadata>(MetadataKey::IngressProofSweepCursor, vec![0xCD_u8; 12])?)
    })?;

    for _ in 0..2 {
        ensure_db_version_compatible(&pair.consensus, &pair.cache)?;
        assert_eq!(get_raw::<CachedDataRoots>(&pair.cache, key), bytes);
        assert_eq!(
            pair.cache
                .tx()?
                .get::<CacheMetadata>(MetadataKey::IngressProofSweepCursor)?,
            None
        );
        assert_eq!(
            pair.cache.tx()?.get::<CachedDataRoots>(key)?,
            Some(root.clone())
        );
        assert_eq!(pair.stamps().1, current);
    }
    Ok(())
}

#[test]
fn compact_db_term_fee_word_lengths_and_hash_list_boundaries_round_trip() {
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
        let bytes = encode_data_tx(&tx);
        let bound = bind_data_tx(decode_data_tx(&bytes).expect("decode"), tx.id).expect("bind");
        assert!(
            bound.eq_tx(&tx) && encode_data_tx(&bound) == bytes,
            "len {len}"
        );
    }

    for count in [127_usize, 128, 16_383, 16_384, 719_900] {
        let ids = (0..count)
            .map(|i| H256::from_low_u64_be(u64::try_from(i).unwrap_or(u64::MAX)))
            .collect();
        let header = IrysBlockHeader::V1(IrysBlockHeaderV1 {
            block_hash: hash32(0xA0),
            data_ledgers: vec![DataTransactionLedger {
                ledger_id: 1,
                tx_root: hash32(0xA1),
                tx_ids: H256List(ids),
                ..Default::default()
            }],
            ..Default::default()
        });
        let bytes = encode_block(&header);
        let bound =
            bind_block(decode_block(&bytes).expect("decode"), header.block_hash).expect("bind");
        assert_eq!((&bound, encode_block(&bound)), (&header, bytes), "{count}");
    }
}
