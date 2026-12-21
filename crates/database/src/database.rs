use std::ops::RangeBounds;
use std::path::Path;

use irys_types::DbSyncMode;

use crate::db_cache::{
    CachedChunk, CachedChunkIndexEntry, CachedChunkIndexMetadata, CachedDataRoot,
    CachedIngressChunkRoot, CachedIngressChunkRootKey,
};
use crate::tables::{
    CacheMetadata, CachedChunks, CachedChunksIndex, CachedDataRoots, CachedIngressChunkRoots,
    CompactCachedIngressProof, CompactCommitment, CompactIrysBlockHeader, CompactLedgerIndexItem,
    CompactTxHeader, IngressProofSubKey, IngressProofs, IrysBlockHeaders, IrysBlockIndexItems,
    IrysBlockStreamEvents, IrysCommitments, IrysDataTxHeaders, IrysPoAChunks, Metadata,
    MigratedBlockHashes, PeerListItems,
};

use crate::DatabaseProvider;
use crate::db::{IrysDatabaseExt as _, IrysDupCursorExt};
use crate::metadata::MetadataKey;
use crate::reth_ext::IrysRethDatabaseEnvMetricsExt as _;
use crate::scoped_tx::{Cache, ScopedTxMut};
use irys_types::data_tree::{Geometry, chunk_key, verify_data_chunk};
use irys_types::ingress::CachedIngressProof;
use irys_types::irys::IrysSigner;
use irys_types::{
    BlockHash, BlockHeight, BlockIndexItem, CommitmentTransaction, DataCommitment, DataLedger,
    DataTransactionHeader, DataTransactionMetadata, DatabaseVersion, H256, IngressProof,
    IrysAddress, IrysBlockHeader, IrysPeerId, IrysTransactionId, LedgerIndexItem,
    MAX_STORED_INGRESS_PROOFS_PER_SIGNER, MEGABYTE, PeerListItem, TxChunkOffset, UnixTimestamp,
    UnpackedChunk, generate_signer_chunk_root,
};
use reth_db::TableSet;
use reth_db::cursor::DbDupCursorRO as _;
use reth_db::mdbx::init_db_for;
use reth_db::table::{Table, TableInfo};
use reth_db::transaction::DbTx;
use reth_db::transaction::DbTxMut;
use reth_db::{
    ClientVersion, DatabaseEnv, DatabaseError,
    cursor::*,
    mdbx::{DatabaseArguments, MaxReadTransactionDuration},
};
use std::collections::BTreeSet;
use tracing::{debug, warn};

/// Extension trait adding Irys preset constructors to [`DatabaseArguments`].
pub trait IrysDatabaseArgs {
    /// Default args with the given sync mode.
    ///
    /// Unbounded read transaction duration, 10 MB growth step, 20 MB shrink threshold.
    fn irys_default(sync_mode: DbSyncMode) -> eyre::Result<DatabaseArguments>;

    /// Default args with `UtterlyNoSync` — for tests only.
    fn irys_testing() -> eyre::Result<DatabaseArguments>;

    /// Cache-tuned args: larger growth/shrink thresholds (50 MB / 100 MB).
    fn irys_cache(sync_mode: DbSyncMode) -> eyre::Result<DatabaseArguments>;
}

#[cfg(test)]
mod compact_ingress_leaf_tests {
    use super::*;
    use crate::db::{DatabaseProviderCacheExt as _, DatabaseProviderTestExt as _};
    use crate::db_cache::CachedDataRoot;
    use irys_testing_utils::utils::TempDirBuilder;
    use irys_types::Base64;
    use irys_types::DataRoot;
    use irys_types::data_tree::Geometry;
    use irys_types::ingress::{generate_ingress_proof_from_root, verify_ingress_proof_range};
    use irys_types::irys::IrysSigner;

    fn open_test_db() -> eyre::Result<(tempfile::TempDir, DatabaseProvider)> {
        let dir = TempDirBuilder::new().build();
        let db = DatabaseProvider::for_testing(dir.path(), &dir.path().join("cache"))?;
        Ok((dir, db))
    }

    #[test]
    fn complete_leaves_require_every_position_and_signer() -> eyre::Result<()> {
        let (_dir, db) = open_test_db()?;
        let data_commitment = DataCommitment(H256::random());
        let address = IrysAddress::random();
        let other_address = IrysAddress::random();
        let hashes = [H256::random(), H256::random(), H256::random()];

        // Persist out of order and repeat an offset: exact keys make the
        // duplicate idempotent, but the missing middle position stays incomplete.
        db.update_cache_eyre(|tx| {
            store_signer_chunk_root(
                tx,
                data_commitment,
                address,
                TxChunkOffset::from(2),
                hashes[2],
            )?;
            store_signer_chunk_root(
                tx,
                data_commitment,
                address,
                TxChunkOffset::from(0),
                hashes[0],
            )?;
            store_signer_chunk_root(
                tx,
                data_commitment,
                address,
                TxChunkOffset::from(0),
                hashes[0],
            )?;
            Ok(())
        })?;
        db.view_cache_eyre(|tx| {
            assert!(
                complete_ingress_chunk_roots(tx.inner(), data_commitment, address, 71, 32)?
                    .is_none()
            );
            assert!(
                complete_ingress_chunk_roots(tx.inner(), data_commitment, other_address, 71, 32)?
                    .is_none(),
                "leaves from another signer must not receive completion credit"
            );
            Ok(())
        })?;

        db.update_cache_eyre(|tx| {
            store_signer_chunk_root(
                tx,
                data_commitment,
                address,
                TxChunkOffset::from(1),
                hashes[1],
            )?;
            Ok(())
        })?;
        db.view_cache_eyre(|tx| {
            assert_eq!(
                complete_ingress_chunk_roots(tx.inner(), data_commitment, address, 71, 32)?
                    .unwrap()
                    .into_iter()
                    .map(|root| root.signer_chunk_root)
                    .collect::<Vec<_>>(),
                hashes.to_vec()
            );
            Ok(())
        })?;

        let conflict = db.update_cache_eyre(|tx| {
            store_signer_chunk_root(
                tx,
                data_commitment,
                address,
                TxChunkOffset::from(1),
                H256::random(),
            )
            .map_err(eyre::Report::from)
        });
        assert!(
            conflict.is_err(),
            "a duplicate offset cannot change its hash"
        );
        Ok(())
    }

    /// The count is per signer and per root, and an invalid `data_size` is
    /// `false`, not an error.
    #[test]
    fn ingress_chunk_root_count_complete_needs_one_leaf_per_chunk() -> eyre::Result<()> {
        let (_dir, db) = open_test_db()?;
        let data_commitment = DataCommitment(H256::random());
        let signer = IrysAddress::random();
        let other_signer = IrysAddress::random();
        // Two 32-byte chunks.
        let complete = |tx: &_, address| {
            ingress_chunk_root_count_complete(tx, data_commitment, address, 64, 32)
        };

        db.update_cache_eyre(|tx| {
            assert!(!complete(tx.inner(), signer)?);
            store_signer_chunk_root(
                tx,
                data_commitment,
                signer,
                TxChunkOffset::from(0),
                H256::random(),
            )?;
            store_signer_chunk_root(
                tx,
                data_commitment,
                other_signer,
                TxChunkOffset::from(1),
                H256::random(),
            )?;
            assert!(
                !complete(tx.inner(), signer)?,
                "the other signer's leaf does not count"
            );
            store_signer_chunk_root(
                tx,
                data_commitment,
                signer,
                TxChunkOffset::from(1),
                H256::random(),
            )?;
            assert!(complete(tx.inner(), signer)?);
            assert!(!ingress_chunk_root_count_complete(
                tx.inner(),
                data_commitment,
                signer,
                96,
                32
            )?);
            assert!(!ingress_chunk_root_count_complete(
                tx.inner(),
                data_commitment,
                signer,
                0,
                32
            )?);
            Ok(())
        })
    }

    #[test]
    fn unassigned_node_signs_its_widest_complete_range() -> eyre::Result<()> {
        let (_dir, db) = open_test_db()?;
        let data_commitment = DataCommitment(H256::random());
        let address = IrysAddress::random();
        let hashes = [
            H256::random(),
            H256::random(),
            H256::random(),
            H256::random(),
        ];

        db.update_cache_eyre(|tx| {
            for (offset, hash) in [
                (0, hashes[0]),
                (2, hashes[1]),
                (3, hashes[2]),
                (4, hashes[3]),
            ] {
                store_signer_chunk_root(
                    tx,
                    data_commitment,
                    address,
                    TxChunkOffset::from(offset),
                    hash,
                )?;
            }
            Ok(())
        })?;

        db.view_cache_eyre(|tx| {
            assert_eq!(
                widest_complete_chunk_root_range(tx.inner(), data_commitment, address, 160, 32)?,
                Some((2, 5))
            );
            let roots = complete_ingress_chunk_roots_in_range(
                tx.inner(),
                data_commitment,
                address,
                2,
                5,
                160,
                32,
            )?
            .expect("widest range is complete");
            assert_eq!(roots.len(), 3);
            assert_eq!(roots[0].signer_chunk_root, hashes[1]);
            assert_eq!(roots[2].signer_chunk_root, hashes[3]);
            Ok(())
        })
    }

    #[test]
    fn compact_leaf_root_matches_chunk_verification_for_a_sub_range() -> eyre::Result<()> {
        let (_dir, db) = open_test_db()?;
        let consensus = irys_types::ConsensusConfig::testing();
        let geometry = consensus.data_tree_geometry()?;
        let signer = IrysSigner::random_signer(&consensus);
        let chunks = [
            vec![1_u8; 32],
            vec![2_u8; 32],
            vec![3_u8; 32],
            vec![4_u8; 7],
        ];
        let data_size = 103;
        let data_root = DataRoot(H256::repeat_byte(7));
        let data_commitment =
            irys_types::data_tree::data_commitment(&geometry, data_root, data_size);
        let chunk_start = 1;
        let chunk_end = 4;

        db.update_cache_eyre(|tx| {
            for chunk_index in chunk_start..chunk_end {
                store_signer_chunk_root(
                    tx,
                    data_commitment,
                    signer.address(),
                    TxChunkOffset::from(chunk_index),
                    generate_signer_chunk_root(
                        &geometry,
                        &chunks[usize::try_from(chunk_index).expect("chunk index fits usize")],
                        signer.address(),
                    )?,
                )?;
            }
            Ok(())
        })?;

        let ingress_root = db.view_cache_eyre(|tx| {
            let roots = complete_ingress_chunk_roots_in_range(
                tx.inner(),
                data_commitment,
                signer.address(),
                chunk_start,
                chunk_end,
                data_size,
                geometry.chunk_size(),
            )?
            .expect("the persisted sub-range is complete");
            let mut builder = irys_data_tree::IngressTreeBuilder::new(
                geometry,
                data_commitment.into(),
                data_size,
                signer.address().0.0,
                chunk_start,
                chunk_end,
            )?;
            for (chunk_index, root) in (chunk_start..chunk_end).zip(roots) {
                builder.push_signer_chunk_root(
                    root.signer_chunk_root.0.into(),
                    geometry.chunk_len(data_size, chunk_index)?,
                )?;
            }
            Ok::<_, eyre::Report>(builder.finish()?.into())
        })?;

        let proof = generate_ingress_proof_from_root(
            &signer,
            H256::random(),
            data_root,
            data_size,
            chunk_start,
            chunk_end,
            ingress_root,
            consensus.chain_id,
            H256::repeat_byte(9),
        )?;

        let recovered = verify_ingress_proof_range(
            &proof,
            &chunks[1..],
            consensus.chain_id,
            &geometry,
            signer.address(),
        )?;
        assert_eq!(recovered, signer.address());
        Ok(())
    }

    #[test]
    fn deleting_ingress_leaves_is_scoped_to_one_data_root() -> eyre::Result<()> {
        let (_dir, db) = open_test_db()?;
        let target_root = DataCommitment(H256::random());
        let other_root = DataCommitment(H256::random());
        let first_signer = IrysAddress::random();
        let second_signer = IrysAddress::random();

        db.update_cache_eyre(|tx| {
            store_signer_chunk_root(
                tx,
                target_root,
                first_signer,
                TxChunkOffset::from(0),
                H256::random(),
            )?;
            store_signer_chunk_root(
                tx,
                target_root,
                second_signer,
                TxChunkOffset::from(1),
                H256::random(),
            )?;
            store_signer_chunk_root(
                tx,
                other_root,
                first_signer,
                TxChunkOffset::from(0),
                H256::random(),
            )?;
            assert_eq!(
                delete_ingress_chunk_roots_by_commitment(tx, target_root)?,
                2
            );
            Ok(())
        })?;

        db.view_cache_eyre(|tx| {
            assert!(
                cached_ingress_chunk_root(
                    tx.inner(),
                    target_root,
                    first_signer,
                    TxChunkOffset::from(0)
                )?
                .is_none()
            );
            assert!(
                cached_ingress_chunk_root(
                    tx.inner(),
                    target_root,
                    second_signer,
                    TxChunkOffset::from(1)
                )?
                .is_none()
            );
            assert!(
                cached_ingress_chunk_root(
                    tx.inner(),
                    other_root,
                    first_signer,
                    TxChunkOffset::from(0)
                )?
                .is_some(),
                "deleting one root must preserve another root's leaves"
            );
            Ok(())
        })
    }

    /// Root and chunk proof of a one-chunk upload under the testing geometry.
    fn one_chunk_tree(bytes: &[u8]) -> (DataRoot, Base64) {
        let tree = irys_data_tree::DataTree::from_bytes(Geometry::TESTING, bytes)
            .expect("one-chunk data tree");
        (
            tree.data_root().into(),
            Base64(tree.chunk_proof(0).expect("chunk proof").into_bytes()),
        )
    }

    #[test]
    fn startup_backfill_recovers_legacy_cached_bodies_idempotently() -> eyre::Result<()> {
        let (_dir, db) = open_test_db()?;
        let address = IrysAddress::random();
        let tx_offset = TxChunkOffset::from(0);
        let bytes = vec![7_u8; 8];
        let (data_root, data_path) = one_chunk_tree(&bytes);
        let chunk = UnpackedChunk {
            data_root,
            data_size: 8,
            data_path,
            bytes: Base64(bytes),
            tx_offset,
        };
        let geometry = Geometry::TESTING;
        let data_commitment = chunk.data_commitment(&geometry);
        let proven_tx = H256::random();
        let missing_tx = H256::random();
        let mut proof = IngressProof::default();
        proof.tx_id = proven_tx;
        db.update_cache_eyre(|tx| {
            tx.put::<CachedDataRoots>(
                data_commitment,
                CachedDataRoot {
                    data_size: 8,
                    data_root,
                    txid_set: vec![proven_tx, missing_tx],
                    block_set: vec![H256::random()],
                    ..Default::default()
                },
            )?;
            tx.put::<IngressProofs>(
                proven_tx,
                CompactCachedIngressProof(CachedIngressProof { address, proof }),
            )?;
            cache_chunk(tx, &chunk, &geometry)?;
            Ok(())
        })?;

        assert_eq!(
            backfill_cached_ingress_chunk_roots(&db, address, &geometry)?,
            BTreeSet::from([data_commitment])
        );
        let expected = generate_signer_chunk_root(&geometry, &chunk.bytes.0, address)?;
        db.view_cache_eyre(|tx| {
            assert_eq!(
                cached_ingress_chunk_root(tx.inner(), data_commitment, address, tx_offset)?
                    .expect("legacy cached body must be backfilled")
                    .signer_chunk_root,
                expected
            );
            Ok(())
        })?;

        // A second startup sees the existing record and leaves it unchanged.
        assert_eq!(
            backfill_cached_ingress_chunk_roots(&db, address, &geometry)?,
            BTreeSet::from([data_commitment])
        );
        Ok(())
    }

    #[test]
    fn startup_backfill_rejects_cached_body_that_does_not_match_path() -> eyre::Result<()> {
        let (_dir, db) = open_test_db()?;
        let address = IrysAddress::random();
        let (data_root, data_path) = one_chunk_tree(&[7_u8; 8]);
        let chunk = UnpackedChunk {
            data_root,
            data_size: 8,
            data_path,
            bytes: Base64(vec![8_u8; 8]),
            tx_offset: TxChunkOffset::from(0),
        };
        let geometry = Geometry::TESTING;
        let data_commitment = chunk.data_commitment(&geometry);
        db.update_cache_eyre(|tx| {
            tx.put::<CachedDataRoots>(
                data_commitment,
                CachedDataRoot {
                    data_size: 8,
                    data_root,
                    block_set: vec![H256::random()],
                    ..Default::default()
                },
            )?;
            cache_chunk(tx, &chunk, &geometry)?;
            Ok(())
        })?;

        assert!(backfill_cached_ingress_chunk_roots(&db, address, &geometry)?.is_empty());
        db.view_cache_eyre(|tx| {
            assert!(
                cached_ingress_chunk_root(tx.inner(), data_commitment, address, chunk.tx_offset)?
                    .is_none(),
                "an invalid cached body must not become ingress-proof input"
            );
            Ok(())
        })?;
        Ok(())
    }

    #[test]
    fn cache_chunk_verified_skips_a_chunk_whose_data_root_is_gone() -> eyre::Result<()> {
        let (_dir, db) = open_test_db()?;
        let tx_offset = TxChunkOffset::from(0);
        let chunk = UnpackedChunk {
            data_root: DataRoot(H256::random()),
            data_size: 8,
            data_path: Base64::default(),
            bytes: Base64(vec![7_u8; 8]),
            tx_offset,
        };
        let geometry = Geometry::TESTING;
        let data_commitment = chunk.data_commitment(&geometry);
        let body_key = chunk_key(data_commitment, tx_offset);

        let outcome = db.update_cache_eyre(|tx| cache_chunk_verified(tx, &chunk, &geometry))?;
        assert_eq!(outcome, CacheChunkOutcome::DataRootGone);
        db.view_cache_eyre(|tx| {
            assert!(cached_chunk_meta_by_offset(tx, data_commitment, tx_offset)?.is_none());
            assert!(tx.get::<CachedChunks>(body_key)?.is_none());
            assert_eq!(tx.entries::<CachedChunksIndex>()?, 0);
            assert_eq!(tx.entries::<CachedChunks>()?, 0);
            Ok(())
        })?;

        db.update_cache_eyre(|tx| {
            tx.put::<CachedDataRoots>(
                data_commitment,
                CachedDataRoot {
                    data_size: 8,
                    data_root: chunk.data_root,
                    ..Default::default()
                },
            )?;
            Ok(())
        })?;
        assert_eq!(
            db.update_cache_eyre(|tx| cache_chunk_verified(tx, &chunk, &geometry))?,
            CacheChunkOutcome::Written
        );
        assert_eq!(
            db.update_cache_eyre(|tx| cache_chunk_verified(tx, &chunk, &geometry))?,
            CacheChunkOutcome::Duplicate
        );
        db.view_cache_eyre(|tx| {
            assert!(cached_chunk_meta_by_offset(tx, data_commitment, tx_offset)?.is_some());
            assert!(tx.get::<CachedChunks>(body_key)?.is_some());
            Ok(())
        })?;
        Ok(())
    }

    #[test]
    fn capacity_eviction_requires_a_durable_storage_offset() -> eyre::Result<()> {
        let (_dir, db) = open_test_db()?;
        let address = IrysAddress::random();
        let tx_offset = TxChunkOffset::from(0);
        let chunk = UnpackedChunk {
            data_root: DataRoot(H256::random()),
            data_size: 8,
            data_path: Base64::default(),
            bytes: Base64(vec![7_u8; 8]),
            tx_offset,
        };
        let geometry = Geometry::TESTING;
        let data_commitment = chunk.data_commitment(&geometry);
        db.update_cache_eyre(|tx| {
            tx.put::<CachedDataRoots>(
                data_commitment,
                CachedDataRoot {
                    data_size: 8,
                    data_root: chunk.data_root,
                    ..Default::default()
                },
            )?;
            cache_chunk(tx, &chunk, &geometry)?;
            Ok(())
        })?;
        let meta = db
            .view_cache_eyre(|tx| cached_chunk_meta_by_offset(tx, data_commitment, tx_offset))?
            .expect("cached chunk has index metadata");
        db.update_cache_eyre(|tx| {
            tx.delete::<CachedChunksIndex>(data_commitment, None)?;
            tx.put::<CachedChunksIndex>(
                data_commitment,
                CachedChunkIndexEntry {
                    index: tx_offset,
                    meta: CachedChunkIndexMetadata {
                        updated_at: UnixTimestamp::from_secs(0),
                        ..meta
                    },
                },
            )?;
            Ok(())
        })?;

        db.update_cache_eyre(|tx| {
            // Durability without a compact hash is not reclaimable. This is
            // possible during rolling upgrade before startup backfill reaches
            // a legacy cached body.
            assert_eq!(
                reclaim_cached_chunks_older_than(
                    tx,
                    data_commitment,
                    address,
                    &BTreeSet::from([tx_offset]),
                    UnixTimestamp::from_secs(1),
                )?,
                ReclaimCounts {
                    no_ingress_hash: 1,
                    ..Default::default()
                },
                "the kept body is reported as missing its ingress hash"
            );
            assert_eq!(
                delete_reclaimable_cached_chunks_older_than(
                    tx,
                    data_commitment,
                    address,
                    &BTreeSet::from([tx_offset]),
                    UnixTimestamp::from_secs(1),
                )?,
                0,
                "a durable body without a compact ingress hash must be retained"
            );

            // A validated hash is not a durability signal either: recording
            // one must never authorize dropping the body by itself.
            store_signer_chunk_root(tx, data_commitment, address, tx_offset, H256::random())?;
            assert_eq!(
                delete_reclaimable_cached_chunks_older_than(
                    tx,
                    data_commitment,
                    address,
                    &BTreeSet::new(),
                    UnixTimestamp::from_secs(1),
                )?,
                0,
                "a body no storage module reports as durable must be retained"
            );

            // A different offset being durable says nothing about this one.
            assert_eq!(
                delete_reclaimable_cached_chunks_older_than(
                    tx,
                    data_commitment,
                    address,
                    &BTreeSet::from([TxChunkOffset::from(1)]),
                    UnixTimestamp::from_secs(1),
                )?,
                0,
                "durability credit must not leak across chunk offsets"
            );

            // Durable, but not yet older than the age threshold.
            assert_eq!(
                reclaim_cached_chunks_older_than(
                    tx,
                    data_commitment,
                    address,
                    &BTreeSet::from([tx_offset]),
                    UnixTimestamp::from_secs(0),
                )?,
                ReclaimCounts {
                    too_young: 1,
                    ..Default::default()
                }
            );
            assert_eq!(
                reclaim_cached_chunks_older_than(
                    tx,
                    data_commitment,
                    address,
                    &BTreeSet::new(),
                    UnixTimestamp::from_secs(1),
                )?,
                ReclaimCounts::default(),
                "a body outside the durable set is not counted"
            );
            assert_eq!(
                delete_reclaimable_cached_chunks_older_than(
                    tx,
                    data_commitment,
                    address,
                    &BTreeSet::from([tx_offset]),
                    UnixTimestamp::from_secs(0),
                )?,
                0,
                "a durable body newer than the age threshold must be retained"
            );

            assert_eq!(
                delete_reclaimable_cached_chunks_older_than(
                    tx,
                    data_commitment,
                    address,
                    &BTreeSet::from([tx_offset]),
                    UnixTimestamp::from_secs(1),
                )?,
                1
            );
            Ok(())
        })?;
        db.view_cache_eyre(|tx| {
            assert!(cached_chunk_by_chunk_offset(tx, data_commitment, tx_offset)?.is_none());
            assert!(
                cached_ingress_chunk_root(tx.inner(), data_commitment, address, tx_offset)?
                    .is_some(),
                "the leaf must outlive the body it was derived from, so proof \
                 generation still works after reclamation"
            );
            Ok(())
        })?;
        Ok(())
    }
}

impl IrysDatabaseArgs for DatabaseArguments {
    fn irys_default(sync_mode: DbSyncMode) -> eyre::Result<DatabaseArguments> {
        Ok(Self::new(ClientVersion::default())
            .with_max_read_transaction_duration(Some(MaxReadTransactionDuration::Unbounded))
            // see https://github.com/isar/libmdbx/blob/0e8cb90d0622076ce8862e5ffbe4f5fcaa579006/mdbx.h#L3608
            .with_growth_step((10 * MEGABYTE).into())
            .with_shrink_threshold((20 * MEGABYTE).try_into()?)
            .with_sync_mode(Some(sync_mode.into())))
    }

    fn irys_testing() -> eyre::Result<DatabaseArguments> {
        // Cap the geometry so each unit-test DB doesn't reserve reth's 8 TiB
        // default map — many concurrent test envs would otherwise exhaust the
        // process's virtual address space (see `TEST_DB_GEOMETRY_MAX_SIZE`).
        Ok(Self::irys_default(DbSyncMode::UtterlyNoSync)?
            .with_geometry_max_size(Some(irys_types::TEST_DB_GEOMETRY_MAX_SIZE)))
    }

    fn irys_cache(sync_mode: DbSyncMode) -> eyre::Result<DatabaseArguments> {
        Ok(Self::new(ClientVersion::default())
            .with_max_read_transaction_duration(Some(MaxReadTransactionDuration::Unbounded))
            // see https://github.com/isar/libmdbx/blob/0e8cb90d0622076ce8862e5ffbe4f5fcaa579006/mdbx.h#L3608
            .with_growth_step((50 * MEGABYTE).into())
            .with_shrink_threshold((100 * MEGABYTE).try_into()?)
            // Cache preset adjusts geometry for larger write batches (bigger growth
            // step / shrink threshold). Durability semantics are determined by the
            // caller-provided sync_mode, not by this preset.
            .with_sync_mode(Some(sync_mode.into())))
    }
}

/// Builds [`DatabaseArguments`] for the **main consensus** database from a
/// [`irys_types::DatabaseConfig`]. Production uses reth's large default geometry;
/// when the config sets `geometry_max_size` (test configs do) that caps both the
/// max DB size and the virtual address-space reservation MDBX makes at open, so
/// many concurrent node databases don't exhaust the process's address space.
pub fn consensus_db_args(
    db_config: &irys_types::DatabaseConfig,
) -> eyre::Result<DatabaseArguments> {
    let mut args = DatabaseArguments::irys_default(db_config.sync_mode)?;
    if let Some(max_size) = db_config.geometry_max_size {
        args = args.with_geometry_max_size(Some(max_size));
    }
    Ok(args)
}

/// Builds [`DatabaseArguments`] for the **cache** database from a
/// [`irys_types::DatabaseConfig`]: the `irys_cache` preset with `cache_sync_mode`,
/// capped by `geometry_max_size` exactly as [`consensus_db_args`] is.
pub fn cache_db_args(db_config: &irys_types::DatabaseConfig) -> eyre::Result<DatabaseArguments> {
    let mut args = DatabaseArguments::irys_cache(db_config.cache_sync_mode)?;
    if let Some(max_size) = db_config.geometry_max_size {
        args = args.with_geometry_max_size(Some(max_size));
    }
    Ok(args)
}

// MDBX-SUBMODULE-INDEX: delete this function with the MDBX submodule engine. Consensus keeps consensus_db_args.
/// Builds [`DatabaseArguments`] for a **storage submodule** database from a
/// [`irys_types::DatabaseConfig`]. Production reserves 2 TiB; `geometry_max_size`
/// (set by test configs) overrides that with a small cap.
pub fn submodule_db_args(
    db_config: &irys_types::DatabaseConfig,
) -> eyre::Result<DatabaseArguments> {
    let max_size = db_config
        .geometry_max_size
        .unwrap_or(2 * irys_types::TERABYTE);
    Ok(
        DatabaseArguments::irys_default(db_config.sync_mode)?
            .with_geometry_max_size(Some(max_size)),
    )
}

