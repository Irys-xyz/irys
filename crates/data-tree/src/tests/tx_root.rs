use proptest::prelude::*;

use crate::error::TxRootError;
use crate::hash::{TxRootEntry, tx_entry_hash, tx_root_count, tx_root_leaf, tx_root_node};
use crate::shape::depth;
use crate::tx_root::{TxRootTree, verify_tx_root_path, verify_tx_root_path_at_offset};
use crate::types::{HASH_SIZE, NodeHash};

fn entry(index: usize, data_size: u64, chunk_size: u64) -> TxRootEntry {
    let byte = u8::try_from(index % 251).unwrap();
    TxRootEntry {
        ledger_id: 1,
        tx_id: [byte; HASH_SIZE],
        data_root: [byte.wrapping_add(1); HASH_SIZE],
        data_size,
        prefix_size: index as u64,
        metadata_format: byte,
        chunk_size,
    }
}

fn entries(count: usize) -> Vec<TxRootEntry> {
    (0..count)
        .map(|index| entry(index, (index % 7 + 1) as u64, 2))
        .collect()
}

#[test]
fn required_shapes_build_prove_and_verify() {
    for count in [0_usize, 1, 2, 3, 5, 8, 100] {
        let entries = entries(count);
        let tree = TxRootTree::from_entries(&entries).unwrap();
        assert_eq!(tree.leaf_count(), count);
        if count == 0 {
            assert_eq!(tree.root(), NodeHash::from([0; HASH_SIZE]));
            assert_eq!(
                tree.proof(0),
                Err(TxRootError::LeafIndexOutOfRange {
                    leaf_index: 0,
                    leaf_count: 0,
                })
            );
            assert!(matches!(
                verify_tx_root_path(&tree.root(), 0, 0, &[], &entry(0, 1, 1)),
                Err(TxRootError::LeafCountOutOfRange { leaf_count: 0 })
            ));
            continue;
        }
        let mut expected_start = 0_u64;
        for (index, entry) in entries.iter().enumerate() {
            let proof = tree.proof(index).unwrap();
            assert_eq!(
                proof.len(),
                16 + 32 * depth(index as u32, count as u32).unwrap() as usize
            );
            let expected_end = expected_start + entry.data_size.div_ceil(entry.chunk_size);
            assert_eq!(
                verify_tx_root_path(&tree.root(), index, count, &proof, entry),
                Ok((expected_start..expected_end, tree.block_total_chunks()))
            );
            assert_eq!(
                verify_tx_root_path_at_offset(
                    &tree.root(),
                    index,
                    count,
                    &proof,
                    entry,
                    expected_start,
                ),
                Ok((expected_start..expected_end, tree.block_total_chunks()))
            );
            expected_start = expected_end;
        }
    }
}

#[test]
fn verifier_rejects_every_path_field_and_entry_field() {
    let entries = entries(5);
    let tree = TxRootTree::from_entries(&entries).unwrap();
    let proof = tree.proof(2).unwrap();
    let root = tree.root();

    for position in [7_usize, 15]
        .into_iter()
        .chain((16..proof.len()).step_by(HASH_SIZE))
    {
        let mut tampered = proof.clone();
        tampered[position] ^= 1;
        assert_eq!(
            verify_tx_root_path(&root, 2, 5, &tampered, &entries[2]),
            Err(TxRootError::RootMismatch)
        );
    }
    for mutate in 0..6 {
        let mut entry = entries[2];
        match mutate {
            0 => entry.ledger_id ^= 1,
            1 => entry.tx_id[0] ^= 1,
            2 => entry.data_root[0] ^= 1,
            3 => entry.data_size += entry.chunk_size,
            4 => entry.prefix_size ^= 1,
            5 => entry.metadata_format ^= 1,
            _ => unreachable!(),
        }
        assert_eq!(
            verify_tx_root_path(&root, 2, 5, &proof, &entry),
            Err(TxRootError::RootMismatch)
        );
    }
    assert_eq!(
        verify_tx_root_path(&root, 3, 5, &proof, &entries[2]),
        Err(TxRootError::RootMismatch)
    );
    assert_eq!(
        verify_tx_root_path(&root, 2, 6, &proof, &entries[2]),
        Err(TxRootError::RootMismatch)
    );

    if let Ok(above_u32) = usize::try_from(u64::from(u32::MAX) + 1) {
        assert_eq!(
            verify_tx_root_path(&root, 0, above_u32, &proof, &entries[0]),
            Err(TxRootError::LeafCountOutOfRange {
                leaf_count: above_u32,
            })
        );
    }
}

