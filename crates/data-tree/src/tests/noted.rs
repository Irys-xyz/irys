//! Noted-tree examples, rejection cases, and properties (spec §13).

use proptest::prelude::*;

use sha2::{Digest as _, Sha256};

use crate::error::{NotedError, NotedVerifyError};
use crate::hash::{
    NotedTreeDomain, TaggedHashDomain, TxRootDomain, TxRootEntry, checked_tx_chunk_count,
    noted_count_root, noted_leaf, noted_node,
};
use crate::noted::{NotedPath, NotedProof, NotedRoot, NotedTree, verify_noted_path};
use crate::shape::{SiblingSide, path_steps};
use crate::types::{HASH_SIZE, NodeHash};

use super::TestNotedDomain;

type TestNotedTree = NotedTree<TestNotedDomain>;

fn raw_root(root: NotedRoot<TestNotedDomain>) -> NodeHash {
    NodeHash::from(*root.as_bytes())
}

enum OtherNotedDomain {}

impl NotedTreeDomain for OtherNotedDomain {
    type Entry = ([u8; 32], u64);

    fn leaf_value(entry: &Self::Entry) -> [u8; 32] {
        entry.0
    }

    fn leaf_size(entry: &Self::Entry) -> Result<u64, NotedError> {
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

fn validate_noted_path(
    root: &NodeHash,
    leaf_index: usize,
    leaf_count: usize,
    proof: &[u8],
) -> Result<NotedPath, NotedError> {
    crate::noted::validate_noted_path::<TestNotedDomain>(root, leaf_index, leaf_count, proof)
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
fn every_leaf_returns_its_exact_range() {
    for leaf_count in [1_usize, 2, 3, 5, 8] {
        let sizes: Vec<u64> = (0..leaf_count)
            .map(|leaf_index| u64::try_from(leaf_index % 7 + 1).expect("small size fits"))
            .collect();
        let leaves = leaves(&sizes);
        let tree = TestNotedTree::from_entries(&leaves).unwrap();
        let mut start = 0_u64;
        for (leaf_index, ((value, size), proof)) in leaves
            .iter()
            .zip((0..leaf_count).map(|index| tree.proof(index).unwrap()))
            .enumerate()
        {
            let end = start + size;
            assert_eq!(
                validate_noted_path(&raw_root(tree.root()), leaf_index, leaf_count, &proof),
                Ok(NotedPath {
                    value: *value,
                    start,
                    end,
                })
            );
            start = end;
        }
    }
}

#[test]
fn proof_does_not_verify_under_another_domain() {
    let leaves = leaves(&[1, 2, 3]);
    let tree = TestNotedTree::from_entries(&leaves).unwrap();
    let proof = tree.proof(1).unwrap();
    assert_eq!(
        crate::noted::validate_noted_path::<OtherNotedDomain>(&raw_root(tree.root()), 1, 3, &proof),
        Err(NotedError::RootMismatch)
    );
}

#[test]
fn empty_noted_tree_root_is_32_zero_bytes() {
    assert_eq!(
        TestNotedTree::from_entries(&[]).map(|tree| (tree.leaf_count(), *tree.root().as_bytes())),
        Ok((0, [0; HASH_SIZE]))
    );
    let tree = TestNotedTree::from_entries(&[]).unwrap();
    assert_eq!(
        noted_count_root::<TestNotedDomain>(&NodeHash::from([9; HASH_SIZE]), 0).unwrap(),
        raw_root(tree.root())
    );

    let mut wrapped = Vec::with_capacity(100);
    let tag_hash = Sha256::digest(TestNotedDomain::count_hash_domain().name().as_bytes());
    wrapped.extend_from_slice(&tag_hash);
    wrapped.extend_from_slice(&tag_hash);
    wrapped.extend_from_slice(&[0; HASH_SIZE]);
    wrapped.extend_from_slice(&0_u32.to_be_bytes());
    assert_ne!(tree.root().as_bytes(), Sha256::digest(&wrapped).as_slice());

    assert_eq!(
        validate_noted_path(&raw_root(tree.root()), 0, 0, &[]),
        Err(NotedError::LeafIndexOutOfRange {
            leaf_index: 0,
            leaf_count: 0,
        })
    );
    assert_eq!(
        validate_noted_path(&NodeHash::from([1; HASH_SIZE]), 0, 0, &[]),
        Err(NotedError::RootMismatch)
    );
    assert_eq!(
        tree.proof(0),
        Err(NotedError::LeafIndexOutOfRange {
            leaf_index: 0,
            leaf_count: 0,
        })
    );
}

#[test]
fn builder_rejects_zero_sizes_and_overflow() {
    for (sizes, leaf_index) in [(&[0, 1, 1][..], 0), (&[1, 0, 1], 1), (&[1, 1, 0], 2)] {
        assert!(matches!(
            TestNotedTree::from_entries(&leaves(sizes)),
            Err(NotedError::ZeroSizeLeaf { leaf_index: actual }) if actual == leaf_index
        ));
    }
    assert!(matches!(
        TestNotedTree::from_entries(&leaves(&[u64::MAX, 1])),
        Err(NotedError::OffsetOverflow { leaf_index: 1 })
    ));
}

#[test]
fn verifier_rejects_bad_indexes_and_lengths_before_hashing() {
    let tree = TestNotedTree::from_entries(&leaves(&[1, 2, 3])).unwrap();
    let proof = tree.proof(1).unwrap();
    assert_eq!(
        validate_noted_path(&raw_root(tree.root()), 0, 0, &proof),
        Err(NotedError::RootMismatch)
    );
    assert_eq!(
        validate_noted_path(&raw_root(tree.root()), 3, 3, &proof),
        Err(NotedError::LeafIndexOutOfRange {
            leaf_index: 3,
            leaf_count: 3,
        })
    );
    let extra = [proof.as_slice(), &[0_u8; 40]].concat();
    for bad in [&proof[..proof.len() - 40], extra.as_slice()] {
        assert!(matches!(
            validate_noted_path(&raw_root(tree.root()), 1, 3, bad),
            Err(NotedError::InvalidProofLength { .. })
        ));
    }
}

#[test]
fn count_root_rejects_an_out_of_range_leaf_count() {
    let Some(leaf_count) = usize::try_from(u64::from(u32::MAX) + 1).ok() else {
        return;
    };
    assert_eq!(
        noted_count_root::<TestNotedDomain>(&NodeHash::from([0; HASH_SIZE]), leaf_count),
        Err(NotedError::LeafCountOutOfRange { leaf_count })
    );
}

#[test]
fn wrong_count_fails_when_the_path_shape_is_the_same() {
    let tree = TestNotedTree::from_entries(&leaves(&[1, 2, 3])).unwrap();
    let proof = tree.proof(0).unwrap();
    assert_eq!(
        validate_noted_path(&raw_root(tree.root()), 0, 4, &proof),
        Err(NotedError::RootMismatch)
    );
}

#[test]
fn verifier_enforces_leaf_and_pivot_notes() {
    let value = [7_u8; HASH_SIZE];
    let mut zero_end = Vec::from(value);
    zero_end.extend_from_slice(&0_u64.to_be_bytes());
    assert_eq!(
        validate_noted_path(&unchecked_root(0, 1, &zero_end), 0, 1, &zero_end),
        Err(NotedError::InvalidLeafNote)
    );

    let tree = TestNotedTree::from_entries(&leaves(&[1; 8])).unwrap();
    let mut bad_right = tree.proof(6).unwrap().into_bytes();
    let previous_right = note(&bad_right, 2);
    set_note(&mut bad_right, 3, previous_right);
    let bad_right_root = unchecked_root(6, 8, &bad_right);
    assert_eq!(
        validate_noted_path(&bad_right_root, 6, 8, &bad_right),
        Err(NotedError::InvalidRightPivot)
    );

    let mut bad_left = tree.proof(0).unwrap().into_bytes();
    let first_left = note(&bad_left, 1);
    set_note(&mut bad_left, 2, first_left);
    let bad_left_root = unchecked_root(0, 8, &bad_left);
    assert_eq!(
        validate_noted_path(&bad_left_root, 0, 8, &bad_left),
        Err(NotedError::InvalidLeftPivot)
    );
}

fn note(proof: &[u8], step: usize) -> u64 {
    let start = step * 40 + HASH_SIZE;
    u64::from_be_bytes(proof[start..start + 8].try_into().unwrap())
}

fn set_note(proof: &mut [u8], step: usize, value: u64) {
    let start = step * 40 + HASH_SIZE;
    proof[start..start + 8].copy_from_slice(&value.to_be_bytes());
}

fn unchecked_root(leaf_index: usize, leaf_count: usize, proof: &[u8]) -> NodeHash {
    let (value, end) = proof[..40].split_at(HASH_SIZE);
    let value: [u8; HASH_SIZE] = value.try_into().unwrap();
    let end = u64::from_be_bytes(end.try_into().unwrap());
    let mut root = noted_leaf::<TestNotedDomain>(&value, end);
    for (step, side) in proof[40..]
        .chunks_exact(40)
        .zip(path_steps(leaf_index, leaf_count).unwrap())
    {
        let sibling = NodeHash::from(<[u8; HASH_SIZE]>::try_from(&step[..HASH_SIZE]).unwrap());
        let pivot = u64::from_be_bytes(step[HASH_SIZE..].try_into().unwrap());
        root = match side {
            SiblingSide::Left => noted_node::<TestNotedDomain>(&sibling, &root, pivot),
            SiblingSide::Right => noted_node::<TestNotedDomain>(&root, &sibling, pivot),
        };
    }
    noted_count_root::<TestNotedDomain>(&root, leaf_count).unwrap()
}

fn noted_input() -> impl Strategy<Value = Vec<([u8; HASH_SIZE], u64)>> {
    prop::collection::vec((any::<[u8; HASH_SIZE]>(), 1_u64..=1_000_000), 1..=24)
}

proptest! {
    #[test]
    fn random_trees_round_trip(leaves in noted_input()) {
        let tree = TestNotedTree::from_entries(&leaves).unwrap();
        let mut start = 0_u64;
        for (leaf_index, (value, size)) in leaves.iter().enumerate() {
            let end = start + size;
            let proof = tree.proof(leaf_index).unwrap();
            prop_assert_eq!(
                validate_noted_path(&raw_root(tree.root()), leaf_index, leaves.len(), &proof),
                Ok(NotedPath { value: *value, start, end })
            );
            start = end;
        }
    }

    #[test]
    fn one_changed_proof_byte_fails(
        leaves in noted_input(),
        selector in any::<usize>(),
        replacement in any::<u8>(),
    ) {
        let tree = TestNotedTree::from_entries(&leaves).unwrap();
        let leaf_index = selector % leaves.len();
        let mut proof = tree.proof(leaf_index).unwrap().into_bytes();
        let byte_index = selector % proof.len();
        let original = proof[byte_index];
        proof[byte_index] = if replacement == original { original ^ 1 } else { replacement };
        prop_assert!(validate_noted_path(&raw_root(tree.root()), leaf_index, leaves.len(), &proof).is_err());
    }

    #[test]
    fn another_index_or_count_fails(leaves in noted_input(), selector in any::<usize>()) {
        let tree = TestNotedTree::from_entries(&leaves).unwrap();
        let leaf_index = selector % leaves.len();
        let proof = tree.proof(leaf_index).unwrap();
        let other_index = if leaves.len() == 1 { 1 } else { (leaf_index + 1) % leaves.len() };
        prop_assert!(validate_noted_path(&raw_root(tree.root()), other_index, leaves.len(), &proof).is_err());

        // A different count fails through either its shape or the count root.
        let other_count = leaves.len().checked_mul(2).unwrap();
        prop_assert!(validate_noted_path(&raw_root(tree.root()), leaf_index, other_count, &proof).is_err());
    }
}

fn tx_root_entry(byte: u8, data_size: u64, chunk_size: u64) -> TxRootEntry {
    TxRootEntry {
        ledger_id: 1,
        tx_id: [byte; HASH_SIZE],
        data_root: [byte.wrapping_add(1); HASH_SIZE],
        data_size,
        prefix_size: 0,
        metadata_format: 1,
        chunk_size,
    }
}

#[test]
fn tx_root_domain_opens_cumulative_chunk_ends() {
    let entries = [
        tx_root_entry(1, 8, 4),
        tx_root_entry(2, 4, 4),
        tx_root_entry(3, 9, 4),
    ];
    let tree = NotedTree::<TxRootDomain>::from_entries(&entries).unwrap();
    let root = NotedRoot::<TxRootDomain>::from_header(*tree.root().as_bytes());
    assert_eq!(root, tree.root());
    assert_eq!(
        NotedRoot::<TxRootDomain>::from_anchor(*tree.root().as_bytes()),
        tree.root()
    );
    let mut start = 0_u64;
    for (index, entry) in entries.iter().enumerate() {
        let proof = tree.proof(index).unwrap();
        assert_eq!(proof.len() % 40, 0);
        assert!(proof.len() / 40 <= 33);
        let opened = verify_noted_path(&root, index, entries.len(), &proof, entry).unwrap();
        let width = checked_tx_chunk_count(entry.data_size, entry.chunk_size).unwrap();
        assert_eq!(opened.start, start);
        assert_eq!(opened.end - opened.start, width);
        start = opened.end;
        let stored = NotedProof::<TxRootDomain>::from_database(proof.clone().into_bytes());
        assert_eq!(stored.as_bytes(), proof.as_bytes());
    }
    assert_eq!(start, 6);

    let proof = tree.proof(0).unwrap();
    let mut changed = entries[0];
    changed.tx_id[0] ^= 1;
    assert!(matches!(
        verify_noted_path(&root, 0, entries.len(), &proof, &changed),
        Err(NotedVerifyError::EntryMismatch { .. })
    ));
    changed = entries[0];
    changed.chunk_size = 8;
    assert!(matches!(
        verify_noted_path(&root, 0, entries.len(), &proof, &changed),
        Err(NotedVerifyError::RangeWidthMismatch {
            expected: 1,
            actual: 2,
            ..
        })
    ));

    assert_eq!(checked_tx_chunk_count(1, 0), Err(NotedError::ChunkSizeZero));
    assert_eq!(checked_tx_chunk_count(0, 4), Err(NotedError::DataSizeZero));
    let one = NotedTree::<TxRootDomain>::from_entries(&entries[..1]).unwrap();
    assert_eq!(one.proof(0).unwrap().len(), 40);
    let empty = NotedTree::<TxRootDomain>::from_entries(&[]).unwrap();
    assert_eq!(empty.root().as_bytes(), &[0; HASH_SIZE]);
}