/// Opens up an existing database or creates a new one at the specified path. Creates tables if
/// necessary. Read/Write mode.
pub fn open_or_create_db<P: AsRef<Path>, T: TableSet + TableInfo>(
    path: P,
    tables: &[T],
    args: DatabaseArguments,
) -> eyre::Result<DatabaseEnv> {
    // `with_metrics_and_tables` registers per-table counter/histogram handles
    // eagerly. A metrics recorder must be installed first; handles bound while
    // the no-op recorder is active stay no-op for the process lifetime.
    let db = init_db_for::<P, T>(path, args)?.with_metrics_and_tables(tables);

    Ok(db)
}

pub fn open_or_create_cache_db<P: AsRef<Path>, T: TableSet + TableInfo>(
    path: P,
    tables: &[T],
    sync_mode: DbSyncMode,
) -> eyre::Result<DatabaseEnv> {
    open_or_create_db(path, tables, DatabaseArguments::irys_cache(sync_mode)?)
}

/// Inserts a [`IrysBlockHeader`] into [`IrysBlockHeaders`]
#[tracing::instrument(level = "debug", skip_all, fields(block_hash = ?block.block_hash))]
pub fn insert_block_header<T: DbTxMut>(tx: &T, block: &IrysBlockHeader) -> eyre::Result<()> {
    // A version 2 capacity header has no chunk and no row. A data header
    // still stores the chunk apart from the header body.
    if block.poa_chunk_required() {
        if let Some(chunk) = &block.poa.chunk {
            tx.put::<IrysPoAChunks>(block.block_hash, chunk.clone().into())?;
        } else {
            tracing::error!(block.hash = ?block.block_hash, target = "db::block_header", "poa chunk not present when writing the header");
        }
    }
    let mut block_without_chunk = block.clone();
    block_without_chunk.poa.chunk = None;
    tx.put::<IrysBlockHeaders>(
        block.block_hash,
        CompactIrysBlockHeader::for_key(block_without_chunk, block.block_hash)?,
    )?;
    Ok(())
}

/// Gets a [`IrysBlockHeader`] by it's [`BlockHash`]
pub fn block_header_by_hash<T: DbTx>(
    tx: &T,
    block_hash: &BlockHash,
    include_chunk: bool,
    // TODO: we should be typing these Results correctly (DatabaseError instead of eyre::Report)
) -> eyre::Result<Option<IrysBlockHeader>> {
    let mut block = tx
        .get::<IrysBlockHeaders>(*block_hash)?
        .map(|row| row.into_value(*block_hash))
        .transpose()?;

    if include_chunk
        && let Some(ref mut b) = block
        && b.poa_chunk_required()
    {
        b.poa.chunk = tx.get::<IrysPoAChunks>(*block_hash)?.map(Into::into);
        if b.poa.chunk.is_none() {
            match b {
                IrysBlockHeader::V1(_) => {}
                IrysBlockHeader::V2(_) => {
                    eyre::bail!(
                        "poa chunk not present when reading the header {}",
                        block_hash
                    );
                }
            }
        }
        if b.poa.chunk.is_none() && b.height != 0 {
            tracing::error!(block.hash = ?b.block_hash, height = b.height,  target = "db::block_header", "poa chunk not present when reading the header");
        }
    }

    Ok(block)
}

/// Resolves a block hash to its height, verifying canonical membership.
///
/// Looks up the hash in [`IrysBlockHeaders`] to get the height, then cross-checks
/// [`MigratedBlockHashes`] to confirm the canonical block at that height matches
/// the requested hash. Returns `None` if the block is unknown or non-canonical
/// (e.g., an orphan from a resolved fork).
///
/// Both reads happen in the same MDBX read transaction to avoid split-view races
/// during concurrent migration or rollback.
pub fn canonical_block_height_by_hash<T: DbTx>(
    tx: &T,
    block_hash: &BlockHash,
) -> eyre::Result<Option<u64>> {
    let Some(hdr) = tx
        .get::<IrysBlockHeaders>(*block_hash)?
        .map(|row| row.into_value(*block_hash))
        .transpose()?
    else {
        return Ok(None);
    };

    let canonical_hash = tx.get::<MigratedBlockHashes>(hdr.height)?;
    if canonical_hash == Some(*block_hash) {
        Ok(Some(hdr.height))
    } else {
        Ok(None)
    }
}

/// Returns the canonical block header at `height`, verified against
/// [`MigratedBlockHashes`].
///
/// `Ok(None)` when no canonical block is recorded at `height` (MBH has no row).
/// `Err` when MBH attests a canonical block at `height` but `IrysBlockHeaders`
/// has no entry for that hash — the two tables disagree, a hard inconsistency.
pub fn canonical_header_at_height<T: DbTx>(
    tx: &T,
    height: u64,
) -> eyre::Result<Option<IrysBlockHeader>> {
    let Some(canonical_hash) = tx.get::<MigratedBlockHashes>(height)? else {
        return Ok(None);
    };
    // MBH attested a canonical block at this height; a missing header means the
    // two tables disagree.
    let header = block_header_by_hash(tx, &canonical_hash, false)?.ok_or_else(|| {
        eyre::eyre!(
            "canonical metadata inconsistent: MigratedBlockHashes[{}] = {} but IrysBlockHeaders has no entry for that hash",
            height,
            canonical_hash
        )
    })?;
    if header.height != height {
        eyre::bail!(
            "canonical metadata inconsistent: MigratedBlockHashes[{}] = {} but IrysBlockHeaders[{}].height = {}",
            height,
            canonical_hash,
            canonical_hash,
            header.height
        );
    }
    Ok(Some(header))
}

/// Inserts a [`DataTransactionHeader`] into [`IrysDataTxHeaders`]
pub fn insert_tx_header<T: DbTxMut>(tx: &T, tx_header: &DataTransactionHeader) -> eyre::Result<()> {
    Ok(tx.put::<IrysDataTxHeaders>(
        tx_header.id,
        CompactTxHeader::for_key(tx_header.clone(), tx_header.id)?,
    )?)
}

/// Gets a [`DataTransactionHeader`] by it's [`IrysTransactionId`]
pub fn tx_header_by_txid<T: DbTx>(
    tx: &T,
    txid: &IrysTransactionId,
) -> eyre::Result<Option<DataTransactionHeader>> {
    if let Some(mut header) = tx
        .get::<IrysDataTxHeaders>(*txid)?
        .map(|row| row.into_value(*txid))
        .transpose()?
    {
        // Load metadata from separate table if it exists
        if let Some(metadata) = crate::get_data_tx_metadata(tx, txid)? {
            *header.metadata_mut() = metadata;
        }
        Ok(Some(header))
    } else {
        Ok(None)
    }
}

/// Fork-aware canonical-height lookups
/// ====================================
///
/// `IrysDataTxMetadata` (the non-fork-aware hint table written from
/// whatever block last became the local node's tip at a given height) is
/// not safe to trust on its own when answering "is this tx canonically
/// included on the chain a validator is currently evaluating?".  An
/// orphaned tip can leave a stranded `included_height` / `promoted_height`
/// behind, and Phase-1 scrub only fires on reorg.
///
/// `MigratedBlockHashes` (MBH) records the local node's canonical block hash
/// at each migrated height.  It is *branch-invariant* — attests the same hash
/// from every chain's perspective — ONLY for heights below the reorg floor.
///
/// **Reorg ceiling.**  Network-partition / deep-reorg recovery lets a
/// reorg rewind and rewrite already-migrated MBH rows up to
/// `block_tree_depth` deep (`recover_from_network_partition` →
/// `truncate_to_height` → `delete_block_index_range`).  So within
/// `(tip - block_tree_depth, tip - block_migration_depth]`, MBH is a
/// LOCAL-canonical view that can change across a reorg and disagree between
/// nodes evaluating competing forks.  Only heights at/below
/// `tip - block_tree_depth` are finalized and safe to key on by existence
/// alone.
///
/// The two helpers in this section return a height from `IrysDataTxMetadata`
/// only if MBH has a row for it ≤ `max_height` AND the canonical block at that
/// height actually carries the tx in the corresponding ledger (Submit for
/// `included_height`, Publish for `promoted_height`).  They return primitive
/// `Option<u64>` (no header mutation) so call sites can't accidentally treat a
/// stranded hint as canonical.  The content check is what makes `Some(h)` mean
/// "canonically included at `h` on THIS node's canonical chain" rather than "a
/// hint pointing at `h` exists": canonical metadata is now written only at
/// migration (atomically with `MigratedBlockHashes`), but a legacy/stranded
/// row — e.g. one written at depth-0 confirmation before that fix, or an
/// orphaned tip's row surviving a restart-interrupted reorg — can still collide
/// with a different canonical block migrated at the same height, where the
/// MBH-existence check alone would read it as truth.
///
/// The content check neutralizes stranded rows, but it does NOT make the result
/// branch-invariant inside the reorg window: `MigratedBlockHashes` is node-local
/// and can differ per branch above the reorg floor, so `Some(h)` is only
/// branch-agnostic when `h` is BELOW the reorg floor (`tip - block_tree_depth`),
/// where MBH is stable across every node/branch — exactly the contract of
/// `canonical_commitment_included_height`.  Callers evaluating a specific branch
/// within the reorg window must therefore either cap `max_height` at/below the
/// reorg floor or confirm membership against that branch's own by-hash ancestry;
/// they must not treat an in-window `Some(h)` as authoritative for a branch other
/// than this node's own.  Current callers:
///   - `data_txs_are_valid` (`block_validation.rs`) uses the content-based
///     ancestry walk (`get_previous_tx_inclusions`) as its primary path and
///     only falls back to these helpers for inclusions strictly below its
///     inclusion-history walk window (which spans at least the reorg window).
///   - the NC-0042 expiry fast path
///     (`ledger_expiry::resolve_submit_inclusion`) relies on the config
///     invariant that a ledger slot's lifetime exceeds `block_tree_depth`
///     (enforced in `Config::validate`), so any *expired* tx's inclusion is
///     necessarily below the reorg floor.
///   - `lookup_via_migrated_metadata` (`tx_inclusion.rs`) re-reads the block
///     and re-checks Submit membership before trusting the height.
/// Re-audit all of these together (and the `Searching { Publish }` arm in
/// `data_txs_are_valid`) whenever the reorg ceiling or those windows change.
fn canonical_metadata_height<T: DbTx>(
    tx: &T,
    txid: &IrysTransactionId,
    max_height: u64,
    pick: impl FnOnce(&DataTransactionMetadata) -> Option<u64>,
    ledger: DataLedger,
    field_name: &'static str,
) -> eyre::Result<Option<u64>> {
    let Some(metadata) = crate::get_data_tx_metadata(tx, txid)? else {
        return Ok(None);
    };
    let Some(height) = pick(&metadata) else {
        return Ok(None);
    };
    if height > max_height {
        debug!(
            tx.id = %txid,
            tx.height = height,
            max_height,
            field = field_name,
            "canonical lookup: metadata height exceeds max_height — rejecting hint"
        );
        return Ok(None);
    }
    // MBH-verified canonical header at the hint height. `None` = no canonical
    // block migrated at `height` (stranded local-tip write or not yet migrated);
    // `Err` = MBH/header cross-table inconsistency (surfaced to the caller).
    let Some(canonical_header) = canonical_header_at_height(tx, height)? else {
        debug!(
            tx.id = %txid,
            tx.height = height,
            field = field_name,
            "canonical lookup: MigratedBlockHashes has no row for hint — rejecting (stranded write or unmigrated)"
        );
        return Ok(None);
    };
    // Content check: a stranded/legacy metadata row not backed by canonical
    // block content (one not written atomically with `MigratedBlockHashes` at
    // migration — e.g. a depth-0 confirmation-time row from before metadata
    // became migration-only, or an orphaned tip's row surviving a
    // restart-interrupted reorg) can collide with a *different* canonical block
    // that migrated at the same height. `MigratedBlockHashes` existence alone
    // would then read that stranded hint as canonical truth.
    // Requiring the canonical block to actually carry the tx in `ledger` makes
    // such rows harmless — `Some(h)` proves canonical inclusion at `h`, not
    // merely that a hint exists. (This is the data-tx analogue of the check in
    // `canonical_commitment_included_height`.)
    if !canonical_header
        .get_data_ledger_tx_ids_ordered(ledger)
        .is_some_and(|ids| ids.contains(txid))
    {
        debug!(
            tx.id = %txid,
            tx.height = height,
            field = field_name,
            "canonical lookup: canonical block at hint does not carry tx in ledger — rejecting (stranded write)"
        );
        return Ok(None);
    }
    Ok(Some(height))
}

/// Returns the content-verified Submit-ledger inclusion height of `txid`, if
/// any, capped at `max_height`.
///
/// `Some(h)` means: `IrysDataTxMetadata` carries `included_height = h ≤
/// max_height`, `MigratedBlockHashes[h]` is `Some` (canonical), AND the
/// canonical block at `h` actually carries `txid` in its Submit ledger.  The
/// content check neutralizes a stranded hint left behind by an orphaned tip
/// (see `canonical_metadata_height`).
///
/// `None` means: tx unknown, metadata missing, hint > `max_height`, hint not
/// confirmed by MBH (stranded/unmigrated), OR the canonical block at the hint
/// does not include the tx.  Callers cannot distinguish these cases from the
/// return value alone — by design, since they all share the same outcome at
/// every existing call site ("no canonical Submit at or below `max_height`").
pub fn canonical_submit_height<T: DbTx>(
    tx: &T,
    txid: &IrysTransactionId,
    max_height: u64,
) -> eyre::Result<Option<u64>> {
    canonical_metadata_height(
        tx,
        txid,
        max_height,
        |m| m.included_height,
        DataLedger::Submit,
        "included_height",
    )
}

/// Returns the content-verified Publish (promotion) height of `txid`, if any,
/// capped at `max_height`.
///
/// `Some(h)` means: `IrysDataTxMetadata` carries `promoted_height = h ≤
/// max_height`, `MigratedBlockHashes[h]` is `Some` (canonical), AND the
/// canonical block at `h` actually carries `txid` in its Publish ledger.
///
/// `None` is the validator-safe answer for *all* of: tx unknown, no
/// `promoted_height` hint, hint > `max_height`, hint not confirmed by MBH, OR
/// the canonical block at the hint does not include the tx.  This covers the
/// stranded-`promoted_height` bug: an orphaned local-tip write can leave a hint
/// that `MigratedBlockHashes` never recorded (unmigrated), or — once a
/// *different* block later migrates at the same height — one that MBH confirms
/// but the canonical block does not actually carry. Both now classify as "no
/// canonical promotion."
pub fn canonical_promoted_height<T: DbTx>(
    tx: &T,
    txid: &IrysTransactionId,
    max_height: u64,
) -> eyre::Result<Option<u64>> {
    canonical_metadata_height(
        tx,
        txid,
        max_height,
        |m| m.promoted_height,
        DataLedger::Publish,
        "promoted_height",
    )
}

/// Returns the content-verified commitment inclusion height of `txid`, if any,
/// capped at `max_height`.
///
/// `Some(h)` means: `IrysCommitmentTxMetadata` carries `included_height = h ≤
/// max_height`, `MigratedBlockHashes[h]` is `Some` (canonical), AND the
/// canonical block at `h` actually carries `txid` in its commitment ledger.
///
/// The final content check exists to neutralize a stranded/legacy metadata row
/// not backed by canonical block content. Canonical metadata is now written only
/// at migration (atomically with `MigratedBlockHashes`), but a legacy row
/// written at depth-0 confirmation — or any `included_height` hint an orphaned
/// local tip left behind that no `ReorgEvent` cleared because the node restarted
/// before processing the orphan (the tree is rebuilt from the block index, which
/// forgets confirmed-but-unmigrated tips) — can survive. Once ANY winning block
/// later migrates at `h`, the MBH check alone reads that stranded hint as
/// canonical truth. Requiring the canonical header to actually include the tx
/// makes such stranded rows harmless — the invariant is that `Some(h)` proves
/// canonical inclusion at `h`, not merely that a hint exists.
/// Like the data-tx `canonical_submit_height`, this is only branch-invariant
/// BELOW the reorg floor — callers must pass `max_height ≤ tip -
/// block_tree_depth` and cover the reorg window by-hash separately.
///
/// `None` = tx unknown / no `included_height` / hint > `max_height` / hint not
/// confirmed by MBH / canonical block at the hint does not include the tx
/// (stranded write from an orphaned block).
///
/// Returns `Err` on cross-table inconsistency: MBH attests a canonical block at
/// `h` but `IrysBlockHeaders` has no entry for that hash.
pub fn canonical_commitment_included_height<T: DbTx>(
    tx: &T,
    txid: &IrysTransactionId,
    max_height: u64,
) -> eyre::Result<Option<u64>> {
    let Some(metadata) = crate::db_index::get_commitment_tx_metadata(tx, txid)? else {
        return Ok(None);
    };
    let Some(height) = metadata.included_height else {
        return Ok(None);
    };
    if height > max_height {
        return Ok(None);
    }
    let Some(canonical_header) = canonical_header_at_height(tx, height)? else {
        return Ok(None);
    };
    // Content check: a stranded hint from an orphaned tip points at a canonical
    // block that does not actually carry this commitment tx — treat it as no
    // canonical inclusion.
    if !canonical_header.commitment_tx_ids().contains(txid) {
        return Ok(None);
    }
    Ok(Some(height))
}

/// Writes `included_height = 0` for every commitment tx in the genesis block.
///
/// The commitment replay-dedup's finalized lookup
/// ([`canonical_commitment_included_height`]) keys on
/// `IrysCommitmentTxMetadata.included_height`, which is written for ordinary
/// blocks at migration by `BlockMigrationService`. Genesis
/// first-includes its commitments but is the block-index head, so it never
/// flows through the migration metadata writer and no row is ever
/// written for its commitment tx ids. Once genesis falls below the reorg floor
/// (`tip - block_tree_depth`), that finalized lookup is the ONLY dedup path
/// that can see a replayed genesis commitment — the by-hash ancestry walk only
/// covers the reorg window — so the row must exist for the dedup to be sound.
///
/// The write is unconditional and trivially idempotent (same value every boot):
/// a genesis commitment tx's only canonical inclusion IS genesis, so
/// `included_height = 0` is always correct; any pre-existing different value
/// would itself be a stray row this corrects. Running it at every boot (not
/// only at fresh genesis init) makes already-initialized data dirs converge on
/// upgrade restart — init-only would leave existing nodes without the row while
/// fresh nodes have it, yielding node-divergent replay verdicts.
///
/// Genesis must already be persisted before this runs. A missing
/// `MigratedBlockHashes[0]` or missing genesis header is therefore a hard
/// invariant violation and returns `Err` (fail loud, node refuses to start)
/// rather than silently skipping.
pub fn backfill_genesis_commitment_included_height(db: &DatabaseProvider) -> eyre::Result<()> {
    db.update_eyre(|tx| {
        let Some(genesis_header) = canonical_header_at_height(tx, 0)? else {
            eyre::bail!("genesis commitment backfill: MigratedBlockHashes has no row at height 0")
        };
        let commitment_ids = genesis_header.commitment_tx_ids();
        if !commitment_ids.is_empty() {
            crate::db_index::batch_set_commitment_tx_included_height(tx, commitment_ids.iter(), 0)?;
        }
        Ok(())
    })
}

/// Inserts a [`CommitmentTransaction`] into [`IrysCommitments`]
pub fn insert_commitment_tx<T: DbTxMut>(
    tx: &T,
    commitment_tx: &CommitmentTransaction,
) -> eyre::Result<()> {
    Ok(tx.put::<IrysCommitments>(
        commitment_tx.id(),
        CompactCommitment::for_key(commitment_tx.clone(), commitment_tx.id())?,
    )?)
}

/// Gets a [`CommitmentTransaction`] by it's [`IrysTransactionId`]
pub fn commitment_tx_by_txid<T: DbTx>(
    tx: &T,
    txid: &IrysTransactionId,
) -> eyre::Result<Option<CommitmentTransaction>> {
    Ok(tx
        .get::<IrysCommitments>(*txid)?
        .map(|row| row.into_value(*txid))
        .transpose()?)
}

/// Takes a [`DataTransactionHeader`] and caches its `data_commitment` and tx.id in a
/// cache database table ([`CachedDataRoots`]). Tracks all the tx.ids' that share the same
/// `data_commitment` (the same `data_root` and `data_size` under `geometry`).
pub fn cache_data_root(
    tx: &crate::scoped_tx::ScopedTxMut<crate::scoped_tx::Cache>,
    tx_header: &DataTransactionHeader,
    block_header: Option<&IrysBlockHeader>,
    geometry: &Geometry,
) -> eyre::Result<Option<CachedDataRoot>> {
    let key = tx_header.data_commitment(geometry);

    // Access the current cached entry from the database
    let result = tx.get::<CachedDataRoots>(key)?;

    // Create or update the CachedDataRoot
    let mut cached_data_root = match result {
        Some(existing) => existing,
        None => CachedDataRoot {
            data_size: tx_header.data_size,
            data_root: tx_header.data_root,
            txid_set: vec![tx_header.id],
            block_set: vec![],
            expiry_height: None,
            cached_at: UnixTimestamp::now()
                .map_err(|e| eyre::eyre!("Failed to get current timestamp: {}", e))?,
        },
    };

    // If the entry exists, update the timestamp and add the txid if necessary
    if !cached_data_root.txid_set.contains(&tx_header.id) {
        cached_data_root.txid_set.push(tx_header.id);
    }

    // If a block header is provided, record it in block_set and clear any
    // pre-confirmation expiry.  Authoritative block_set maintenance happens
    // atomically with the tip change in
    // `BlockMigrationService::persist_metadata` (see
    // `update_data_root_block_set` / `remove_data_root_block_set_entry`) —
    // by the time this is called from mempool's `on_block_confirmed`, the
    // hash is already present.  The append is kept as a defensive idempotent
    // write so direct callers of `cache_data_root` (tests, etc.) get
    // consistent state.
    if let Some(block_header) = block_header {
        if !cached_data_root
            .block_set
            .contains(&block_header.block_hash)
        {
            cached_data_root.block_set.push(block_header.block_hash);
        }
        cached_data_root.expiry_height = None;
    }

    // Update the database with the modified or new entry
    tx.put::<CachedDataRoots>(key, cached_data_root.clone())?;

    // Surface anomalous writes: a CDR with `block_set.is_empty()` and
    // `expiry_height.is_none()` has no lifetime bound and will land in the
    // `(None, None)` arm of `prune_data_root_cache` (evicted unless a local
    // ingress proof is present).  Under the authoritative-writer model this
    // should not be produced by the normal flow: confirmed entries get
    // their block_set populated by `BlockMigrationService::persist_metadata`
    // Phase 3, and unconfirmed entries get `expiry_height` set by
    // `cache_data_root_with_expiry`.  Direct callers of `cache_data_root`
    // that bypass both paths (e.g. test fixtures) can produce
    // this state — warn so operators see them.
    if cached_data_root.block_set.is_empty() && cached_data_root.expiry_height.is_none() {
        warn!(
            data_commitment = %key,
            tx.id = %tx_header.id,
            had_block_header = block_header.is_some(),
            "cached_data_commitment.anomalous_write: block_set empty and expiry_height None — entry has no lifetime bound"
        );
    }

    Ok(Some(cached_data_root))
}

/// Gets a [`CachedDataRoot`] by its [`DataCommitment`] from [`CachedDataRoots`] .
pub fn cached_data_root_by_commitment(
    tx: &crate::scoped_tx::ScopedTx<crate::scoped_tx::Cache>,
    data_commitment: DataCommitment,
) -> eyre::Result<Option<CachedDataRoot>> {
    Ok(tx.get::<CachedDataRoots>(data_commitment)?)
}

/// Ensures `block_hash` is present in the `block_set` of an existing
/// [`CachedDataRoot`] and clears `expiry_height` (matching `cache_data_root`'s
/// confirmation semantics). No-op if no entry exists for `data_commitment`.
/// helper is intended for migration-time consistency and must not fabricate
/// cache entries for commitments whose chunks the node never tracked.
///
/// **Append-before-clear ordering** (mirrors the `(empty, None)` warn in
/// `remove_data_root_block_set_entry`): the `block_set.push` happens before
/// `expiry_height` is cleared in the same write tx, so the
/// `(block_set.is_empty(), expiry_height.is_none())` post-condition is
/// unreachable here — the new block_hash anchors the lifetime bound before
/// the pre-confirmation expiry is dropped.  No warn arm needed.
///
/// Returns `true` if the row was modified.
pub fn update_data_root_block_set(
    tx: &ScopedTxMut<Cache>,
    data_commitment: DataCommitment,
    block_hash: H256,
) -> eyre::Result<bool> {
    let Some(mut cdr) = tx.get::<CachedDataRoots>(data_commitment)? else {
        return Ok(false);
    };
    let already_present = cdr.block_set.contains(&block_hash);
    let needs_expiry_clear = cdr.expiry_height.is_some();
    if already_present && !needs_expiry_clear {
        return Ok(false);
    }
    if !already_present {
        cdr.block_set.push(block_hash);
    }
    if needs_expiry_clear {
        cdr.expiry_height = None;
    }
    tx.put::<CachedDataRoots>(data_commitment, cdr)?;
    Ok(true)
}

/// Removes `block_hash` from the `block_set` of an existing [`CachedDataRoot`].
/// Used when migration clears an orphaned block during reorg so `block_set`
/// stops accumulating dead references.  No-op if the entry is absent or the
/// hash is not present.  `expiry_height` is intentionally left untouched: any
/// re-anchoring of an orphaned tx is handled by the mempool reorg path.
///
/// Returns `true` if the row was modified.
pub fn remove_data_root_block_set_entry(
    tx: &ScopedTxMut<Cache>,
    data_commitment: DataCommitment,
    block_hash: H256,
) -> eyre::Result<bool> {
    let Some(mut cdr) = tx.get::<CachedDataRoots>(data_commitment)? else {
        return Ok(false);
    };
    let before = cdr.block_set.len();
    cdr.block_set.retain(|h| h != &block_hash);
    if cdr.block_set.len() == before {
        return Ok(false);
    }
    let now_anomalous = cdr.block_set.is_empty() && cdr.expiry_height.is_none();
    tx.put::<CachedDataRoots>(data_commitment, cdr)?;
    if now_anomalous {
        // Reorg scrub left the CDR with no canonical block hashes and no
        // pre-confirmation expiry.  Mempool's orphan re-anchor path
        // (`handle_confirmed_data_tx_reorg`) is expected to re-ingest the
        // orphaned tx and restore `expiry_height` via
        // `cache_data_root_with_expiry`.  If that doesn't happen, the entry
        // sits in the `(None, None)` arm and is only evicted by
        // `prune_data_root_cache` after the local-proof exemption check.
        warn!(
            %data_commitment,
            removed_block_hash = %block_hash,
            "cached_data_commitment.anomalous_state_after_scrub: block_set now empty and expiry_height None — awaiting mempool orphan re-anchor or prune"
        );
    }
    Ok(true)
}

type IsDuplicate = bool;

/// Caches a [`UnpackedChunk`] - returns `true` if the chunk was a duplicate (present in [`CachedChunks`])
/// and was not inserted into [`CachedChunksIndex`] or [`CachedChunks`]
/// This function ensures that the chunk's `data_commitment` exists in CachedDataRoots before
/// storing the chunk.
pub fn cache_chunk(
    tx: &crate::scoped_tx::ScopedTxMut<crate::scoped_tx::Cache>,
    chunk: &UnpackedChunk,
    geometry: &Geometry,
) -> eyre::Result<IsDuplicate> {
    let data_commitment = chunk.data_commitment(geometry);
    if tx.get::<CachedDataRoots>(data_commitment)?.is_none() {
        return Err(eyre::eyre!(
            "Data commitment {} not found in CachedDataRoots",
            data_commitment
        ));
    }

    Ok(cache_chunk_verified(tx, chunk, geometry)? == CacheChunkOutcome::Duplicate)
}

