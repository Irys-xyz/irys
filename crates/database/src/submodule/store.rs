//! RocksDB v1 submodule store behavior tests.

use std::thread;
use std::time::{Duration, Instant};

use irys_testing_utils::utils::TempDirBuilder;
use irys_types::{DataCommitment, DataRoot, H256, PartitionChunkOffset, RelativeChunkOffset};

use super::rocks::{RocksSubmoduleStore, RocksWrite};
use super::tables::{ChunkPathHashes, DataRootInfo, DataRootInfos, Placement, TxLeafBinding};

fn put_registration(store: &RocksSubmoduleStore, offset: u32, byte: u8) -> eyre::Result<()> {
    store.update_registration(|tx| {
        let at = PartitionChunkOffset::from(offset);
        ensure_placement_cover(tx, at)?;
        tx.add_full_data_path(at, vec![byte])?;
        tx.set_path_hashes_by_offset(
            at,
            ChunkPathHashes {
                data_path_hash: Some(H256::repeat_byte(byte)),
                tx_path_hash: None,
            },
        )
    })
}

use irys_types::data_tree::Geometry;

fn binding(data_root: H256, tx_id: H256, data_size: u64) -> TxLeafBinding {
    TxLeafBinding {
        ledger_id: 1,
        tx_id,
        data_root,
        data_size,
        ..Default::default()
    }
}

fn commitment(root: H256, size: u64) -> DataCommitment {
    irys_types::data_tree::data_commitment(&Geometry::TESTING, DataRoot(root), size)
}

fn bind_as_root(tx: &mut RocksWrite<'_>, hash: H256) -> eyre::Result<()> {
    tx.add_tx_leaf_binding(hash, &binding(hash, hash, 32), &Geometry::TESTING)
}

/// A one-offset interval so a data-path write at `offset` has coverage.
/// RocksDB v1 drops a data path that no interval covers. Other offsets stay untouched.
fn ensure_placement_cover(
    tx: &mut RocksWrite<'_>,
    offset: PartitionChunkOffset,
) -> eyre::Result<()> {
    if tx.tx_interval_at(offset)?.is_some() {
        return Ok(());
    }
    let hash = H256::repeat_byte(1);
    bind_as_root(tx, hash)?;
    tx.add_tx_path_hash_to_offset_range(offset, offset, Some(hash))?;
    tx.add_data_root_info(
        commitment(hash, 32),
        &DataRootInfo {
            start_offset: RelativeChunkOffset(0),
            data_size: 32,
            data_root: DataRoot(hash),
        },
    )
}

fn expect_data_hash(bytes: &[u8]) -> H256 {
    H256(irys_types::hash_sha256(bytes))
}

fn path_at(store: &RocksSubmoduleStore, offset: u32) -> eyre::Result<Option<ChunkPathHashes>> {
    store.view(|tx| tx.get_path_hashes_by_offset(PartitionChunkOffset::from(offset)))
}

fn open_rocks(
    prefix: &str,
    f: impl Fn(&RocksSubmoduleStore) -> eyre::Result<()>,
) -> eyre::Result<()> {
    let dir = TempDirBuilder::new().prefix(prefix).build();
    let rocks = RocksSubmoduleStore::open(dir.path().join("index"))?;
    f(&rocks)
}

fn install_placement(
    tx: &mut RocksWrite<'_>,
    start: u32,
    end: u32,
    data_root: H256,
    prefix: H256,
    start_offset: i32,
    data_size: u64,
) -> eyre::Result<()> {
    let hash = binding(data_root, prefix, data_size).tx_entry_hash(&Geometry::TESTING);
    tx.add_tx_leaf_binding(
        hash,
        &binding(data_root, prefix, data_size),
        &Geometry::TESTING,
    )?;
    tx.add_tx_path_hash_to_offset_range(
        PartitionChunkOffset::from(start),
        PartitionChunkOffset::from(end),
        Some(hash),
    )?;
    tx.add_data_root_info(
        commitment(data_root, data_size),
        &DataRootInfo {
            start_offset: RelativeChunkOffset(start_offset),
            data_size,
            data_root: DataRoot(data_root),
        },
    )?;
    Ok(())
}

/// Every v2 chunk proof length is stored and read back as given: the
/// 36-byte prefix of a one-chunk upload, and longer proofs.
#[test]
fn every_v2_chunk_proof_length_round_trips() -> eyre::Result<()> {
    open_rocks("v2_proof_lengths", |store| {
        store.update(|tx| {
            install_placement(
                tx,
                0,
                10,
                H256::repeat_byte(9),
                H256::repeat_byte(1),
                0,
                11 * 32,
            )
        })?;
        for (offset, hash_count) in [(1_u32, 1_usize), (2, 2), (3, 26)] {
            let proof = vec![u8::try_from(hash_count)?; 4 + hash_count * 32];
            store.update(|tx| {
                tx.add_full_data_path(PartitionChunkOffset::from(offset), proof.clone())
            })?;
            assert_eq!(
                store.view(|tx| tx.get_data_path_by_offset(PartitionChunkOffset::from(offset)))?,
                Some(proof),
                "{hash_count} hashes"
            );
        }
        Ok(())
    })
}

#[test]
fn data_root_infos_bounded_truncates_at_limit() -> eyre::Result<()> {
    let root = H256::repeat_byte(3);
    let size = 32_u64;
    let data_commitment = commitment(root, size);
    open_rocks("data_root_bounded", |store| {
        store.insert_data_root_copies(&data_commitment, &DataRoot(root), size, 2..4)?;

        let one = store.data_root_infos_bounded(data_commitment, 1)?;
        assert_eq!(one.rows.len(), 1, "{one:?}");
        assert!(one.truncated);
        assert!(one.error.is_none());
        assert_eq!(one.data_root_rows_read, 1);

        let two = store.data_root_infos_bounded(data_commitment, 2)?;
        assert_eq!(two.rows.len(), 2, "{two:?}");
        assert!(!two.truncated);
        assert!(two.error.is_none());
        assert_eq!(two.data_root_rows_read, 2);
        Ok(())
    })
}

#[test]
fn placement_reads_follow_the_interval_and_the_leaf_binding() -> eyre::Result<()> {
    open_rocks("submodule_placement", |store| {
        let root_a = H256::repeat_byte(1);
        let root_b = H256::repeat_byte(2);
        let prefix_a = H256::repeat_byte(3);
        let prefix_b = H256::repeat_byte(4);
        store.update(|tx| {
            install_placement(tx, 0, 4, root_a, prefix_a, 0, 5 * 262_144)?;
            // Clipped: the tx starts before this submodule's first offset.
            install_placement(tx, 10, 12, root_b, prefix_b, -5, 20 * 262_144)?;
            install_placement(tx, 50, 51, root_a, H256::repeat_byte(5), 50, 5 * 262_144)?;
            let seen = tx
                .placement_at(PartitionChunkOffset::from(10))?
                .expect("uncommitted placement is visible");
            assert_eq!(seen.data_root.0, root_b);
            assert_eq!(seen.tx_start_offset, RelativeChunkOffset(-5));
            Ok(())
        })?;

        let at_two = store
            .view(|tx| tx.placement_at(PartitionChunkOffset::from(2)))?
            .expect("interval covers 2");
        assert_eq!(
            at_two,
            Placement {
                data_root: DataRoot(root_a),
                data_commitment: commitment(root_a, 5 * 262_144),
                tx_start_offset: RelativeChunkOffset(0),
                data_size: 5 * 262_144,
                ledger: None,
                start: PartitionChunkOffset::from(0),
                end: PartitionChunkOffset::from(4),
                block_height: None,
                tx_index: None,
            }
        );
        assert!(
            store
                .view(|tx| tx.placement_at(PartitionChunkOffset::from(5)))?
                .is_none()
        );
        let later = store
            .view(|tx| tx.placement_at(PartitionChunkOffset::from(50)))?
            .expect("second placement of root A");
        assert_eq!(later.tx_start_offset, RelativeChunkOffset(50));
        assert_eq!(later.data_size, 5 * 262_144);

        let range = store.view(|tx| {
            tx.placements_in_range(
                PartitionChunkOffset::from(4),
                PartitionChunkOffset::from(10),
            )
        })?;
        assert_eq!(
            range
                .iter()
                .map(|placement| placement.data_root.0)
                .collect::<Vec<_>>(),
            vec![root_a, root_b]
        );
        let gap = store.view(|tx| {
            tx.placements_in_range(PartitionChunkOffset::from(6), PartitionChunkOffset::from(9))
        })?;
        assert!(gap.is_empty());

        let for_a =
            store.view(|tx| tx.placements_for_data_commitment(commitment(root_a, 5 * 262_144)))?;
        assert_eq!(
            for_a
                .iter()
                .map(|placement| placement.start)
                .collect::<Vec<_>>(),
            vec![
                PartitionChunkOffset::from(0),
                PartitionChunkOffset::from(50)
            ]
        );
        let for_b =
            store.view(|tx| tx.placements_for_data_commitment(commitment(root_b, 20 * 262_144)))?;
        assert_eq!(for_b.len(), 1);
        assert_eq!(for_b[0].start, PartitionChunkOffset::from(10));
        assert_eq!(for_b[0].tx_start_offset, RelativeChunkOffset(-5));

        store.update(|tx| {
            let hash = H256::repeat_byte(7);
            tx.add_tx_leaf_binding(
                hash,
                &binding(root_a, prefix_a, 262_144),
                &Geometry::TESTING,
            )?;
            tx.add_tx_path_hash_to_offset_range(
                PartitionChunkOffset::from(30),
                PartitionChunkOffset::from(30),
                Some(hash),
            )?;
            tx.add_data_root_info(
                commitment(root_a, 262_144),
                &DataRootInfo {
                    start_offset: RelativeChunkOffset(30),
                    data_size: 262_144,
                    data_root: DataRoot(root_a),
                },
            )?;
            let at_30 = tx
                .placement_at(PartitionChunkOffset::from(30))?
                .expect("RocksDB v1 keeps the placement without a tx path");
            assert_eq!(at_30.data_root.0, root_a);
            assert_eq!(at_30.tx_start_offset, RelativeChunkOffset(30));
            Ok(())
        })?;
        Ok(())
    })
}