#[test]
fn verifier_reports_exact_length_before_geometry() {
    let tree = TxRootTree::from_entries(&entries(3)).unwrap();
    let proof = tree.proof(1).unwrap();
    let bad_entry = entry(1, 0, 0);
    for bad in [
        proof[..proof.len() - 1].to_vec(),
        proof[..proof.len() - HASH_SIZE].to_vec(),
        [proof.as_slice(), &[0]].concat(),
        [proof.as_slice(), &[0; HASH_SIZE]].concat(),
    ] {
        assert!(matches!(
            verify_tx_root_path(&tree.root(), 1, 3, &bad, &bad_entry),
            Err(TxRootError::InvalidProofLength { .. })
        ));
    }
}

#[test]
fn verifier_reports_geometry_and_range_rules() {
    assert_eq!(
        TxRootTree::from_entries(&[entry(0, 1, 0)]).unwrap_err(),
        TxRootError::ChunkSizeZero
    );
    assert_eq!(
        TxRootTree::from_entries(&[entry(0, 0, 1)]).unwrap_err(),
        TxRootError::DataSizeZero
    );

    let single = TxRootTree::from_entries(&[entry(0, 1, 1)]).unwrap();
    let mut overflow = single.proof(0).unwrap();
    overflow[..8].copy_from_slice(&u64::MAX.to_be_bytes());
    overflow[8..16].copy_from_slice(&u64::MAX.to_be_bytes());
    assert!(matches!(
        verify_tx_root_path(&single.root(), 0, 1, &overflow, &entry(0, 1, 1)),
        Err(TxRootError::ChunkRangeOverflow { .. })
    ));

    let mut nonzero_first = single.proof(0).unwrap();
    nonzero_first[..8].copy_from_slice(&1_u64.to_be_bytes());
    nonzero_first[8..16].copy_from_slice(&2_u64.to_be_bytes());
    assert_eq!(
        verify_tx_root_path(&single.root(), 0, 1, &nonzero_first, &entry(0, 1, 1)),
        Err(TxRootError::FirstLeafStartMismatch { actual: 1 })
    );

    let tree = TxRootTree::from_entries(&entries(3)).unwrap();
    let mut last = tree.proof(2).unwrap();
    let wrong_total = tree.block_total_chunks() + 1;
    last[8..16].copy_from_slice(&wrong_total.to_be_bytes());
    assert_eq!(
        verify_tx_root_path(&tree.root(), 2, 3, &last, &entries(3)[2]),
        Err(TxRootError::LastLeafEndMismatch {
            expected: wrong_total,
            actual: tree.block_total_chunks(),
        })
    );

    let mut middle = tree.proof(1).unwrap();
    middle[8..16].copy_from_slice(&1_u64.to_be_bytes());
    assert!(matches!(
        verify_tx_root_path(&tree.root(), 1, 3, &middle, &entries(3)[1]),
        Err(TxRootError::EndPastBlockTotal { .. })
    ));
    assert_eq!(
        verify_tx_root_path_at_offset(
            &tree.root(),
            1,
            3,
            &tree.proof(1).unwrap(),
            &entries(3)[1],
            9
        ),
        Err(TxRootError::TrustedOffsetMismatch {
            expected: 9,
            actual: 1,
        })
    );
}

#[test]
fn wrong_geometry_fails_for_first_middle_and_last_leaves() {
    let entries = vec![entry(0, 5, 4), entry(1, 5, 4), entry(2, 5, 4)];
    let tree = TxRootTree::from_entries(&entries).unwrap();
    for (index, expected) in [
        TxRootError::RootMismatch,
        TxRootError::RootMismatch,
        TxRootError::LastLeafEndMismatch {
            expected: 6,
            actual: 5,
        },
    ]
    .into_iter()
    .enumerate()
    {
        let mut wrong = entries[index];
        wrong.chunk_size = 5;
        assert_eq!(
            verify_tx_root_path(
                &tree.root(),
                index,
                entries.len(),
                &tree.proof(index).unwrap(),
                &wrong,
            ),
            Err(expected)
        );
    }
}