/// What [`cache_chunk_verified`] did with a chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheChunkOutcome {
    Written,
    /// Already present in [`CachedChunks`]; nothing was inserted.
    Duplicate,
    /// The chunk's `data_commitment` is absent from [`CachedDataRoots`]; nothing was inserted.
    DataRootGone,
}

/// Caches a [`UnpackedChunk`] for callers that check the `data_commitment` earlier than the
/// commit (e.g. the write-behind writer).
///
/// The [`CachedDataRoots`] row is re-read in the same transaction as the writes, so a
/// commitment pruned since the caller's check cannot leave orphaned chunk rows. A chunk whose
/// commitment is gone is skipped and reported as [`CacheChunkOutcome::DataRootGone`].
#[tracing::instrument(level = "trace", skip_all)]
pub fn cache_chunk_verified(
    tx: &crate::scoped_tx::ScopedTxMut<crate::scoped_tx::Cache>,
    chunk: &UnpackedChunk,
    geometry: &Geometry,
) -> eyre::Result<CacheChunkOutcome> {
    let data_commitment = chunk.data_commitment(geometry);
    // The body is keyed by commitment and chunk index.
    // Proof storage identity does not define body identity.
    let chunk_key = chunk_key(data_commitment, chunk.tx_offset);

    if tx.get::<CachedDataRoots>(data_commitment)?.is_none() {
        debug!(
            "Data commitment {} is no longer cached, skipping chunk {}",
            &data_commitment, &chunk_key
        );
        return Ok(CacheChunkOutcome::DataRootGone);
    }

    if tx.get::<CachedChunks>(chunk_key)?.is_some() {
        warn!(
            "Chunk {} of {} is already cached, skipping..",
            &chunk_key, &data_commitment
        );
        return Ok(CacheChunkOutcome::Duplicate);
    }

    let value = CachedChunkIndexEntry {
        index: chunk.tx_offset,
        meta: CachedChunkIndexMetadata {
            chunk_key,
            chunk_path_hash: chunk.chunk_path_hash(),
            updated_at: UnixTimestamp::now()
                .map_err(|e| eyre::eyre!("Failed to get current timestamp: {}", e))?,
        },
    };

    debug!(
        "Caching chunk {} ({}) of {}",
        &chunk.tx_offset, &chunk_key, &data_commitment
    );

    tx.put::<CachedChunksIndex>(data_commitment, value)?;
    tx.put::<CachedChunks>(
        chunk_key,
        CachedChunk {
            chunk: Some(chunk.bytes.clone()),
            data_path: chunk.data_path.clone(),
            data_commitment,
            tx_offset: chunk.tx_offset,
        },
    )?;
    Ok(CacheChunkOutcome::Written)
}

/// Retrieves a cached chunk ([`CachedChunkIndexMetadata`]) from the [`CachedChunksIndex`] using its parent [`DataCommitment`] and [`TxChunkOffset`]
pub fn cached_chunk_meta_by_offset(
    tx: &crate::scoped_tx::ScopedTx<crate::scoped_tx::Cache>,
    data_commitment: DataCommitment,
    chunk_offset: TxChunkOffset,
) -> eyre::Result<Option<CachedChunkIndexMetadata>> {
    let mut cursor = tx.cursor_dup_read::<CachedChunksIndex>()?;
    Ok(cursor
        .seek_by_key_subkey(data_commitment, *chunk_offset)?
        // make sure we find the exact subkey - dupsort seek can seek to the value, or a value greater than if it doesn't exist.
        .filter(|result| result.index == chunk_offset)
        .map(|index_entry| index_entry.meta))
}
/// Retrieves a cached chunk ([`(CachedChunkIndexMetadata, CachedChunk)`]) from the cache ([`CachedChunks`] and [`CachedChunksIndex`]) using its parent  [`DataCommitment`] and [`TxChunkOffset`]
pub fn cached_chunk_by_chunk_offset(
    tx: &crate::scoped_tx::ScopedTx<crate::scoped_tx::Cache>,
    data_commitment: DataCommitment,
    chunk_offset: TxChunkOffset,
) -> eyre::Result<Option<(CachedChunkIndexMetadata, CachedChunk)>> {
    let mut cursor = tx.cursor_dup_read::<CachedChunksIndex>()?;

    if let Some(index_entry) = cursor
        .seek_by_key_subkey(data_commitment, *chunk_offset)?
        .filter(|e| e.index == chunk_offset)
    {
        let meta: CachedChunkIndexMetadata = index_entry.into();
        // the cached chunk always has an entry if the index entry exists
        Ok(Some((
            meta.clone(),
            tx.get::<CachedChunks>(meta.chunk_key)?
                .ok_or_else(|| eyre::eyre!("Chunk has an index entry but no data entry"))?,
        )))
    } else {
        Ok(None)
    }
}

/// Checks whether a chunk is held in the cache without copying its 256 KiB body
/// on the common hit path.
///
/// Looks up the small [`CachedChunksIndex`] row for `(data_commitment, tx_offset)`
/// and compares its `chunk_key`. The index row and body are written and
/// deleted together, so an index match confirms possession directly. Falls back
/// to [`CachedChunks`] only on an index miss, preserving possession checks for
/// keys cached under different coordinates while costing nothing on a miss.
pub fn cached_chunk_is_held(
    tx: &crate::scoped_tx::ScopedTx<crate::scoped_tx::Cache>,
    data_commitment: DataCommitment,
    tx_offset: TxChunkOffset,
    expected_chunk_key: &irys_types::ChunkKey,
) -> eyre::Result<bool> {
    if let Some(meta) = cached_chunk_meta_by_offset(tx, data_commitment, tx_offset)?
        && meta.chunk_key == *expected_chunk_key
    {
        return Ok(true);
    }
    Ok(tx.get::<CachedChunks>(*expected_chunk_key)?.is_some())
}

/// Announcement metadata for `(data_commitment, tx_offset)` from the chunk cache
/// index without reading the 256 KiB chunk body from [`CachedChunks`].
///
/// The tree root and size come from [`CachedDataRoots`]. `Ok(None)` when the commitment is
/// not cached, the offset is outside `[0, chunk_count(data_size))`, or the
/// offset is not indexed (reclaim deletes the index entry and body atomically).
pub fn cached_chunk_announcement(
    tx: &crate::scoped_tx::ScopedTx<crate::scoped_tx::Cache>,
    data_commitment: DataCommitment,
    tx_offset: TxChunkOffset,
    geometry: &Geometry,
) -> eyre::Result<Option<irys_types::gossip::v2::ChunkAnnouncement>> {
    let Some(cached_data_root) = cached_data_root_by_commitment(tx, data_commitment)? else {
        return Ok(None);
    };
    let Ok(chunk_count) = crate::db_cache::data_size_to_chunk_count(
        cached_data_root.data_size,
        geometry.chunk_size(),
    ) else {
        return Ok(None);
    };
    if *tx_offset >= chunk_count {
        debug!(
            %data_commitment,
            tx_offset = %tx_offset,
            data_size = cached_data_root.data_size,
            "data commitment offset is past the cached data size"
        );
        return Ok(None);
    }
    let Some(meta) = cached_chunk_meta_by_offset(tx, data_commitment, tx_offset)? else {
        return Ok(None);
    };
    Ok(Some(irys_types::gossip::v2::ChunkAnnouncement {
        data_root: cached_data_root.data_root,
        data_size: cached_data_root.data_size,
        tx_offset,
        chunk_path_hash: meta.chunk_path_hash,
    }))
}

/// Unpacked body for `(data_commitment, tx_offset)` from the chunk cache.
///
/// `data_root` and `data_size` come from [`CachedDataRoots`], never from a
/// caller, so a peer cannot make us echo a wrong size. `Ok(None)` when the
/// commitment is not cached, the offset is outside `[0, chunk_count(data_size))`,
/// the offset is not indexed, or the body was reclaimed.
pub fn cached_unpacked_chunk(
    tx: &crate::scoped_tx::ScopedTx<crate::scoped_tx::Cache>,
    data_commitment: DataCommitment,
    tx_offset: TxChunkOffset,
    geometry: &Geometry,
) -> eyre::Result<Option<UnpackedChunk>> {
    let Some(cdr) = cached_data_root_by_commitment(tx, data_commitment)? else {
        return Ok(None);
    };
    let Ok(chunk_count) =
        crate::db_cache::data_size_to_chunk_count(cdr.data_size, geometry.chunk_size())
    else {
        return Ok(None);
    };
    if *tx_offset >= chunk_count {
        debug!(
            %data_commitment,
            tx_offset = %tx_offset,
            data_size = cdr.data_size,
            "data commitment offset is past the cached data size"
        );
        return Ok(None);
    }
    let Some((_meta, cached)) = cached_chunk_by_chunk_offset(tx, data_commitment, tx_offset)?
    else {
        return Ok(None);
    };
    let Some(bytes) = cached.chunk else {
        debug!(
            %data_commitment,
            tx_offset = %tx_offset,
            "cache index hit but chunk body missing; cannot serve data commitment fetch"
        );
        return Ok(None);
    };
    Ok(Some(UnpackedChunk {
        data_root: cdr.data_root,
        data_size: cdr.data_size,
        data_path: cached.data_path,
        bytes,
        tx_offset,
    }))
}

/// Retrieves one validated compact ingress chunk root for an exact signer and tx offset.
pub fn cached_ingress_chunk_root<T: DbTx>(
    tx: &T,
    data_commitment: DataCommitment,
    address: IrysAddress,
    tx_offset: TxChunkOffset,
) -> Result<Option<CachedIngressChunkRoot>, DatabaseError> {
    let key = CachedIngressChunkRootKey {
        data_commitment,
        address,
    };
    let mut cursor = tx.cursor_dup_read::<CachedIngressChunkRoots>()?;
    Ok(cursor
        .seek_by_key_subkey(key, *tx_offset)?
        .filter(|leaf| leaf.tx_offset == tx_offset))
}

/// `true` when `address` has one compact chunk root per chunk of `data_size`.
///
/// A count check only, for a cheap filter: [`complete_ingress_chunk_roots`] still
/// checks every offset. A `data_size` with no valid chunk count is `false`.
pub fn ingress_chunk_root_count_complete<T>(
    tx: &T,
    data_commitment: DataCommitment,
    address: IrysAddress,
    data_size: u64,
    chunk_size: u64,
) -> eyre::Result<bool>
where
    T: DbTx,
    T::DupCursor<CachedIngressChunkRoots>: IrysDupCursorExt<CachedIngressChunkRoots>,
{
    let Ok(expected_count) = crate::db_cache::data_size_to_chunk_count(data_size, chunk_size)
    else {
        return Ok(false);
    };
    let key = CachedIngressChunkRootKey {
        data_commitment,
        address,
    };
    let mut cursor = tx.cursor_dup_read::<CachedIngressChunkRoots>()?;
    Ok(cursor.dup_count(key)?.unwrap_or(0) == expected_count)
}

/// Loads a complete, gap-free compact signer-bound chunk-root sequence.
///
/// `None` means at least one expected validated position has not been recorded.
/// Rows are returned only after every exact offset is present.
pub fn complete_ingress_chunk_roots<T>(
    tx: &T,
    data_commitment: DataCommitment,
    address: IrysAddress,
    data_size: u64,
    chunk_size: u64,
) -> eyre::Result<Option<Vec<CachedIngressChunkRoot>>>
where
    T: DbTx,
    T::DupCursor<CachedIngressChunkRoots>: IrysDupCursorExt<CachedIngressChunkRoots>,
{
    let expected_count = crate::db_cache::data_size_to_chunk_count(data_size, chunk_size)?;
    complete_ingress_chunk_roots_in_range(
        tx,
        data_commitment,
        address,
        0,
        expected_count,
        data_size,
        chunk_size,
    )
}

/// Loads a complete, gap-free compact chunk-root sequence for the requested
/// half-open transaction-relative chunk range.
pub fn complete_ingress_chunk_roots_in_range<T>(
    tx: &T,
    data_commitment: DataCommitment,
    address: IrysAddress,
    chunk_start: u32,
    chunk_end: u32,
    data_size: u64,
    chunk_size: u64,
) -> eyre::Result<Option<Vec<CachedIngressChunkRoot>>>
where
    T: DbTx,
    T::DupCursor<CachedIngressChunkRoots>: IrysDupCursorExt<CachedIngressChunkRoots>,
{
    let expected_count = crate::db_cache::data_size_to_chunk_count(data_size, chunk_size)?;
    eyre::ensure!(
        chunk_start < chunk_end && chunk_end <= expected_count,
        "invalid ingress chunk-root range [{chunk_start}, {chunk_end}) for {expected_count} chunks"
    );
    let key = CachedIngressChunkRootKey {
        data_commitment,
        address,
    };
    let mut cursor = tx.cursor_dup_read::<CachedIngressChunkRoots>()?;
    // Rows may be missing, so do not reserve the full range before the first read.
    let mut roots = Vec::with_capacity(((chunk_end - chunk_start) as usize).min(1024));
    let mut walker = cursor.walk_dup(Some(key), Some(chunk_start))?;
    for raw_offset in chunk_start..chunk_end {
        let Some((walked_key, leaf)) = walker.next().transpose()? else {
            return Ok(None);
        };
        if walked_key != key || leaf.tx_offset != TxChunkOffset::from(raw_offset) {
            return Ok(None);
        }
        roots.push(leaf);
    }
    Ok(Some(roots))
}

/// Returns the widest gap-free transaction-relative range for which `address`
/// has compact signer-bound chunk roots. Equal-width runs choose the lower start.
pub fn widest_complete_chunk_root_range<T>(
    tx: &T,
    data_commitment: DataCommitment,
    address: IrysAddress,
    data_size: u64,
    chunk_size: u64,
) -> eyre::Result<Option<(u32, u32)>>
where
    T: DbTx,
    T::DupCursor<CachedIngressChunkRoots>: IrysDupCursorExt<CachedIngressChunkRoots>,
{
    let chunk_count = crate::db_cache::data_size_to_chunk_count(data_size, chunk_size)?;
    let key = CachedIngressChunkRootKey {
        data_commitment,
        address,
    };
    let mut cursor = tx.cursor_dup_read::<CachedIngressChunkRoots>()?;
    let mut walker = cursor.walk_dup(Some(key), None)?;
    let mut widest = None;
    let mut run_start = None;
    let mut previous = None;

    while let Some((walked_key, leaf)) = walker.next().transpose()? {
        if walked_key != key {
            break;
        }
        let offset = u32::from(leaf.tx_offset);
        if offset >= chunk_count {
            break;
        }
        if previous.is_none_or(|previous_offset| offset != previous_offset + 1) {
            run_start = Some(offset);
        }
        previous = Some(offset);
        let start = run_start.expect("a visited leaf starts a run");
        let end = offset + 1;
        if widest.is_none_or(|(widest_start, widest_end)| end - start > widest_end - widest_start) {
            widest = Some((start, end));
        }
    }
    Ok(widest)
}

/// Persists one validated signer-bound chunk root idempotently. The key
/// includes the signer address, so a key change cannot silently reuse roots
/// derived for another signer. Recording a root never authorizes cached-body eviction; see
/// [`delete_reclaimable_cached_chunks_older_than`].
pub fn store_signer_chunk_root(
    tx: &ScopedTxMut<Cache>,
    data_commitment: DataCommitment,
    address: IrysAddress,
    tx_offset: TxChunkOffset,
    signer_chunk_root: H256,
) -> Result<(), DatabaseError> {
    let key = CachedIngressChunkRootKey {
        data_commitment,
        address,
    };
    let mut cursor = tx.cursor_dup_read::<CachedIngressChunkRoots>()?;
    // A duplicate gossip delivery must not change an already-validated root.
    if let Some(existing) = cursor
        .seek_by_key_subkey(key, *tx_offset)?
        .filter(|existing| existing.tx_offset == tx_offset)
    {
        if existing.signer_chunk_root != signer_chunk_root {
            return Err(DatabaseError::Other(format!(
                "conflicting ingress chunk root for data commitment {data_commitment}, address {address}, offset {tx_offset}"
            )));
        }
        return Ok(());
    }
    drop(cursor);
    tx.put::<CachedIngressChunkRoots>(
        key,
        CachedIngressChunkRoot {
            tx_offset,
            signer_chunk_root,
        },
    )
}

/// Backfills compact ingress hashes for validated chunk bodies cached by a
/// pre-compact-leaf binary and returns commitments that should retry proof generation.
///
/// Existing records are scanned first, so ordinary restarts only perform
/// metadata reads. Chunk bodies are hashed only when the current signer lacks
/// the exact `(data_commitment, tx_offset)` record. The write phase rechecks that the
/// cache row and body still exist, preventing terminal cache cleanup from racing a
/// stale backfill snapshot and resurrecting orphan leaf state.
pub fn backfill_cached_ingress_chunk_roots(
    db: &DatabaseProvider,
    address: IrysAddress,
    geometry: &Geometry,
) -> eyre::Result<BTreeSet<DataCommitment>> {
    use crate::db::DatabaseProviderCacheExt as _;
    let (mut retry_roots, missing) = db.view_cache_eyre(|tx| {
        let mut existing = BTreeSet::new();
        let mut retry_roots = BTreeSet::new();
        let mut leaf_roots = BTreeSet::new();
        let mut leaf_cursor = tx.cursor_read::<CachedIngressChunkRoots>()?;
        let mut leaf_walker = leaf_cursor.walk(None)?;
        while let Some((key, leaf)) = leaf_walker.next().transpose()? {
            if key.address != address {
                continue;
            }
            existing.insert((key.data_commitment, leaf.tx_offset));
            leaf_roots.insert(key.data_commitment);
        }
        drop(leaf_walker);
        drop(leaf_cursor);

        for data_commitment in leaf_roots {
            if let Some(cdr) = tx.get::<CachedDataRoots>(data_commitment)?
                && !cdr.block_set.is_empty()
            {
                let mut tx_ids = cdr.txid_set;
                tx_ids.sort_unstable();
                tx_ids.dedup();
                let mut missing_proof = false;
                for tx_id in tx_ids {
                    if ingress_proofs_by_tx_signer(tx, tx_id, address)?.is_empty() {
                        missing_proof = true;
                        break;
                    }
                }
                if missing_proof {
                    retry_roots.insert(data_commitment);
                }
            }
        }

        let mut missing = Vec::new();
        let mut chunk_cursor = tx.cursor_dup_read::<CachedChunksIndex>()?;
        let mut chunk_walker = chunk_cursor.walk(None)?;
        while let Some((data_commitment, entry)) = chunk_walker.next().transpose()? {
            if existing.contains(&(data_commitment, entry.index)) {
                continue;
            }
            // The cached proof is checked against the commitment that keys the
            // cache row and the size the row keeps.
            let Some(data_size) = tx
                .get::<CachedDataRoots>(data_commitment)?
                .map(|cdr| cdr.data_size)
            else {
                continue;
            };
            let Some(cached) = tx.get::<CachedChunks>(entry.meta.chunk_key)? else {
                warn!(
                    %data_commitment,
                    tx_offset = %entry.index,
                    "Skipping ingress-hash backfill for an index entry without a cached body"
                );
                continue;
            };
            let Some(bytes) = cached.chunk else {
                continue;
            };
            if let Err(error) = verify_data_chunk(
                geometry,
                data_commitment,
                data_size,
                entry.index,
                &bytes.0,
                &cached.data_path.0,
            ) {
                warn!(
                    %data_commitment,
                    tx_offset = %entry.index,
                    %error,
                    "Skipping invalid cached chunk during ingress-root backfill"
                );
                continue;
            }
            let signer_chunk_root = generate_signer_chunk_root(geometry, &bytes.0, address)?;
            missing.push((
                data_commitment,
                entry.index,
                entry.meta.chunk_key,
                signer_chunk_root,
            ));
        }
        Ok((retry_roots, missing))
    })?;

    let inserted_roots = db.update_cache_eyre(|tx| {
        let mut inserted_roots = BTreeSet::new();
        for (data_commitment, tx_offset, chunk_key, signer_chunk_root) in &missing {
            if tx.get::<CachedDataRoots>(*data_commitment)?.is_none()
                || tx.get::<CachedChunks>(*chunk_key)?.is_none()
            {
                continue;
            }
            store_signer_chunk_root(
                tx,
                *data_commitment,
                address,
                *tx_offset,
                *signer_chunk_root,
            )?;
            inserted_roots.insert(*data_commitment);
        }
        Ok(inserted_roots)
    })?;
    retry_roots.extend(inserted_roots);
    Ok(retry_roots)
}

/// Deletes every cached ingress chunk root associated with a data commitment.
/// The deletion covers all signer keys.
pub fn delete_ingress_chunk_roots_by_commitment(
    tx: &ScopedTxMut<Cache>,
    data_commitment: DataCommitment,
) -> eyre::Result<u64> {
    let start = CachedIngressChunkRootKey {
        data_commitment,
        address: IrysAddress::default(),
    };
    let mut cursor = tx.cursor_read::<CachedIngressChunkRoots>()?;
    let mut walker = cursor.walk(Some(start))?;
    let mut keys = BTreeSet::new();
    let mut deleted = 0_u64;
    while let Some((key, _)) = walker.next().transpose()? {
        if key.data_commitment != data_commitment {
            break;
        }
        keys.insert(key);
        deleted = deleted.saturating_add(1);
    }
    drop(walker);
    drop(cursor);
    for key in &keys {
        tx.delete::<CachedIngressChunkRoots>(*key, None)?;
    }
    Ok(deleted)
}

/// Deletes [`CachedChunk`]s from [`CachedChunks`] by looking up the [`ChunkKey`] in [`CachedChunksIndex`]
/// It also removes the index values
pub fn delete_cached_chunks_by_data_commitment(
    tx: &crate::scoped_tx::ScopedTxMut<crate::scoped_tx::Cache>,
    data_commitment: DataCommitment,
) -> eyre::Result<u64> {
    let mut chunks_pruned = 0;
    // get all chunks specified by the `CachedChunksIndex`
    let mut cursor = tx.cursor_dup_write::<CachedChunksIndex>()?;
    let mut walker = cursor.walk_dup(Some(data_commitment), None)?; // iterate a specific key's subkeys
    while let Some((_k, c)) = walker.next().transpose()? {
        // delete them
        tx.delete::<CachedChunks>(c.meta.chunk_key, None)?;
        chunks_pruned += 1;
    }
    // delete the key (and all subkeys) from the index
    tx.delete::<CachedChunksIndex>(data_commitment, None)?;
    Ok(chunks_pruned)
}

/// Capacity-prunes only bodies old enough to evict, present in
/// `durable_tx_offsets`, and backed by the current signer's compact ingress
/// hash. The independent gates preserve the reclamation invariant during
/// rolling upgrade as well as normal writes.
pub fn delete_reclaimable_cached_chunks_older_than(
    tx: &crate::scoped_tx::ScopedTxMut<crate::scoped_tx::Cache>,
    data_commitment: DataCommitment,
    address: IrysAddress,
    durable_tx_offsets: &BTreeSet<TxChunkOffset>,
    older_than: UnixTimestamp,
) -> eyre::Result<u64> {
    reclaim_cached_chunks_older_than(tx, data_commitment, address, durable_tx_offsets, older_than)
        .map(|counts| counts.deleted)
}

/// What [`reclaim_cached_chunks_older_than`] did with the bodies of one root
/// whose offsets were in `durable_tx_offsets`. Other bodies of the root are
/// not counted.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ReclaimCounts {
    pub deleted: u64,
    /// Durable, but updated at or after `older_than`.
    pub too_young: u64,
    /// Durable and old enough, but the current signer has no compact ingress
    /// hash for the chunk. These are never deleted by this path.
    pub no_ingress_hash: u64,
}

/// [`delete_reclaimable_cached_chunks_older_than`], reporting why each
/// durable body was kept or deleted.
pub fn reclaim_cached_chunks_older_than(
    tx: &ScopedTxMut<Cache>,
    data_commitment: DataCommitment,
    address: IrysAddress,
    durable_tx_offsets: &BTreeSet<TxChunkOffset>,
    older_than: UnixTimestamp,
) -> eyre::Result<ReclaimCounts> {
    let mut counts = ReclaimCounts::default();
    let leaf_key = CachedIngressChunkRootKey {
        data_commitment,
        address,
    };
    let mut leaf_cursor = tx.cursor_dup_read::<CachedIngressChunkRoots>()?;
    let mut cursor = tx.cursor_dup_write::<CachedChunksIndex>()?;
    let mut walker = cursor.walk_dup(Some(data_commitment), None)?;
    while let Some((_key, entry)) = walker.next().transpose()? {
        if !durable_tx_offsets.contains(&entry.index) {
            continue;
        }
        if entry.meta.updated_at >= older_than {
            counts.too_young += 1;
            continue;
        }
        let has_ingress_hash = leaf_cursor
            .seek_by_key_subkey(leaf_key, *entry.index)?
            .is_some_and(|leaf| leaf.tx_offset == entry.index);
        if !has_ingress_hash {
            counts.no_ingress_hash += 1;
            continue;
        }
        tx.delete::<CachedChunks>(entry.meta.chunk_key, None)?;
        walker.delete_current()?;
        counts.deleted += 1;
    }
    // MDBX removes the dupsort key with its final value, preserving the
    // `dup_count(root) == None` empty-bucket invariant used by cache callers.
    Ok(counts)
}

/// Capacity-prunes bodies of `tx_offsets` older than `older_than`, with no
/// durability or ingress-hash gate. Only for chunks this node is neither
/// assigned to store nor proving: their only copy is not here.
pub fn delete_unprotected_cached_chunks_older_than(
    tx: &ScopedTxMut<Cache>,
    data_commitment: DataCommitment,
    tx_offsets: &BTreeSet<TxChunkOffset>,
    older_than: UnixTimestamp,
) -> eyre::Result<u64> {
    let mut chunks_pruned = 0;
    let mut cursor = tx.cursor_dup_write::<CachedChunksIndex>()?;
    let mut walker = cursor.walk_dup(Some(data_commitment), None)?;
    while let Some((_key, entry)) = walker.next().transpose()? {
        if entry.meta.updated_at >= older_than || !tx_offsets.contains(&entry.index) {
            continue;
        }
        tx.delete::<CachedChunks>(entry.meta.chunk_key, None)?;
        walker.delete_current()?;
        chunks_pruned += 1;
    }
    Ok(chunks_pruned)
}

pub fn get_cache_size<T: Table, TX: DbTx>(tx: &TX, chunk_size: u64) -> eyre::Result<(u64, u64)> {
    let chunk_count: usize = tx.entries::<T>()?;
    let chunk_count_u64 = u64::try_from(chunk_count)
        .map_err(|_| eyre::eyre!("Cache size chunk_count does not fit into u64"))?;
    let total_size = chunk_count_u64
        .checked_mul(chunk_size)
        .ok_or_else(|| eyre::eyre!("Cache size calculation overflow"))?;
    Ok((chunk_count_u64, total_size))
}

pub fn insert_peer_list_item<T: DbTxMut>(
    tx: &T,
    peer_id: &IrysPeerId,
    peer_list_entry: &PeerListItem,
) -> eyre::Result<()> {
    // Convert PeerListItem to PeerListItemInner for database storage
    let inner = peer_list_entry.to_inner();

    // Validate that the peer_id in the payload matches the supplied peer_id
    if peer_list_entry.peer_id != *peer_id {
        eyre::bail!(
            "Peer ID mismatch: supplied peer_id {:?} does not match PeerListItem.peer_id {:?}",
            peer_id,
            peer_list_entry.peer_id
        );
    }

    Ok(tx.put::<PeerListItems>(*peer_id, inner.into())?)
}

/// Deletes a peer from the persistent peer list. Returns `true` if a row was
/// present. Used to evict a peer we can no longer peer with (e.g. a `chain_id`
/// mismatch surfaced during a handshake) so it is not reloaded on restart.
pub fn delete_peer_list_item<T: DbTxMut>(tx: &T, peer_id: &IrysPeerId) -> eyre::Result<bool> {
    Ok(tx.delete::<PeerListItems>(*peer_id, None)?)
}