#[test]
fn update_commit_is_visible_to_the_next_view() -> eyre::Result<()> {
    open_rocks("submodule_store_commit", |store| {
        let offset = PartitionChunkOffset::from(3);
        let hashes = ChunkPathHashes {
            data_path_hash: Some(H256::repeat_byte(1)),
            tx_path_hash: Some(H256::repeat_byte(2)),
        };
        store.update(|tx| {
            bind_as_root(tx, H256::repeat_byte(2))?;
            tx.set_path_hashes_by_offset(offset, hashes.clone())
        })?;
        let got = store
            .view(|tx| tx.get_path_hashes_by_offset(offset))?
            .expect("committed row");
        assert_eq!(got.tx_path_hash, hashes.tx_path_hash);
        assert!(got.data_path_hash.is_none());
        Ok(())
    })
}

#[test]
fn failed_update_does_not_commit() -> eyre::Result<()> {
    open_rocks("submodule_store_abort", |store| {
        let offset = PartitionChunkOffset::from(1);
        let err = store
            .update(|tx| -> eyre::Result<()> {
                tx.set_path_hashes_by_offset(
                    offset,
                    ChunkPathHashes {
                        data_path_hash: Some(H256::repeat_byte(9)),
                        tx_path_hash: None,
                    },
                )?;
                eyre::bail!("reject batch");
            })
            .unwrap_err();
        assert!(err.to_string().contains("reject batch"));
        let got = store.view(|tx| tx.get_path_hashes_by_offset(offset))?;
        assert_eq!(got, None);
        Ok(())
    })
}

#[test]
fn write_batch_reads_its_own_uncommitted_appends() -> eyre::Result<()> {
    open_rocks("submodule_store_ryw", |store| {
        let data_root = H256::repeat_byte(4);
        let first = DataRootInfo {
            start_offset: RelativeChunkOffset(0),
            data_size: 32,
            data_root: DataRoot(data_root),
        };
        let second = DataRootInfo {
            start_offset: RelativeChunkOffset(8),
            data_size: 32,
            data_root: DataRoot(data_root),
        };
        store.update(|tx| {
            // Two placements share the root. Each info names its interval start.
            bind_as_root(tx, data_root)?;
            tx.add_tx_path_hash_to_offset_range(
                PartitionChunkOffset(0),
                PartitionChunkOffset(0),
                Some(data_root),
            )?;
            tx.add_tx_path_hash_to_offset_range(
                PartitionChunkOffset(8),
                PartitionChunkOffset(8),
                Some(data_root),
            )?;
            tx.add_data_root_info_at(PartitionChunkOffset(0), commitment(data_root, 32), &first)?;
            tx.add_data_root_info_at(PartitionChunkOffset(8), commitment(data_root, 32), &second)?;
            let infos = tx
                .get_data_root_infos_for_commitment(commitment(data_root, 32))?
                .expect("uncommitted appends are visible in this batch");
            assert_eq!(infos.0.len(), 2);
            Ok(())
        })?;
        let infos =
            store.view(|tx| tx.get_data_root_infos_for_commitment(commitment(data_root, 32)))?;
        assert_eq!(infos.expect("committed list").0.len(), 2);
        Ok(())
    })
}

#[test]
fn placement_registration_refuses_a_foreign_live_root() -> eyre::Result<()> {
    use irys_types::data_tree::Geometry;
    open_rocks("placement_owner_guard", |store| {
        let root = H256::zero();
        let foreign = H256::repeat_byte(22);
        let owned = irys_types::data_tree::data_commitment(&Geometry::TESTING, DataRoot(root), 32);
        let other =
            irys_types::data_tree::data_commitment(&Geometry::TESTING, DataRoot(foreign), 32);
        assert_ne!(owned.0, root);
        assert_ne!(owned, other);
        store.update(|tx| place_sized_span(tx, root, root, 32, 1, 3))?;
        let before = store.view(|tx| {
            tx.tx_intervals_in_range(PartitionChunkOffset(0), PartitionChunkOffset(5))
        })?;
        let err = store
            .update(|tx| place_sized_span(tx, foreign, foreign, 32, 2, 4))
            .unwrap_err();
        assert!(
            err.to_string().contains("overlaps live commitment"),
            "{err}"
        );
        assert_eq!(
            store.view(|tx| {
                tx.tx_intervals_in_range(PartitionChunkOffset(0), PartitionChunkOffset(5))
            })?,
            before
        );
        store.update(|tx| place_sized_span(tx, root, root, 32, 1, 3))?;
        // A different path can carry the same commitment during replay.
        store.update(|tx| {
            tx.add_tx_leaf_binding(foreign, &binding(root, foreign, 32), &Geometry::TESTING)?;
            tx.add_tx_path_hash_to_offset_range(
                PartitionChunkOffset(2),
                PartitionChunkOffset(2),
                Some(foreign),
            )
        })?;
        assert_eq!(
            store.view(|tx| {
                let row = tx.tx_interval_at(PartitionChunkOffset(2))?.unwrap();
                tx.interval_data_root(&row)
            })?,
            root
        );
        assert_eq!(
            store.view(|tx| {
                let row = tx.tx_interval_at(PartitionChunkOffset(2))?.unwrap();
                tx.interval_data_commitment(&row)
            })?,
            owned
        );
        store.update(|tx| {
            tx.add_tx_path_hash_to_offset_range(
                PartitionChunkOffset(1),
                PartitionChunkOffset(3),
                None,
            )?;
            place_sized_span(tx, foreign, foreign, 32, 1, 3)
        })?;
        assert_eq!(
            store.view(|tx| {
                let row = tx.tx_interval_at(PartitionChunkOffset(2))?.unwrap();
                tx.interval_data_root(&row)
            })?,
            foreign
        );
        Ok(())
    })
}

/// Two sizes of one root are two commitments. An overlapping span is
/// refused until the live span is cleared. The same commitment may replay it.
#[test]
fn placement_registration_refuses_another_size_of_the_same_root() -> eyre::Result<()> {
    use irys_types::data_tree::Geometry;
    open_rocks("placement_size_guard", |store| {
        let root = H256::repeat_byte(9);
        let small = irys_types::data_tree::data_commitment(&Geometry::TESTING, DataRoot(root), 32);
        let large = irys_types::data_tree::data_commitment(&Geometry::TESTING, DataRoot(root), 64);
        assert_ne!(small.0, root);
        assert_ne!(small, large);
        store.update(|tx| place_sized_span(tx, H256::repeat_byte(1), root, 32, 1, 3))?;
        let err = store
            .update(|tx| place_sized_span(tx, H256::repeat_byte(2), root, 64, 2, 4))
            .unwrap_err();
        assert!(
            err.to_string().contains("overlaps live commitment"),
            "{err}"
        );
        store.update(|tx| place_sized_span(tx, H256::repeat_byte(3), root, 32, 2, 2))?;
        Ok(())
    })
}