fn forged_three_leaf_root(ranges: [(u64, u64); 3], total: u64) -> NodeHash {
    let entries = [entry(0, 1, 1), entry(1, 1, 1), entry(2, 1, 1)];
    let leaves = [0, 1, 2].map(|index| {
        tx_root_leaf(
            &tx_entry_hash(&entries[index]),
            ranges[index].0,
            ranges[index].1,
        )
    });
    let inner = tx_root_node(&tx_root_node(&leaves[0], &leaves[1]), &leaves[2]);
    tx_root_count(&inner, 3, total).unwrap()
}

fn forged_middle_proof(ranges: [(u64, u64); 3], total: u64) -> Vec<u8> {
    let entries = [entry(0, 1, 1), entry(1, 1, 1), entry(2, 1, 1)];
    let first = tx_root_leaf(&tx_entry_hash(&entries[0]), ranges[0].0, ranges[0].1);
    let last = tx_root_leaf(&tx_entry_hash(&entries[2]), ranges[2].0, ranges[2].1);
    let mut proof = Vec::with_capacity(80);
    proof.extend_from_slice(&ranges[1].0.to_be_bytes());
    proof.extend_from_slice(&total.to_be_bytes());
    proof.extend_from_slice(first.as_bytes());
    proof.extend_from_slice(last.as_bytes());
    proof
}

#[test]
fn plain_proof_catches_edges_but_not_hidden_middle_boundaries() {
    let middle_entry = entry(1, 1, 1);
    for ranges in [[(0, 1), (0, 1), (2, 3)], [(0, 1), (2, 3), (3, 4)]] {
        let total = ranges[2].1;
        let root = forged_three_leaf_root(ranges, total);
        let proof = forged_middle_proof(ranges, total);
        assert_eq!(
            verify_tx_root_path(&root, 1, 3, &proof, &middle_entry),
            Ok((ranges[1].0..ranges[1].1, total)),
            "a plain middle proof does not reveal an adjacent overlap or gap"
        );
    }

    let ranges = [(0_u64, 1_u64), (1, 2), (2, 3)];
    let wrong_total = 4_u64;
    let entries = [entry(0, 1, 1), entry(1, 1, 1), entry(2, 1, 1)];
    let first = tx_root_leaf(&tx_entry_hash(&entries[0]), 0, 1);
    let middle = tx_root_leaf(&tx_entry_hash(&entries[1]), 1, 2);
    let mut last_proof = Vec::with_capacity(48);
    last_proof.extend_from_slice(&ranges[2].0.to_be_bytes());
    last_proof.extend_from_slice(&wrong_total.to_be_bytes());
    last_proof.extend_from_slice(tx_root_node(&first, &middle).as_bytes());
    assert_eq!(
        verify_tx_root_path(
            &forged_three_leaf_root(ranges, wrong_total),
            2,
            3,
            &last_proof,
            &entries[2],
        ),
        Err(TxRootError::LastLeafEndMismatch {
            expected: wrong_total,
            actual: 3,
        }),
        "the last-leaf edge rule catches a count root with the wrong total"
    );
}

#[test]
fn verifier_rejects_a_zero_size_and_an_index_past_the_count() {
    let root = NodeHash::from([0; HASH_SIZE]);
    let proof = vec![0_u8; size_of::<u64>() * 2];
    assert_eq!(
        verify_tx_root_path(&root, 0, 1, &proof, &entry(0, 0, 1)),
        Err(TxRootError::DataSizeZero)
    );
    assert_eq!(
        verify_tx_root_path(&root, 0, 1, &proof, &entry(0, 1, 0)),
        Err(TxRootError::ChunkSizeZero)
    );
    assert_eq!(
        verify_tx_root_path(&root, 1, 1, &proof, &entry(0, 1, 1)),
        Err(TxRootError::LeafIndexOutOfRange {
            leaf_index: 1,
            leaf_count: 1,
        })
    );
}