/// Gets all ingress proofs associated with one transaction.
pub fn ingress_proofs_by_tx(
    read_tx: &crate::scoped_tx::ScopedTx<crate::scoped_tx::Cache>,
    tx_id: H256,
) -> eyre::Result<Vec<(H256, CompactCachedIngressProof)>> {
    let mut cursor = read_tx.cursor_dup_read::<IngressProofs>()?;
    let walker = cursor.walk_dup(Some(tx_id), None)?;
    let proofs: Vec<(H256, CompactCachedIngressProof)> =
        walker.collect::<Result<Vec<_>, DatabaseError>>()?;

    Ok(proofs)
}

pub fn ingress_proofs_by_tx_signer(
    read_tx: &crate::scoped_tx::ScopedTx<crate::scoped_tx::Cache>,
    tx_id: H256,
    address: IrysAddress,
) -> eyre::Result<Vec<CompactCachedIngressProof>> {
    let mut cursor = read_tx.cursor_dup_read::<IngressProofs>()?;
    let walker = cursor.walk_dup(
        Some(tx_id),
        Some(IngressProofSubKey {
            address,
            chunk_start: 0,
        }),
    )?;
    let mut proofs = Vec::new();
    for entry in walker {
        let (_, proof) = entry?;
        if proof.address != address {
            break;
        }
        proofs.push(proof);
    }
    Ok(proofs)
}

/// Deletes all ingress proof rows for a specific (transaction, address) pair,
/// leaving proofs from other signers intact.
/// Returns `true` if any row was deleted, `false` if no matching row was found.
///
/// **Test-only** (`#[cfg(test)]`). This performs **no content check** (no TOCTOU
/// guard), so it must never become a production deletion path: gating it on
/// `cfg(test)` makes that misuse impossible at compile time. Production callers
/// that need TOCTOU safety must use [`delete_ingress_proof_if_unchanged`].
#[cfg(test)]
pub(crate) fn delete_ingress_proof_by_signer(
    tx: &crate::scoped_tx::ScopedTxMut<crate::scoped_tx::Cache>,
    tx_id: H256,
    address: IrysAddress,
) -> eyre::Result<bool> {
    let mut cursor = tx.cursor_dup_read::<IngressProofs>()?;
    let walker = cursor.walk_dup(
        Some(tx_id),
        Some(IngressProofSubKey {
            address,
            chunk_start: 0,
        }),
    )?;
    let mut existing_proofs = Vec::new();
    for entry in walker {
        let (_, proof) = entry?;
        if proof.address != address {
            break;
        }
        existing_proofs.push(proof);
    }
    let deleted = !existing_proofs.is_empty();
    for existing in existing_proofs {
        tx.delete::<IngressProofs>(tx_id, Some(existing))?;
    }
    Ok(deleted)
}

/// Deletes the ingress proof for (transaction, address, chunk start) only if the
/// stored row still matches `expected`. Used by the prune loop to close the
/// TOCTOU window between the scan and the delete: if another task stored a fresh
/// proof for the same key between the scan and this call, the stale scanned
/// value will not match and the fresh proof is preserved.
/// Returns `true` if the row was deleted, `false` if absent or content differs.
pub fn delete_ingress_proof_if_unchanged(
    tx: &crate::scoped_tx::ScopedTxMut<crate::scoped_tx::Cache>,
    tx_id: H256,
    expected: CompactCachedIngressProof,
) -> eyre::Result<bool> {
    let address = expected.address;
    let chunk_start = expected.proof.chunk_start;
    match tx
        .cursor_dup_read::<IngressProofs>()?
        .seek_by_key_subkey(
            tx_id,
            IngressProofSubKey {
                address,
                chunk_start,
            },
        )?
        .filter(|current| current.address == address && current.proof.chunk_start == chunk_start)
    {
        // Compare inner CachedIngressProof (derives PartialEq); the wrapper does not.
        Some(current) if current.0 == expected.0 => {
            tx.delete::<IngressProofs>(tx_id, Some(current))?;
            Ok(true)
        }
        _ => Ok(false),
    }
}

/// Result of applying the ingress proof replacement and signer-limit policy.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum StoreOutcome {
    Stored,
    Replaced,
    DroppedAsDuplicate,
    RejectedOverLimit,
}

pub fn store_ingress_proof(
    db: &DatabaseProvider,
    ingress_proof: &IngressProof,
    signer: &IrysSigner,
    geometry: &irys_types::data_tree::Geometry,
    new_anchor_height: Option<u64>,
    minimum_valid_anchor_height: u64,
    reanchor_margin: u64,
    anchor_height: impl Fn(H256) -> eyre::Result<Option<u64>>,
) -> eyre::Result<StoreOutcome> {
    use crate::db::DatabaseProviderCacheExt as _;
    db.update_cache_eyre(|rw_tx| {
        store_ingress_proof_checked(
            rw_tx,
            ingress_proof,
            signer,
            geometry,
            new_anchor_height,
            minimum_valid_anchor_height,
            reanchor_margin,
            anchor_height,
        )
    })
}

pub fn store_ingress_proof_checked(
    tx: &crate::scoped_tx::ScopedTxMut<crate::scoped_tx::Cache>,
    ingress_proof: &IngressProof,
    signer: &IrysSigner,
    geometry: &irys_types::data_tree::Geometry,
    new_anchor_height: Option<u64>,
    minimum_valid_anchor_height: u64,
    reanchor_margin: u64,
    anchor_height: impl Fn(H256) -> eyre::Result<Option<u64>>,
) -> eyre::Result<StoreOutcome> {
    store_ingress_proof_for_address_checked(
        tx,
        ingress_proof,
        signer.address(),
        geometry,
        new_anchor_height,
        minimum_valid_anchor_height,
        reanchor_margin,
        anchor_height,
        false,
    )
}

fn store_ingress_proof_for_address_checked(
    tx: &crate::scoped_tx::ScopedTxMut<crate::scoped_tx::Cache>,
    ingress_proof: &IngressProof,
    address: IrysAddress,
    geometry: &irys_types::data_tree::Geometry,
    new_anchor_height: Option<u64>,
    minimum_valid_anchor_height: u64,
    reanchor_margin: u64,
    anchor_height: impl Fn(H256) -> eyre::Result<Option<u64>>,
    from_peer: bool,
) -> eyre::Result<StoreOutcome> {
    let data_commitment = ingress_proof.data_commitment(geometry)?;
    let new_covers_whole_tx = ingress_proof.chunk_start == 0
        && ingress_proof.chunk_end == geometry.chunk_count(ingress_proof.data_size)?;
    let cdr = tx.get::<CachedDataRoots>(data_commitment)?.ok_or_else(|| {
        eyre::eyre!("Data commitment {data_commitment} not found in CachedDataRoots")
    })?;
    eyre::ensure!(
        cdr.txid_set.contains(&ingress_proof.tx_id),
        "Ingress proof transaction {} is not a member of cached commitment {data_commitment}",
        ingress_proof.tx_id
    );
    eyre::ensure!(
        (cdr.data_root, cdr.data_size) == (ingress_proof.data_root, ingress_proof.data_size),
        "Ingress proof transaction fields do not match CachedDataRoots"
    );
    let tx_id = ingress_proof.tx_id;

    let mut cursor = tx.cursor_dup_read::<IngressProofs>()?;
    let walker = cursor.walk_dup(
        Some(tx_id),
        Some(IngressProofSubKey {
            address,
            chunk_start: 0,
        }),
    )?;
    let mut existing_proofs = Vec::new();
    for entry in walker {
        let (_, proof) = entry?;
        if proof.address != address {
            break;
        }
        existing_proofs.push(proof);
    }

    let stored_anchor_heights = existing_proofs
        .iter()
        .map(|existing| anchor_height(existing.proof.anchor))
        .collect::<eyre::Result<Vec<_>>>()?;
    let mut replace = vec![false; existing_proofs.len()];
    for (index, existing) in existing_proofs.iter().enumerate() {
        let old = &existing.proof;
        let ranges_overlap =
            ingress_proof.chunk_start < old.chunk_end && old.chunk_start < ingress_proof.chunk_end;
        if !ranges_overlap {
            continue;
        }

        let ranges_equal = ingress_proof.chunk_start == old.chunk_start
            && ingress_proof.chunk_end == old.chunk_end;
        let stored_anchor_height = stored_anchor_heights[index];
        let old_is_live =
            stored_anchor_height.is_some_and(|height| height >= minimum_valid_anchor_height);

        if !old_is_live {
            replace[index] = true;
            continue;
        }

        let new_anchor_is_past_margin = new_anchor_height.is_some_and(|new_height| {
            stored_anchor_height
                .is_some_and(|old_height| new_height > old_height.saturating_add(reanchor_margin))
        });
        if ranges_equal {
            if new_anchor_is_past_margin {
                replace[index] = true;
            } else {
                return Ok(StoreOutcome::DroppedAsDuplicate);
            }
            continue;
        }

        // A strictly wider containing proof from a peer must double the stored
        // length within a re-anchor window, or cover the whole tx. This bounds the
        // replacements a peer can force to about log2 of the chunk count, not one per
        // added chunk. The whole-tx proof is the widest possible, so it ends the chain.
        // This node's own proofs are not bounded: they grow only as its held runs and
        // complete units grow, and dropping them would make the sweep sign them again.
        let new_contains_old = ingress_proof.chunk_start <= old.chunk_start
            && ingress_proof.chunk_end >= old.chunk_end;
        let new_anchor_not_older = new_anchor_height
            .zip(stored_anchor_height)
            .is_some_and(|(new_height, old_height)| new_height >= old_height);
        let new_range_at_least_doubles = new_contains_old && {
            let new_range_len =
                u64::from(ingress_proof.chunk_end) - u64::from(ingress_proof.chunk_start);
            let old_range_len = u64::from(old.chunk_end) - u64::from(old.chunk_start);
            new_range_len >= old_range_len * 2
        };
        if new_contains_old
            && new_anchor_not_older
            && (!from_peer
                || new_anchor_is_past_margin
                || new_range_at_least_doubles
                || new_covers_whole_tx)
        {
            replace[index] = true;
        } else {
            return Ok(StoreOutcome::DroppedAsDuplicate);
        }
    }

    let resulting_proof_count =
        existing_proofs.len() - replace.iter().filter(|replace| **replace).count() + 1;
    if resulting_proof_count > usize::from(MAX_STORED_INGRESS_PROOFS_PER_SIGNER) {
        let new_anchor_is_live =
            new_anchor_height.is_some_and(|height| height >= minimum_valid_anchor_height);
        if !new_anchor_is_live {
            return Ok(StoreOutcome::RejectedOverLimit);
        }

        let mut proofs_over_limit =
            resulting_proof_count - usize::from(MAX_STORED_INGRESS_PROOFS_PER_SIGNER);
        let mut dead_proofs = existing_proofs
            .iter()
            .zip(&stored_anchor_heights)
            .enumerate()
            .filter_map(|(index, (existing, height))| {
                (!replace[index]
                    && !height.is_some_and(|height| height >= minimum_valid_anchor_height))
                .then_some((index, existing.proof.chunk_start))
            })
            .collect::<Vec<_>>();
        dead_proofs.sort_unstable_by_key(|(_, chunk_start)| *chunk_start);
        for (index, _) in dead_proofs.into_iter().take(proofs_over_limit) {
            replace[index] = true;
            proofs_over_limit -= 1;
        }

        if proofs_over_limit > 0 {
            let oldest_live = existing_proofs
                .iter()
                .zip(&stored_anchor_heights)
                .enumerate()
                .filter_map(|(index, (existing, height))| {
                    if replace[index] {
                        return None;
                    }
                    let height = (*height)?;
                    (height >= minimum_valid_anchor_height).then_some((
                        index,
                        height,
                        existing.proof.chunk_start,
                    ))
                })
                .min_by_key(|(_, height, chunk_start)| (*height, *chunk_start));
            let Some((oldest_index, oldest_height, _)) = oldest_live else {
                return Ok(StoreOutcome::RejectedOverLimit);
            };
            if !new_anchor_height.is_some_and(|new_height| new_height > oldest_height) {
                return Ok(StoreOutcome::RejectedOverLimit);
            }
            replace[oldest_index] = true;
        }
    }

    let outcome = if replace.iter().any(|replace| *replace) {
        StoreOutcome::Replaced
    } else {
        StoreOutcome::Stored
    };
    for (existing, replace) in existing_proofs.into_iter().zip(replace) {
        if replace {
            tx.delete::<IngressProofs>(tx_id, Some(existing))?;
        }
    }

    tx.put::<IngressProofs>(
        tx_id,
        CompactCachedIngressProof(CachedIngressProof {
            address,
            proof: ingress_proof.clone(),
        }),
    )?;
    Ok(outcome)
}

pub fn store_external_ingress_proof_checked(
    tx: &crate::scoped_tx::ScopedTxMut<crate::scoped_tx::Cache>,
    ingress_proof: &IngressProof,
    address: IrysAddress,
    geometry: &irys_types::data_tree::Geometry,
    new_anchor_height: Option<u64>,
    minimum_valid_anchor_height: u64,
    reanchor_margin: u64,
    anchor_height: impl Fn(H256) -> eyre::Result<Option<u64>>,
) -> eyre::Result<StoreOutcome> {
    store_ingress_proof_for_address_checked(
        tx,
        ingress_proof,
        address,
        geometry,
        new_anchor_height,
        minimum_valid_anchor_height,
        reanchor_margin,
        anchor_height,
        true,
    )
}

/// Stores block index data in the database for a given block.
///
/// Decomposes the block header into individual LedgerIndexItems for efficient storage
/// and pruning. Each ledger (Publish, Submit, etc.) is stored as a separate SubKey under the
/// block_height, allowing ledgers to be pruned independently without affecting others in the block.
pub fn insert_block_index_items_for_block<T: DbTxMut>(
    tx: &T,
    block: &IrysBlockHeader,
) -> eyre::Result<()> {
    // Loop though each ledger in the blocks data_ledger list  and
    // create a CompactLedgerIndexItem for it at that height
    // Build a CompactIrysBlockIndexItem wrapper for each LedgerIndexItem
    // Post all of them to the DB with a single write TX

    // Delete any existing dups for this height to make the insert idempotent
    let _ = tx.delete::<IrysBlockIndexItems>(block.height, None);

    for data_ledger in block.data_ledgers.iter() {
        // Create a LedgerIndexItem for each data ledger in the block
        let ledger_enum = DataLedger::try_from(data_ledger.ledger_id)?;
        let ledger_index_item = LedgerIndexItem {
            total_chunks: data_ledger.total_chunks,
            tx_root: data_ledger.tx_root,
            ledger: ledger_enum,
        };

        // Convert it to a compact type for db persistence
        let compact_ledger_index_item = CompactLedgerIndexItem(ledger_index_item);

        // Use the db write tx to persist the entry at the specified block_height
        tx.put::<IrysBlockIndexItems>(block.height, compact_ledger_index_item)?;
    }

    // Update the block hash index as well
    tx.put::<MigratedBlockHashes>(block.height, block.block_hash)?;

    Ok(())
}

/// Reconstructs a BlockIndexItem from the db for a given block height.
///
/// Retrieves block_hash and all LedgerIndexItems at the specified height, then combines them
/// into a single BlockIndexItem structure used for chunk validation during mining.
pub fn block_index_item_by_height<T: DbTx>(
    tx: &T,
    height: &BlockHeight,
) -> eyre::Result<BlockIndexItem> {
    // Step 1: Retrieve CompactLedgerIndexItems for each DataLedger at the given block_height.
    let mut cursor = tx.cursor_dup_read::<IrysBlockIndexItems>()?;
    let walker = cursor.walk_dup(Some(*height), None)?; // iterate over all subkeys
    let ledger_index_items: Vec<(BlockHeight, CompactLedgerIndexItem)> =
        walker.collect::<Result<Vec<_>, DatabaseError>>()?;

    // Step 2: Retrieve the block_hash
    let block_hash = tx
        .get::<MigratedBlockHashes>(*height)?
        .ok_or_else(|| eyre::eyre!("No block hash found at height {}", height))?;

    // Step 3: Transform the CompactLedgerIndexItems into a single BlockIndexItem.
    // This transformation is necessary because:
    // - CompactLedgerIndexItem: Optimized for pruning term ledgers efficiently
    // - BlockIndexItem: Optimized for validation of chunks within a block (mining)
    let mut ledgers: Vec<LedgerIndexItem> = Vec::new();
    for ledger_item in &ledger_index_items {
        ledgers.push(LedgerIndexItem {
            total_chunks: ledger_item.1.total_chunks,
            tx_root: ledger_item.1.tx_root,
            ledger: ledger_item.1.ledger,
        });
    }

    // Step 4: Build and return the BlockIndexItem
    let num_ledgers: u8 = ledger_index_items.len().try_into()?;
    let block_index_item = BlockIndexItem {
        num_ledgers,
        block_hash,
        ledgers,
    };

    Ok(block_index_item)
}

/// Deletes all LedgerIndexItems for the specified ledger bounded by the height range.
///
/// This function preserves LedgerIndexItems for other ledgers at the same heights,
/// only removing entries that match the target ledger.
pub fn prune_ledger_range<T: DbTxMut, U: RangeBounds<BlockHeight>>(
    tx: &T,
    ledger: DataLedger,
    range: U,
) -> eyre::Result<()> {
    let mut cursor = tx.cursor_write::<IrysBlockIndexItems>()?;
    let mut range_walker = cursor.walk_range(range)?;

    while let Some(result) = range_walker.next() {
        let (_height, item) = result?;
        if item.ledger == ledger {
            range_walker.delete_current()?;
        }
    }
    Ok(())
}

/// Inserts a single [`BlockIndexItem`] into the block index tables.
///
/// Writes the `block_hash` to [`MigratedBlockHashes`] and each [`LedgerIndexItem`]
/// to [`IrysBlockIndexItems`]. Used by the migration path and `push_item`.
pub fn insert_block_index_item<T: DbTxMut>(
    tx: &T,
    height: BlockHeight,
    item: &BlockIndexItem,
) -> eyre::Result<()> {
    // Delete any existing dups for this height to make the insert idempotent
    let _ = tx.delete::<IrysBlockIndexItems>(height, None);

    tx.put::<MigratedBlockHashes>(height, item.block_hash)?;
    for ledger_item in &item.ledgers {
        tx.put::<IrysBlockIndexItems>(height, CompactLedgerIndexItem(ledger_item.clone()))?;
    }
    Ok(())
}

/// Returns the latest (highest) block height in the block index, or `None` if empty.
pub fn block_index_latest_height<T: DbTx>(tx: &T) -> eyre::Result<Option<u64>> {
    let mut cursor = tx.cursor_read::<MigratedBlockHashes>()?;
    Ok(cursor.last()?.map(|(height, _)| height))
}

/// Returns the canonical migrated block hash recorded at `height`.
pub fn block_index_hash_by_height<T: DbTx>(
    tx: &T,
    height: BlockHeight,
) -> eyre::Result<Option<H256>> {
    Ok(tx.get::<MigratedBlockHashes>(height)?)
}

/// Returns the number of blocks stored in the block index.
pub fn block_index_num_blocks<T: DbTx>(tx: &T) -> eyre::Result<u64> {
    let count = tx.entries::<MigratedBlockHashes>()?;
    Ok(u64::try_from(count)?)
}

/// Deletes block index entries for all heights in the given range from both tables.
///
/// Used for rollback operations. Removes entries from both [`IrysBlockIndexItems`]
/// and [`MigratedBlockHashes`].
pub fn delete_block_index_range<T: DbTxMut, U: RangeBounds<BlockHeight> + Clone>(
    tx: &T,
    range: U,
) -> eyre::Result<()> {
    // Delete from IrysBlockIndexItems
    let mut cursor = tx.cursor_write::<IrysBlockIndexItems>()?;
    let mut range_walker = cursor.walk_range(range.clone())?;
    while let Some(result) = range_walker.next() {
        let (_height, _item) = result?;
        range_walker.delete_current()?;
    }
    drop(range_walker);
    drop(cursor);

    // Delete from MigratedBlockHashes
    let mut cursor = tx.cursor_write::<MigratedBlockHashes>()?;
    let mut range_walker = cursor.walk_range(range)?;
    while let Some(result) = range_walker.next() {
        let (_height, _hash) = result?;
        range_walker.delete_current()?;
    }

    Ok(())
}

pub fn walk_all<T: Table, TX: DbTx>(
    read_tx: &TX,
) -> eyre::Result<Vec<(<T as Table>::Key, <T as Table>::Value)>> {
    let mut read_cursor = read_tx.cursor_read::<T>()?;
    let walker = read_cursor.walk(None)?;
    Ok(walker.collect::<Result<Vec<_>, _>>()?)
}

pub fn set_database_schema_version<T: DbTxMut>(
    tx: &T,
    version: DatabaseVersion,
) -> Result<(), DatabaseError> {
    tx.put::<Metadata>(
        MetadataKey::DBSchemaVersion,
        (version as u32).to_le_bytes().to_vec(),
    )
}

pub fn database_schema_version<T: DbTx>(tx: &mut T) -> Result<Option<u32>, DatabaseError> {
    if let Some(bytes) = tx.get::<Metadata>(MetadataKey::DBSchemaVersion)? {
        let arr: [u8; 4] = bytes.as_slice().try_into().map_err(|_| {
            DatabaseError::Other(
                "Db schema version metadata does not have exactly 4 bytes".to_string(),
            )
        })?;

        Ok(Some(u32::from_le_bytes(arr)))
    } else {
        Ok(None)
    }
}

/// The finalized block last sent to the execution layer.
///
/// Stored before the fork-choice update that announces it, so a restart can
/// never announce, or open a reorg window below, a lower finalized block. The
/// block index derives a finalized height from its tip, but the tip can go down
/// (a stop between the fork-choice update and migration, or a partition
/// recovery onto a fork that is not taller). This record cannot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FinalizedBlock {
    pub height: BlockHeight,
    pub block_hash: BlockHash,
}

const FINALIZED_BLOCK_RECORD_LEN: usize = 8 + 32;

/// Reads the [`FinalizedBlock`] record. `None` when no fork-choice update has
/// stored one yet, or an operator rollback deleted it.
pub fn finalized_block<T: DbTx>(tx: &T) -> eyre::Result<Option<FinalizedBlock>> {
    let Some(bytes) = tx.get::<Metadata>(MetadataKey::FinalizedBlock)? else {
        return Ok(None);
    };
    let record: [u8; FINALIZED_BLOCK_RECORD_LEN] = bytes.as_slice().try_into().map_err(|_| {
        eyre::eyre!(
            "finalized block record has {} bytes, expected {FINALIZED_BLOCK_RECORD_LEN}",
            bytes.len()
        )
    })?;
    let (height, block_hash) = record.split_at(8);
    Ok(Some(FinalizedBlock {
        height: u64::from_be_bytes(height.try_into().expect("8-byte split")),
        block_hash: BlockHash::from_slice(block_hash),
    }))
}

/// Stores `block` as the [`FinalizedBlock`] record.
///
/// The record only advances. The same block again is a no-op. A lower height,
/// or a different block at the same height, is an error: either means the
/// caller is about to announce a finalized block that contradicts one it
/// already announced.
pub fn advance_finalized_block<T: DbTxMut + DbTx>(
    tx: &T,
    block: &FinalizedBlock,
) -> eyre::Result<()> {
    if let Some(stored) = finalized_block(tx)? {
        if stored == *block {
            return Ok(());
        }
        eyre::ensure!(
            block.height > stored.height,
            "finalized block would recede or conflict: stored {}@{}, new {}@{}",
            stored.block_hash,
            stored.height,
            block.block_hash,
            block.height,
        );
    }
    let mut record = Vec::with_capacity(FINALIZED_BLOCK_RECORD_LEN);
    record.extend_from_slice(&block.height.to_be_bytes());
    record.extend_from_slice(block.block_hash.as_bytes());
    tx.put::<Metadata>(MetadataKey::FinalizedBlock, record)?;
    Ok(())
}

/// Deletes the [`FinalizedBlock`] record. Only an operator rollback below the
/// finalized block does this; the node then derives finalized from the block
/// index again.
pub fn delete_finalized_block<T: DbTxMut>(tx: &T) -> eyre::Result<()> {
    tx.delete::<Metadata>(MetadataKey::FinalizedBlock, None)?;
    Ok(())
}

/// Resolves the ordered transaction headers of one ledger of a migrated block.
///
/// Fails closed: a tx id with no header row aborts the read rather than yielding a truncated
/// ledger — a dropped tx would shift the derived `tx_start_offset` of every surviving tx, so a
/// short result silently misrepresents canonical contents.
pub fn block_ledger_tx_headers<T: DbTx>(
    tx: &T,
    header: &IrysBlockHeader,
    ledger: DataLedger,
) -> eyre::Result<Vec<DataTransactionHeader>> {
    let ledger_id = ledger.get_id();
    let Some(data_ledger) = header
        .data_ledgers
        .iter()
        .find(|dl| dl.ledger_id == ledger_id)
    else {
        return Ok(Vec::new());
    };
    let mut txs = Vec::with_capacity(data_ledger.tx_ids.0.len());
    for tx_id in &data_ledger.tx_ids.0 {
        let header = tx_header_by_txid(tx, tx_id)?
            .ok_or_else(|| eyre::eyre!("canonical block missing tx header for {tx_id}"))?;
        txs.push(header);
    }
    Ok(txs)
}

/// Appends a block-stream event to the durable log, assigning and returning the next monotonic
/// `seq`.
///
/// Appends are serialized by the consensus environment's writer gate / single RW txn:
/// confirmation and migration append inside their canonical txns; the producer appends only
/// during startup reconciliation. Reading the last key and incrementing within the same write
/// transaction is race-free. `seq` keys sort numerically because reth encodes integer DB keys
/// big-endian (the same property the block-index range scans rely on).
pub fn append_block_stream_event<T: DbTx + DbTxMut>(tx: &T, value: Vec<u8>) -> eyre::Result<u64> {
    let next_seq = {
        let mut cursor = tx.cursor_read::<IrysBlockStreamEvents>()?;
        match cursor.last()? {
            Some((seq, _)) => seq
                .checked_add(1)
                .ok_or_else(|| eyre::eyre!("block-stream seq overflow"))?,
            None => 0,
        }
    };
    tx.put::<IrysBlockStreamEvents>(next_seq, value)?;
    Ok(next_seq)
}

/// Reads block-stream events with `seq >= from_seq`, ascending and unbounded — callers cap the
/// span via `from_seq`.
pub fn read_block_stream_from<T: DbTx>(tx: &T, from_seq: u64) -> eyre::Result<Vec<(u64, Vec<u8>)>> {
    let mut cursor = tx.cursor_read::<IrysBlockStreamEvents>()?;
    let mut events = Vec::new();
    for entry in cursor.walk(Some(from_seq))? {
        events.push(entry?);
    }
    Ok(events)
}

/// Reads up to `limit` block-stream events with `seq >= from_seq`, ascending — the bounded page served
/// on `GET /internal/blocks/events`. Unlike [`read_block_stream_from`], the walk is capped at `limit` so
/// a large log cannot be drained into a single response.
pub fn read_block_stream_range<T: DbTx>(
    tx: &T,
    from_seq: u64,
    limit: usize,
) -> eyre::Result<Vec<(u64, Vec<u8>)>> {
    let mut cursor = tx.cursor_read::<IrysBlockStreamEvents>()?;
    let mut events = Vec::new();
    for entry in cursor.walk(Some(from_seq))?.take(limit) {
        events.push(entry?);
    }
    Ok(events)
}

/// Returns the highest `seq` in the block-stream log, or `None` if empty. Lets the producer rebuild
/// its in-memory de-dup state from just the log tail on startup, without reading the whole log.
pub fn block_stream_latest_seq<T: DbTx>(tx: &T) -> eyre::Result<Option<u64>> {
    let mut cursor = tx.cursor_read::<IrysBlockStreamEvents>()?;
    Ok(cursor.last()?.map(|(seq, _)| seq))
}