fn place_sized_span(
    tx: &mut RocksWrite<'_>,
    path: H256,
    root: H256,
    data_size: u64,
    start: u32,
    end: u32,
) -> eyre::Result<()> {
    tx.add_tx_leaf_binding(path, &binding(root, path, data_size), &Geometry::TESTING)?;
    tx.add_tx_path_hash_to_offset_range(
        PartitionChunkOffset::from(start),
        PartitionChunkOffset::from(end),
        Some(path),
    )
}

#[test]
fn tx_range_preserves_data_path_hashes_and_appends() -> eyre::Result<()> {
    open_rocks("submodule_store_tx_range", |store| {
        let data_hash = H256::repeat_byte(4);
        let data_bytes = vec![4_u8, 5, 6];
        let old_tx = H256::repeat_byte(5);
        let new_tx = H256::repeat_byte(6);
        let tail_tx = H256::repeat_byte(7);
        store.update(|tx| {
            bind_as_root(tx, old_tx)?;
            bind_as_root(tx, new_tx)?;
            bind_as_root(tx, tail_tx)?;
            // The interval goes in before the data path so RocksDB v1 keeps the bytes.
            tx.set_path_hashes_by_offset(
                PartitionChunkOffset::from(2),
                ChunkPathHashes {
                    data_path_hash: Some(data_hash),
                    tx_path_hash: Some(old_tx),
                },
            )?;
            tx.add_full_data_path(PartitionChunkOffset::from(2), data_bytes.clone())?;
            tx.add_tx_path_hash_to_offset_range(
                PartitionChunkOffset(0),
                PartitionChunkOffset(3),
                None,
            )?;
            tx.add_tx_path_hash_to_offset_range(
                PartitionChunkOffset::from(0),
                PartitionChunkOffset::from(3),
                Some(new_tx),
            )?;
            tx.add_tx_path_hash_to_offset_range(
                PartitionChunkOffset::from(4),
                PartitionChunkOffset::from(5),
                Some(tail_tx),
            )
        })?;
        let at_two = path_at(store, 2)?.expect("offset 2");
        assert_eq!(at_two.data_path_hash, Some(expect_data_hash(&data_bytes)));
        assert_eq!(at_two.tx_path_hash, Some(new_tx));
        let at_zero = path_at(store, 0)?.expect("offset 0");
        assert_eq!(at_zero.data_path_hash, None);
        assert_eq!(at_zero.tx_path_hash, Some(new_tx));
        let at_five = path_at(store, 5)?.expect("offset 5");
        assert_eq!(at_five.data_path_hash, None);
        assert_eq!(at_five.tx_path_hash, Some(tail_tx));
        store.update(|tx| {
            bind_as_root(tx, tail_tx)?;
            tx.add_tx_path_hash_to_offset_range(
                PartitionChunkOffset::from(6),
                PartitionChunkOffset::from(7),
                Some(tail_tx),
            )
        })?;
        let at_six = path_at(store, 6)?.expect("offset 6");
        assert_eq!(at_six.data_path_hash, None);
        assert_eq!(at_six.tx_path_hash, Some(tail_tx));
        let at_two = path_at(store, 2)?.expect("offset 2 after append");
        assert_eq!(at_two.data_path_hash, Some(expect_data_hash(&data_bytes)));
        Ok(())
    })
}

#[test]
fn reassign_merges_with_the_left_neighbor() -> eyre::Result<()> {
    open_rocks("submodule_store_merge_left", |store| {
        let hash_a = H256::repeat_byte(1);
        let hash_b = H256::repeat_byte(2);
        store.update(|tx| {
            bind_as_root(tx, hash_a)?;
            bind_as_root(tx, hash_b)?;
            tx.add_tx_path_hash_to_offset_range(
                PartitionChunkOffset::from(0),
                PartitionChunkOffset::from(4),
                Some(hash_a),
            )?;
            tx.add_tx_path_hash_to_offset_range(
                PartitionChunkOffset::from(5),
                PartitionChunkOffset::from(9),
                Some(hash_b),
            )
        })?;
        assert_eq!(store.interval_row_count()?, 2);
        store.update(|tx| {
            tx.add_tx_path_hash_to_offset_range(
                PartitionChunkOffset(5),
                PartitionChunkOffset(9),
                None,
            )?;
            bind_as_root(tx, hash_a)?;
            tx.add_tx_path_hash_to_offset_range(
                PartitionChunkOffset::from(5),
                PartitionChunkOffset::from(9),
                Some(hash_a),
            )
        })?;
        assert_eq!(store.interval_row_count()?, 1);
        let at_nine = store
            .view(|tx| tx.get_path_hashes_by_offset(PartitionChunkOffset::from(9)))?
            .expect("merged span covers the old right edge");
        assert_eq!(at_nine.tx_path_hash, Some(hash_a));
        store.update(|tx| {
            tx.add_tx_path_hash_to_offset_range(
                PartitionChunkOffset(0),
                PartitionChunkOffset(2),
                None,
            )?;
            bind_as_root(tx, hash_b)?;
            tx.add_tx_path_hash_to_offset_range(
                PartitionChunkOffset::from(0),
                PartitionChunkOffset::from(2),
                Some(hash_b),
            )
        })?;
        assert_eq!(store.interval_row_count()?, 2);
        let at_three = store
            .view(|tx| tx.get_path_hashes_by_offset(PartitionChunkOffset::from(3)))?
            .expect("right remnant");
        assert_eq!(at_three.tx_path_hash, Some(hash_a));
        let at_nine = store
            .view(|tx| tx.get_path_hashes_by_offset(PartitionChunkOffset::from(9)))?
            .expect("right remnant still reaches the old end");
        assert_eq!(at_nine.tx_path_hash, Some(hash_a));
        Ok(())
    })
}

fn index_tx_span(tx: &mut RocksWrite<'_>, hash: H256, start: u32, end: u32) -> eyre::Result<()> {
    tx.add_tx_leaf_binding(hash, &binding(hash, hash, 32), &Geometry::TESTING)?;
    tx.add_tx_path_hash_to_offset_range(
        PartitionChunkOffset::from(start),
        PartitionChunkOffset::from(end),
        Some(hash),
    )
}

fn leaf_for(hash: H256) -> TxLeafBinding {
    binding(hash, hash, 32)
}

#[test]
fn clearing_one_span_leaves_far_interval_intact() -> eyre::Result<()> {
    open_rocks("submodule_tx_path_gc", |store| {
        let shared = H256::repeat_byte(3);
        store.update(|tx| {
            index_tx_span(tx, shared, 0, 1)?;
            index_tx_span(tx, shared, 10, 11)?;
            tx.add_tx_path_hash_to_offset_range(
                PartitionChunkOffset::from(0),
                PartitionChunkOffset::from(1),
                None,
            )
        })?;
        let far = store
            .view(|tx| tx.get_path_hashes_by_offset(PartitionChunkOffset::from(10)))?
            .expect("far interval");
        assert_eq!(far.tx_path_hash, Some(shared));
        assert!(
            store
                .view(|tx| tx.get_path_hashes_by_offset(PartitionChunkOffset::from(0)))?
                .is_none()
        );

        store.update(|tx| {
            tx.add_tx_path_hash_to_offset_range(
                PartitionChunkOffset::from(10),
                PartitionChunkOffset::from(11),
                None,
            )
        })?;
        assert!(
            store
                .view(|tx| tx.get_path_hashes_by_offset(PartitionChunkOffset::from(10)))?
                .is_none()
        );
        Ok(())
    })
}

#[test]
fn replacing_a_span_updates_interval_owner() -> eyre::Result<()> {
    open_rocks("submodule_tx_path_replace", |store| {
        let old = H256::repeat_byte(4);
        let new = H256::repeat_byte(8);
        store.update(|tx| index_tx_span(tx, old, 0, 4))?;
        store.update(|tx| {
            tx.add_tx_path_hash_to_offset_range(
                PartitionChunkOffset(0),
                PartitionChunkOffset(4),
                None,
            )?;
            tx.add_tx_leaf_binding(new, &leaf_for(new), &Geometry::TESTING)?;
            tx.add_tx_path_hash_to_offset_range(
                PartitionChunkOffset::from(0),
                PartitionChunkOffset::from(4),
                Some(new),
            )
        })?;
        let at_zero = store
            .view(|tx| tx.get_path_hashes_by_offset(PartitionChunkOffset::from(0)))?
            .expect("replacement interval");
        assert_eq!(at_zero.tx_path_hash, Some(new));
        Ok(())
    })
}

