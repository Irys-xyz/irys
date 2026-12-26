//! `TxRootTree` (Merkle sum tree) examples, rejection cases, and properties (spec §13).

use proptest::prelude::*;
use sha2::{Digest as _, Sha256};

use crate::error::{TxRootError, TxRootVerifyError};
use crate::hash::{
    TaggedHashDomain, TxRootDomain, TxRootEntry, TxRootTreeDomain, checked_tx_chunk_count,
    tx_root_count_root, tx_root_leaf, tx_root_node,
};
use crate::shape::{SiblingSide, path_steps};
use crate::tx_root::{
    TxRoot, TxRootLeaf, TxRootOpening, TxRootPath, TxRootTree, verify_tx_root_path,
};
use crate::types::{HASH_SIZE, NodeHash};

use super::TestTxRootDomain;

type TestTxRootTree = TxRootTree<TestTxRootDomain>;

fn raw_root(root: TxRoot<TestTxRootDomain>) -> NodeHash {
    NodeHash::from(*root.as_bytes())
}

enum OtherTxRootDomain {}

impl TxRootTreeDomain for OtherTxRootDomain {
    type Entry = ([u8; 32], u64);

    fn leaf_value(entry: &Self::Entry) -> [u8; 32] {
        entry.0
    }

    fn leaf_size(entry: &Self::Entry) -> Result<u64, TxRootError> {
        Ok(entry.1)
    }

    fn leaf_hash_domain() -> &'static TaggedHashDomain {
        static DOMAIN: TaggedHashDomain = TaggedHashDomain::new("test/other-tree/leaf");
        &DOMAIN
    }

    fn node_hash_domain() -> &'static TaggedHashDomain {
        static DOMAIN: TaggedHashDomain = TaggedHashDomain::new("test/other-tree/node");
        &DOMAIN
    }

    fn count_hash_domain() -> &'static TaggedHashDomain {
        static DOMAIN: TaggedHashDomain = TaggedHashDomain::new("test/other-tree/count");
        &DOMAIN
    }
}

fn validate_tx_root_path(
    root: &NodeHash,
    leaf_index: usize,
    leaf_count: usize,
    proof: &[u8],
    entry_hash: &[u8; HASH_SIZE],
    leaf_width: u64,
) -> Result<TxRootOpening, TxRootError> {
    crate::tx_root::validate_tx_root_path::<TestTxRootDomain>(
        root, leaf_index, leaf_count, proof, entry_hash, leaf_width,
    )
}

fn leaves(sizes: &[u64]) -> Vec<([u8; HASH_SIZE], u64)> {
    sizes
        .iter()
        .enumerate()
        .map(|(leaf_index, size)| {
            let mut value = [0_u8; HASH_SIZE];
            for (byte_index, byte) in value.iter_mut().enumerate() {
                *byte = u8::try_from((leaf_index * HASH_SIZE + byte_index) % 251)
                    .expect("the modulus fits u8");
            }
            (value, *size)
        })
        .collect()
}

#[test]
fn saved_leaves_build_the_same_tree() {
    for count in [0_usize, 1, 2, 3, 100] {
        let sizes: Vec<u64> = (1..=count as u64).collect();
        let entries = leaves(&sizes);
        let tree = TestTxRootTree::from_entries(&entries).unwrap();
        let saved_leaves = TxRootLeaf::from_entries::<TestTxRootDomain>(&entries).unwrap();
        let saved = TestTxRootTree::from_leaves(&saved_leaves).unwrap();
        assert_eq!(saved.root(), tree.root());
        assert_eq!(saved.total_width(), tree.total_width());
        assert_eq!(saved.leaf_count(), tree.leaf_count());
        for index in 0..count {
            assert_eq!(saved.proof(index), tree.proof(index));
        }
    }
}