/// Returns the lowest `seq` still retained in the block-stream log (the first key), or `None` if the log
/// is empty. Count-based pruning advances this floor over time, so a poll cursor below it is a truncation
/// rather than a contiguous resume point.
pub fn block_stream_lowest_seq<T: DbTx>(tx: &T) -> eyre::Result<Option<u64>> {
    let mut cursor = tx.cursor_read::<IrysBlockStreamEvents>()?;
    Ok(cursor.first()?.map(|(seq, _)| seq))
}

/// Returns `(lowest_retained_seq, logical_len)` for the block-stream log in one read: the lowest retained
/// `seq` (the prune floor, `0` if empty) and the current highest retained `seq` plus one (`0` if empty —
/// no high-watermark is persisted, so a fully emptied log reports `0`). Shared by the SSE `subscribe`
/// snapshot and the `/events` poll so both derive the cursor window from one read; each clamps that
/// window differently by design, so only the read is shared, never the clamp.
pub fn block_stream_log_bounds<T: DbTx>(tx: &T) -> eyre::Result<(u64, u64)> {
    let lowest = block_stream_lowest_seq(tx)?.unwrap_or(0);
    let logical_len = match block_stream_latest_seq(tx)? {
        Some(seq) => seq
            .checked_add(1)
            .ok_or_else(|| eyre::eyre!("block-stream seq overflow"))?,
        None => 0,
    };
    Ok((lowest, logical_len))
}

/// Prunes block-stream events with `seq < keep_from_seq` — count-based retention, deleting the
/// oldest beyond the configured window.
pub fn prune_block_stream_below<T: DbTxMut>(tx: &T, keep_from_seq: u64) -> eyre::Result<()> {
    if keep_from_seq == 0 {
        return Ok(());
    }
    let mut cursor = tx.cursor_write::<IrysBlockStreamEvents>()?;
    let mut range_walker = cursor.walk_range(0..keep_from_seq)?;
    while let Some(result) = range_walker.next() {
        result?;
        range_walker.delete_current()?;
    }
    Ok(())
}

/// Set the schema version in the cache database's `CacheMetadata` table.
pub fn set_cache_database_schema_version<T: DbTxMut>(
    tx: &T,
    version: DatabaseVersion,
) -> Result<(), DatabaseError> {
    tx.put::<CacheMetadata>(
        MetadataKey::DBSchemaVersion,
        u32::from(version).to_le_bytes().to_vec(),
    )
}