#[test]
fn empty_data_root_infos_refused_while_interval_is_live() -> eyre::Result<()> {
    open_rocks("submodule_empty_data_root", |store| {
        let root = H256::repeat_byte(5);
        let info = DataRootInfo {
            start_offset: RelativeChunkOffset(1),
            data_size: 32,
            data_root: DataRoot(root),
        };
        let err = store
            .update(|tx| tx.add_data_root_info(commitment(root, 32), &info))
            .unwrap_err();
        assert!(err.to_string().contains("no unfilled placement"), "{err}");
        store.update(|tx| {
            bind_as_root(tx, root)?;
            tx.add_tx_path_hash_to_offset_range(
                PartitionChunkOffset::from(1),
                PartitionChunkOffset::from(1),
                Some(root),
            )?;
            tx.add_data_root_info(commitment(root, 32), &info)
        })?;
        Ok(())
    })
}

#[test]
fn data_path_batch_keeps_an_existing_tx_path_hash() -> eyre::Result<()> {
    open_rocks("submodule_store_data_path_batch", |store| {
        let offset = PartitionChunkOffset::from(4);
        let tx_hash = H256::repeat_byte(7);
        let data_hash = H256::repeat_byte(8);
        store.update(|tx| {
            bind_as_root(tx, tx_hash)?;
            tx.set_path_hashes_by_offset(
                offset,
                ChunkPathHashes {
                    data_path_hash: None,
                    tx_path_hash: Some(tx_hash),
                },
            )
        })?;
        store.update(|tx| tx.write_data_path_updates(vec![(offset, data_hash, vec![1, 2, 3])]))?;
        let hashes = store
            .view(|tx| tx.get_path_hashes_by_offset(offset))?
            .expect("offset row");
        assert_eq!(hashes.tx_path_hash, Some(tx_hash));
        assert_eq!(hashes.data_path_hash, Some(expect_data_hash(&[1, 2, 3])));
        let path = store.view(|tx| tx.get_data_path_by_offset(offset))?;
        assert_eq!(path, Some(vec![1, 2, 3]));
        Ok(())
    })
}

#[test]
fn uncommitted_writes_change_gap_scans() -> eyre::Result<()> {
    open_rocks("submodule_store_gaps", |store| {
        store.update(|tx| {
            let tx_hash = H256::repeat_byte(3);
            bind_as_root(tx, tx_hash)?;
            tx.add_tx_path_hash_to_offset_range(
                PartitionChunkOffset::from(0),
                PartitionChunkOffset::from(0),
                Some(tx_hash),
            )?;
            tx.add_tx_path_hash_to_offset_range(
                PartitionChunkOffset::from(2),
                PartitionChunkOffset::from(2),
                Some(tx_hash),
            )?;
            tx.write_data_path_updates(vec![(
                PartitionChunkOffset::from(1),
                H256::repeat_byte(4),
                vec![1],
            )])?;
            assert_eq!(
                tx.missing_path_hash_ranges(
                    PartitionChunkOffset::from(0),
                    PartitionChunkOffset::from(4),
                )?,
                vec![
                    (PartitionChunkOffset::from(1), PartitionChunkOffset::from(2)),
                    (PartitionChunkOffset::from(3), PartitionChunkOffset::from(4)),
                ]
            );
            tx.del_path_hashes_by_offset(PartitionChunkOffset::from(0))?;
            assert_eq!(
                tx.first_missing_path_hash_offset(
                    PartitionChunkOffset::from(0),
                    PartitionChunkOffset::from(4),
                )?,
                Some(PartitionChunkOffset::from(0))
            );
            let uncovered = tx.get_data_path_by_offset(PartitionChunkOffset::from(1))?;
            assert!(
                uncovered.is_none(),
                "RocksDB v1 drops a data path that has no interval"
            );
            Ok(())
        })?;
        Ok(())
    })
}

fn placement_span(placement: &Placement) -> (u32, u32, i32) {
    (
        placement.start.0,
        placement.end.0,
        placement.tx_start_offset.0,
    )
}

/// A middle hole splits one placement into two remnants that share a tx
/// start. Dropping the left remnant still returns the right one.
/// A different root written into the hole does not hide either remnant.
/// Expiring both remnants removes the data root.
#[test]
fn middle_hole_lists_both_segments_for_the_data_root() -> eyre::Result<()> {
    open_rocks("submodule_middle_hole", |store| {
        let root = H256::repeat_byte(7);
        let other = H256::repeat_byte(8);
        store.update(|tx| install_placement(tx, 0, 9, root, H256::repeat_byte(1), 0, 320))?;
        let whole = store.view(|tx| tx.placements_for_data_commitment(commitment(root, 320)))?;
        assert_eq!(
            whole.iter().map(placement_span).collect::<Vec<_>>(),
            vec![(0, 9, 0)]
        );

        store.drop_uninitialized_coverage(
            &[(PartitionChunkOffset::from(4), PartitionChunkOffset::from(6))],
            32,
        )?;
        let ranged = store.view(|tx| {
            tx.placements_in_range(PartitionChunkOffset::from(0), PartitionChunkOffset::from(9))
        })?;
        let by_root = store.view(|tx| tx.placements_for_data_commitment(commitment(root, 320)))?;
        let expect = vec![(0, 3, 0), (7, 9, 0)];
        assert_eq!(
            ranged.iter().map(placement_span).collect::<Vec<_>>(),
            expect,
            "ranged {ranged:?}"
        );
        assert_eq!(
            by_root.iter().map(placement_span).collect::<Vec<_>>(),
            expect,
            "by root {by_root:?}"
        );

        store.update(|tx| install_placement(tx, 4, 6, other, H256::repeat_byte(2), 4, 96))?;
        let by_root = store.view(|tx| tx.placements_for_data_commitment(commitment(root, 320)))?;
        assert_eq!(
            by_root.iter().map(placement_span).collect::<Vec<_>>(),
            expect,
            "hole filled by another root {by_root:?}"
        );
        let middle = store.view(|tx| tx.placements_for_data_commitment(commitment(other, 96)))?;
        assert_eq!(
            middle.iter().map(placement_span).collect::<Vec<_>>(),
            vec![(4, 6, 4)]
        );

        store.drop_uninitialized_coverage(
            &[(PartitionChunkOffset::from(0), PartitionChunkOffset::from(3))],
            32,
        )?;
        let right = store.view(|tx| tx.placements_for_data_commitment(commitment(root, 320)))?;
        assert_eq!(
            right.iter().map(placement_span).collect::<Vec<_>>(),
            vec![(7, 9, 0)],
            "left remnant gone {right:?}"
        );

        store.drop_uninitialized_coverage(
            &[(PartitionChunkOffset::from(7), PartitionChunkOffset::from(9))],
            32,
        )?;
        let gone = store.view(|tx| tx.placements_for_data_commitment(commitment(root, 320)))?;
        assert!(gone.is_empty(), "full expiry {gone:?}");
        let middle = store.view(|tx| tx.placements_for_data_commitment(commitment(other, 96)))?;
        assert_eq!(
            middle.iter().map(placement_span).collect::<Vec<_>>(),
            vec![(4, 6, 4)],
            "the other root stays"
        );
        Ok(())
    })
}

/// The only interval starts before the span, and no key is `>=` the span
/// start. The span still overlaps that row, so the tail is punched.
#[test]
fn last_interval_overlaps_a_span_when_seek_misses() -> eyre::Result<()> {
    open_rocks("submodule_last_interval_seek", |store| {
        let root = H256::repeat_byte(1);
        let prefix = H256::repeat_byte(2);
        store.update(|tx| install_placement(tx, 0, 9, root, prefix, 0, 32))?;
        let span = [(PartitionChunkOffset::from(8), PartitionChunkOffset::from(9))];
        assert!(
            store.view(|tx| tx.tx_intervals_overlap_ranges(&span))?,
            "interval [0, 9] covers span [8, 9]"
        );
        store.drop_uninitialized_coverage(&span, 32)?;
        let at_zero = store
            .view(|tx| tx.tx_interval_at(PartitionChunkOffset::from(0)))?
            .expect("remnant");
        assert_eq!(at_zero.end, PartitionChunkOffset::from(7));
        assert!(
            store
                .view(|tx| tx.tx_interval_at(PartitionChunkOffset::from(8)))?
                .is_none()
        );
        let infos = store
            .view(|tx| tx.get_data_root_infos_for_commitment(commitment(root, 32)))?
            .expect("info extent does not overlap the tail");
        assert_eq!(infos.0.len(), 1);
        assert_eq!(infos.0[0].data_size, 32);
        Ok(())
    })
}