proptest! {
    #[test]
    fn random_sizes_round_trip(sizes in prop::collection::vec(1_u64..=1_000_000, 1..=100), chunk_size in 1_u64..=10_000) {
        let entries: Vec<_> = sizes.iter().enumerate().map(|(index, size)| entry(index, *size, chunk_size)).collect();
        let tree = TxRootTree::from_entries(&entries).unwrap();
        for (index, entry) in entries.iter().enumerate() {
            prop_assert!(verify_tx_root_path(&tree.root(), index, entries.len(), &tree.proof(index).unwrap(), entry).is_ok());
        }
    }

    #[test]
    fn exact_path_length_passes_and_one_byte_off_does_not(
        (index, count, proof) in proof_of_exact_length()
    ) {
        let root = NodeHash::from([0; HASH_SIZE]);
        let entry = entry(0, 1, 1);
        let index = index as usize;
        let count = count as usize;
        let exact = verify_tx_root_path(&root, index, count, &proof, &entry);
        prop_assert!(
            !matches!(exact, Err(TxRootError::InvalidProofLength { .. })),
            "an exact path length must pass the length check: {exact:?}"
        );
        let at_offset = verify_tx_root_path_at_offset(&root, index, count, &proof, &entry, 0);
        prop_assert!(
            !matches!(at_offset, Err(TxRootError::InvalidProofLength { .. })),
            "the offset check uses the same length: {at_offset:?}"
        );

        let mut short = proof.clone();
        short.pop();
        let mut long = proof;
        long.push(0);
        for bytes in [short, long] {
            let path = verify_tx_root_path(&root, index, count, &bytes, &entry);
            let offset = verify_tx_root_path_at_offset(&root, index, count, &bytes, &entry, 0);
            prop_assert!(
                matches!(path, Err(TxRootError::InvalidProofLength { .. })),
                "one byte off the exact length: {path:?}"
            );
            prop_assert!(
                matches!(offset, Err(TxRootError::InvalidProofLength { .. })),
                "one byte off the exact length: {offset:?}"
            );
        }
    }

    #[test]
    fn counts_outside_u32_stop_before_the_path(
        count in counts_that_stop_before_the_path(),
        bytes in prop::collection::vec(any::<u8>(), 0..=64)
    ) {
        let root = NodeHash::from([0; HASH_SIZE]);
        let entry = entry(0, 1, 1);
        let path = verify_tx_root_path(&root, 0, count, &bytes, &entry);
        let offset = verify_tx_root_path_at_offset(&root, 0, count, &bytes, &entry, 0);
        prop_assert!(
            matches!(path, Err(TxRootError::LeafCountOutOfRange { leaf_count }) if leaf_count == count),
            "{path:?}"
        );
        prop_assert!(
            matches!(offset, Err(TxRootError::LeafCountOutOfRange { leaf_count }) if leaf_count == count),
            "{offset:?}"
        );
    }

    #[test]
    fn indexes_outside_the_count_stop_before_the_path(
        (index, count) in (1_u32..=64).prop_flat_map(|count| (count..count.saturating_add(4), Just(count))),
        bytes in prop::collection::vec(any::<u8>(), 0..=64)
    ) {
        let root = NodeHash::from([0; HASH_SIZE]);
        let entry = entry(0, 1, 1);
        let index = index as usize;
        let count = count as usize;
        let path = verify_tx_root_path(&root, index, count, &bytes, &entry);
        let offset = verify_tx_root_path_at_offset(&root, index, count, &bytes, &entry, 0);
        prop_assert!(
            matches!(
                path,
                Err(TxRootError::LeafIndexOutOfRange { leaf_index, leaf_count })
                    if leaf_index == index && leaf_count == count
            ),
            "{path:?}"
        );
        prop_assert!(
            matches!(offset, Err(TxRootError::LeafIndexOutOfRange { .. })),
            "{offset:?}"
        );
    }
}

/// Zero is out of range on every width. A count above `u32::MAX` fits only in
/// a 64-bit `usize`; the old cast truncated it to a valid count on 32-bit.
fn counts_that_stop_before_the_path() -> impl Strategy<Value = usize> {
    let zero = Just(0_usize);
    #[cfg(target_pointer_width = "64")]
    {
        prop_oneof![
            zero,
            (1_u64..=64).prop_map(|extra| {
                usize::try_from(u64::from(u32::MAX) + extra)
                    .expect("count above u32::MAX fits usize")
            })
        ]
    }
    #[cfg(not(target_pointer_width = "64"))]
    {
        zero
    }
}

fn proof_of_exact_length() -> impl Strategy<Value = (u32, u32, Vec<u8>)> {
    (1_u32..=64).prop_flat_map(|count| {
        (0..count).prop_flat_map(move |index| {
            let len = size_of::<u64>() * 2
                + HASH_SIZE * depth(index, count).expect("index is below the count") as usize;
            prop::collection::vec(any::<u8>(), len).prop_map(move |proof| (index, count, proof))
        })
    })
}