/// Read the schema version from the cache database's `CacheMetadata` table.
pub fn cache_database_schema_version<T: DbTx>(tx: &mut T) -> Result<Option<u32>, DatabaseError> {
    if let Some(bytes) = tx.get::<CacheMetadata>(MetadataKey::DBSchemaVersion)? {
        let arr: [u8; 4] = bytes.as_slice().try_into().map_err(|_| {
            DatabaseError::Other(
                "Cache DB schema version metadata does not have exactly 4 bytes".to_string(),
            )
        })?;
        Ok(Some(u32::from_le_bytes(arr)))
    } else {
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        block_header_by_hash, commitment_tx_by_txid, db::IrysDatabaseExt as _,
        insert_commitment_tx, tables::ConsensusTables,
    };
    #[cfg(feature = "arbitrary")]
    use arbitrary::Arbitrary as _;
    use irys_types::{CommitmentTransaction, DataTransactionHeader, H256, IrysBlockHeader};
    use rand::Rng as _;
    use reth_db::Database as _;

    use super::{
        IrysDatabaseArgs as _, insert_block_header, insert_tx_header, open_or_create_db,
        tx_header_by_txid,
    };

    #[test]
    fn cached_unpacked_chunk_reads_body_and_local_data_size() -> eyre::Result<()> {
        use super::{cache_chunk, cache_data_root, cached_unpacked_chunk};
        use crate::DatabaseProvider;
        use crate::db::{DatabaseProviderCacheExt as _, DatabaseProviderTestExt as _};
        use irys_types::data_tree::Geometry;
        use irys_types::{
            DataCommitment, DataRoot, DataTransactionHeaderV1, DataTransactionHeaderV1WithMetadata,
            DataTransactionMetadata, TxChunkOffset, UnpackedChunk,
        };

        let path = irys_testing_utils::utils::TempDirBuilder::new().build();
        let db = DatabaseProvider::for_testing(path.path(), &path.path().join("cache"))?;
        let geometry = Geometry::TESTING;
        let data_root = DataRoot(H256::random());
        let header = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1 {
                data_root,
                data_size: 32,
                ..Default::default()
            },
            metadata: DataTransactionMetadata::new(),
        });
        let data_commitment = header.data_commitment(&geometry);
        let chunk = UnpackedChunk {
            data_root,
            data_size: 32,
            data_path: vec![1, 2, 3].into(),
            bytes: vec![9_u8; 32].into(),
            tx_offset: TxChunkOffset::from(0),
        };
        db.update_cache_eyre(|tx| {
            cache_data_root(tx, &header, None, &geometry)?;
            cache_chunk(tx, &chunk, &geometry)?;
            Ok(())
        })?;

        let read = db
            .view_cache_eyre(|tx| {
                cached_unpacked_chunk(tx, data_commitment, TxChunkOffset::from(0), &geometry)
            })?
            .expect("cached body");
        assert_eq!(read.data_size, 32, "data_size comes from CachedDataRoots");
        assert_eq!(
            read.data_root, data_root,
            "data_root comes from CachedDataRoots"
        );
        assert_eq!(read.bytes.0, vec![9_u8; 32]);
        assert_eq!(read.data_path, chunk.data_path);

        assert!(
            db.view_cache_eyre(|tx| cached_unpacked_chunk(
                tx,
                DataCommitment(H256::random()),
                TxChunkOffset::from(0),
                &geometry
            ))?
            .is_none()
        );
        assert!(
            db.view_cache_eyre(|tx| cached_unpacked_chunk(
                tx,
                data_commitment,
                TxChunkOffset::from(1),
                &geometry
            ))?
            .is_none()
        );
        Ok(())
    }

    #[test]
    fn cached_unpacked_chunk_is_none_when_body_reclaimed() -> eyre::Result<()> {
        use super::{cache_chunk, cache_data_root, cached_unpacked_chunk};
        use crate::DatabaseProvider;
        use crate::db::{DatabaseProviderCacheExt as _, DatabaseProviderTestExt as _};
        use crate::tables::CachedChunks;
        use irys_types::data_tree::Geometry;
        use irys_types::{
            DataRoot, DataTransactionHeaderV1, DataTransactionHeaderV1WithMetadata,
            DataTransactionMetadata, TxChunkOffset, UnpackedChunk,
        };

        let path = irys_testing_utils::utils::TempDirBuilder::new().build();
        let db = DatabaseProvider::for_testing(path.path(), &path.path().join("cache"))?;
        let geometry = Geometry::TESTING;
        let data_root = DataRoot(H256::random());
        let header = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1 {
                data_root,
                data_size: 32,
                ..Default::default()
            },
            metadata: DataTransactionMetadata::new(),
        });
        let data_commitment = header.data_commitment(&geometry);
        let chunk = UnpackedChunk {
            data_root,
            data_size: 32,
            data_path: vec![1, 2, 3].into(),
            bytes: vec![9_u8; 32].into(),
            tx_offset: TxChunkOffset::from(0),
        };
        let body_key = chunk.chunk_key(&geometry);
        db.update_cache_eyre(|tx| {
            cache_data_root(tx, &header, None, &geometry)?;
            cache_chunk(tx, &chunk, &geometry)?;
            let mut row = tx.get::<CachedChunks>(body_key)?.expect("row");
            row.chunk = None;
            tx.put::<CachedChunks>(body_key, row)?;
            Ok(())
        })?;

        assert!(
            db.view_cache_eyre(|tx| cached_unpacked_chunk(
                tx,
                data_commitment,
                TxChunkOffset::from(0),
                &geometry
            ))?
            .is_none()
        );
        Ok(())
    }
    use reth_db::mdbx::DatabaseArguments;

    /// Two commitments of one data tree root can carry byte-identical chunk
    /// paths. Each keeps its own index row and body, and pruning one leaves
    /// the other readable.
    #[test]
    fn two_sizes_of_one_root_keep_their_own_cached_bodies() -> eyre::Result<()> {
        use super::{
            cache_chunk_verified, cached_chunk_by_chunk_offset,
            delete_cached_chunks_by_data_commitment,
        };
        use crate::DatabaseProvider;
        use crate::db::{DatabaseProviderCacheExt as _, DatabaseProviderTestExt as _};
        use irys_types::data_tree::{Geometry, data_commitment};
        use irys_types::{Base64, DataRoot, TxChunkOffset, UnpackedChunk};

        let path = irys_testing_utils::utils::TempDirBuilder::new().build();
        let db = DatabaseProvider::for_testing(path.path(), &path.path().join("cache"))?;
        let geometry = Geometry::TESTING;
        let root = DataRoot(H256::repeat_byte(0x2A));
        let chunk_of_size = |data_size: u64| UnpackedChunk {
            data_root: root,
            data_size,
            data_path: Base64(vec![9_u8; 64]),
            bytes: Base64(vec![7_u8; 32]),
            tx_offset: TxChunkOffset::from(0),
        };
        let small = chunk_of_size(64);
        let large = chunk_of_size(96);
        assert_eq!(small.data_path, large.data_path);
        let small_commitment = data_commitment(&geometry, root, 64);
        let large_commitment = data_commitment(&geometry, root, 96);
        assert_ne!(small_commitment, large_commitment);

        db.update_cache_eyre(|tx| {
            for (commitment, data_size) in [(small_commitment, 64), (large_commitment, 96)] {
                tx.put::<crate::tables::CachedDataRoots>(
                    commitment,
                    crate::db_cache::CachedDataRoot {
                        data_size,
                        data_root: root,
                        ..Default::default()
                    },
                )?;
            }
            Ok(())
        })?;
        let small_outcome =
            db.update_cache_eyre(|tx| cache_chunk_verified(tx, &small, &geometry))?;
        let large_outcome =
            db.update_cache_eyre(|tx| cache_chunk_verified(tx, &large, &geometry))?;
        assert_eq!(small_outcome, super::CacheChunkOutcome::Written);
        assert_eq!(large_outcome, super::CacheChunkOutcome::Written);

        let read = |commitment| {
            db.view_cache_eyre(|tx| {
                cached_chunk_by_chunk_offset(tx, commitment, TxChunkOffset::from(0))
            })
        };
        let (small_meta, small_body) = read(small_commitment)?.expect("small size is cached");
        let (large_meta, large_body) = read(large_commitment)?.expect("large size is cached");
        assert_ne!(small_meta.chunk_key, large_meta.chunk_key);
        assert_eq!(small_body.chunk, Some(small.bytes));
        assert_eq!(large_body.chunk, Some(large.bytes.clone()));

        db.update_cache_eyre(|tx| delete_cached_chunks_by_data_commitment(tx, small_commitment))?;
        assert!(read(small_commitment)?.is_none());
        let (_, large_body) = read(large_commitment)?.expect("large size survives the prune");
        assert_eq!(large_body.chunk, Some(large.bytes));
        Ok(())
    }

    #[test]
    fn version_2_capacity_header_stores_no_poa_chunk_row() -> eyre::Result<()> {
        use crate::tables::IrysPoAChunks;
        use irys_types::{Base64, DataLedger, IrysBlockHeaderV1};
        use reth_db::transaction::{DbTx as _, DbTxMut as _};

        let path = irys_testing_utils::utils::TempDirBuilder::new().build();
        let open = || {
            open_or_create_db(
                path.path(),
                ConsensusTables::ALL,
                DatabaseArguments::irys_testing().unwrap(),
            )
            .unwrap()
        };
        let db = open();

        let mut capacity = IrysBlockHeader::V2(IrysBlockHeaderV1::new_mock_header());
        capacity.poa.chunk = None;
        capacity.poa.tx_path = None;
        capacity.poa.data_path = None;
        capacity.poa.ledger_id = None;
        capacity.block_hash = H256::repeat_byte(1);
        capacity.height = 3;
        db.update_eyre(|tx| insert_block_header(tx, &capacity))?;
        assert!(
            db.view_eyre(|tx| Ok(tx.get::<IrysPoAChunks>(capacity.block_hash)?))?
                .is_none()
        );
        db.update_eyre(|tx| {
            tx.put::<IrysPoAChunks>(capacity.block_hash, Base64(vec![9]).into())?;
            Ok(())
        })?;
        let full = db
            .view_eyre(|tx| block_header_by_hash(tx, &capacity.block_hash, true))?
            .expect("header");
        assert!(
            full.poa.chunk.is_none(),
            "a stale capacity row is not a chunk"
        );
        let stripped = db
            .view_eyre(|tx| block_header_by_hash(tx, &capacity.block_hash, false))?
            .expect("header");
        assert!(stripped.poa.chunk.is_none());

        let mut data = IrysBlockHeader::V2(IrysBlockHeaderV1::new_mock_header());
        data.poa.ledger_id = Some(DataLedger::Publish.into());
        data.poa.tx_path = Some(Base64(vec![1; 16]));
        data.poa.data_path = Some(Base64(vec![2; 16]));
        data.poa.chunk = Some(Base64(vec![7; 4]));
        data.block_hash = H256::repeat_byte(2);
        data.height = 4;
        db.update_eyre(|tx| insert_block_header(tx, &data))?;
        let with_chunk = db
            .view_eyre(|tx| block_header_by_hash(tx, &data.block_hash, true))?
            .expect("data header");
        assert_eq!(with_chunk.poa.chunk, data.poa.chunk);
        let without_chunk = db
            .view_eyre(|tx| block_header_by_hash(tx, &data.block_hash, false))?
            .expect("stripped data header");
        assert!(without_chunk.poa.chunk.is_none());
        assert!(
            db.view_eyre(|tx| Ok(tx.get::<IrysPoAChunks>(data.block_hash)?))?
                .is_some(),
            "a stripped read leaves the data row"
        );

        let mut missing = data.clone();
        missing.block_hash = H256::repeat_byte(3);
        missing.poa.chunk = None;
        missing.height = 5;
        db.update_eyre(|tx| insert_block_header(tx, &missing))?;
        assert!(
            db.view_eyre(|tx| Ok(tx.get::<IrysPoAChunks>(missing.block_hash)?))?
                .is_none()
        );
        let missing_read = db.view_eyre(|tx| block_header_by_hash(tx, &missing.block_hash, true));
        assert!(
            missing_read.is_err(),
            "a full version 2 data read needs the chunk row, got {missing_read:?}"
        );
        let missing_stripped = db
            .view_eyre(|tx| block_header_by_hash(tx, &missing.block_hash, false))?
            .expect("stripped data header");
        assert!(missing_stripped.poa.chunk.is_none());

        let mut v1 = IrysBlockHeader::new_mock_header();
        let v1_chunk = v1.poa.chunk.clone();
        v1.block_hash = H256::repeat_byte(4);
        v1.height = 6;
        assert!(v1_chunk.is_some());
        db.update_eyre(|tx| insert_block_header(tx, &v1))?;
        let v1_read = db
            .view_eyre(|tx| block_header_by_hash(tx, &v1.block_hash, true))?
            .expect("version 1 header");
        assert_eq!(v1_read.poa.chunk, v1_chunk);
        let mut v1_missing = IrysBlockHeader::new_mock_header();
        v1_missing.poa.chunk = None;
        v1_missing.block_hash = H256::repeat_byte(5);
        v1_missing.height = 7;
        db.update_eyre(|tx| insert_block_header(tx, &v1_missing))?;
        let v1_missing_read = db
            .view_eyre(|tx| block_header_by_hash(tx, &v1_missing.block_hash, true))?
            .expect("version 1 still returns a header when the chunk row is absent");
        assert!(v1_missing_read.poa.chunk.is_none());

        drop(db);
        let db = open();
        let reloaded = db
            .view_eyre(|tx| block_header_by_hash(tx, &capacity.block_hash, true))?
            .expect("reloaded capacity header");
        assert!(reloaded.poa.chunk.is_none());
        let v1_reloaded = db
            .view_eyre(|tx| block_header_by_hash(tx, &v1.block_hash, true))?
            .expect("reloaded version 1 header");
        assert_eq!(v1_reloaded.poa.chunk, v1_chunk);
        let missing_reloaded =
            db.view_eyre(|tx| block_header_by_hash(tx, &missing.block_hash, true));
        assert!(
            missing_reloaded.is_err(),
            "a restart keeps the full data read in error, got {missing_reloaded:?}"
        );
        Ok(())
    }

    #[test]
    fn finalized_block_record_only_advances() -> eyre::Result<()> {
        use super::{
            FinalizedBlock, advance_finalized_block, delete_finalized_block, finalized_block,
        };

        let path = irys_testing_utils::utils::TempDirBuilder::new().build();
        let db = open_or_create_db(
            path.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().unwrap(),
        )
        .unwrap();

        assert_eq!(db.view_eyre(finalized_block)?, None);

        let first = FinalizedBlock {
            height: 5,
            block_hash: H256::random(),
        };
        db.update_eyre(|tx| advance_finalized_block(tx, &first))?;
        assert_eq!(db.view_eyre(finalized_block)?, Some(first));

        // The same block again is a no-op.
        db.update_eyre(|tx| advance_finalized_block(tx, &first))?;
        assert_eq!(db.view_eyre(finalized_block)?, Some(first));

        // A lower height, or another block at the same height, is refused.
        for refused in [
            FinalizedBlock {
                height: 4,
                block_hash: H256::random(),
            },
            FinalizedBlock {
                height: 5,
                block_hash: H256::random(),
            },
        ] {
            assert!(
                db.update_eyre(|tx| advance_finalized_block(tx, &refused))
                    .is_err(),
                "{refused:?} must be refused"
            );
            assert_eq!(db.view_eyre(finalized_block)?, Some(first));
        }

        let higher = FinalizedBlock {
            height: 6,
            block_hash: H256::random(),
        };
        db.update_eyre(|tx| advance_finalized_block(tx, &higher))?;
        assert_eq!(db.view_eyre(finalized_block)?, Some(higher));

        db.update_eyre(delete_finalized_block)?;
        assert_eq!(db.view_eyre(finalized_block)?, None);
        Ok(())
    }

    #[test]
    fn block_stream_log_append_read_prune() -> eyre::Result<()> {
        use super::{
            append_block_stream_event, block_stream_lowest_seq, prune_block_stream_below,
            read_block_stream_from, read_block_stream_range,
        };

        let path = irys_testing_utils::utils::TempDirBuilder::new().build();
        let db = open_or_create_db(
            path.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().unwrap(),
        )
        .unwrap();

        // Empty log: no floor, empty bounded range.
        assert_eq!(db.view_eyre(block_stream_lowest_seq)?, None);
        assert!(
            db.view_eyre(|tx| read_block_stream_range(tx, 0, 10))?
                .is_empty()
        );

        assert_eq!(
            db.update_eyre(|tx| append_block_stream_event(tx, b"a".to_vec()))?,
            0
        );
        assert_eq!(
            db.update_eyre(|tx| append_block_stream_event(tx, b"b".to_vec()))?,
            1
        );
        assert_eq!(
            db.update_eyre(|tx| append_block_stream_event(tx, b"c".to_vec()))?,
            2
        );

        let suffix = db.view_eyre(|tx| read_block_stream_from(tx, 1))?;
        assert_eq!(suffix, vec![(1, b"b".to_vec()), (2, b"c".to_vec())]);
        assert_eq!(db.view_eyre(block_stream_lowest_seq)?, Some(0));

        // Bounded range honours both from_seq and limit; limit 0 is an empty probe.
        let seqs: Vec<u64> = db
            .view_eyre(|tx| read_block_stream_range(tx, 1, 2))?
            .into_iter()
            .map(|(seq, _)| seq)
            .collect();
        assert_eq!(seqs, vec![1, 2]);
        assert!(
            db.view_eyre(|tx| read_block_stream_range(tx, 0, 0))?
                .is_empty()
        );

        // Cross the 0xFF byte boundary to prove numeric (big-endian) key ordering.
        for _ in 0..260 {
            db.update_eyre(|tx| append_block_stream_event(tx, b"x".to_vec()))?;
        }
        let seqs: Vec<u64> = db
            .view_eyre(|tx| read_block_stream_from(tx, 0))?
            .into_iter()
            .map(|(seq, _)| seq)
            .collect();
        assert!(
            seqs.windows(2).all(|w| w[0] < w[1]),
            "seq must sort numerically across the byte boundary"
        );
        assert_eq!(seqs.last().copied(), Some(262)); // 3 + 260 events ⇒ last seq 262

        db.update_eyre(|tx| prune_block_stream_below(tx, 260))?;
        let kept: Vec<u64> = db
            .view_eyre(|tx| read_block_stream_from(tx, 0))?
            .into_iter()
            .map(|(seq, _)| seq)
            .collect();
        assert_eq!(kept, vec![260, 261, 262]);
        assert_eq!(db.view_eyre(block_stream_lowest_seq)?, Some(260));
        Ok(())
    }

    #[test]
    fn block_stream_log_bounds_reports_floor_and_logical_len() -> eyre::Result<()> {
        use super::{append_block_stream_event, block_stream_log_bounds, prune_block_stream_below};

        let path = irys_testing_utils::utils::TempDirBuilder::new().build();
        let db = open_or_create_db(
            path.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().unwrap(),
        )
        .unwrap();

        // Empty log: floor 0, logical_len 0.
        assert_eq!(db.view_eyre(block_stream_log_bounds)?, (0, 0));

        for b in [b"a", b"b", b"c"] {
            db.update_eyre(|tx| append_block_stream_event(tx, b.to_vec()))?;
        } // seqs 0..=2 → logical_len 3
        assert_eq!(db.view_eyre(block_stream_log_bounds)?, (0, 3));

        // Pruning advances the floor; logical_len (highest seq + 1) is unchanged.
        db.update_eyre(|tx| prune_block_stream_below(tx, 2))?;
        assert_eq!(db.view_eyre(block_stream_log_bounds)?, (2, 3));
        Ok(())
    }

    #[test]
    fn insert_and_get_tests() -> eyre::Result<()> {
        let path = irys_testing_utils::utils::TempDirBuilder::new().build();
        println!("TempDir: {:?}", path);

        // Generate arbitrary metadata using Arbitrary trait with properly sized buffer
        let mut rng = rand::thread_rng();
        let (min, max) = irys_types::DataTransactionMetadata::size_hint(0);
        let length = max.unwrap_or(min.saturating_mul(4).max(256));
        let bytes: Vec<u8> = (0..length).map(|_| rng.r#gen()).collect();
        let mut u = arbitrary::Unstructured::new(&bytes);

        let tx_header =
            DataTransactionHeader::V1(irys_types::DataTransactionHeaderV1WithMetadata {
                tx: irys_types::DataTransactionHeaderV1::default(),
                metadata: irys_types::DataTransactionMetadata::arbitrary(&mut u)?,
            });

        let db = open_or_create_db(
            path.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().unwrap(),
        )
        .unwrap();

        // Write a Tx
        let _ = db.update(|tx| insert_tx_header(tx, &tx_header))?;

        // Read a Tx
        let result = db.view_eyre(|tx| tx_header_by_txid(tx, &tx_header.id))?;
        let result_as_v1 = result
            .as_ref()
            .and_then(|h| h.try_as_header_v1().cloned())
            .unwrap();
        assert_eq!(result_as_v1, tx_header.try_as_header_v1().cloned().unwrap());

        // Write a commitment tx
        let commitment_tx = CommitmentTransaction::V2(irys_types::CommitmentV2WithMetadata {
            tx: irys_types::CommitmentTransactionV2 {
                // Override some defaults to insure deserialization is working
                id: H256::from([10_u8; 32]),
                ..Default::default()
            },
            metadata: Default::default(),
        });
        let _ = db.update(|tx| insert_commitment_tx(tx, &commitment_tx))?;

        // Read a commitment tx
        let result = db.view_eyre(|tx| commitment_tx_by_txid(tx, &commitment_tx.id()))?;
        assert_eq!(result, Some(commitment_tx));

        let mut block_header = IrysBlockHeader::new_mock_header();
        block_header.block_hash.0[0] = 1;

        // Write a Block
        let _ = db.update(|tx| insert_block_header(tx, &block_header))?;

        // Read a Block
        let result = db.view_eyre(|tx| block_header_by_hash(tx, &block_header.block_hash, true))?;
        let result2 = db
            .view_eyre(|tx| block_header_by_hash(tx, &block_header.block_hash, false))?
            .unwrap();

        assert_eq!(result, Some(block_header.clone()));

        // check block is retrieved without its chunk
        block_header.poa.chunk = None;
        assert_eq!(result2, block_header);
        Ok(())
    }

    #[test]
    fn delete_peer_list_item_removes_it() -> eyre::Result<()> {
        use super::{delete_peer_list_item, insert_peer_list_item};
        use crate::tables::PeerListItems;
        use reth_db::transaction::DbTx as _;

        let path = irys_testing_utils::utils::TempDirBuilder::new().build();
        let db = open_or_create_db(
            path.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().unwrap(),
        )
        .unwrap();

        let peer_id = irys_types::IrysPeerId::from([7_u8; 20]);
        let peer = irys_types::PeerListItem {
            peer_id,
            mining_address: irys_types::IrysAddress::from([7_u8; 20]),
            reputation_score: irys_types::PeerScore::new(irys_types::PeerScore::INITIAL),
            response_time: 10,
            address: irys_types::PeerAddress {
                gossip: "127.0.0.1:8000".parse().unwrap(),
                api: "127.0.0.1:9000".parse().unwrap(),
                execution: irys_types::RethPeerInfo::default(),
            },
            last_seen: 0,
            is_online: true,
            protocol_version: irys_types::ProtocolVersion::default(),
            ..Default::default()
        };

        db.update_eyre(|tx| insert_peer_list_item(tx, &peer_id, &peer))?;
        assert!(
            db.view_eyre(|tx| Ok(tx.get::<PeerListItems>(peer_id)?.is_some()))?,
            "peer should be present after insert"
        );

        let deleted = db.update_eyre(|tx| delete_peer_list_item(tx, &peer_id))?;
        assert!(deleted, "delete should report the row existed");
        assert!(
            db.view_eyre(|tx| Ok(tx.get::<PeerListItems>(peer_id)?.is_none()))?,
            "peer should be gone after delete"
        );
        Ok(())
    }

    /// Builds a stored-able header at `height` whose commitment ledger carries
    /// `commitment_tx_ids`.
    fn header_with_commitments(height: u64, commitment_tx_ids: Vec<H256>) -> IrysBlockHeader {
        irys_testing_utils::mock_header_with_commitments(height, commitment_tx_ids)
    }

    #[test]
    fn canonical_commitment_included_height_requires_mbh() -> eyre::Result<()> {
        use crate::tables::MigratedBlockHashes;
        use crate::{canonical_commitment_included_height, set_commitment_tx_included_height};
        use reth_db::transaction::DbTxMut as _;

        let path = irys_testing_utils::utils::TempDirBuilder::new().build();
        let db = open_or_create_db(
            path.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().unwrap(),
        )
        .unwrap();
        let txid = H256::random();

        // Write inclusion height 10, but no MBH row yet -> not canonical.
        db.update(|tx| set_commitment_tx_included_height(tx, &txid, 10))??;
        assert_eq!(
            db.view(|tx| canonical_commitment_included_height(tx, &txid, 100))??,
            None
        );

        // MBH points at height 10 but no stored header for that hash -> the
        // MBH/IrysBlockHeaders cross-table disagreement now fails loud.
        db.update(|tx| tx.put::<MigratedBlockHashes>(10, H256::random()))??;
        assert!(
            db.view(|tx| canonical_commitment_included_height(tx, &txid, 100))?
                .is_err(),
            "missing canonical header for the MBH hash must be a cross-table Err"
        );

        // MBH points at a real stored header that does NOT carry the txid ->
        // stranded row, no canonical inclusion.
        let other_block = header_with_commitments(10, vec![H256::random()]);
        db.update(|tx| {
            insert_block_header(tx, &other_block)?;
            tx.put::<MigratedBlockHashes>(10, other_block.block_hash)?;
            Ok::<_, eyre::Report>(())
        })??;
        assert_eq!(
            db.view(|tx| canonical_commitment_included_height(tx, &txid, 100))??,
            None
        );

        // MBH points at a stored header that DOES carry the txid -> canonical.
        let including_block = header_with_commitments(10, vec![txid]);
        db.update(|tx| {
            insert_block_header(tx, &including_block)?;
            tx.put::<MigratedBlockHashes>(10, including_block.block_hash)?;
            Ok::<_, eyre::Report>(())
        })??;
        assert_eq!(
            db.view(|tx| canonical_commitment_included_height(tx, &txid, 100))??,
            Some(10)
        );

        // max_height below the inclusion height -> filtered out.
        assert_eq!(
            db.view(|tx| canonical_commitment_included_height(tx, &txid, 5))??,
            None
        );

        // Unknown tx -> None.
        assert_eq!(
            db.view(|tx| canonical_commitment_included_height(tx, &H256::random(), 100))??,
            None
        );
        Ok(())
    }

    /// A stranded metadata row (an orphaned tip left an `included_height` hint,
    /// and a different winning block later migrated at that height) must NOT
    /// read as canonical inclusion: the content check on the canonical header
    /// makes such rows harmless.
    #[test]
    fn canonical_commitment_included_height_ignores_stranded_row() -> eyre::Result<()> {
        use crate::tables::MigratedBlockHashes;
        use crate::{canonical_commitment_included_height, set_commitment_tx_included_height};
        use reth_db::transaction::DbTxMut as _;

        let path = irys_testing_utils::utils::TempDirBuilder::new().build();
        let db = open_or_create_db(
            path.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().unwrap(),
        )
        .unwrap();
        let txid = H256::random();

        // Stranded hint: the tx was confirmed at the orphaned tip at height 10,
        // but the block that actually migrated there carries different txs.
        let winning_block = header_with_commitments(10, vec![H256::random(), H256::random()]);
        db.update(|tx| {
            set_commitment_tx_included_height(tx, &txid, 10)?;
            insert_block_header(tx, &winning_block)?;
            tx.put::<MigratedBlockHashes>(10, winning_block.block_hash)?;
            Ok::<_, eyre::Report>(())
        })??;

        assert_eq!(
            db.view(|tx| canonical_commitment_included_height(tx, &txid, 100))??,
            None,
            "stranded row must not be treated as canonical inclusion"
        );
        Ok(())
    }

    /// Genesis first-includes its commitments but never flows through the
    /// migration metadata writer, so no dedup row is written for it at
    /// init. The startup backfill must write `included_height = 0` for each
    /// genesis commitment so the finalized lookup resolves them once genesis
    /// passes the reorg floor — and must be idempotent across boots.
    #[test]
    fn backfill_genesis_commitment_included_height_is_idempotent() -> eyre::Result<()> {
        use crate::DatabaseProvider;
        use crate::backfill_genesis_commitment_included_height;
        use crate::canonical_commitment_included_height;
        use crate::db::DatabaseProviderTestExt as _;
        use crate::tables::MigratedBlockHashes;
        use reth_db::transaction::DbTxMut as _;

        let path = irys_testing_utils::utils::TempDirBuilder::new().build();
        let db = DatabaseProvider::for_testing(path.path(), &path.path().join("cache"))?;

        // Persist genesis the way `persist_genesis_block_and_commitments` does:
        // header at height 0 carrying its commitment ledger, plus MBH[0].
        let c0 = H256::random();
        let c1 = H256::random();
        let genesis = header_with_commitments(0, vec![c0, c1]);
        db.update(|tx| {
            insert_block_header(tx, &genesis)?;
            tx.put::<MigratedBlockHashes>(0, genesis.block_hash)?;
            Ok::<_, eyre::Report>(())
        })??;

        // No dedup row exists before the backfill — this is the gap the fix closes.
        assert_eq!(
            db.view(|tx| canonical_commitment_included_height(tx, &c0, u64::MAX))??,
            None,
            "no genesis commitment row before backfill"
        );

        backfill_genesis_commitment_included_height(&db)?;

        // Each genesis commitment now resolves to height 0 (also exercises the
        // content check against the genesis header).
        for id in [c0, c1] {
            assert_eq!(
                db.view(|tx| canonical_commitment_included_height(tx, &id, u64::MAX))??,
                Some(0),
                "genesis commitment must resolve to included_height 0 after backfill"
            );
        }

        // Second boot writes the same value — trivially idempotent.
        backfill_genesis_commitment_included_height(&db)?;
        for id in [c0, c1] {
            assert_eq!(
                db.view(|tx| canonical_commitment_included_height(tx, &id, u64::MAX))??,
                Some(0),
                "backfill must be idempotent across boots"
            );
        }
        Ok(())
    }

    /// A missing `MigratedBlockHashes[0]` at backfill time is a hard invariant
    /// violation (genesis must be persisted first) and must fail loud rather
    /// than silently skip.
    #[test]
    fn backfill_genesis_commitment_included_height_fails_without_mbh() -> eyre::Result<()> {
        use crate::DatabaseProvider;
        use crate::backfill_genesis_commitment_included_height;
        use crate::db::DatabaseProviderTestExt as _;

        let path = irys_testing_utils::utils::TempDirBuilder::new().build();
        let db = DatabaseProvider::for_testing(path.path(), &path.path().join("cache"))?;

        assert!(
            backfill_genesis_commitment_included_height(&db).is_err(),
            "missing MigratedBlockHashes[0] must fail loud"
        );
        Ok(())
    }

    #[test]
    fn delete_ingress_proof_by_signer_deletes_only_that_signer() -> eyre::Result<()> {
        use super::{
            delete_ingress_proof_by_signer, ingress_proofs_by_tx, ingress_proofs_by_tx_signer,
        };
        use crate::DatabaseProvider;
        use crate::{
            db::{DatabaseProviderCacheExt as _, DatabaseProviderTestExt as _},
            db_cache::CachedDataRoot,
            tables::{CachedDataRoots, CompactCachedIngressProof, IngressProofs},
        };
        use irys_types::{IrysAddress, ingress::CachedIngressProof};

        let path = irys_testing_utils::utils::TempDirBuilder::new().build();
        let db = DatabaseProvider::for_testing(path.path(), &path.path().join("cache"))?;

        let data_commitment = irys_types::DataCommitment(H256::random());
        let tx_id = H256::random();
        let addr_a = IrysAddress::random();
        let addr_b = IrysAddress::random();
        let addr_c = IrysAddress::random();

        // Build minimal distinct proofs for addr_a and addr_b.
        let make_proof = |address: IrysAddress, proof_hash: H256| {
            let mut p = irys_types::IngressProof::default();
            p.tx_id = tx_id;
            p.ingress_root = irys_types::IngressRoot(proof_hash);
            CompactCachedIngressProof(CachedIngressProof { address, proof: p })
        };

        let proof_a = make_proof(addr_a, H256::from([1_u8; 32]));
        let proof_b = make_proof(addr_b, H256::from([2_u8; 32]));

        // Seed: minimal CDR + two proof rows.
        db.update_cache_eyre(|tx| {
            tx.put::<CachedDataRoots>(
                data_commitment,
                CachedDataRoot {
                    data_size: 64,
                    data_root: Default::default(),
                    txid_set: vec![tx_id],
                    block_set: vec![],
                    expiry_height: None,
                    cached_at: irys_types::UnixTimestamp::default(),
                },
            )?;
            tx.put::<IngressProofs>(tx_id, proof_a.clone())?;
            tx.put::<IngressProofs>(tx_id, proof_b.clone())?;
            Ok(())
        })?;

        // Both rows present initially.
        assert_eq!(
            db.view_cache_eyre(|tx| ingress_proofs_by_tx(tx, tx_id))?
                .len(),
            2,
            "expected 2 proofs after seeding"
        );

        // Delete addr_a — must return true and remove only that row.
        let deleted =
            db.update_cache_eyre(|tx| delete_ingress_proof_by_signer(tx, tx_id, addr_a))?;
        assert!(deleted, "deleting addr_a row must return true");

        assert!(
            db.view_cache_eyre(|tx| ingress_proofs_by_tx_signer(tx, tx_id, addr_a))?
                .is_empty(),
            "addr_a proof must be gone"
        );
        assert!(
            !db.view_cache_eyre(|tx| ingress_proofs_by_tx_signer(tx, tx_id, addr_b))?
                .is_empty(),
            "addr_b proof must survive"
        );

        // Deleting addr_a again returns false (already absent).
        let deleted_again =
            db.update_cache_eyre(|tx| delete_ingress_proof_by_signer(tx, tx_id, addr_a))?;
        assert!(!deleted_again, "second delete of addr_a must return false");

        // Deleting a never-stored addr_c returns false.
        let deleted_c =
            db.update_cache_eyre(|tx| delete_ingress_proof_by_signer(tx, tx_id, addr_c))?;
        assert!(!deleted_c, "delete of absent addr_c must return false");

        Ok(())
    }

    #[test]
    fn delete_ingress_proof_if_unchanged_preserves_refreshed_proof() -> eyre::Result<()> {
        use super::{delete_ingress_proof_if_unchanged, ingress_proofs_by_tx_signer};
        use crate::DatabaseProvider;
        use crate::{
            db::{DatabaseProviderCacheExt as _, DatabaseProviderTestExt as _},
            db_cache::CachedDataRoot,
            tables::{CachedDataRoots, CompactCachedIngressProof, IngressProofs},
        };
        use irys_types::{IrysAddress, ingress::CachedIngressProof};

        let path = irys_testing_utils::utils::TempDirBuilder::new().build();
        let db = DatabaseProvider::for_testing(path.path(), &path.path().join("cache"))?;

        let data_commitment = irys_types::DataCommitment(H256::random());
        let tx_id = H256::random();
        let addr_a = IrysAddress::random();

        let make_proof = |proof_hash: H256| {
            let mut p = irys_types::IngressProof::default();
            p.tx_id = tx_id;
            p.ingress_root = irys_types::IngressRoot(proof_hash);
            CompactCachedIngressProof(CachedIngressProof {
                address: addr_a,
                proof: p,
            })
        };

        let proof_p1 = make_proof(H256::from([0xAA_u8; 32]));
        let proof_p2 = make_proof(H256::from([0xBB_u8; 32]));

        // absent-key case: returns false without error.
        let absent = db.update_cache_eyre(|tx| {
            delete_ingress_proof_if_unchanged(tx, tx_id, proof_p1.clone())
        })?;
        assert!(!absent, "absent key must return false");

        // Insert CDR and P1.
        db.update_cache_eyre(|tx| {
            tx.put::<CachedDataRoots>(
                data_commitment,
                CachedDataRoot {
                    data_size: 64,
                    data_root: Default::default(),
                    txid_set: vec![tx_id],
                    block_set: vec![],
                    expiry_height: None,
                    cached_at: irys_types::UnixTimestamp::default(),
                },
            )?;
            tx.put::<IngressProofs>(tx_id, proof_p1.clone())?;
            Ok(())
        })?;

        // Simulate refresh: replace P1 with P2 in the store (overwrite between scan and delete).
        db.update_cache_eyre(|tx| {
            tx.delete::<IngressProofs>(tx_id, Some(proof_p1.clone()))?;
            tx.put::<IngressProofs>(tx_id, proof_p2.clone())?;
            Ok(())
        })?;

        // CAS with stale P1 must return false and leave P2 intact.
        let stale = db.update_cache_eyre(|tx| {
            delete_ingress_proof_if_unchanged(tx, tx_id, proof_p1.clone())
        })?;
        assert!(
            !stale,
            "stale expected value must return false (TOCTOU guard)"
        );

        assert!(
            !db.view_cache_eyre(|tx| ingress_proofs_by_tx_signer(tx, tx_id, addr_a))?
                .is_empty(),
            "P2 must still be present after stale CAS"
        );

        // CAS with current P2 must return true and remove the row.
        let deleted = db.update_cache_eyre(|tx| {
            delete_ingress_proof_if_unchanged(tx, tx_id, proof_p2.clone())
        })?;
        assert!(deleted, "matching expected value must return true");

        assert!(
            db.view_cache_eyre(|tx| ingress_proofs_by_tx_signer(tx, tx_id, addr_a))?
                .is_empty(),
            "row must be gone after successful CAS delete"
        );

        Ok(())
    }

    mod ingress_proof_storage_tests {
        use super::super::{
            StoreOutcome, delete_ingress_proof_if_unchanged, ingress_proofs_by_tx_signer,
            store_external_ingress_proof_checked, store_ingress_proof_for_address_checked,
        };
        use crate::{
            DatabaseProvider,
            db::{DatabaseProviderCacheExt as _, DatabaseProviderTestExt as _},
            db_cache::CachedDataRoot,
            tables::{CachedDataRoots, IngressProofs},
        };
        use irys_types::{
            DataCommitment, DataRoot, H256, IngressProof, IrysAddress,
            MAX_STORED_INGRESS_PROOFS_PER_SIGNER, data_tree::Geometry,
        };
        use proptest::prelude::*;
        use reth_db::cursor::DbDupCursorRO as _;

        const MAX_PROOFS: u8 = MAX_STORED_INGRESS_PROOFS_PER_SIGNER;
        const MINIMUM_VALID_ANCHOR_HEIGHT: u64 = 50;
        const REANCHOR_MARGIN: u64 = 10;
        const TEN_CHUNK_DATA_SIZE: u64 = 320;
        const CAP_TEST_DATA_SIZE: u64 = 1024;

        fn test_tx_id() -> H256 {
            H256::repeat_byte(0x24)
        }

        fn open_cache_with_data_root()
        -> eyre::Result<(tempfile::TempDir, DatabaseProvider, DataCommitment)> {
            open_cache_with_data_root_for_size(TEN_CHUNK_DATA_SIZE)
        }

        fn open_cache_with_data_root_for_size(
            data_size: u64,
        ) -> eyre::Result<(tempfile::TempDir, DatabaseProvider, DataCommitment)> {
            let path = irys_testing_utils::utils::TempDirBuilder::new().build();
            let db = DatabaseProvider::for_testing(path.path(), &path.path().join("cache"))?;
            let data_root = DataRoot(H256::repeat_byte(0x42));
            let data_commitment =
                irys_types::data_tree::data_commitment(&Geometry::TESTING, data_root, data_size);
            db.update_cache_eyre(|tx| {
                tx.put::<CachedDataRoots>(
                    data_commitment,
                    CachedDataRoot {
                        data_root,
                        data_size,
                        txid_set: vec![test_tx_id()],
                        ..Default::default()
                    },
                )?;
                Ok(())
            })?;
            Ok((path, db, data_commitment))
        }

        fn proof(chunk_start: u32, chunk_end: u32, anchor_byte: u8) -> IngressProof {
            proof_for_size(chunk_start, chunk_end, anchor_byte, TEN_CHUNK_DATA_SIZE)
        }

        fn cap_test_proof(chunk_start: u32, chunk_end: u32, anchor_byte: u8) -> IngressProof {
            proof_for_size(chunk_start, chunk_end, anchor_byte, CAP_TEST_DATA_SIZE)
        }

        fn proof_for_size(
            chunk_start: u32,
            chunk_end: u32,
            anchor_byte: u8,
            data_size: u64,
        ) -> IngressProof {
            let mut proof = IngressProof::default();
            proof.tx_id = test_tx_id();
            proof.data_root = DataRoot(H256::repeat_byte(0x42));
            proof.data_size = data_size;
            proof.chunk_start = chunk_start;
            proof.chunk_end = chunk_end;
            proof.anchor = H256::repeat_byte(anchor_byte);
            proof.ingress_root =
                irys_types::IngressRoot(H256::repeat_byte(anchor_byte.wrapping_add(1)));
            proof
        }

        fn valid_proof_range(data_size: u64) -> impl Strategy<Value = (u32, u32)> {
            let chunk_count = Geometry::TESTING
                .chunk_count(data_size)
                .expect("the fixture data size is valid");
            (0..chunk_count).prop_flat_map(move |chunk_start| {
                (Just(chunk_start), chunk_start + 1..=chunk_count)
            })
        }

        fn store(
            db: &DatabaseProvider,
            proof: &IngressProof,
            address: IrysAddress,
            new_anchor_height: Option<u64>,
            anchor_heights: &[(H256, u64)],
        ) -> eyre::Result<StoreOutcome> {
            db.update_cache_eyre(|tx| {
                store_external_ingress_proof_checked(
                    tx,
                    proof,
                    address,
                    &Geometry::TESTING,
                    new_anchor_height,
                    MINIMUM_VALID_ANCHOR_HEIGHT,
                    REANCHOR_MARGIN,
                    |anchor| {
                        Ok(anchor_heights.iter().find_map(|(known_anchor, height)| {
                            (*known_anchor == anchor).then_some(*height)
                        }))
                    },
                )
            })
        }

        fn stored_proofs(
            db: &DatabaseProvider,
            data_commitment: DataCommitment,
            address: IrysAddress,
        ) -> eyre::Result<Vec<crate::tables::CompactCachedIngressProof>> {
            let _ = data_commitment;
            db.view_cache_eyre(|tx| ingress_proofs_by_tx_signer(tx, test_tx_id(), address))
        }

        #[test]
        fn containing_proof_with_newer_anchor_replaces_contained() -> eyre::Result<()> {
            let (_path, db, data_commitment) = open_cache_with_data_root()?;
            let address = IrysAddress::random();
            let contained = proof(5, 10, 1);
            let containing = proof(0, 10, 2);
            store(&db, &contained, address, Some(100), &[])?;

            assert_eq!(
                store(
                    &db,
                    &containing,
                    address,
                    Some(101),
                    &[(contained.anchor, 100)],
                )?,
                StoreOutcome::Replaced
            );
            let stored = stored_proofs(&db, data_commitment, address)?;
            assert_eq!(stored.len(), 1);
            assert_eq!(stored[0].proof, containing);
            Ok(())
        }

        #[test]
        fn equal_anchor_widening_replaces_the_contained_proof() -> eyre::Result<()> {
            let (_path, db, data_commitment) = open_cache_with_data_root()?;
            let address = IrysAddress::random();
            let contained = proof(5, 10, 1);
            let containing = proof(0, 10, 2);
            store(&db, &contained, address, Some(100), &[])?;

            assert_eq!(
                store(
                    &db,
                    &containing,
                    address,
                    Some(100),
                    &[(contained.anchor, 100)],
                )?,
                StoreOutcome::Replaced
            );
            let stored = stored_proofs(&db, data_commitment, address)?;
            assert_eq!(stored.len(), 1);
            assert_eq!(stored[0].proof, containing);
            Ok(())
        }

        #[test]
        fn same_anchor_widening_without_doubling_is_dropped() -> eyre::Result<()> {
            let (_path, db, data_commitment) = open_cache_with_data_root()?;
            let address = IrysAddress::random();
            let original = proof(0, 4, 1);
            let wider = proof(0, 5, 1);
            store(&db, &original, address, Some(100), &[])?;

            assert_eq!(
                store(&db, &wider, address, Some(100), &[(original.anchor, 100)],)?,
                StoreOutcome::DroppedAsDuplicate
            );
            let stored = stored_proofs(&db, data_commitment, address)?;
            assert_eq!(stored.len(), 1);
            assert_eq!(stored[0].proof, original);
            Ok(())
        }

        #[test]
        fn same_anchor_widening_to_the_whole_tx_replaces() -> eyre::Result<()> {
            let (_path, db, data_commitment) = open_cache_with_data_root()?;
            let address = IrysAddress::random();
            // 320 bytes in 32-byte chunks: 10 chunks. 10 is not double 6.
            let slot = proof(0, 6, 1);
            let whole = proof(0, 10, 1);
            assert_eq!(Geometry::TESTING.chunk_count(whole.data_size)?, 10);
            store(&db, &slot, address, Some(100), &[])?;

            assert_eq!(
                store(&db, &whole, address, Some(100), &[(slot.anchor, 100)])?,
                StoreOutcome::Replaced
            );
            let stored = stored_proofs(&db, data_commitment, address)?;
            assert_eq!(stored.len(), 1);
            assert_eq!(stored[0].proof, whole);
            Ok(())
        }

        #[test]
        fn own_same_anchor_widening_without_doubling_replaces() -> eyre::Result<()> {
            let (_path, db, data_commitment) = open_cache_with_data_root()?;
            let address = IrysAddress::random();
            let original = proof(0, 4, 1);
            let wider = proof(0, 5, 1);
            let store_own = |proof: &IngressProof, anchor_heights: &[(H256, u64)]| {
                db.update_cache_eyre(|tx| {
                    store_ingress_proof_for_address_checked(
                        tx,
                        proof,
                        address,
                        &Geometry::TESTING,
                        Some(100),
                        MINIMUM_VALID_ANCHOR_HEIGHT,
                        REANCHOR_MARGIN,
                        |anchor| {
                            Ok(anchor_heights.iter().find_map(|(known_anchor, height)| {
                                (*known_anchor == anchor).then_some(*height)
                            }))
                        },
                        false,
                    )
                })
            };
            store_own(&original, &[])?;

            assert_eq!(
                store_own(&wider, &[(original.anchor, 100)])?,
                StoreOutcome::Replaced
            );
            let stored = stored_proofs(&db, data_commitment, address)?;
            assert_eq!(stored.len(), 1);
            assert_eq!(stored[0].proof, wider);
            Ok(())
        }

        #[test]
        fn same_anchor_widening_that_doubles_replaces() -> eyre::Result<()> {
            let (_path, db, data_commitment) = open_cache_with_data_root()?;
            let address = IrysAddress::random();
            let original = proof(0, 4, 1);
            let wider = proof(0, 8, 1);
            store(&db, &original, address, Some(100), &[])?;

            assert_eq!(
                store(&db, &wider, address, Some(100), &[(original.anchor, 100)],)?,
                StoreOutcome::Replaced
            );
            let stored = stored_proofs(&db, data_commitment, address)?;
            assert_eq!(stored.len(), 1);
            assert_eq!(stored[0].proof, wider);
            Ok(())
        }

        #[test]
        fn widening_without_doubling_replaces_past_reanchor_margin() -> eyre::Result<()> {
            let (_path, db, data_commitment) = open_cache_with_data_root()?;
            let address = IrysAddress::random();
            let original = proof(0, 4, 1);
            let wider = proof(0, 5, 2);
            store(&db, &original, address, Some(100), &[])?;

            assert_eq!(
                store(&db, &wider, address, Some(111), &[(original.anchor, 100)],)?,
                StoreOutcome::Replaced
            );
            let stored = stored_proofs(&db, data_commitment, address)?;
            assert_eq!(stored.len(), 1);
            assert_eq!(stored[0].proof, wider);
            Ok(())
        }

        #[test]
        fn widening_without_doubling_is_dropped_within_reanchor_margin() -> eyre::Result<()> {
            let (_path, db, data_commitment) = open_cache_with_data_root()?;
            let address = IrysAddress::random();
            let original = proof(0, 4, 1);
            let wider = proof(0, 5, 2);
            store(&db, &original, address, Some(100), &[])?;

            assert_eq!(
                store(&db, &wider, address, Some(101), &[(original.anchor, 100)],)?,
                StoreOutcome::DroppedAsDuplicate
            );
            let stored = stored_proofs(&db, data_commitment, address)?;
            assert_eq!(stored.len(), 1);
            assert_eq!(stored[0].proof, original);
            Ok(())
        }

        #[test]
        fn same_anchor_widening_sequence_is_logarithmically_bounded() -> eyre::Result<()> {
            let (_path, db, data_commitment) = open_cache_with_data_root()?;
            let address = IrysAddress::random();
            let anchor = H256::repeat_byte(1);
            let anchor_heights = [(anchor, 100)];
            let mut stored_ends = Vec::new();
            let mut replacements = 0;

            // 320 bytes in 32-byte chunks: 10 chunks.
            let chunk_count = Geometry::TESTING.chunk_count(proof(0, 1, 1).data_size)?;
            assert_eq!(chunk_count, 10);
            for chunk_end in 1..=chunk_count {
                let candidate = proof(0, chunk_end, 1);
                let outcome = store(&db, &candidate, address, Some(100), &anchor_heights)?;
                if matches!(outcome, StoreOutcome::Stored | StoreOutcome::Replaced) {
                    stored_ends.push(chunk_end);
                }
                if outcome == StoreOutcome::Replaced {
                    replacements += 1;
                }
            }

            // Doubling steps, then the whole tx (10 is not double 8).
            assert_eq!(stored_ends, [1, 2, 4, 8, 10]);
            assert_eq!(replacements, 4);
            let stored = stored_proofs(&db, data_commitment, address)?;
            assert_eq!(stored.len(), 1);
            assert_eq!(
                (stored[0].proof.chunk_start, stored[0].proof.chunk_end),
                (0, chunk_count)
            );
            Ok(())
        }

        #[test]
        fn older_anchor_widening_is_dropped() -> eyre::Result<()> {
            let (_path, db, data_commitment) = open_cache_with_data_root()?;
            let address = IrysAddress::random();
            let contained = proof(5, 10, 1);
            let containing = proof(0, 10, 2);
            store(&db, &contained, address, Some(100), &[])?;

            assert_eq!(
                store(
                    &db,
                    &containing,
                    address,
                    Some(99),
                    &[(contained.anchor, 100)],
                )?,
                StoreOutcome::DroppedAsDuplicate
            );
            assert_eq!(
                stored_proofs(&db, data_commitment, address)?[0].proof,
                contained
            );
            Ok(())
        }

        #[test]
        fn expired_stored_proof_does_not_block_a_partial_overlap() -> eyre::Result<()> {
            let (_path, db, data_commitment) = open_cache_with_data_root()?;
            let address = IrysAddress::random();
            let expired = proof(0, 6, 1);
            let partial_overlap = proof(4, 10, 2);
            store(&db, &expired, address, Some(49), &[])?;

            assert_eq!(
                store(
                    &db,
                    &partial_overlap,
                    address,
                    Some(50),
                    &[(expired.anchor, 49)],
                )?,
                StoreOutcome::Replaced
            );
            assert_eq!(
                stored_proofs(&db, data_commitment, address)?[0].proof,
                partial_overlap
            );
            Ok(())
        }

        #[test]
        fn noncanonical_stored_proof_does_not_block_a_partial_overlap() -> eyre::Result<()> {
            let (_path, db, data_commitment) = open_cache_with_data_root()?;
            let address = IrysAddress::random();
            let noncanonical = proof(0, 6, 1);
            let partial_overlap = proof(4, 10, 2);
            store(&db, &noncanonical, address, None, &[])?;

            assert_eq!(
                store(&db, &partial_overlap, address, Some(100), &[],)?,
                StoreOutcome::Replaced
            );
            assert_eq!(
                stored_proofs(&db, data_commitment, address)?[0].proof,
                partial_overlap
            );
            Ok(())
        }

        #[test]
        fn equal_range_replaces_an_expired_stored_proof_inside_the_margin() -> eyre::Result<()> {
            let (_path, db, data_commitment) = open_cache_with_data_root()?;
            let address = IrysAddress::random();
            let expired = proof(0, 6, 1);
            let replacement = proof(0, 6, 2);
            store(&db, &expired, address, Some(49), &[])?;

            assert_eq!(
                store(
                    &db,
                    &replacement,
                    address,
                    Some(50),
                    &[(expired.anchor, 49)],
                )?,
                StoreOutcome::Replaced
            );
            assert_eq!(
                stored_proofs(&db, data_commitment, address)?[0].proof,
                replacement
            );
            Ok(())
        }

        #[test]
        fn partial_overlap_with_newer_anchor_is_dropped() -> eyre::Result<()> {
            let (_path, db, data_commitment) = open_cache_with_data_root()?;
            let address = IrysAddress::random();
            let stored_proof = proof(0, 6, 1);
            let partial_overlap = proof(5, 10, 2);
            store(&db, &stored_proof, address, Some(100), &[])?;

            assert_eq!(
                store(
                    &db,
                    &partial_overlap,
                    address,
                    Some(101),
                    &[(stored_proof.anchor, 100)],
                )?,
                StoreOutcome::DroppedAsDuplicate
            );
            assert_eq!(
                stored_proofs(&db, data_commitment, address)?[0].proof,
                stored_proof
            );
            Ok(())
        }

        #[test]
        fn narrower_proof_replaces_after_old_anchor_expires() -> eyre::Result<()> {
            let (_path, db, data_commitment) = open_cache_with_data_root()?;
            let address = IrysAddress::random();
            let expired = proof(0, 10, 1);
            let narrower = proof(5, 10, 2);
            store(&db, &expired, address, Some(49), &[])?;

            assert_eq!(
                store(&db, &narrower, address, Some(50), &[(expired.anchor, 49)],)?,
                StoreOutcome::Replaced
            );
            assert_eq!(
                stored_proofs(&db, data_commitment, address)?[0].proof,
                narrower
            );
            Ok(())
        }

        #[test]
        fn older_wider_proof_is_dropped() -> eyre::Result<()> {
            let (_path, db, data_commitment) = open_cache_with_data_root()?;
            let address = IrysAddress::random();
            let contained = proof(0, 5, 1);
            let older_wider = proof(0, 10, 2);
            store(&db, &contained, address, Some(150), &[])?;

            assert_eq!(
                store(
                    &db,
                    &older_wider,
                    address,
                    Some(100),
                    &[(contained.anchor, 150)],
                )?,
                StoreOutcome::DroppedAsDuplicate
            );
            assert_eq!(
                stored_proofs(&db, data_commitment, address)?[0].proof,
                contained
            );
            Ok(())
        }

        #[test]
        fn partial_overlap_at_equal_height_is_dropped() -> eyre::Result<()> {
            let (_path, db, data_commitment) = open_cache_with_data_root()?;
            let address = IrysAddress::random();
            let stored_proof = proof(0, 6, 1);
            let partial_overlap = proof(5, 10, 2);
            store(&db, &stored_proof, address, Some(100), &[])?;

            assert_eq!(
                store(
                    &db,
                    &partial_overlap,
                    address,
                    Some(100),
                    &[(stored_proof.anchor, 100)],
                )?,
                StoreOutcome::DroppedAsDuplicate
            );
            assert_eq!(
                stored_proofs(&db, data_commitment, address)?[0].proof,
                stored_proof
            );
            Ok(())
        }

        #[test]
        fn disjoint_ranges_are_stored_side_by_side() -> eyre::Result<()> {
            let (_path, db, data_commitment) = open_cache_with_data_root()?;
            let address = IrysAddress::random();
            let first = proof(0, 3, 1);
            let second = proof(7, 10, 2);
            store(&db, &first, address, Some(100), &[])?;

            assert_eq!(
                store(&db, &second, address, Some(100), &[(first.anchor, 100)],)?,
                StoreOutcome::Stored
            );
            let stored = stored_proofs(&db, data_commitment, address)?;
            assert_eq!(stored.len(), 2);
            assert_eq!(stored[0].proof, first);
            assert_eq!(stored[1].proof, second);
            Ok(())
        }

        #[test]
        fn equal_range_newer_anchor_replaces_only_past_the_margin() -> eyre::Result<()> {
            let (_path, db, _data_commitment) = open_cache_with_data_root()?;
            let address = IrysAddress::random();
            let original = proof(0, 4, 1);
            let at_margin = proof(0, 4, 2);
            let past_margin = proof(0, 4, 3);
            store(&db, &original, address, Some(100), &[])?;

            assert_eq!(
                store(
                    &db,
                    &at_margin,
                    address,
                    Some(110),
                    &[(original.anchor, 100)],
                )?,
                StoreOutcome::DroppedAsDuplicate
            );
            assert_eq!(
                store(
                    &db,
                    &past_margin,
                    address,
                    Some(111),
                    &[(original.anchor, 100)],
                )?,
                StoreOutcome::Replaced
            );
            let off_canonical_reanchor = proof(0, 4, 4);
            assert_eq!(
                store(&db, &off_canonical_reanchor, address, Some(112), &[],)?,
                StoreOutcome::Replaced
            );
            let stored =
                db.view_cache_eyre(|tx| ingress_proofs_by_tx_signer(tx, test_tx_id(), address))?;
            assert_eq!(stored.len(), 1);
            assert_eq!(stored[0].proof, off_canonical_reanchor);
            Ok(())
        }

        #[test]
        fn equal_range_noncanonical_new_anchor_does_not_replace() -> eyre::Result<()> {
            let (_path, db, _data_commitment) = open_cache_with_data_root()?;
            let address = IrysAddress::random();
            let original = proof(0, 4, 1);
            let noncanonical = proof(0, 4, 2);
            store(&db, &original, address, Some(100), &[])?;

            assert_eq!(
                store(&db, &noncanonical, address, None, &[(original.anchor, 100)],)?,
                StoreOutcome::DroppedAsDuplicate
            );
            let stored =
                db.view_cache_eyre(|tx| ingress_proofs_by_tx_signer(tx, test_tx_id(), address))?;
            assert_eq!(stored.len(), 1);
            assert_eq!(stored[0].proof, original);

            let wider_replacement = proof(0, 6, 3);
            assert_eq!(
                store(
                    &db,
                    &wider_replacement,
                    address,
                    None,
                    &[(original.anchor, 100)],
                )?,
                StoreOutcome::DroppedAsDuplicate
            );
            Ok(())
        }

        #[test]
        fn anchor_lookup_error_leaves_stored_proofs_untouched() -> eyre::Result<()> {
            let (_path, db, _data_commitment) = open_cache_with_data_root()?;
            let address = IrysAddress::random();
            let first = proof(0, 2, 1);
            let second = proof(2, 4, 2);
            let replacement = proof(0, 2, 3);
            store(&db, &first, address, Some(100), &[])?;
            store(&db, &second, address, Some(100), &[(first.anchor, 100)])?;

            db.update_cache_eyre(|tx| {
                let error = store_external_ingress_proof_checked(
                    tx,
                    &replacement,
                    address,
                    &Geometry::TESTING,
                    Some(111),
                    MINIMUM_VALID_ANCHOR_HEIGHT,
                    REANCHOR_MARGIN,
                    |_| Err(eyre::eyre!("anchor lookup failed")),
                )
                .expect_err("anchor lookup error must be returned");
                assert!(error.to_string().contains("anchor lookup failed"));

                let mut cursor = tx.cursor_dup_read::<IngressProofs>()?;
                let stored = cursor
                    .walk_dup(Some(test_tx_id()), None)?
                    .map(|entry| entry.map(|(_, proof)| proof))
                    .collect::<Result<Vec<_>, _>>()?;
                assert_eq!(stored.len(), 2);
                assert_eq!(stored[0].proof, first);
                assert_eq!(stored[1].proof, second);
                Ok(())
            })?;
            Ok(())
        }

        #[test]
        fn signer_at_limit_replaces_its_oldest_proof_with_a_newer_anchor() -> eyre::Result<()> {
            let (_path, db, data_commitment) =
                open_cache_with_data_root_for_size(CAP_TEST_DATA_SIZE)?;
            let address = IrysAddress::random();
            let mut anchor_heights = Vec::new();
            for index in 0..MAX_PROOFS {
                let stored =
                    cap_test_proof(u32::from(index) * 2, u32::from(index) * 2 + 1, index + 1);
                let height = if index < 2 { 90 } else { 100 };
                store(&db, &stored, address, Some(height), &anchor_heights)?;
                anchor_heights.push((stored.anchor, height));
            }
            let replacement = cap_test_proof(16, 17, 20);

            assert_eq!(
                store(&db, &replacement, address, Some(91), &anchor_heights,)?,
                StoreOutcome::Replaced
            );
            let stored = stored_proofs(&db, data_commitment, address)?;
            assert_eq!(stored.len(), usize::from(MAX_PROOFS));
            assert!(stored.iter().all(|stored| stored.proof.chunk_start != 0));
            assert!(stored.iter().any(|stored| stored.proof == replacement));
            Ok(())
        }

        #[test]
        fn signer_at_limit_with_equal_anchor_is_rejected() -> eyre::Result<()> {
            let (_path, db, data_commitment) =
                open_cache_with_data_root_for_size(CAP_TEST_DATA_SIZE)?;
            let address = IrysAddress::random();
            let mut anchor_heights = Vec::new();
            for index in 0..MAX_PROOFS {
                let stored =
                    cap_test_proof(u32::from(index) * 2, u32::from(index) * 2 + 1, index + 1);
                store(&db, &stored, address, Some(100), &anchor_heights)?;
                anchor_heights.push((stored.anchor, 100));
            }
            let rejected = cap_test_proof(16, 17, 20);

            assert_eq!(
                store(&db, &rejected, address, Some(100), &anchor_heights,)?,
                StoreOutcome::RejectedOverLimit
            );
            let stored = stored_proofs(&db, data_commitment, address)?;
            assert_eq!(stored.len(), usize::from(MAX_PROOFS));
            assert!(stored.iter().all(|stored| stored.proof != rejected));
            Ok(())
        }

        #[test]
        fn live_proof_at_limit_replaces_the_lowest_dead_proof() -> eyre::Result<()> {
            let (_path, db, data_commitment) =
                open_cache_with_data_root_for_size(CAP_TEST_DATA_SIZE)?;
            let address = IrysAddress::random();
            let mut anchor_heights = Vec::new();
            for index in 0..MAX_PROOFS {
                let stored =
                    cap_test_proof(u32::from(index) * 2, u32::from(index) * 2 + 1, index + 1);
                store(&db, &stored, address, Some(49), &anchor_heights)?;
                anchor_heights.push((stored.anchor, 49));
            }
            let replacement = cap_test_proof(16, 17, 20);

            assert_eq!(
                store(&db, &replacement, address, Some(100), &anchor_heights)?,
                StoreOutcome::Replaced
            );
            let stored = stored_proofs(&db, data_commitment, address)?;
            assert_eq!(stored.len(), usize::from(MAX_PROOFS));
            assert!(stored.iter().all(|stored| stored.proof.chunk_start != 0));
            assert!(stored.iter().any(|stored| stored.proof == replacement));
            Ok(())
        }

        #[test]
        fn live_proof_at_limit_replaces_dead_before_live() -> eyre::Result<()> {
            let (_path, db, data_commitment) =
                open_cache_with_data_root_for_size(CAP_TEST_DATA_SIZE)?;
            let address = IrysAddress::random();
            let mut anchor_heights = Vec::new();
            for index in 0..MAX_PROOFS {
                let stored =
                    cap_test_proof(u32::from(index) * 2, u32::from(index) * 2 + 1, index + 1);
                let height = if index == 0 { 49 } else { 100 };
                store(&db, &stored, address, Some(height), &anchor_heights)?;
                anchor_heights.push((stored.anchor, height));
            }
            let replacement = cap_test_proof(16, 17, 20);

            assert_eq!(
                store(&db, &replacement, address, Some(101), &anchor_heights)?,
                StoreOutcome::Replaced
            );
            let stored = stored_proofs(&db, data_commitment, address)?;
            assert_eq!(stored.len(), usize::from(MAX_PROOFS));
            assert!(stored.iter().all(|stored| stored.proof.chunk_start != 0));
            for live_start in (2..16).step_by(2) {
                assert!(
                    stored
                        .iter()
                        .any(|stored| stored.proof.chunk_start == live_start)
                );
            }
            assert!(stored.iter().any(|stored| stored.proof == replacement));
            Ok(())
        }

        #[test]
        fn dead_proof_at_limit_does_not_evict_dead_proofs() -> eyre::Result<()> {
            let (_path, db, data_commitment) =
                open_cache_with_data_root_for_size(CAP_TEST_DATA_SIZE)?;
            let address = IrysAddress::random();
            let mut original = Vec::new();
            let mut anchor_heights = Vec::new();
            for index in 0..MAX_PROOFS {
                let stored =
                    cap_test_proof(u32::from(index) * 2, u32::from(index) * 2 + 1, index + 1);
                store(&db, &stored, address, Some(49), &anchor_heights)?;
                anchor_heights.push((stored.anchor, 49));
                original.push(stored);
            }
            let rejected = cap_test_proof(16, 17, 20);

            assert_eq!(
                store(&db, &rejected, address, None, &anchor_heights)?,
                StoreOutcome::RejectedOverLimit
            );
            let stored = stored_proofs(&db, data_commitment, address)?;
            assert_eq!(
                stored
                    .into_iter()
                    .map(|stored| stored.0.proof)
                    .collect::<Vec<_>>(),
                original
            );
            Ok(())
        }

        proptest! {
            #[test]
            fn stored_proofs_of_one_signer_never_overlap(
                stores in prop::collection::vec(
                    (valid_proof_range(CAP_TEST_DATA_SIZE), 0_u64..180, any::<bool>()),
                    1..48,
                )
            ) {
                let (_path, db, data_commitment) =
                    open_cache_with_data_root_for_size(CAP_TEST_DATA_SIZE).unwrap();
                let address = IrysAddress::random();
                let mut anchor_heights = Vec::new();

                for (index, ((chunk_start, chunk_end), height, is_canonical)) in stores.into_iter().enumerate() {
                    let candidate = cap_test_proof(chunk_start, chunk_end, (index + 1) as u8);
                    let new_anchor_height = is_canonical.then_some(height);
                    store(
                        &db,
                        &candidate,
                        address,
                        new_anchor_height,
                        &anchor_heights,
                    ).unwrap();
                    if is_canonical {
                        anchor_heights.push((candidate.anchor, height));
                    }

                    let stored = stored_proofs(&db, data_commitment, address).unwrap();
                    for (left_index, left) in stored.iter().enumerate() {
                        for right in &stored[left_index + 1..] {
                            prop_assert!(
                                left.proof.chunk_end <= right.proof.chunk_start
                                    || right.proof.chunk_end <= left.proof.chunk_start,
                                "overlapping ranges [{}, {}) and [{}, {})",
                                left.proof.chunk_start,
                                left.proof.chunk_end,
                                right.proof.chunk_start,
                                right.proof.chunk_end,
                            );
                        }
                    }
                }
            }
        }

        #[test]
        fn delete_if_unchanged_matches_the_range() -> eyre::Result<()> {
            let (_path, db, _data_commitment) = open_cache_with_data_root()?;
            let address = IrysAddress::random();
            let first = proof(0, 2, 1);
            let second = proof(2, 4, 2);
            store(&db, &first, address, Some(100), &[])?;
            store(&db, &second, address, Some(100), &[(first.anchor, 100)])?;
            let first_stored = db.view_cache_eyre(|tx| {
                Ok(ingress_proofs_by_tx_signer(tx, test_tx_id(), address)?
                    .into_iter()
                    .find(|stored| stored.proof.chunk_start == first.chunk_start)
                    .expect("first range stored"))
            })?;

            assert!(db.update_cache_eyre(|tx| {
                delete_ingress_proof_if_unchanged(tx, test_tx_id(), first_stored.clone())
            })?);
            let stored =
                db.view_cache_eyre(|tx| ingress_proofs_by_tx_signer(tx, test_tx_id(), address))?;
            assert_eq!(stored.len(), 1);
            assert_eq!(stored[0].proof, second);
            Ok(())
        }
    }

    mod canonical_height_tests {
        use crate::{
            canonical_promoted_height, canonical_submit_height, db::IrysDatabaseExt as _,
            db_index::set_data_tx_included_height, db_index::set_data_tx_promoted_height,
            insert_block_header, insert_tx_header, tables::ConsensusTables,
            tables::MigratedBlockHashes,
        };
        use irys_types::{
            DataLedger, DataTransactionHeader, DataTransactionLedger, H256, H256List,
            IrysBlockHeader,
        };
        use reth_db::{Database as _, DatabaseError, transaction::DbTxMut as _};
        use rstest::rstest;

        use super::open_or_create_db;
        use crate::IrysDatabaseArgs as _;
        use reth_db::mdbx::DatabaseArguments;

        fn make_tx_header(tx_id: H256) -> DataTransactionHeader {
            DataTransactionHeader::V1(irys_types::DataTransactionHeaderV1WithMetadata {
                tx: irys_types::DataTransactionHeaderV1 {
                    id: tx_id,
                    ..Default::default()
                },
                metadata: Default::default(),
            })
        }

        /// Insert a canonical block header at `height`/`block_hash` carrying
        /// `tx_ids` in `ledger`, and record it in `MigratedBlockHashes`. This is
        /// the state the content check in `canonical_metadata_height` verifies:
        /// a real migrated block whose ledger actually carries the tx.
        fn insert_canonical_block(
            tx: &(impl reth_db::transaction::DbTxMut + reth_db::transaction::DbTx),
            height: u64,
            block_hash: H256,
            ledger: DataLedger,
            tx_ids: Vec<H256>,
        ) -> Result<(), DatabaseError> {
            let mut header = IrysBlockHeader::new_mock_header();
            header.height = height;
            header.block_hash = block_hash;
            header.data_ledgers = vec![DataTransactionLedger {
                ledger_id: ledger as u32,
                tx_root: H256::zero(),
                tx_ids: H256List(tx_ids),
                total_chunks: 0,
                expires: None,
                proofs: None,
                required_proof_count: None,
            }];
            insert_block_header(tx, &header).map_err(|e| DatabaseError::Other(e.to_string()))?;
            tx.put::<MigratedBlockHashes>(height, block_hash)?;
            Ok(())
        }

        #[rstest]
        #[case::within_height_and_migrated(10, true, true)]
        #[case::height_equals_max(5, true, true)]
        #[case::height_exceeds_max(3, true, false)]
        #[case::unmigrated_height(10, false, false)]
        /// `canonical_submit_height` returns Some iff metadata is set, ≤ max_height,
        /// and confirmed by `MigratedBlockHashes`.
        fn submit_height_respects_bounds_and_migration(
            #[case] max_height: u64,
            #[case] insert_migration: bool,
            #[case] expect_found: bool,
        ) {
            let path = irys_testing_utils::utils::TempDirBuilder::new().build();
            let db = open_or_create_db(
                path.path(),
                ConsensusTables::ALL,
                DatabaseArguments::irys_testing().unwrap(),
            )
            .unwrap();

            let tx_id = H256::random();
            let tx_header = make_tx_header(tx_id);
            let block_hash_at_5 = H256::random();

            db.update(|tx| -> Result<(), DatabaseError> {
                insert_tx_header(tx, &tx_header)
                    .map_err(|e| DatabaseError::Other(e.to_string()))?;
                set_data_tx_included_height(tx, &tx_id, 5)?;
                if insert_migration {
                    insert_canonical_block(
                        tx,
                        5,
                        block_hash_at_5,
                        DataLedger::Submit,
                        vec![tx_id],
                    )?;
                }
                Ok(())
            })
            .unwrap()
            .unwrap();

            let result = db
                .view_eyre(|tx| canonical_submit_height(tx, &tx_id, max_height))
                .unwrap();
            assert_eq!(
                result.is_some(),
                expect_found,
                "max_height={max_height}, migrated={insert_migration} => found={expect_found}"
            );
        }

        /// Regression for the stranded-`promoted_height` bug.  Setup mirrors
        /// the production fault that crashed the validator with
        /// `BlockBoundsLookupError`:
        ///   - tx has `included_height = 5` with `MBH[5]` set (canonical Submit)
        ///   - tx has `promoted_height = 24688` with `MBH[24688] = None`
        ///     (writer block became a local tip via FCFS tie-break, was
        ///     later orphaned, never migrated, and the node didn't reorg
        ///     away from it so Phase 1 scrub never ran).
        ///
        /// Pre-fix the validator's DB fallback raised
        /// `BlockBoundsLookupError` (NodeFault → restart) on the MBH
        /// mismatch.  Post-fix `canonical_promoted_height` returns `None`
        /// for the same input — the explicit "no canonical promotion per
        /// the migration index" signal the validator now relies on to fall
        /// through to accept.
        ///
        /// `canonical_submit_height` independently still returns
        /// `Some(submit_height)` — the Submit row is MBH-confirmed, only
        /// the Publish row is stranded.
        #[test]
        fn promoted_height_returns_none_when_mbh_disagrees() {
            let path = irys_testing_utils::utils::TempDirBuilder::new().build();
            let db = open_or_create_db(
                path.path(),
                ConsensusTables::ALL,
                DatabaseArguments::irys_testing().unwrap(),
            )
            .unwrap();

            let tx_id = H256::random();
            let tx_header = make_tx_header(tx_id);
            let canonical_submit_hash = H256::random();
            let submit_height = 5_u64;
            let stranded_promote_height = 24_688_u64;
            let parent_height = 25_000_u64;

            db.update(|tx| -> Result<(), DatabaseError> {
                insert_tx_header(tx, &tx_header)
                    .map_err(|e| DatabaseError::Other(e.to_string()))?;
                // Canonical Submit inclusion: metadata hint + MBH + header agree.
                set_data_tx_included_height(tx, &tx_id, submit_height)?;
                insert_canonical_block(
                    tx,
                    submit_height,
                    canonical_submit_hash,
                    DataLedger::Submit,
                    vec![tx_id],
                )?;
                // Stranded promotion: metadata hint set, MBH deliberately absent.
                set_data_tx_promoted_height(tx, &tx_id, stranded_promote_height)?;
                Ok(())
            })
            .unwrap()
            .unwrap();

            let submit = db
                .view_eyre(|tx| canonical_submit_height(tx, &tx_id, parent_height))
                .unwrap();
            let promoted = db
                .view_eyre(|tx| canonical_promoted_height(tx, &tx_id, parent_height))
                .unwrap();

            assert_eq!(
                submit,
                Some(submit_height),
                "canonical_submit_height must still attest the MBH-confirmed Submit row"
            );
            assert_eq!(
                promoted, None,
                "canonical_promoted_height MUST be None when MBH[promoted_height] is None; \
                 a Some(_) here would let the validator treat the stranded \
                 non-fork-aware hint as canonical evidence of a prior promotion \
                 (the original BlockBoundsLookupError-then-NodeFault bug)"
            );
        }

        /// Companion to `promoted_height_returns_none_when_mbh_disagrees`:
        /// when MBH agrees, `canonical_promoted_height` MUST surface the
        /// hint — otherwise the validator's legitimate double-publish
        /// signal disappears.
        #[test]
        fn promoted_height_returns_some_when_mbh_agrees() {
            let path = irys_testing_utils::utils::TempDirBuilder::new().build();
            let db = open_or_create_db(
                path.path(),
                ConsensusTables::ALL,
                DatabaseArguments::irys_testing().unwrap(),
            )
            .unwrap();

            let tx_id = H256::random();
            let tx_header = make_tx_header(tx_id);
            let submit_hash = H256::random();
            let publish_hash = H256::random();
            let submit_height = 5_u64;
            let promote_height = 7_u64;
            let parent_height = 25_000_u64;

            db.update(|tx| -> Result<(), DatabaseError> {
                insert_tx_header(tx, &tx_header)
                    .map_err(|e| DatabaseError::Other(e.to_string()))?;
                set_data_tx_included_height(tx, &tx_id, submit_height)?;
                set_data_tx_promoted_height(tx, &tx_id, promote_height)?;
                insert_canonical_block(
                    tx,
                    submit_height,
                    submit_hash,
                    DataLedger::Submit,
                    vec![tx_id],
                )?;
                insert_canonical_block(
                    tx,
                    promote_height,
                    publish_hash,
                    DataLedger::Publish,
                    vec![tx_id],
                )?;
                Ok(())
            })
            .unwrap()
            .unwrap();

            let submit = db
                .view_eyre(|tx| canonical_submit_height(tx, &tx_id, parent_height))
                .unwrap();
            let promoted = db
                .view_eyre(|tx| canonical_promoted_height(tx, &tx_id, parent_height))
                .unwrap();

            assert_eq!(submit, Some(submit_height));
            assert_eq!(
                promoted,
                Some(promote_height),
                "MBH-confirmed promotion whose canonical block carries the tx must survive the cross-check"
            );
        }

        /// Content-check regression: a stranded `promoted_height` hint that
        /// points at a height where a *different* canonical block has migrated
        /// (`MBH[h] = Some`) — but that block does NOT carry the tx in its
        /// Publish ledger. This is the restart-interrupted-reorg collision the
        /// content check exists to neutralize: a legacy metadata row written at
        /// depth-0 confirmation (before metadata became migration-only) left by
        /// an orphaned tip with `promoted_height = h` can survive, and once a
        /// winning block later migrates at `h` the
        /// MBH-existence check alone would read the stale hint as a real prior
        /// promotion → false `PublishTxAlreadyIncluded` rejecting a legitimate
        /// block. Requiring the canonical block to actually carry the tx makes
        /// the stranded row return `None`.
        #[test]
        fn promoted_height_returns_none_when_canonical_block_lacks_tx() {
            let path = irys_testing_utils::utils::TempDirBuilder::new().build();
            let db = open_or_create_db(
                path.path(),
                ConsensusTables::ALL,
                DatabaseArguments::irys_testing().unwrap(),
            )
            .unwrap();

            let tx_id = H256::random();
            let unrelated_tx = H256::random();
            let tx_header = make_tx_header(tx_id);
            let submit_hash = H256::random();
            let publish_hash = H256::random();
            let submit_height = 5_u64;
            let stranded_promote_height = 7_u64;
            let parent_height = 25_000_u64;

            db.update(|tx| -> Result<(), DatabaseError> {
                insert_tx_header(tx, &tx_header)
                    .map_err(|e| DatabaseError::Other(e.to_string()))?;
                // Genuine canonical Submit inclusion.
                set_data_tx_included_height(tx, &tx_id, submit_height)?;
                insert_canonical_block(
                    tx,
                    submit_height,
                    submit_hash,
                    DataLedger::Submit,
                    vec![tx_id],
                )?;
                // Stranded promotion hint at `stranded_promote_height`, where a
                // DIFFERENT canonical block migrated that carries an unrelated
                // tx (NOT `tx_id`) in its Publish ledger.
                set_data_tx_promoted_height(tx, &tx_id, stranded_promote_height)?;
                insert_canonical_block(
                    tx,
                    stranded_promote_height,
                    publish_hash,
                    DataLedger::Publish,
                    vec![unrelated_tx],
                )?;
                Ok(())
            })
            .unwrap()
            .unwrap();

            let submit = db
                .view_eyre(|tx| canonical_submit_height(tx, &tx_id, parent_height))
                .unwrap();
            let promoted = db
                .view_eyre(|tx| canonical_promoted_height(tx, &tx_id, parent_height))
                .unwrap();

            assert_eq!(
                submit,
                Some(submit_height),
                "the genuine Submit inclusion (canonical block carries the tx) must still attest"
            );
            assert_eq!(
                promoted, None,
                "a stranded promoted_height whose canonical block does not carry the tx MUST be \
                 rejected by the content check — otherwise a legitimate promotion is falsely \
                 rejected as PublishTxAlreadyIncluded"
            );
        }

        /// `canonical_promoted_height` rejects hints above `max_height`,
        /// mirroring the existing `included_height > max_height` rejection.
        /// A peer could otherwise present metadata claiming a future
        /// promotion that hasn't happened yet from the validator's
        /// vantage point.
        #[test]
        fn promoted_height_returns_none_when_above_max_height() {
            let path = irys_testing_utils::utils::TempDirBuilder::new().build();
            let db = open_or_create_db(
                path.path(),
                ConsensusTables::ALL,
                DatabaseArguments::irys_testing().unwrap(),
            )
            .unwrap();

            let tx_id = H256::random();
            let tx_header = make_tx_header(tx_id);
            let submit_height = 3_u64;
            let promote_height = 10_u64;
            let parent_height = 5_u64; // < promote_height
            let submit_hash = H256::random();
            let publish_hash = H256::random();

            db.update(|tx| -> Result<(), DatabaseError> {
                insert_tx_header(tx, &tx_header)
                    .map_err(|e| DatabaseError::Other(e.to_string()))?;
                set_data_tx_included_height(tx, &tx_id, submit_height)?;
                set_data_tx_promoted_height(tx, &tx_id, promote_height)?;
                tx.put::<MigratedBlockHashes>(submit_height, submit_hash)?;
                tx.put::<MigratedBlockHashes>(promote_height, publish_hash)?;
                Ok(())
            })
            .unwrap()
            .unwrap();

            let promoted = db
                .view_eyre(|tx| canonical_promoted_height(tx, &tx_id, parent_height))
                .unwrap();
            assert_eq!(
                promoted, None,
                "promoted_height > max_height must return None — \
                 it's not visible to the validator's parent_height window"
            );
        }
        /// Band-cap invariant that the promotion-prevalidation fallback in
        /// `data_txs_are_valid` relies on: a fully-canonical, content-valid row
        /// at a height inside the reorg-mutable band `(reorg_floor, parent]` is
        /// returned when queried up to `parent_height` but excluded once the
        /// query is capped at or below `reorg_floor`.  The Searching{Publish}
        /// fallback now caps strictly *below* its inclusion-history walk
        /// window — in production config that walk bottoms out at the reorg
        /// floor, so the fallback's actual cap sits one height below it — so a
        /// node-local band row (which describes this node's chain, not the
        /// candidate's branch) cannot decide validity and fork the network.
        /// Any cap `<= reorg_floor`, including the validator's stricter one,
        /// excludes the band row exercised below.
        #[test]
        fn band_height_row_excluded_below_reorg_floor() {
            let path = irys_testing_utils::utils::TempDirBuilder::new().build();
            let db = open_or_create_db(
                path.path(),
                ConsensusTables::ALL,
                DatabaseArguments::irys_testing().unwrap(),
            )
            .unwrap();

            let tx_id = H256::random();
            let tx_header = make_tx_header(tx_id);
            // Candidate at height 100 with block_tree_depth = 8 -> reorg_floor 92.
            // The row sits at 95, inside the reorg-mutable band (92, 99].
            let band_height = 95_u64;
            let parent_height = 99_u64;
            let reorg_floor = 92_u64;
            let block_hash = H256::random();

            db.update(|tx| -> Result<(), DatabaseError> {
                insert_tx_header(tx, &tx_header)
                    .map_err(|e| DatabaseError::Other(e.to_string()))?;
                set_data_tx_included_height(tx, &tx_id, band_height)?;
                insert_canonical_block(
                    tx,
                    band_height,
                    block_hash,
                    DataLedger::Submit,
                    vec![tx_id],
                )?;
                Ok(())
            })
            .unwrap()
            .unwrap();

            let at_parent = db
                .view_eyre(|tx| canonical_submit_height(tx, &tx_id, parent_height))
                .unwrap();
            assert_eq!(
                at_parent,
                Some(band_height),
                "the old parent-height cap WOULD consult the band row (the fork vector)"
            );

            let at_floor = db
                .view_eyre(|tx| canonical_submit_height(tx, &tx_id, reorg_floor))
                .unwrap();
            assert_eq!(
                at_floor, None,
                "capping at the reorg floor must exclude the band-height row"
            );
        }
    }

    /// Direct tests for the `update_data_root_block_set` /
    /// `remove_data_root_block_set_entry` helpers introduced for the
    /// `BlockMigrationService`-as-authoritative-writer refactor.  These pin
    /// the idempotency / no-op / expiry-handling semantics independently of
    /// the migration call site.
    mod data_root_block_set_helpers {
        use crate::DatabaseProvider;
        use crate::{
            cache_data_root,
            db::{DatabaseProviderCacheExt as _, DatabaseProviderTestExt as _},
            remove_data_root_block_set_entry,
            tables::CachedDataRoots,
            update_data_root_block_set,
        };
        use irys_testing_utils::utils::tempfile;
        use irys_types::data_tree::{Geometry, data_commitment};
        use irys_types::{DataCommitment, DataRoot, DataTransactionHeader, H256};

        /// Returns `(env, tempdir)`.  The caller must bind the tempdir to a
        /// variable that lives the duration of the test — dropping it before
        /// the env removes the underlying directory.
        fn open_db() -> (DatabaseProvider, tempfile::TempDir) {
            let tmp = irys_testing_utils::utils::TempDirBuilder::new().build();
            let env = DatabaseProvider::for_testing(tmp.path(), &tmp.path().join("cache"))
                .expect("open test databases");
            (env, tmp)
        }

        /// The cache key of a 64-byte upload with this root.
        fn commitment_of(data_root: H256) -> DataCommitment {
            data_commitment(&Geometry::TESTING, DataRoot(data_root), 64)
        }

        /// Build a CDR for `data_root` with the given txid in its txid_set
        /// and `block_set = initial_block_set`, `expiry_height = expiry`.
        fn seed_cdr(
            db: &DatabaseProvider,
            data_root: H256,
            tx_id: H256,
            initial_block_set: Vec<H256>,
            expiry: Option<u64>,
        ) {
            let tx_header =
                DataTransactionHeader::V1(irys_types::DataTransactionHeaderV1WithMetadata {
                    tx: irys_types::DataTransactionHeaderV1 {
                        id: tx_id,
                        data_root: DataRoot(data_root),
                        data_size: 64,
                        ..Default::default()
                    },
                    metadata: Default::default(),
                });
            db.update_cache(|tx| -> eyre::Result<()> {
                cache_data_root(tx, &tx_header, None, &Geometry::TESTING)?;
                let mut cdr = tx
                    .get::<CachedDataRoots>(commitment_of(data_root))?
                    .expect("seed_cdr: cache_data_root must produce an entry");
                cdr.block_set = initial_block_set;
                cdr.expiry_height = expiry;
                tx.put::<CachedDataRoots>(commitment_of(data_root), cdr)?;
                Ok(())
            })
            .unwrap()
            .unwrap();
        }

        fn read_cdr(
            db: &DatabaseProvider,
            data_root: H256,
        ) -> Option<crate::db_cache::CachedDataRoot> {
            db.view_cache(|tx| tx.get::<CachedDataRoots>(commitment_of(data_root)))
                .unwrap()
                .unwrap()
        }

        #[test]
        fn update_returns_false_when_cdr_missing() {
            let (db, _tmp) = open_db();
            let res = db
                .update_cache_eyre(|tx| {
                    update_data_root_block_set(tx, DataCommitment(H256::random()), H256::random())
                })
                .unwrap();
            assert!(!res, "missing CDR must be a no-op returning false");
        }

        #[test]
        fn update_appends_hash_and_clears_expiry() {
            let (db, _tmp) = open_db();
            let data_root = H256::random();
            let tx_id = H256::random();
            let new_hash = H256::random();
            seed_cdr(&db, data_root, tx_id, vec![], Some(42));

            let res = db
                .update_cache_eyre(|tx| {
                    update_data_root_block_set(tx, commitment_of(data_root), new_hash)
                })
                .unwrap();
            assert!(res, "append + clear-expiry must report a modification");

            let cdr = read_cdr(&db, data_root).expect("CDR present");
            assert_eq!(cdr.block_set, vec![new_hash]);
            assert!(cdr.expiry_height.is_none(), "expiry must be cleared");
        }

        #[test]
        fn update_is_idempotent_when_hash_present_and_expiry_already_cleared() {
            let (db, _tmp) = open_db();
            let data_root = H256::random();
            let tx_id = H256::random();
            let existing_hash = H256::random();
            seed_cdr(&db, data_root, tx_id, vec![existing_hash], None);

            let res = db
                .update_cache_eyre(|tx| {
                    update_data_root_block_set(tx, commitment_of(data_root), existing_hash)
                })
                .unwrap();
            assert!(
                !res,
                "no-op when hash already present and expiry already cleared"
            );

            let cdr = read_cdr(&db, data_root).expect("CDR present");
            assert_eq!(cdr.block_set, vec![existing_hash], "block_set unchanged");
        }

        #[test]
        fn update_clears_expiry_even_if_hash_already_present() {
            let (db, _tmp) = open_db();
            let data_root = H256::random();
            let tx_id = H256::random();
            let existing_hash = H256::random();
            seed_cdr(&db, data_root, tx_id, vec![existing_hash], Some(99));

            let res = db
                .update_cache_eyre(|tx| {
                    update_data_root_block_set(tx, commitment_of(data_root), existing_hash)
                })
                .unwrap();
            assert!(res, "modification reported when expiry is cleared");

            let cdr = read_cdr(&db, data_root).expect("CDR present");
            assert_eq!(cdr.block_set, vec![existing_hash], "block_set unchanged");
            assert!(cdr.expiry_height.is_none(), "expiry cleared");
        }

        #[test]
        fn remove_returns_false_when_cdr_missing() {
            let (db, _tmp) = open_db();
            let res = db
                .update_cache_eyre(|tx| {
                    remove_data_root_block_set_entry(
                        tx,
                        DataCommitment(H256::random()),
                        H256::random(),
                    )
                })
                .unwrap();
            assert!(!res, "missing CDR must be a no-op returning false");
        }

        #[test]
        fn remove_returns_false_when_hash_absent() {
            let (db, _tmp) = open_db();
            let data_root = H256::random();
            let tx_id = H256::random();
            let other_hash = H256::random();
            seed_cdr(&db, data_root, tx_id, vec![other_hash], Some(5));

            let res = db
                .update_cache_eyre(|tx| {
                    remove_data_root_block_set_entry(tx, commitment_of(data_root), H256::random())
                })
                .unwrap();
            assert!(!res, "hash not in block_set must be a no-op");

            let cdr = read_cdr(&db, data_root).expect("CDR present");
            assert_eq!(cdr.block_set, vec![other_hash], "block_set unchanged");
            assert_eq!(cdr.expiry_height, Some(5), "expiry unchanged");
        }

        #[test]
        fn remove_strips_hash_and_leaves_expiry_alone() {
            let (db, _tmp) = open_db();
            let data_root = H256::random();
            let tx_id = H256::random();
            let target_hash = H256::random();
            let keep_hash = H256::random();
            seed_cdr(
                &db,
                data_root,
                tx_id,
                vec![target_hash, keep_hash],
                Some(50),
            );

            let res = db
                .update_cache_eyre(|tx| {
                    remove_data_root_block_set_entry(tx, commitment_of(data_root), target_hash)
                })
                .unwrap();
            assert!(res, "hash present must report a modification");

            let cdr = read_cdr(&db, data_root).expect("CDR present");
            assert_eq!(cdr.block_set, vec![keep_hash], "only target removed");
            assert_eq!(
                cdr.expiry_height,
                Some(50),
                "expiry_height intentionally left untouched per helper docblock"
            );
        }

        /// Scrubbing the last hash from `block_set` while `expiry_height` is
        /// already `None` leaves the CDR in the anomalous (None, None)
        /// state.  The helper still completes successfully; the warn! at the
        /// call site (logged but not test-asserted here) is the observable
        /// signal for operators.
        #[test]
        fn remove_can_leave_cdr_in_anomalous_state() {
            let (db, _tmp) = open_db();
            let data_root = H256::random();
            let tx_id = H256::random();
            let only_hash = H256::random();
            seed_cdr(&db, data_root, tx_id, vec![only_hash], None);

            let res = db
                .update_cache_eyre(|tx| {
                    remove_data_root_block_set_entry(tx, commitment_of(data_root), only_hash)
                })
                .unwrap();
            assert!(res, "hash present must report a modification");

            let cdr = read_cdr(&db, data_root).expect("CDR present");
            assert!(cdr.block_set.is_empty(), "block_set scrubbed to empty");
            assert!(
                cdr.expiry_height.is_none(),
                "expiry intentionally left untouched"
            );
        }
    }

    mod cached_chunk_reclaim {
        use super::super::{
            ReclaimCounts, delete_unprotected_cached_chunks_older_than,
            reclaim_cached_chunks_older_than,
        };
        use super::*;
        use crate::{
            db_cache::{
                CachedChunkIndexEntry, CachedChunkIndexMetadata, CachedIngressChunkRoot,
                CachedIngressChunkRootKey,
            },
            scoped_tx::{Cache, ScopedTxMut},
            tables::{CachedChunksIndex, CachedIngressChunkRoots},
        };
        use irys_types::{ChunkKey, DataCommitment, IrysAddress, TxChunkOffset, UnixTimestamp};
        use reth_db::{
            cursor::DbDupCursorRO as _,
            transaction::{DbTx as _, DbTxMut as _},
        };
        use std::collections::BTreeSet;

        const OLD: u64 = 100;
        const YOUNG: u64 = 300;
        const OLDER_THAN: u64 = 200;

        fn offset(value: u32) -> TxChunkOffset {
            TxChunkOffset::from(u64::from(value))
        }

        fn chunk_key(index: u32) -> ChunkKey {
            let mut bytes = [0_u8; 32];
            bytes[..4].copy_from_slice(&index.to_be_bytes());
            ChunkKey(H256::from(bytes))
        }

        /// One root; per offset: (updated_at, has compact ingress chunk root).
        fn seed(
            db: &reth_db::DatabaseEnv,
            data_commitment: DataCommitment,
            address: IrysAddress,
            rows: &[(u32, u64, bool)],
        ) {
            let tx = db.tx_mut().unwrap();
            for &(index, updated_at, has_leaf) in rows {
                tx.put::<CachedChunksIndex>(
                    data_commitment,
                    CachedChunkIndexEntry {
                        index: offset(index),
                        meta: CachedChunkIndexMetadata {
                            chunk_key: chunk_key(index),
                            chunk_path_hash: chunk_key(index).0,
                            updated_at: UnixTimestamp::from_secs(updated_at),
                        },
                    },
                )
                .unwrap();
                if has_leaf {
                    tx.put::<CachedIngressChunkRoots>(
                        CachedIngressChunkRootKey {
                            data_commitment,
                            address,
                        },
                        CachedIngressChunkRoot {
                            tx_offset: offset(index),
                            signer_chunk_root: H256::random(),
                        },
                    )
                    .unwrap();
                }
            }
            tx.commit().unwrap();
        }

        fn remaining_offsets(
            db: &reth_db::DatabaseEnv,
            data_commitment: DataCommitment,
        ) -> Vec<u32> {
            let tx = db.tx().unwrap();
            let mut cursor = tx.cursor_dup_read::<CachedChunksIndex>().unwrap();
            let mut walker = cursor.walk_dup(Some(data_commitment), None).unwrap();
            let mut out = Vec::new();
            while let Some((_, entry)) = walker.next().transpose().unwrap() {
                out.push(entry.index.0);
            }
            out
        }

        fn open_db() -> (reth_db::DatabaseEnv, impl Sized) {
            let path = irys_testing_utils::utils::TempDirBuilder::new().build();
            let db = open_or_create_db(
                path.path(),
                crate::tables::CacheTables::ALL,
                DatabaseArguments::irys_testing().unwrap(),
            )
            .unwrap();
            (db, path)
        }

        /// MDBX fails an internal assertion (`tree_rebalance: mc->tree->items > 0`) and aborts the
        /// process when a dupsort walk deletes through its cursor and the same table gets a write
        /// before the walk ends. Collect the changes and write them after the walk.
        #[test]
        #[ignore = "aborts the test process; kept as a reference for the MDBX behaviour"]
        fn put_during_delete_current_walk_aborts() {
            let (db, _dir) = open_db();
            let data_commitment = DataCommitment(H256::random());
            let rows: Vec<_> = (0..200).map(|index| (index, YOUNG, false)).collect();
            seed(&db, data_commitment, IrysAddress::random(), &rows);

            let tx = db.tx_mut().unwrap();
            let mut cursor = tx.cursor_dup_write::<CachedChunksIndex>().unwrap();
            let mut walker = cursor.walk_dup(Some(data_commitment), None).unwrap();
            while let Some((_, mut entry)) = walker.next().transpose().unwrap() {
                walker.delete_current().unwrap();
                entry.meta.updated_at = UnixTimestamp::from_secs(OLD);
                tx.put::<CachedChunksIndex>(data_commitment, entry).unwrap();
            }
            drop(walker);
            tx.commit().unwrap();

            assert_eq!(
                remaining_offsets(&db, data_commitment),
                (0..200).collect::<Vec<u32>>()
            );
        }

        #[test]
        fn reclaim_deletes_interleaved_entries_exactly() {
            let (db, _dir) = open_db();
            let data_commitment = DataCommitment(H256::random());
            let address = IrysAddress::random();
            seed(
                &db,
                data_commitment,
                address,
                &[
                    (0, OLD, true),
                    (1, YOUNG, true),
                    (2, OLD, true),
                    (3, OLD, false),
                    (4, OLD, true),
                    (5, OLD, true),
                    (6, YOUNG, true),
                    (7, OLD, true),
                ],
            );
            // Offset 7 is not durable: neither deleted nor counted.
            let durable: BTreeSet<TxChunkOffset> = (0..7).map(offset).collect();

            let tx = ScopedTxMut::<Cache>::new(db.tx_mut().unwrap());
            let counts = reclaim_cached_chunks_older_than(
                &tx,
                data_commitment,
                address,
                &durable,
                UnixTimestamp::from_secs(OLDER_THAN),
            )
            .unwrap();
            tx.commit().unwrap();

            assert_eq!(
                counts,
                ReclaimCounts {
                    deleted: 4,
                    too_young: 2,
                    no_ingress_hash: 1,
                }
            );
            assert_eq!(remaining_offsets(&db, data_commitment), vec![1, 3, 6, 7]);
        }

        #[test]
        fn delete_unprotected_deletes_interleaved_entries_exactly() {
            let (db, _dir) = open_db();
            let data_commitment = DataCommitment(H256::random());
            let address = IrysAddress::random();
            seed(
                &db,
                data_commitment,
                address,
                &[
                    (0, OLD, false),
                    (1, YOUNG, false),
                    (2, OLD, false),
                    (3, OLD, false),
                    (4, OLD, false),
                    (5, YOUNG, false),
                    (6, OLD, false),
                    (7, OLD, false),
                ],
            );
            // Offsets 3 and 7 are old but outside the prune set.
            let prune_set: BTreeSet<TxChunkOffset> =
                [0, 1, 2, 4, 5, 6].into_iter().map(offset).collect();

            let tx = ScopedTxMut::<Cache>::new(db.tx_mut().unwrap());
            let pruned = delete_unprotected_cached_chunks_older_than(
                &tx,
                data_commitment,
                &prune_set,
                UnixTimestamp::from_secs(OLDER_THAN),
            )
            .unwrap();
            tx.commit().unwrap();

            assert_eq!(pruned, 4);
            assert_eq!(remaining_offsets(&db, data_commitment), vec![1, 3, 5, 7]);
        }

        /// Enough dupsort values for the root's duplicates to spill out of a
        /// single page into a nested tree.
        const MANY: u32 = 5000;

        #[test]
        fn reclaim_deletes_across_many_duplicates() {
            let (db, _dir) = open_db();
            let data_commitment = DataCommitment(H256::random());
            let address = IrysAddress::random();
            let rows: Vec<_> = (0..MANY)
                .map(|index| (index, if index % 3 == 0 { YOUNG } else { OLD }, true))
                .collect();
            seed(&db, data_commitment, address, &rows);
            let durable: BTreeSet<TxChunkOffset> = (0..MANY).map(offset).collect();

            let tx = ScopedTxMut::<Cache>::new(db.tx_mut().unwrap());
            let counts = reclaim_cached_chunks_older_than(
                &tx,
                data_commitment,
                address,
                &durable,
                UnixTimestamp::from_secs(OLDER_THAN),
            )
            .unwrap();
            tx.commit().unwrap();

            let young: Vec<u32> = (0..MANY).filter(|index| index % 3 == 0).collect();
            assert_eq!(counts.too_young, young.len() as u64);
            assert_eq!(counts.deleted, u64::from(MANY) - young.len() as u64);
            assert_eq!(counts.no_ingress_hash, 0);
            assert_eq!(remaining_offsets(&db, data_commitment), young);
        }

        #[test]
        fn delete_unprotected_deletes_across_many_duplicates() {
            let (db, _dir) = open_db();
            let data_commitment = DataCommitment(H256::random());
            let address = IrysAddress::random();
            let rows: Vec<_> = (0..MANY)
                .map(|index| (index, if index % 3 == 0 { YOUNG } else { OLD }, false))
                .collect();
            seed(&db, data_commitment, address, &rows);
            let prune_set: BTreeSet<TxChunkOffset> = (0..MANY).map(offset).collect();

            let tx = ScopedTxMut::<Cache>::new(db.tx_mut().unwrap());
            let pruned = delete_unprotected_cached_chunks_older_than(
                &tx,
                data_commitment,
                &prune_set,
                UnixTimestamp::from_secs(OLDER_THAN),
            )
            .unwrap();
            tx.commit().unwrap();

            let young: Vec<u32> = (0..MANY).filter(|index| index % 3 == 0).collect();
            assert_eq!(pruned, u64::from(MANY) - young.len() as u64);
            assert_eq!(remaining_offsets(&db, data_commitment), young);
        }

        #[test]
        fn cached_chunk_announcement_returns_fields_and_none_cases() {
            use crate::{ScopedTx, cache_chunk, cache_data_root, cached_chunk_announcement};
            use irys_types::{
                Base64, DataCommitment, DataRoot, DataTransactionHeaderV1,
                DataTransactionHeaderV1WithMetadata, DataTransactionMetadata, UnpackedChunk,
                data_tree::{Geometry, data_commitment},
            };

            let (db, _dir) = open_db();
            let geometry = Geometry::TESTING;
            let chunk_size = geometry.chunk_size();
            let data_size = chunk_size * 2;
            let data_root = DataRoot(H256::random());
            let data_commitment = data_commitment(&geometry, data_root, data_size);
            let missing_commitment = DataCommitment(H256::random());

            let tx_header = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
                tx: DataTransactionHeaderV1 {
                    data_root,
                    data_size,
                    ..Default::default()
                },
                metadata: DataTransactionMetadata::new(),
            });
            let chunk0 = UnpackedChunk {
                data_root,
                data_size,
                data_path: Base64(vec![1, 2, 3, 4]),
                bytes: Base64(vec![0xAA; 32]),
                tx_offset: TxChunkOffset::from(0_u32),
            };

            let wtx = ScopedTxMut::<Cache>::new(db.tx_mut().unwrap());
            cache_data_root(&wtx, &tx_header, None, &geometry).unwrap();
            cache_chunk(&wtx, &chunk0, &geometry).unwrap();
            wtx.commit().unwrap();

            let rtx = ScopedTx::<Cache>::new(db.tx().unwrap());

            // Hit: returns the externally announced coordinates from metadata + index.
            let ann = cached_chunk_announcement(
                &rtx,
                data_commitment,
                TxChunkOffset::from(0_u32),
                &geometry,
            )
            .unwrap()
            .expect("cached offset 0 should return an announcement");
            assert_eq!(ann.data_root, data_root);
            assert_eq!(ann.data_size, data_size);
            assert_eq!(ann.tx_offset, TxChunkOffset::from(0_u32));
            assert_eq!(ann.chunk_path_hash, chunk0.chunk_path_hash());

            // Miss 1: no CachedDataRoots row.
            assert!(
                cached_chunk_announcement(
                    &rtx,
                    missing_commitment,
                    TxChunkOffset::from(0_u32),
                    &geometry
                )
                .unwrap()
                .is_none()
            );

            // Miss 2: offset past data_size (data_size holds 2 chunks: 0 and 1).
            assert!(
                cached_chunk_announcement(
                    &rtx,
                    data_commitment,
                    TxChunkOffset::from(2_u32),
                    &geometry,
                )
                .unwrap()
                .is_none()
            );

            // Miss 3: offset within data_size, but no CachedChunksIndex row for offset 1.
            assert!(
                cached_chunk_announcement(
                    &rtx,
                    data_commitment,
                    TxChunkOffset::from(1_u32),
                    &geometry,
                )
                .unwrap()
                .is_none()
            );
        }

        #[test]
        fn cached_chunk_is_held_uses_index_and_falls_back_to_body_table() {
            use crate::{
                ScopedTx, cache_chunk, cache_data_root, cached_chunk_is_held,
                db_cache::{CachedChunkIndexEntry, CachedChunkIndexMetadata},
            };
            use irys_types::{
                Base64, ChunkKey, DataCommitment, DataRoot, DataTransactionHeaderV1,
                DataTransactionHeaderV1WithMetadata, DataTransactionMetadata, UnpackedChunk,
                data_tree::{Geometry, data_commitment},
            };

            let (db, _dir) = open_db();
            let geometry = Geometry::TESTING;
            let chunk_size = geometry.chunk_size();
            let data_root = DataRoot(H256::random());
            let data_commitment = data_commitment(&geometry, data_root, chunk_size);
            let other_commitment = DataCommitment(H256::random());
            let index_only_commitment = DataCommitment(H256::random());
            let index_only_key = ChunkKey(H256::random());
            let missing_key = ChunkKey(H256::random());

            let tx_header = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
                tx: DataTransactionHeaderV1 {
                    data_root,
                    data_size: chunk_size,
                    ..Default::default()
                },
                metadata: DataTransactionMetadata::new(),
            });
            let chunk0 = UnpackedChunk {
                data_root,
                data_size: chunk_size,
                data_path: Base64(vec![9, 8, 7, 6]),
                bytes: Base64(vec![0xBB; 32]),
                tx_offset: TxChunkOffset::from(0_u32),
            };
            let chunk0_key = chunk0.chunk_key(&geometry);

            let wtx = ScopedTxMut::<Cache>::new(db.tx_mut().unwrap());
            cache_data_root(&wtx, &tx_header, None, &geometry).unwrap();
            cache_chunk(&wtx, &chunk0, &geometry).unwrap();
            // Insert an index-only row (no CachedChunks body) to prove the fast
            // path answers directly from CachedChunksIndex without decoding the body.
            wtx.put::<CachedChunksIndex>(
                index_only_commitment,
                CachedChunkIndexEntry {
                    index: TxChunkOffset::from(0_u32),
                    meta: CachedChunkIndexMetadata {
                        chunk_key: index_only_key,
                        chunk_path_hash: H256::random(),
                        updated_at: UnixTimestamp::from_secs(1),
                    },
                },
            )
            .unwrap();
            wtx.commit().unwrap();

            let rtx = ScopedTx::<Cache>::new(db.tx().unwrap());

            // 1. Normal hit via index row.
            assert!(
                cached_chunk_is_held(
                    &rtx,
                    data_commitment,
                    TxChunkOffset::from(0_u32),
                    &chunk0_key,
                )
                .unwrap()
            );
            // 2. Fast-path proof: index match alone returns true without reading CachedChunks.
            assert!(
                cached_chunk_is_held(
                    &rtx,
                    index_only_commitment,
                    TxChunkOffset::from(0_u32),
                    &index_only_key
                )
                .unwrap()
            );
            // 3. Index hit with a different hash must not false-positive.
            assert!(
                !cached_chunk_is_held(
                    &rtx,
                    index_only_commitment,
                    TxChunkOffset::from(0_u32),
                    &missing_key
                )
                .unwrap()
            );
            // 4. Fallback hit: hash cached under different coordinates is still found.
            assert!(
                cached_chunk_is_held(
                    &rtx,
                    other_commitment,
                    TxChunkOffset::from(5_u32),
                    &chunk0_key,
                )
                .unwrap()
            );
            // 5. True miss: neither index nor body present.
            assert!(
                !cached_chunk_is_held(
                    &rtx,
                    other_commitment,
                    TxChunkOffset::from(0_u32),
                    &missing_key,
                )
                .unwrap()
            );
        }
    }
}