/// An uninitialized tail splits the interval. The data-root info stays,
/// with its original `data_size`, so the remnant still resolves. Removing the
/// remnant drops the info.
#[test]
fn uninitialized_tail_keeps_the_data_root_info() -> eyre::Result<()> {
    open_rocks("submodule_partial_uninit", |store| {
        let root = H256::repeat_byte(3);
        let prefix = H256::repeat_byte(4);
        store.update(|tx| {
            install_placement(tx, 0, 9, root, prefix, 0, 10 * 32)?;
            Ok(())
        })?;
        store.drop_uninitialized_coverage(
            &[(PartitionChunkOffset::from(8), PartitionChunkOffset::from(9))],
            32,
        )?;
        let at_zero = store
            .view(|tx| tx.placement_at(PartitionChunkOffset::from(0)))?
            .expect("remnant placement");
        assert_eq!(at_zero.end, PartitionChunkOffset::from(7));
        assert_eq!(at_zero.data_size, 10 * 32);
        assert_eq!(at_zero.data_root.0, root);
        assert_eq!(at_zero.tx_start_offset, RelativeChunkOffset(0));
        assert!(
            store
                .view(|tx| tx.placement_at(PartitionChunkOffset::from(8)))?
                .is_none()
        );
        assert_eq!(
            store.view(|tx| tx.get_data_root_infos_for_commitment(commitment(root, 320)))?,
            Some(DataRootInfos(vec![DataRootInfo {
                start_offset: RelativeChunkOffset(0),
                data_size: 10 * 32,
                data_root: DataRoot(root),
            }]))
        );

        store.drop_uninitialized_coverage(
            &[(PartitionChunkOffset::from(0), PartitionChunkOffset::from(7))],
            32,
        )?;
        assert!(
            store
                .view(|tx| tx.placement_at(PartitionChunkOffset::from(0)))?
                .is_none()
        );
        assert!(
            store
                .view(|tx| tx.get_data_root_infos_for_commitment(commitment(root, 320)))?
                .is_none()
        );
        Ok(())
    })
}

/// The tail split still keeps the info. A far interval of the same root does
/// not keep the local info after the local extent is gone. A negative
/// info start is read from partition offset 0.
#[test]
fn uninitialized_overlap_keeps_remnant_and_far_infos() -> eyre::Result<()> {
    open_rocks("submodule_bounded_intervals", |store| {
        let root = H256::repeat_byte(3);
        store.update(|tx| {
            install_placement(tx, 0, 9, root, H256::repeat_byte(4), 0, 10 * 32)?;
            install_placement(tx, 5_000, 5_000, root, H256::repeat_byte(5), 5_000, 320)?;
            for i in 0..200_u32 {
                let at = 1_000 + i * 2;
                let byte = far_root_byte(i);
                install_placement(
                    tx,
                    at,
                    at,
                    H256::repeat_byte(byte),
                    H256::repeat_byte(byte.wrapping_add(17)),
                    i32::try_from(at)?,
                    32,
                )?;
            }
            Ok(())
        })?;

        store.drop_uninitialized_coverage(
            &[(PartitionChunkOffset::from(8), PartitionChunkOffset::from(9))],
            32,
        )?;
        let infos = store
            .view(|tx| tx.get_data_root_infos_for_commitment(commitment(root, 320)))?
            .expect("remnant keeps the local info");
        assert!(
            infos.0.iter().any(|info| {
                info.start_offset == RelativeChunkOffset(0) && info.data_size == 10 * 32
            }),
            "{infos:?}"
        );
        assert!(
            store
                .view(|tx| tx.placement_at(PartitionChunkOffset::from(0)))?
                .is_some()
        );

        store.drop_uninitialized_coverage(
            &[(PartitionChunkOffset::from(0), PartitionChunkOffset::from(7))],
            32,
        )?;
        let infos = store
            .view(|tx| tx.get_data_root_infos_for_commitment(commitment(root, 320)))?
            .expect("the far placement of this root still has an info");
        assert!(
            infos
                .0
                .iter()
                .all(|info| info.start_offset != RelativeChunkOffset(0)),
            "local info stays: {infos:?}"
        );
        assert!(
            infos
                .0
                .iter()
                .any(|info| info.start_offset == RelativeChunkOffset(5_000)),
            "{infos:?}"
        );

        let neg_root = H256::repeat_byte(9);
        store.update(|tx| {
            install_placement(tx, 0, 1, neg_root, H256::repeat_byte(8), -4, 6 * 32)?;
            Ok(())
        })?;
        store.drop_uninitialized_coverage(
            &[(PartitionChunkOffset::from(1), PartitionChunkOffset::from(1))],
            32,
        )?;
        let neg = store
            .view(|tx| tx.get_data_root_infos_for_commitment(commitment(neg_root, 192)))?
            .expect("extent starts before offset 0 and still covers the remnant");
        assert_eq!(neg.0[0].start_offset, RelativeChunkOffset(-4));
        assert_eq!(neg.0[0].data_size, 6 * 32);
        Ok(())
    })
}

fn far_root_byte(i: u32) -> u8 {
    // 3 and 9 are the roots this test names.
    let mut byte = u8::try_from(i).expect("i fits").saturating_add(1);
    if byte >= 3 {
        byte += 1;
    }
    if byte >= 9 {
        byte += 1;
    }
    byte
}

/// Fragmented spans delete only the rows they cover. A later put in the
/// same batch stays. Overlapping spans count a key once.
#[test]
fn fragmented_spans_drop_only_the_rows_they_cover() -> eyre::Result<()> {
    open_rocks("submodule_fragmented_spans", |store| {
        let kept = H256::repeat_byte(5);
        store.update(|tx| {
            install_placement(tx, 0, 0, H256::repeat_byte(1), H256::repeat_byte(2), 0, 32)?;
            install_placement(tx, 2, 3, H256::repeat_byte(3), H256::repeat_byte(4), 2, 64)?;
            install_placement(tx, 5, 5, kept, H256::repeat_byte(6), 5, 32)?;
            install_placement(tx, 8, 8, H256::repeat_byte(8), H256::repeat_byte(9), 8, 32)?;
            Ok(())
        })?;
        store.drop_uninitialized_coverage(
            &[
                (PartitionChunkOffset::from(0), PartitionChunkOffset::from(0)),
                (PartitionChunkOffset::from(2), PartitionChunkOffset::from(3)),
                (PartitionChunkOffset::from(9), PartitionChunkOffset::from(9)),
            ],
            32,
        )?;
        store.view(|tx| {
            assert!(tx.tx_interval_at(PartitionChunkOffset::from(0))?.is_none());
            assert!(tx.tx_interval_at(PartitionChunkOffset::from(2))?.is_none());
            assert!(tx.tx_interval_at(PartitionChunkOffset::from(5))?.is_some());
            assert!(tx.tx_interval_at(PartitionChunkOffset::from(8))?.is_some());
            Ok(())
        })?;
        let orphans = store.audit_index()?;
        assert!(orphans.is_empty(), "{orphans:?}");
        Ok(())
    })
}

/// Inclusive range delete drops both ends and keeps the neighbors.
/// `u32::MAX` is inside `[MAX, MAX]` and outside `[1, 5]`.
#[test]
fn offset_range_delete_keeps_neighbors_and_the_max_end() -> eyre::Result<()> {
    open_rocks("submodule_range_bounds", |store| {
        let keys = [0_u32, 1, 5, u32::MAX - 1, u32::MAX];
        store.update(|tx| {
            for key in keys {
                let offset = PartitionChunkOffset::from(key);
                ensure_placement_cover(tx, offset)?;
                tx.write_data_path_updates(vec![(
                    offset,
                    H256::repeat_byte((key % 200) as u8),
                    vec![key as u8],
                )])?;
            }
            Ok(())
        })?;

        store.update(|tx| {
            tx.clear_paths_in_inclusive_range(
                PartitionChunkOffset::from(1),
                PartitionChunkOffset::from(5),
            )?;
            assert!(
                tx.get_data_path_by_offset(PartitionChunkOffset::from(1))?
                    .is_none()
            );
            assert!(
                tx.get_data_path_by_offset(PartitionChunkOffset::from(0))?
                    .is_some()
            );
            Ok(())
        })?;
        for key in [0_u32, u32::MAX - 1, u32::MAX] {
            assert!(
                store
                    .view(|tx| tx.get_data_path_by_offset(PartitionChunkOffset::from(key)))?
                    .is_some(),
                "offset {key} stays"
            );
        }
        for key in [1_u32, 5] {
            assert!(
                store
                    .view(|tx| tx.get_path_hashes_by_offset(PartitionChunkOffset::from(key)))?
                    .is_none(),
                "offset {key} is gone"
            );
            assert!(
                store
                    .view(|tx| tx.get_data_path_by_offset(PartitionChunkOffset::from(key)))?
                    .is_none()
            );
        }

        let max = PartitionChunkOffset::from(u32::MAX);
        let before_max = PartitionChunkOffset::from(u32::MAX - 1);
        store.update(|tx| {
            tx.clear_paths_in_inclusive_range(max, max)?;
            assert!(tx.get_data_path_by_offset(max)?.is_none());
            assert!(tx.get_data_path_by_offset(before_max)?.is_some());
            Ok(())
        })?;
        assert!(store.view(|tx| tx.get_data_path_by_offset(max))?.is_none());
        assert!(
            store
                .view(|tx| tx.get_data_path_by_offset(PartitionChunkOffset::from(0)))?
                .is_some()
        );

        store.update(|tx| {
            tx.clear_paths_in_inclusive_range(before_max, max)?;
            Ok(())
        })?;
        assert!(
            store
                .view(|tx| tx.get_data_path_by_offset(before_max))?
                .is_none()
        );

        // A put after the range delete in the same batch stays.
        store.update(|tx| {
            tx.clear_paths_in_inclusive_range(
                PartitionChunkOffset::from(0),
                PartitionChunkOffset::from(0),
            )?;
            // The clear removed coverage. RocksDB v1 keeps the new bytes only under a new interval.
            ensure_placement_cover(tx, PartitionChunkOffset::from(0))?;
            tx.write_data_path_updates(vec![(
                PartitionChunkOffset::from(0),
                H256::repeat_byte(8),
                vec![8],
            )])?;
            assert_eq!(
                tx.get_data_path_by_offset(PartitionChunkOffset::from(0))?,
                Some(vec![8])
            );
            Ok(())
        })?;
        assert_eq!(
            store.view(|tx| tx.get_data_path_by_offset(PartitionChunkOffset::from(0)))?,
            Some(vec![8])
        );
        Ok(())
    })
}