#[test]
fn saved_leaves_reject_zero_width_and_overflow() {
    let mut saved = TxRootLeaf::from_entries::<TestTxRootDomain>(&leaves(&[1, 2, 3])).unwrap();
    saved[1].width = 0;
    assert_eq!(
        TestTxRootTree::from_leaves(&saved).unwrap_err(),
        TxRootError::ZeroSizeLeaf { leaf_index: 1 }
    );

    let overflow = [
        TxRootLeaf {
            leaf_hash: [1; HASH_SIZE],
            width: u64::MAX,
        },
        TxRootLeaf {
            leaf_hash: [2; HASH_SIZE],
            width: 1,
        },
    ];
    assert_eq!(
        TestTxRootTree::from_leaves(&overflow).unwrap_err(),
        TxRootError::OffsetOverflow { leaf_index: 1 }
    );
}

#[test]
fn proof_does_not_verify_under_another_domain() {
    let leaves = leaves(&[1, 2, 3]);
    let tree = TestTxRootTree::from_entries(&leaves).unwrap();
    let proof = tree.proof(1).unwrap();
    assert_eq!(
        crate::tx_root::validate_tx_root_path::<OtherTxRootDomain>(
            &raw_root(tree.root()),
            1,
            3,
            &proof,
            &leaves[1].0,
            leaves[1].1,
        ),
        Err(TxRootError::RootMismatch)
    );
}

#[test]
fn empty_tx_root_tree_root_is_32_zero_bytes() {
    assert_eq!(
        TestTxRootTree::from_entries(&[]).map(|tree| (
            tree.leaf_count(),
            tree.total_width(),
            *tree.root().as_bytes()
        )),
        Ok((0, 0, [0; HASH_SIZE]))
    );
    let tree = TestTxRootTree::from_entries(&[]).unwrap();
    assert_eq!(
        tx_root_count_root::<TestTxRootDomain>(&NodeHash::from([9; HASH_SIZE]), 0).unwrap(),
        raw_root(tree.root())
    );

    let mut wrapped = Vec::with_capacity(100);
    let tag_hash = Sha256::digest(TestTxRootDomain::count_hash_domain().name().as_bytes());
    wrapped.extend_from_slice(&tag_hash);
    wrapped.extend_from_slice(&tag_hash);
    wrapped.extend_from_slice(&[0; HASH_SIZE]);
    wrapped.extend_from_slice(&0_u32.to_be_bytes());
    assert_ne!(tree.root().as_bytes(), Sha256::digest(&wrapped).as_slice());

    assert_eq!(
        validate_tx_root_path(&raw_root(tree.root()), 0, 0, &[], &[0; HASH_SIZE], 1),
        Err(TxRootError::LeafIndexOutOfRange {
            leaf_index: 0,
            leaf_count: 0,
        })
    );
    assert_eq!(
        validate_tx_root_path(
            &NodeHash::from([1; HASH_SIZE]),
            0,
            0,
            &[],
            &[0; HASH_SIZE],
            1
        ),
        Err(TxRootError::RootMismatch)
    );
    assert_eq!(
        tree.proof(0),
        Err(TxRootError::LeafIndexOutOfRange {
            leaf_index: 0,
            leaf_count: 0,
        })
    );
}

#[test]
fn builder_rejects_zero_sizes_and_overflow() {
    for (sizes, leaf_index) in [(&[0, 1, 1][..], 0), (&[1, 0, 1], 1), (&[1, 1, 0], 2)] {
        assert!(matches!(
            TestTxRootTree::from_entries(&leaves(sizes)),
            Err(TxRootError::ZeroSizeLeaf { leaf_index: actual }) if actual == leaf_index
        ));
    }
    assert!(matches!(
        TestTxRootTree::from_entries(&leaves(&[u64::MAX, 1])),
        Err(TxRootError::OffsetOverflow { leaf_index: 1 })
    ));
}