#[test]
fn clear_then_write_in_one_batch_drops_only_the_old_rows() -> eyre::Result<()> {
    open_rocks("submodule_store_clear", |store| {
        let hashes = ChunkPathHashes {
            data_path_hash: Some(H256::repeat_byte(5)),
            tx_path_hash: None,
        };
        store.update(|tx| {
            tx.add_full_data_path(PartitionChunkOffset::from(5), vec![5])?;
            tx.set_path_hashes_by_offset(PartitionChunkOffset::from(5), hashes.clone())?;
            tx.clear()?;
            assert!(
                tx.get_path_hashes_by_offset(PartitionChunkOffset::from(5))?
                    .is_none()
            );
            ensure_placement_cover(tx, PartitionChunkOffset::from(6))?;
            tx.add_full_data_path(PartitionChunkOffset::from(6), vec![5])?;
            tx.set_path_hashes_by_offset(PartitionChunkOffset::from(6), hashes.clone())?;
            Ok(())
        })?;
        assert!(
            store
                .view(|tx| tx.get_path_hashes_by_offset(PartitionChunkOffset::from(5)))?
                .is_none()
        );
        let kept = store
            .view(|tx| tx.get_path_hashes_by_offset(PartitionChunkOffset::from(6)))?
            .expect("row written after clear");
        assert_eq!(kept.data_path_hash, Some(expect_data_hash(&[5])));
        assert!(kept.tx_path_hash.is_none());
        Ok(())
    })
}

/// `clear` removes index families and leaves the reset marker.
#[test]
fn reset_marker_survives_clear() -> eyre::Result<()> {
    open_rocks("submodule_reset_marker", |store| {
        store.update(|tx| {
            tx.set_path_hashes_by_offset(
                PartitionChunkOffset::from(1),
                ChunkPathHashes {
                    data_path_hash: Some(H256::repeat_byte(3)),
                    tx_path_hash: None,
                },
            )
        })?;
        assert!(!store.reset_in_progress()?);
        store.set_reset_in_progress()?;
        store.clear()?;
        assert!(store.reset_in_progress()?);
        assert!(
            store
                .view(|tx| tx.get_path_hashes_by_offset(PartitionChunkOffset::from(1)))?
                .is_none()
        );
        store.clear_reset_in_progress()?;
        assert!(!store.reset_in_progress()?);
        Ok(())
    })
}

#[test]
fn registration_without_group_commit_stays_durable() -> eyre::Result<()> {
    open_rocks("submodule_store_reg_durable", |store| {
        assert!(!store.group_commit_enabled());
        put_registration(store, 1, 1)?;
        assert_eq!(store.group_sync_count(), 0);
        assert!(path_at(store, 1)?.is_some());
        store.sync_group()?;
        assert_eq!(store.group_sync_count(), 0);
        Ok(())
    })
}

#[test]
fn group_commit_write_is_visible_before_sync() -> eyre::Result<()> {
    open_rocks("submodule_store_group_visible", |store| {
        store.enable_group_commit(1_000)?;
        put_registration(store, 3, 4)?;
        assert_eq!(store.group_sync_count(), 0);
        assert_eq!(
            path_at(store, 3)?
                .expect("visible before sync")
                .data_path_hash,
            Some(expect_data_hash(&[4]))
        );
        store.sync_group()?;
        assert_eq!(store.group_sync_count(), 1);
        assert!(path_at(store, 3)?.is_some());
        Ok(())
    })
}

#[test]
fn rocks_full_group_does_not_sync_until_a_durable_write() -> eyre::Result<()> {
    let dir = TempDirBuilder::new()
        .prefix("submodule_rocks_group_n")
        .build();
    let store = RocksSubmoduleStore::open(dir.path().join("index"))?;
    store.set_wal_backstop(Duration::from_secs(60));
    store.enable_group_commit(2)?;
    put_registration(&store, 1, 1)?;
    put_registration(&store, 2, 2)?;
    assert_eq!(store.group_sync_count(), 0);
    assert_eq!(store.wal_sync_count(), 0);
    assert_eq!(store.wal_backstop_sync_count(), 0);
    let published = store.published_generation();
    assert!(published > store.durable_generation());
    store.update_covered(|tx| {
        tx.set_path_hashes_by_offset(
            PartitionChunkOffset::from(3),
            ChunkPathHashes {
                data_path_hash: Some(H256::repeat_byte(3)),
                tx_path_hash: None,
            },
        )
    })?;
    assert_eq!(store.wal_sync_count(), 0);
    store.update(|tx| {
        tx.set_path_hashes_by_offset(
            PartitionChunkOffset::from(4),
            ChunkPathHashes {
                data_path_hash: Some(H256::repeat_byte(4)),
                tx_path_hash: None,
            },
        )
    })?;
    assert_eq!(store.wal_sync_count(), 1);
    assert_eq!(store.wal_backstop_sync_count(), 0);
    assert_eq!(store.group_sync_count(), 0);
    assert!(store.durable_generation() >= published);
    store.wait_until_durable(published)?;
    Ok(())
}

#[test]
fn durable_write_covers_an_open_group() -> eyre::Result<()> {
    open_rocks("submodule_store_group_cover", |store| {
        store.enable_group_commit(8)?;
        put_registration(store, 1, 1)?;
        assert_eq!(store.group_sync_count(), 0);
        store.update(|tx| {
            ensure_placement_cover(tx, PartitionChunkOffset::from(2))?;
            tx.add_full_data_path(PartitionChunkOffset::from(2), vec![2])?;
            tx.set_path_hashes_by_offset(
                PartitionChunkOffset::from(2),
                ChunkPathHashes {
                    data_path_hash: Some(H256::repeat_byte(2)),
                    tx_path_hash: None,
                },
            )
        })?;
        assert_eq!(store.group_sync_count(), 0);
        store.sync_group()?;
        assert_eq!(store.group_sync_count(), 0);
        assert!(path_at(store, 1)?.is_some());
        assert!(path_at(store, 2)?.is_some());
        Ok(())
    })
}

#[test]
fn group_commit_rejects_zero() -> eyre::Result<()> {
    open_rocks("submodule_store_group_zero", |store| {
        let err = store.enable_group_commit(0).unwrap_err();
        assert!(err.to_string().contains("at least 1"));
        assert!(!store.group_commit_enabled());
        Ok(())
    })
}