#[test]
fn verifier_rejects_bad_indexes_and_lengths_before_hashing() {
    let entries = leaves(&[1, 2, 3]);
    let tree = TestTxRootTree::from_entries(&entries).unwrap();
    let proof = tree.proof(1).unwrap();
    assert_eq!(
        validate_tx_root_path(
            &raw_root(tree.root()),
            0,
            0,
            &proof,
            &entries[1].0,
            entries[1].1
        ),
        Err(TxRootError::RootMismatch)
    );
    assert_eq!(
        validate_tx_root_path(
            &raw_root(tree.root()),
            3,
            3,
            &proof,
            &entries[1].0,
            entries[1].1
        ),
        Err(TxRootError::LeafIndexOutOfRange {
            leaf_index: 3,
            leaf_count: 3,
        })
    );
    let extra = [proof.as_slice(), &[0_u8; 40]].concat();
    for bad in [&proof[..proof.len() - 40], extra.as_slice()] {
        assert!(matches!(
            validate_tx_root_path(
                &raw_root(tree.root()),
                1,
                3,
                bad,
                &entries[1].0,
                entries[1].1
            ),
            Err(TxRootError::InvalidProofLength { .. })
        ));
    }
}

#[test]
fn count_root_rejects_an_out_of_range_leaf_count() {
    let Some(leaf_count) = usize::try_from(u64::from(u32::MAX) + 1).ok() else {
        return;
    };
    assert_eq!(
        tx_root_count_root::<TestTxRootDomain>(&NodeHash::from([0; HASH_SIZE]), leaf_count),
        Err(TxRootError::LeafCountOutOfRange { leaf_count })
    );
}

#[test]
fn wrong_count_fails_when_the_path_shape_is_the_same() {
    let entries = leaves(&[1, 2, 3]);
    let tree = TestTxRootTree::from_entries(&entries).unwrap();
    let proof = tree.proof(0).unwrap();
    assert_eq!(
        validate_tx_root_path(
            &raw_root(tree.root()),
            0,
            4,
            &proof,
            &entries[0].0,
            entries[0].1
        ),
        Err(TxRootError::RootMismatch)
    );
}

#[test]
fn verifier_enforces_positive_widths_and_checked_addition() {
    let value = [7_u8; HASH_SIZE];
    // Zero leaf width is rejected even if the root was forged with width 0.
    let zero_leaf_root =
        tx_root_count_root::<TestTxRootDomain>(&tx_root_leaf::<TestTxRootDomain>(&value, 0), 1)
            .unwrap();
    assert_eq!(
        validate_tx_root_path(&zero_leaf_root, 0, 1, &[], &value, 0),
        Err(TxRootError::ZeroSizeLeaf { leaf_index: 0 })
    );

    // Zero sibling width is rejected even if the root was forged with sibling width 0.
    let entries = leaves(&[1, 2]);
    let tree = TestTxRootTree::from_entries(&entries).unwrap();
    let mut zero_sibling = tree.proof(0).unwrap().into_bytes();
    set_width(&mut zero_sibling, 0, 0);
    let zero_sibling_root = unchecked_root(0, 2, &entries[0].0, entries[0].1, &zero_sibling);
    assert_eq!(
        validate_tx_root_path(
            &zero_sibling_root,
            0,
            2,
            &zero_sibling,
            &entries[0].0,
            entries[0].1
        ),
        Err(TxRootError::ZeroSiblingWidth)
    );

    // Overflowing sibling width is rejected before hashing the count root.
    let mut overflow_sibling = tree.proof(0).unwrap().into_bytes();
    set_width(&mut overflow_sibling, 0, u64::MAX);
    let overflow_root = unchecked_root(0, 2, &entries[0].0, entries[0].1, &overflow_sibling);
    assert_eq!(
        validate_tx_root_path(
            &overflow_root,
            0,
            2,
            &overflow_sibling,
            &entries[0].0,
            entries[0].1
        ),
        Err(TxRootError::WidthOverflow)
    );

    // Exact u64::MAX total width succeeds and opens the second leaf at (u64::MAX - 1)..u64::MAX.
    let max_entries = leaves(&[u64::MAX - 1, 1]);
    let max_tree = TestTxRootTree::from_entries(&max_entries).unwrap();
    assert_eq!(max_tree.total_width(), u64::MAX);
    let max_proof = max_tree.proof(1).unwrap();
    assert_eq!(
        validate_tx_root_path(
            &raw_root(max_tree.root()),
            1,
            2,
            &max_proof,
            &max_entries[1].0,
            max_entries[1].1,
        ),
        Ok(TxRootOpening {
            start: u64::MAX - 1,
            end: u64::MAX,
            total_width: u64::MAX,
        })
    );
}

fn set_width(proof: &mut [u8], step: usize, value: u64) {
    let start = step * 40 + HASH_SIZE;
    proof[start..start + 8].copy_from_slice(&value.to_be_bytes());
}

fn unchecked_root(
    leaf_index: usize,
    leaf_count: usize,
    entry_hash: &[u8; HASH_SIZE],
    leaf_width: u64,
    proof: &[u8],
) -> NodeHash {
    let mut root = tx_root_leaf::<TestTxRootDomain>(entry_hash, leaf_width);
    let mut width = leaf_width;
    for (step, side) in proof
        .chunks_exact(40)
        .zip(path_steps(leaf_index, leaf_count).unwrap())
    {
        let sibling = NodeHash::from(<[u8; HASH_SIZE]>::try_from(&step[..HASH_SIZE]).unwrap());
        let sibling_width = u64::from_be_bytes(step[HASH_SIZE..].try_into().unwrap());
        root = match side {
            SiblingSide::Left => {
                tx_root_node::<TestTxRootDomain>(&sibling, sibling_width, &root, width)
            }
            SiblingSide::Right => {
                tx_root_node::<TestTxRootDomain>(&root, width, &sibling, sibling_width)
            }
        };
        width = width.wrapping_add(sibling_width);
    }
    tx_root_count_root::<TestTxRootDomain>(&root, leaf_count).unwrap()
}

fn tx_root_input() -> impl Strategy<Value = Vec<([u8; HASH_SIZE], u64)>> {
    prop::collection::vec((any::<[u8; HASH_SIZE]>(), 1_u64..=1_000_000), 1..=24)
}

proptest! {
    #[test]
    fn random_trees_round_trip(leaves in tx_root_input()) {
        let tree = TestTxRootTree::from_entries(&leaves).unwrap();
        let mut start = 0_u64;
        for (leaf_index, (value, size)) in leaves.iter().enumerate() {
            let end = start + size;
            let proof = tree.proof(leaf_index).unwrap();
            prop_assert_eq!(
                validate_tx_root_path(&raw_root(tree.root()), leaf_index, leaves.len(), &proof, value, *size),
                Ok(TxRootOpening { start, end, total_width: tree.total_width() })
            );
            start = end;
        }
        prop_assert_eq!(start, tree.total_width());
    }

    #[test]
    fn one_changed_proof_byte_fails(
        leaves in prop::collection::vec((any::<[u8; HASH_SIZE]>(), 1_u64..=1_000_000), 2..=24),
        leaf_selector in any::<usize>(),
        byte_selector in any::<usize>(),
        replacement in any::<u8>(),
    ) {
        let tree = TestTxRootTree::from_entries(&leaves).unwrap();
        let leaf_index = leaf_selector % leaves.len();
        let mut proof = tree.proof(leaf_index).unwrap().into_bytes();
        let byte_index = byte_selector % proof.len();
        let original = proof[byte_index];
        proof[byte_index] = if replacement == original { original ^ 1 } else { replacement };
        prop_assert!(validate_tx_root_path(
            &raw_root(tree.root()),
            leaf_index,
            leaves.len(),
            &proof,
            &leaves[leaf_index].0,
            leaves[leaf_index].1,
        ).is_err());
    }

    #[test]
    fn another_index_or_count_fails(leaves in tx_root_input(), selector in any::<usize>()) {
        let tree = TestTxRootTree::from_entries(&leaves).unwrap();
        let leaf_index = selector % leaves.len();
        let proof = tree.proof(leaf_index).unwrap();
        let (value, size) = leaves[leaf_index];
        let other_index = if leaves.len() == 1 { 1 } else { (leaf_index + 1) % leaves.len() };
        prop_assert!(validate_tx_root_path(
            &raw_root(tree.root()),
            other_index,
            leaves.len(),
            &proof,
            &value,
            size,
        ).is_err());

        // A different count fails through either its shape or the count root.
        let other_count = leaves.len().checked_mul(2).unwrap();
        prop_assert!(validate_tx_root_path(
            &raw_root(tree.root()),
            leaf_index,
            other_count,
            &proof,
            &value,
            size,
        ).is_err());

        // A different leaf width fails root verification.
        let other_size = size.checked_add(1).unwrap();
        prop_assert!(validate_tx_root_path(
            &raw_root(tree.root()),
            leaf_index,
            leaves.len(),
            &proof,
            &value,
            other_size,
        ).is_err());
    }
}