#[test]
fn drop_presence_removes_only_presence_rows() -> eyre::Result<()> {
    open_rocks("submodule_presence_reconcile", |store| {
        let tx_hash = H256::repeat_byte(9);
        let data_root = H256::repeat_byte(4);
        let leaf = binding(data_root, tx_hash, 64);
        let info = DataRootInfo {
            start_offset: RelativeChunkOffset(1),
            data_size: 64,
            data_root: DataRoot(data_root),
        };
        let max = PartitionChunkOffset::from(u32::MAX);
        store.update(|tx| {
            tx.add_tx_leaf_binding(tx_hash, &leaf, &Geometry::TESTING)?;
            tx.add_tx_path_hash_to_offset_range(
                PartitionChunkOffset::from(1),
                PartitionChunkOffset::from(3),
                Some(tx_hash),
            )?;
            // The max offset needs its own interval or RocksDB v1 drops that data path.
            tx.add_tx_path_hash_to_offset_range(max, max, Some(tx_hash))?;
            tx.add_data_root_info_at(
                PartitionChunkOffset::from(1),
                commitment(data_root, 64),
                &info,
            )?;
            tx.write_data_path_updates(vec![
                (PartitionChunkOffset::from(1), H256::repeat_byte(1), vec![1]),
                (PartitionChunkOffset::from(3), H256::repeat_byte(3), vec![3]),
                (max, H256::repeat_byte(7), vec![7]),
            ])?;
            Ok(())
        })?;

        let before = store.committed_sequence()?;
        let stats = store.drop_presence_in_ranges(&[
            (PartitionChunkOffset::from(3), PartitionChunkOffset::from(3)),
            (max, max),
        ])?;
        assert_eq!(stats.path_hash_rows, 0);
        assert_eq!(stats.data_path_rows, 2);
        assert!(store.committed_sequence()? > before);

        let data_at =
            |offset: PartitionChunkOffset| store.view(|tx| tx.get_data_path_by_offset(offset));
        assert_eq!(data_at(PartitionChunkOffset::from(1))?, Some(vec![1]));
        assert_eq!(data_at(PartitionChunkOffset::from(3))?, None);
        assert_eq!(data_at(max)?, None);

        let rows = store
            .view(|tx| tx.path_hashes_in_inclusive_range(PartitionChunkOffset::from(0), max))?;
        assert_eq!(
            rows.into_iter()
                .map(|(offset, _)| offset.0)
                .collect::<Vec<_>>(),
            vec![1]
        );
        let placement = store
            .view(|tx| tx.placement_at(PartitionChunkOffset::from(3)))?
            .expect("the interval stays when only presence is dropped");
        assert_eq!(placement.data_root.0, data_root);
        assert_eq!(
            store.view(|tx| tx.get_data_root_infos_for_commitment(commitment(data_root, 64)))?,
            Some(DataRootInfos(vec![info]))
        );

        let seq = store.committed_sequence()?;
        let again = store.drop_presence_in_ranges(&[
            (PartitionChunkOffset::from(3), PartitionChunkOffset::from(3)),
            (max, max),
        ])?;
        assert_eq!(again.rows_removed(), 0);
        let gap = store.drop_presence_in_ranges(&[(
            PartitionChunkOffset::from(10),
            PartitionChunkOffset::from(20),
        )])?;
        assert_eq!(gap.rows_removed(), 0);
        let empty = store.drop_presence_in_ranges(&[])?;
        assert_eq!(empty.rows_removed(), 0);
        let backwards = store.drop_presence_in_ranges(&[(
            PartitionChunkOffset::from(5),
            PartitionChunkOffset::from(4),
        )])?;
        assert_eq!(backwards.rows_removed(), 0);
        assert_eq!(store.committed_sequence()?, seq);
        Ok(())
    })
}

#[test]
fn drop_presence_on_empty_index_does_not_commit() -> eyre::Result<()> {
    open_rocks("submodule_presence_empty", |store| {
        let seq = store.committed_sequence()?;
        let stats = store.drop_presence_in_ranges(&[(
            PartitionChunkOffset::from(0),
            PartitionChunkOffset::from(u32::MAX),
        )])?;
        assert_eq!(stats.rows_removed(), 0);
        assert_eq!(store.committed_sequence()?, seq);
        Ok(())
    })
}

#[test]
fn quiet_registration_syncs_after_the_delay() -> eyre::Result<()> {
    open_rocks("submodule_store_group_delay", |store| {
        store.set_wal_backstop(Duration::from_millis(50));
        store.enable_group_commit(1_000)?;
        let started = Instant::now();
        put_registration(store, 7, 7)?;
        assert_eq!(store.group_sync_count(), 0);
        while store.group_sync_count() == 0 {
            if started.elapsed() > Duration::from_secs(2) {
                eyre::bail!("group sync did not run within 2s");
            }
            thread::sleep(Duration::from_millis(10));
        }
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(40),
            "group sync ran after {elapsed:?}"
        );
        assert!(path_at(store, 7)?.is_some());
        Ok(())
    })
}

/// A clean `DB` drop is not a power loss: close may sync the WAL, and
/// shutdown does sync it. This checks the covering write, then reopen.
#[test]
fn rocks_synced_write_makes_an_unsynced_registration_durable() -> eyre::Result<()> {
    let dir = TempDirBuilder::new()
        .prefix("submodule_rocks_cover_reopen")
        .build();
    let path = dir.path().join("index");
    {
        let store = RocksSubmoduleStore::open(&path)?;
        store.set_wal_backstop(Duration::from_secs(60));
        store.enable_group_commit(8)?;
        put_registration(&store, 1, 1)?;
        assert_eq!(store.wal_sync_count(), 0);
        assert_eq!(store.wal_backstop_sync_count(), 0);
        let published = store.published_generation();
        assert!(published > store.durable_generation());
        store.update(|tx| {
            ensure_placement_cover(tx, PartitionChunkOffset::from(2))?;
            tx.add_full_data_path(PartitionChunkOffset::from(2), vec![2])?;
            tx.set_path_hashes_by_offset(
                PartitionChunkOffset::from(2),
                ChunkPathHashes {
                    data_path_hash: Some(H256::repeat_byte(2)),
                    tx_path_hash: None,
                },
            )
        })?;
        assert!(store.durable_generation() >= published);
        assert_eq!(store.wal_backstop_sync_count(), 0);
        assert_eq!(store.wal_sync_count(), 1);
        store.wait_until_durable(published)?;
    }
    let store = RocksSubmoduleStore::open(&path)?;
    assert!(path_at(&store, 1)?.is_some());
    assert!(path_at(&store, 2)?.is_some());
    Ok(())
}

#[test]
fn rocks_shutdown_syncs_a_quiet_registration() -> eyre::Result<()> {
    let dir = TempDirBuilder::new()
        .prefix("submodule_rocks_shutdown_sync")
        .build();
    let path = dir.path().join("index");
    {
        let store = RocksSubmoduleStore::open(&path)?;
        store.set_wal_backstop(Duration::from_secs(60));
        store.enable_group_commit(8)?;
        put_registration(&store, 6, 6)?;
        assert_eq!(store.wal_sync_count(), 0);
        assert!(store.published_generation() > store.durable_generation());
    }
    let store = RocksSubmoduleStore::open(&path)?;
    assert!(path_at(&store, 6)?.is_some());
    Ok(())
}

#[test]
fn rocks_backstop_syncs_a_quiet_registration() -> eyre::Result<()> {
    let dir = TempDirBuilder::new()
        .prefix("submodule_rocks_backstop")
        .build();
    let store = RocksSubmoduleStore::open(dir.path().join("index"))?;
    let delay = Duration::from_millis(80);
    store.set_wal_backstop(delay);
    store.enable_group_commit(1_000)?;
    assert_eq!(store.wal_backstop_delay(), delay);
    let started = Instant::now();
    put_registration(&store, 4, 4)?;
    let published = store.published_generation();
    assert_eq!(store.wal_sync_count(), 0);
    assert_eq!(store.wal_backstop_sync_count(), 0);
    store.wait_until_durable(published)?;
    let elapsed = started.elapsed();
    assert!(
        elapsed >= delay,
        "backstop sync ran after {elapsed:?}, bound is {delay:?}"
    );
    assert_eq!(store.wal_backstop_sync_count(), 1);
    assert_eq!(store.wal_sync_count(), 1);
    assert_eq!(store.group_sync_count(), 1);
    assert!(store.durable_generation() >= published);
    assert!(path_at(&store, 4)?.is_some());
    Ok(())
}