fn tx_root_entry(byte: u8, data_size: u64, chunk_size: u64) -> TxRootEntry {
    TxRootEntry {
        ledger_id: 1,
        tx_id: [byte; HASH_SIZE],
        data_commitment: crate::DataCommitment::from([byte.wrapping_add(1); HASH_SIZE]),
        data_size,
        prefix_size: 0,
        metadata_format: 1,
        chunk_size,
    }
}

#[test]
fn tx_root_domain_opens_chunk_ranges_and_total_width() {
    let entries = [
        tx_root_entry(1, 8, 4),
        tx_root_entry(2, 4, 4),
        tx_root_entry(3, 9, 4),
    ];
    let tree = TxRootTree::<TxRootDomain>::from_entries(&entries).unwrap();
    let root = TxRoot::<TxRootDomain>::from_header(*tree.root().as_bytes());
    assert_eq!(root, tree.root());
    assert_eq!(
        TxRoot::<TxRootDomain>::from_anchor(*tree.root().as_bytes()),
        tree.root()
    );
    let mut start = 0_u64;
    for (index, entry) in entries.iter().enumerate() {
        let proof = tree.proof(index).unwrap();
        assert_eq!(proof.len() % 40, 0);
        assert!(proof.len() / 40 <= 32);
        let (opened, total_width) =
            verify_tx_root_path(&root, index, entries.len(), &proof, entry).unwrap();
        let width = checked_tx_chunk_count(entry.data_size, entry.chunk_size).unwrap();
        assert_eq!(opened.start, start);
        assert_eq!(opened.end - opened.start, width);
        assert_eq!(total_width, 6);
        start = opened.end;
        let stored = TxRootPath::<TxRootDomain>::from_database(proof.clone().into_bytes());
        assert_eq!(stored.as_bytes(), proof.as_bytes());
    }
    assert_eq!(start, 6);
    assert_eq!(tree.total_width(), 6);

    let proof = tree.proof(0).unwrap();
    let mut changed = entries[0];
    changed.tx_id[0] ^= 1;
    assert_eq!(
        verify_tx_root_path(&root, 0, entries.len(), &proof, &changed),
        Err(TxRootVerifyError::TxRoot(TxRootError::RootMismatch))
    );
    changed = entries[0];
    changed.chunk_size = 8;
    assert_eq!(
        verify_tx_root_path(&root, 0, entries.len(), &proof, &changed),
        Err(TxRootVerifyError::TxRoot(TxRootError::RootMismatch))
    );

    assert_eq!(
        checked_tx_chunk_count(1, 0),
        Err(TxRootError::ChunkSizeZero)
    );
    assert_eq!(checked_tx_chunk_count(0, 4), Err(TxRootError::DataSizeZero));
    // Single-leaf tree has depth 0, so proof is 0 bytes.
    let one = TxRootTree::<TxRootDomain>::from_entries(&entries[..1]).unwrap();
    assert_eq!(one.proof(0).unwrap().len(), 0);
    assert_eq!(
        verify_tx_root_path(&one.root(), 0, 1, &one.proof(0).unwrap(), &entries[0]),
        Ok((0..2, 2))
    );
    let empty = TxRootTree::<TxRootDomain>::from_entries(&[]).unwrap();
    assert_eq!(empty.root().as_bytes(), &[0; HASH_SIZE]);
}