/// RocksDB `SyncWAL` (`FlushWAL(true)`) calls `WALIOStatusCheck` on an IO
/// error. With paranoid checks left on, that is a background error and a
/// file-scope WAL error stops later writes. RocksDB may clear it. This
/// flag does not, so `update` and `update_covered` keep failing. The
/// backstop thread and an explicit sync share that path. Shutdown's last
/// sync does too.
#[test]
fn rocks_wal_sync_failure_rejects_later_writes() -> eyre::Result<()> {
    let dir = TempDirBuilder::new()
        .prefix("submodule_rocks_wal_sync_fail")
        .build();
    let store = RocksSubmoduleStore::open(dir.path().join("index"))?;
    let label = dir
        .path()
        .file_name()
        .expect("temp dir name")
        .to_string_lossy();
    store.set_wal_backstop(Duration::from_secs(60));
    store.enable_group_commit(8)?;
    put_registration(&store, 1, 1)?;
    assert!(!store.wal_sync_failed());
    store.fail_next_wal_sync();
    let err = store.sync_group().unwrap_err();
    assert!(
        err.to_string().contains(label.as_ref()),
        "sync error names the submodule: {err}"
    );
    assert!(store.wal_sync_failed());
    assert!(path_at(&store, 1)?.is_some(), "the row stays visible");
    let update_err = store
        .update(|tx| {
            tx.set_path_hashes_by_offset(
                PartitionChunkOffset::from(2),
                ChunkPathHashes {
                    data_path_hash: Some(H256::repeat_byte(2)),
                    tx_path_hash: None,
                },
            )
        })
        .unwrap_err();
    assert!(update_err.to_string().contains("read-only"), "{update_err}");
    let covered_err = store
        .update_covered(|tx| {
            tx.set_path_hashes_by_offset(
                PartitionChunkOffset::from(3),
                ChunkPathHashes {
                    data_path_hash: Some(H256::repeat_byte(3)),
                    tx_path_hash: None,
                },
            )
        })
        .unwrap_err();
    assert!(
        covered_err.to_string().contains(label.as_ref()),
        "{covered_err}"
    );
    assert!(path_at(&store, 2)?.is_none());
    assert!(path_at(&store, 3)?.is_none());
    Ok(())
}

/// A synced `WriteBatch` shares the sticky failure with `SyncWAL`.
///
/// A write that returns `Ok` does not set it. The rejected batch is not
/// visible. Later `update` and `update_covered` calls fail while the
/// flag is set. Group commit stays on so `update_covered` is the
/// unsynced path, which must still stop.
#[test]
fn rocks_synced_batch_wal_failure_rejects_later_writes() -> eyre::Result<()> {
    let dir = TempDirBuilder::new()
        .prefix("submodule_rocks_synced_batch_fail")
        .build();
    let store = RocksSubmoduleStore::open(dir.path().join("index"))?;
    store.set_wal_backstop(Duration::from_secs(60));
    store.enable_group_commit(8)?;
    store.update(|tx| {
        let at = PartitionChunkOffset::from(1);
        ensure_placement_cover(tx, at)?;
        tx.add_full_data_path(at, vec![1])?;
        tx.set_path_hashes_by_offset(
            at,
            ChunkPathHashes {
                data_path_hash: Some(H256::repeat_byte(1)),
                tx_path_hash: None,
            },
        )
    })?;
    assert!(!store.wal_sync_failed());
    assert!(path_at(&store, 1)?.is_some());
    store.fail_next_synced_write();
    let err = store
        .update(|tx| tx.del_path_hashes_by_offset(PartitionChunkOffset::from(1)))
        .unwrap_err();
    assert!(
        err.to_string().contains("injected"),
        "synced update must hit the write failure: {err}"
    );
    assert!(store.wal_sync_failed(), "a failed synced write must stick");
    assert!(
        path_at(&store, 1)?.is_some(),
        "the rejected batch must not clear the row"
    );
    let update_err = store
        .update(|tx| {
            tx.set_path_hashes_by_offset(
                PartitionChunkOffset::from(3),
                ChunkPathHashes {
                    data_path_hash: Some(H256::repeat_byte(3)),
                    tx_path_hash: None,
                },
            )
        })
        .unwrap_err();
    assert!(update_err.to_string().contains("read-only"), "{update_err}");
    let covered_err = store
        .update_covered(|tx| {
            tx.set_path_hashes_by_offset(
                PartitionChunkOffset::from(4),
                ChunkPathHashes {
                    data_path_hash: Some(H256::repeat_byte(4)),
                    tx_path_hash: None,
                },
            )
        })
        .unwrap_err();
    assert!(
        covered_err.to_string().contains("read-only"),
        "{covered_err}"
    );
    assert!(path_at(&store, 3)?.is_none());
    assert!(path_at(&store, 4)?.is_none());
    Ok(())
}

/// Metadata uses the same synced batch helper as a reset marker.
#[test]
fn rocks_metadata_synced_batch_wal_failure_rejects_later_writes() -> eyre::Result<()> {
    let dir = TempDirBuilder::new()
        .prefix("submodule_rocks_metadata_batch_fail")
        .build();
    let store = RocksSubmoduleStore::open(dir.path().join("index"))?;
    store.fail_next_synced_write();
    let err = store.set_reset_in_progress().unwrap_err();
    assert!(
        err.to_string().contains("injected"),
        "reset marker must hit the synced write: {err}"
    );
    assert!(store.wal_sync_failed());
    assert!(!store.reset_in_progress()?);
    let later = put_registration(&store, 1, 1).unwrap_err();
    assert!(later.to_string().contains("read-only"), "{later}");
    assert!(path_at(&store, 1)?.is_none());
    Ok(())
}

/// Compaction's `flush_wal(true)` is a durable point. Its failure sticks.
#[test]
fn rocks_flush_synced_batch_wal_failure_rejects_later_writes() -> eyre::Result<()> {
    let dir = TempDirBuilder::new()
        .prefix("submodule_rocks_flush_wal_fail")
        .build();
    let store = RocksSubmoduleStore::open(dir.path().join("index"))?;
    put_registration(&store, 1, 1)?;
    assert!(!store.wal_sync_failed());
    store.fail_next_synced_write();
    let err = store.flush_and_compact().unwrap_err();
    assert!(
        err.to_string().contains("injected"),
        "compaction wal flush must hit the failure: {err}"
    );
    assert!(store.wal_sync_failed());
    assert!(path_at(&store, 1)?.is_some());
    let later = put_registration(&store, 2, 2).unwrap_err();
    assert!(later.to_string().contains("read-only"), "{later}");
    assert!(path_at(&store, 2)?.is_none());
    Ok(())
}

/// Group commit appends the WAL without syncing. That append must leave
/// the synced-write failure armed for the next `update`.
#[test]
fn rocks_unsynced_write_preserves_synced_batch_wal_failure() -> eyre::Result<()> {
    let dir = TempDirBuilder::new()
        .prefix("submodule_rocks_unsynced_keeps_fail")
        .build();
    let store = RocksSubmoduleStore::open(dir.path().join("index"))?;
    store.set_wal_backstop(Duration::from_secs(60));
    store.enable_group_commit(8)?;
    store.fail_next_synced_write();
    put_registration(&store, 1, 1)?;
    assert!(!store.wal_sync_failed());
    assert!(path_at(&store, 1)?.is_some());
    let err = store
        .update(|tx| {
            tx.set_path_hashes_by_offset(
                PartitionChunkOffset::from(2),
                ChunkPathHashes {
                    data_path_hash: Some(H256::repeat_byte(2)),
                    tx_path_hash: None,
                },
            )
        })
        .unwrap_err();
    assert!(
        err.to_string().contains("injected"),
        "the unsynced append must not take the synced failure: {err}"
    );
    assert!(store.wal_sync_failed());
    assert!(path_at(&store, 1)?.is_some());
    Ok(())
}

/// The backstop thread uses the same sync as shutdown's last flush.
#[test]
fn rocks_backstop_sync_failure_rejects_later_writes() -> eyre::Result<()> {
    let dir = TempDirBuilder::new()
        .prefix("submodule_rocks_backstop_fail")
        .build();
    let store = RocksSubmoduleStore::open(dir.path().join("index"))?;
    store.set_wal_backstop(Duration::from_millis(30));
    store.enable_group_commit(1_000)?;
    store.fail_next_wal_sync();
    put_registration(&store, 4, 4)?;
    let started = Instant::now();
    while !store.wal_sync_failed() {
        if started.elapsed() > Duration::from_secs(2) {
            eyre::bail!("backstop sync failure did not stick");
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        store
            .update_registration(|tx| {
                tx.set_path_hashes_by_offset(
                    PartitionChunkOffset::from(5),
                    ChunkPathHashes {
                        data_path_hash: Some(H256::repeat_byte(5)),
                        tx_path_hash: None,
                    },
                )
            })
            .is_err()
    );
    assert!(path_at(&store, 4)?.is_some());
    assert!(path_at(&store, 5)?.is_none());
    Ok(())
}

#[test]
fn rocks_backstop_defaults_to_one_second() -> eyre::Result<()> {
    let dir = TempDirBuilder::new()
        .prefix("submodule_rocks_backstop_default")
        .build();
    let store = RocksSubmoduleStore::open(dir.path().join("index"))?;
    store.enable_group_commit(8)?;
    assert_eq!(
        store.wal_backstop_delay(),
        Duration::from_millis(irys_types::DEFAULT_INDEX_WAL_BACKSTOP_MS)
    );
    Ok(())
}
