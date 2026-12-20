//! Shared vectors (spec §10).
//!
//! Each JSON file is regenerated from its pattern. Positive proofs must verify.
//! Negative cases must fail with the recorded error kind. Printed spec §10 hex is
//! compared to the files and is not adjusted to match a mismatch.
//!
//! Mutations match `examples/gen_vectors.rs`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use super::{verify_chunk, verify_segment, verify_segment_range};
use irys_data_tree::{
    CHUNK_ROOT_ITEM_SIZE, DataCommitment, DataPath, DataRoot, DataTree, Geometry, HASH_SIZE,
    IngressTreeBuilder, MAX_SUBTREE_HEIGHT, NodeHash, NotedError, NotedProof, NotedRoot, NotedTree,
    NotedTreeDomain, NotedVerifyError, SEGMENT_INDEX_LEN, SizeError, SubtreeHeight,
    TaggedHashDomain, TxRootEntry, TxRootError, TxRootTree, VerifyError, chunk_key, chunk_leaf,
    chunk_root, data_commitment, depth, empty, ingress_chunk_leaf, ingress_node, leaf, node,
    signer_chunk_root, verify_chunk_root, verify_noted_path, verify_segment_in_chunk,
    verify_tx_root_path, verify_tx_root_path_at_offset,
};
use serde::Deserialize;

/// spec §10: `b[i] = i mod 251`.
const MOD251_MODULUS: usize = 251;
const MOD251: &str = "mod251";
const ZEROS: &str = "zeros";

enum VectorNotedDomain {}

impl NotedTreeDomain for VectorNotedDomain {
    type Entry = ([u8; HASH_SIZE], u64);

    fn leaf_value(entry: &Self::Entry) -> [u8; HASH_SIZE] {
        entry.0
    }

    fn leaf_size(entry: &Self::Entry) -> Result<u64, NotedError> {
        Ok(entry.1)
    }

    fn leaf_hash_domain() -> &'static TaggedHashDomain {
        static DOMAIN: TaggedHashDomain = TaggedHashDomain::new("irys/test/noted-tree/v1/leaf");
        &DOMAIN
    }

    fn node_hash_domain() -> &'static TaggedHashDomain {
        static DOMAIN: TaggedHashDomain = TaggedHashDomain::new("irys/test/noted-tree/v1/node");
        &DOMAIN
    }

    fn count_hash_domain() -> &'static TaggedHashDomain {
        static DOMAIN: TaggedHashDomain = TaggedHashDomain::new("irys/test/noted-tree/v1/count");
        &DOMAIN
    }
}

/// spec §10 primitive group: 4 leaves, node, 6 data commitments, empty(0..=8),
/// 3 spec chunk keys plus the printed key at c = 3, and 5 chunk leaves.
const PRIMITIVE_CASES: usize = 29;
/// spec §10 testing root rows.
const TESTING_ROOT_CASES: usize = 7;
/// One short-final-chunk range under testing and mainnet geometry.
const INGRESS_CASES: usize = 2;
/// spec §10 mainnet sizes, each as mod251 and as zeros.
const MAINNET_ROOT_CASES: usize = 34;
/// Chunk counts 1..=17, plus 3 chunks of 1 GiB, plus the 4 chunks of the printed upload.
const CHUNK_PROOF_CASES: usize = 160;
/// Mainnet segments for chunk counts 1 and 2, four boundary segments, one partial, one printed,
/// plus segments 0 and 1 of the spec §5 mixed leaf.
const SEGMENT_PROOF_CASES: usize = 200;
/// spec §10 consecutive range cases.
const SEGMENT_RANGE_PROOF_CASES: usize = 11;
/// Five boundary flips, another chunk index, another chunk root, proof length ±1 hash, wrong first segment, and byte range ±1 segment.
const SEGMENT_RANGE_NEGATIVE_CASES: usize = 12;
/// spec §10 multi-segment group: m = 1, 2, 4, 64, one adjacent pair, one two-chunk pair.
const MULTI_SEGMENT_CASES: usize = 6;
/// spec §10 negative list, with one case per sibling bit of the printed segment proof,
/// plus the spec §5 verifier-rule cases.
const FIXED_NEGATIVE_CASES: usize = 27;

/// Six positive shapes, including the empty tree, and eleven negative cases (spec §10).
const NOTED_TREE_CASES: usize = 17;
/// Plain transaction-tree shapes in the shared corpus, plus the Publish tree,
/// the 32-sibling max-count path, and its two rejected paths.
const TX_ROOT_CASES: usize = 19;

/// spec §10 `size_proof_wrong_size`: each `n` and its claimed sizes `n'`. One
/// chunk case and one segment case per pair. `n'` is `n − 1`, `n + 1`, the
/// nearest size with another chunk count, and the nearest segment boundary
/// with the same chunk count, in increasing order.
const SIZE_PROOF_CLAIMS: [(u64, &[u64]); 7] = [
    (1, &[2, 8, 33]),
    (8, &[7, 9, 16, 33]),
    (9, &[8, 10, 33]),
    (32, &[24, 31, 33]),
    (33, &[32, 34, 40]),
    (112, &[96, 104, 111, 113]),
    (157, &[156, 158, 160, 161]),
];

/// Two checks, chunk and segment, per claimed size.
const SIZE_PROOF_CASES: usize = 2 * (3 + 4 + 3 + 3 + 3 + 4 + 4);

/// The fixed cases, the moved index, the size-proof cases, the chunk root as
/// a leaf, and the padding slot.
const NEGATIVE_CASES: usize = FIXED_NEGATIVE_CASES + 1 + SIZE_PROOF_CASES + 2;

/// spec §5: test geometry, `n = 20`, one hash other than `empty(0)` at leaf 3.
const MIXED_LEAF_DATA_SIZE: u64 = 20;

/// Width of `be32(c)` at the start of a chunk root item (spec §5).
const CHUNK_INDEX_SIZE: usize = CHUNK_ROOT_ITEM_SIZE - HASH_SIZE;

/// One byte of the stand-in hash. The hash is [`HASH_SIZE`] copies of this byte.
const STAND_IN_HASH_BYTE: u8 = 0xAB;

/// Two digests, `l ‖ r`, each [`HASH_SIZE`] (spec §3, §10).
const TWO_DIGEST_SOURCE_DATA_SIZE: u64 = (HASH_SIZE * 2) as u64;

/// spec §10: test geometry, `n = 20`, claimed as `n' = 25` (`rightmost_segment_padding_slot`).
const PADDING_SLOT_DATA_SIZE: u64 = 20;
const PADDING_SLOT_CLAIMED_DATA_SIZE: u64 = 25;

/// spec §10 negative names before the chunk-leaf cases, in generator order
/// (`examples/gen_vectors.rs`).
const FIXED_NEGATIVE_NAMES: [&str; FIXED_NEGATIVE_CASES] = [
    "wrong_data_size_same_chunk_count",
    "wrong_data_size_other_chunk_count",
    "chunk_index_out_of_range",
    "proof_one_hash_too_long",
    "proof_one_hash_too_short",
    "empty_proof_for_chunk_count_above_one",
    "chunk_length_minus_one",
    "chunk_length_plus_one",
    "data_size_zero",
    "proof_at_another_index",
    "unanchored_commitment",
    "zero_padded_segment",
    "flip_bit_0_of_sibling_0",
    "flip_bit_0_of_sibling_1",
    "flip_bit_0_of_sibling_2",
    "flip_bit_0_of_sibling_3",
    "segment_equal_to_two_hashes_is_a_leaf",
    "pinned_sibling_not_empty_level_0",
    "pinned_sibling_not_empty_level_1",
    "mixed_leaf_segment_2",
    "mixed_leaf_segment_3",
    "chunk_proof_other_chunk_index",
    "chunk_proof_other_chunk_root",
    "chunk_proof_without_chunk_index",
    "segment_proof_other_chunk_index",
    "segment_proof_other_chunk_root",
    "segment_proof_without_chunk_index",
];

/// Every negative name, in generator order.
fn negative_names() -> Vec<String> {
    let mut names: Vec<String> = FIXED_NEGATIVE_NAMES
        .iter()
        .map(ToString::to_string)
        .collect();
    names.push("chunk_proof_at_moved_index".to_string());
    for (data_size, claimed_sizes) in SIZE_PROOF_CLAIMS {
        for claimed_data_size in claimed_sizes {
            for check in ["chunk", "segment"] {
                names.push(format!(
                    "size_proof_wrong_size_{check}_{data_size}_as_{claimed_data_size}"
                ));
            }
        }
    }
    names.push("chunk_root_as_leaf".to_string());
    names.push("rightmost_segment_padding_slot".to_string());
    assert_eq!(names.len(), NEGATIVE_CASES);
    names
}

const FILE_NAMES: [&str; 13] = [
    "chunk_proofs.json",
    "ingress-independent.json",
    "ingress.json",
    "multi_segment.json",
    "negative.json",
    "noted_tree.json",
    "primitives.json",
    "roots_mainnet.json",
    "roots_testing.json",
    "segment_proofs.json",
    "segment_range_negative.json",
    "segment_range_proofs.json",
    "tx_root.json",
];

#[test]
fn shared_vectors_match_the_crate_and_spec() {
    assert_file_set();
    let primitives: VectorFile<PrimitiveCase> = read_json("primitives.json");
    let roots_testing: VectorFile<RootCase> = read_json("roots_testing.json");
    let roots_mainnet: VectorFile<RootCase> = read_json("roots_mainnet.json");
    let chunk_proofs: VectorFile<ChunkProofCase> = read_json("chunk_proofs.json");
    let ingress: VectorFile<IngressCase> = read_json("ingress.json");
    let segment_proofs: VectorFile<SegmentProofCase> = read_json("segment_proofs.json");
    let segment_range_proofs: VectorFile<SegmentRangeProofCase> =
        read_json("segment_range_proofs.json");
    let segment_range_negative: VectorFile<SegmentRangeNegativeCase> =
        read_json("segment_range_negative.json");
    let multi_segment: VectorFile<MultiSegmentCase> = read_json("multi_segment.json");
    let negative: VectorFile<NegativeCase> = read_json("negative.json");
    let noted: VectorFile<NotedTreeCase> = read_json("noted_tree.json");
    let tx_root: VectorFile<TxRootCase> = read_json("tx_root.json");

    assert_eq!(primitives.cases.len(), PRIMITIVE_CASES);
    assert_eq!(roots_testing.cases.len(), TESTING_ROOT_CASES);
    assert_eq!(roots_mainnet.cases.len(), MAINNET_ROOT_CASES);
    assert_eq!(chunk_proofs.cases.len(), CHUNK_PROOF_CASES);
    assert_eq!(ingress.cases.len(), INGRESS_CASES);
    let ingress_rows = [
        (
            Geometry::TESTING,
            MOD251,
            33,
            "3131313131313131313131313131313131313131",
            0,
            2,
        ),
        (
            Geometry::MAINNET,
            MOD251,
            262_145,
            "3131313131313131313131313131313131313131",
            0,
            2,
        ),
    ];
    for (case, (geometry, pattern, data_size, signer, chunk_start, chunk_end)) in
        ingress.cases.iter().zip(ingress_rows)
    {
        assert_same_geometry(&case.geometry, geometry);
        assert_eq!(case.pattern, pattern);
        assert_eq!(case.data_size, data_size);
        assert_eq!(case.signer, signer);
        assert_eq!((case.chunk_start, case.chunk_end), (chunk_start, chunk_end));
    }
    assert_eq!(segment_proofs.cases.len(), SEGMENT_PROOF_CASES);
    assert_eq!(segment_range_proofs.cases.len(), SEGMENT_RANGE_PROOF_CASES);
    assert_eq!(
        segment_range_negative.cases.len(),
        SEGMENT_RANGE_NEGATIVE_CASES
    );
    assert_eq!(multi_segment.cases.len(), MULTI_SEGMENT_CASES);
    assert_eq!(negative.cases.len(), NEGATIVE_CASES);
    assert_eq!(noted.cases.len(), NOTED_TREE_CASES);
    assert_eq!(tx_root.cases.len(), TX_ROOT_CASES);
    assert_descriptions(
        &primitives.description,
        &roots_testing.description,
        &roots_mainnet.description,
        &chunk_proofs.description,
        &ingress.description,
        &segment_proofs.description,
        &segment_range_proofs.description,
        &multi_segment.description,
        &negative.description,
    );
    assert_eq!(
        segment_range_negative.description,
        concat!(
            "Rejected segment range proofs (spec §5, §10). Testing geometry and mod251 bytes. ",
            "The corpus flips one bit in each boundary sibling, in the chunk index and in the chunk root ",
            "of the first covered chunk, changes the proof by one hash, ",
            "claims another first_segment, and supplies bytes one segment shorter or longer than ",
            "the range for which the proof was generated. expected_error names the exact VerifyError."
        )
    );
    assert!(primitives.geometry.is_none(), "primitives have no geometry");
    assert!(chunk_proofs.geometry.is_none());
    assert!(ingress.geometry.is_none());
    assert!(segment_proofs.geometry.is_none());
    assert!(noted.geometry.is_none());
    assert!(tx_root.geometry.is_none());
    assert_same_geometry(
        segment_range_proofs.geometry.as_ref().unwrap(),
        Geometry::TESTING,
    );
    assert_same_geometry(
        segment_range_negative.geometry.as_ref().unwrap(),
        Geometry::TESTING,
    );
    assert_same_geometry(roots_testing.geometry.as_ref().unwrap(), Geometry::TESTING);
    assert_same_geometry(roots_mainnet.geometry.as_ref().unwrap(), Geometry::MAINNET);
    assert_same_geometry(multi_segment.geometry.as_ref().unwrap(), Geometry::MAINNET);
    assert_same_geometry(negative.geometry.as_ref().unwrap(), Geometry::TESTING);

    // Printed hex from spec §10. A mismatch is a bug in the crate or the generator.
    assert_printed_spec(
        &primitives,
        &roots_testing,
        &roots_mainnet,
        &chunk_proofs,
        &segment_proofs,
    );

    check_primitives(&primitives);
    check_roots(&roots_testing);
    check_roots(&roots_mainnet);
    check_chunk_proofs(&chunk_proofs);
    check_ingress(&ingress);
    check_segment_proofs(&segment_proofs);
    check_segment_range_proofs(&segment_range_proofs);
    check_segment_range_negative(&segment_range_negative);
    check_multi_segment(&multi_segment);
    check_negative(&negative);
    check_noted(&noted);
    check_tx_root(&tx_root);
}

#[test]
fn tx_root_vectors_keep_full_integers() {
    let file: VectorFile<TxRootCase> = read_json("tx_root.json");
    check_tx_root(&file);
}

fn check_tx_root(file: &VectorFile<TxRootCase>) {
    assert_eq!(
        file.description,
        concat!(
            "Plain RFC 9162 transaction roots and leaf-to-root paths (spec §10, §13.5). ",
            "Trees have 0, 1, 2, 3, 5, 8, and 100 entries. ",
            "The empty root is 32 zero bytes and has no path. ",
            "Each non-empty tree has paths for its first, middle, and last entries. ",
            "Path bytes are be64(start), be64(block_total_chunks), then 32-byte siblings. ",
            "Use the chunk size recorded on each entry. ",
            "One more tree uses Publish, distinct hash bytes, data sizes with a nonzero high byte, ",
            "and prefixes within the data size. ",
            "One path is index 0 of N = u32::MAX: 32 right siblings and a root folded from those siblings. ",
            "Its proof is 1040 bytes. ",
            "Two cases change that path: one sibling byte is flipped, and the path is one sibling short. ",
            "One tree uses a prefix above 2^32. Its low bits do not survive a binary64 parse. ",
            "One honest tree gives its second entry a different chunk size. ",
            "Rejected paths use a zero chunk size, a zero data size, a nonzero index-0 start, ",
            "a last end that is not the block total, an end past the block total, ",
            "and a trusted offset that is not the path start."
        )
    );
    let expected_indexes: &[(&str, &[usize])] = &[
        ("0_entries", &[]),
        ("1_entries", &[0]),
        ("2_entries", &[0, 1]),
        ("3_entries", &[0, 1, 2]),
        ("5_entries", &[0, 2, 4]),
        ("8_entries", &[0, 4, 7]),
        ("100_entries", &[0, 50, 99]),
        ("publish_in_bounds", &[0, 1, 2]),
        ("index_0_of_u32_max", &[0]),
        ("index_0_of_u32_max_flipped_sibling", &[0]),
        ("index_0_of_u32_max_short_path", &[0]),
        ("prefix_above_u32", &[0]),
        ("second_chunk_size", &[0, 1]),
        ("chunk_size_zero", &[0]),
        ("data_size_zero", &[0]),
        ("nonzero_index_0_start", &[0]),
        ("last_end_not_total", &[0]),
        ("end_past_total", &[0]),
        ("trusted_offset_mismatch", &[0]),
    ];
    assert_eq!(file.cases.len(), expected_indexes.len());
    for (case, (name, indexes)) in file.cases.iter().zip(expected_indexes) {
        assert_eq!(case.name, *name);
        assert_eq!(
            case.proofs.len(),
            indexes.len(),
            "{} must keep its proof list",
            case.name
        );
        let got: Vec<usize> = case.proofs.iter().map(|proof| proof.entry_index).collect();
        assert_eq!(got, *indexes, "{}", case.name);
        let entries: Vec<TxRootEntry> =
            case.entries.iter().map(TxRootEntryVector::decode).collect();
        if case.name == "publish_in_bounds" {
            assert!(entries.iter().enumerate().all(|(index, entry)| {
                let index = u64::try_from(index).expect("index fits");
                let data_size = (1_u64 << 56) + (1_u64 << (40 + 8 * index)) + 4;
                entry.ledger_id == 0
                    && entry.data_size == data_size
                    && entry.data_size != (entry.data_size as f64 as u64)
                    && entry.prefix_size <= entry.data_size
                    && entry.data_size.to_be_bytes()[0] != 0
                    && entry.tx_id.iter().any(|byte| *byte != entry.tx_id[0])
            }));
        }
        if case.name == "prefix_above_u32" {
            let prefix = entries[0].prefix_size;
            assert!(prefix > u64::from(u32::MAX));
            assert_eq!(prefix, (1_u64 << 56) + 4);
            assert_ne!(prefix, prefix as f64 as u64);
        }
        if case.name == "second_chunk_size" {
            assert_eq!(entries[0].chunk_size, 4);
            assert_eq!(entries[1].chunk_size, 8);
            assert_eq!(entries[1].data_size, 8);
        }
        if let Some(expected_error) = &case.expected_error {
            let leaf_count = case
                .leaf_count
                .map(|count| usize::try_from(count).expect("N fits usize"))
                .unwrap_or(entries.len());
            let proof = decode_hex(&case.proofs[0].proof, &case.name);
            let root = NodeHash::from(decode_hash(&case.root));
            let error = if let Some(trusted_start) = case.trusted_start {
                verify_tx_root_path_at_offset(
                    &root,
                    case.proofs[0].entry_index,
                    leaf_count,
                    &proof,
                    &entries[0],
                    trusted_start,
                )
                .expect_err(&case.name)
            } else {
                verify_tx_root_path(
                    &root,
                    case.proofs[0].entry_index,
                    leaf_count,
                    &proof,
                    &entries[0],
                )
                .expect_err(&case.name)
            };
            assert_eq!(tx_root_error_kind(&error), expected_error, "{}", case.name);
            continue;
        }
        if let Some(leaf_count) = case.leaf_count {
            let leaf_count = usize::try_from(leaf_count).expect("N fits usize");
            let proof = decode_hex(&case.proofs[0].proof, &case.name);
            assert_eq!(proof.len(), 1040, "{}", case.name);
            assert_eq!(
                verify_tx_root_path(
                    &NodeHash::from(decode_hash(&case.root)),
                    0,
                    leaf_count,
                    &proof,
                    &entries[0],
                ),
                Ok((
                    case.proofs[0].start..case.proofs[0].end,
                    case.proofs[0].block_total_chunks
                )),
                "{}",
                case.name
            );
            continue;
        }
        let tree = TxRootTree::from_entries(&entries).unwrap();
        assert_eq!(hex_of(tree.root()), case.root, "{}", case.name);
        for vector in &case.proofs {
            let proof = decode_hex(&vector.proof, &case.name);
            assert_eq!(
                tree.proof(vector.entry_index).unwrap(),
                proof,
                "{} entry {}",
                case.name,
                vector.entry_index
            );
            assert_eq!(
                verify_tx_root_path(
                    &NodeHash::from(decode_hash(&case.root)),
                    vector.entry_index,
                    entries.len(),
                    &proof,
                    &entries[vector.entry_index],
                ),
                Ok((vector.start..vector.end, vector.block_total_chunks)),
                "{} entry {}",
                case.name,
                vector.entry_index
            );
        }
    }
}

fn tx_root_error_kind(error: &TxRootError) -> &'static str {
    match error {
        TxRootError::RootMismatch => "root_mismatch",
        TxRootError::InvalidProofLength { .. } => "invalid_proof_length",
        TxRootError::ChunkSizeZero => "chunk_size_zero",
        TxRootError::DataSizeZero => "data_size_zero",
        TxRootError::FirstLeafStartMismatch { .. } => "first_leaf_start_mismatch",
        TxRootError::LastLeafEndMismatch { .. } => "last_leaf_end_mismatch",
        TxRootError::EndPastBlockTotal { .. } => "end_past_block_total",
        TxRootError::TrustedOffsetMismatch { .. } => "trusted_offset_mismatch",
        TxRootError::LeafCountOutOfRange { .. } => "leaf_count_out_of_range",
        TxRootError::LeafIndexOutOfRange { .. } => "leaf_index_out_of_range",
        TxRootError::ChunkRangeOverflow { .. } => "chunk_range_overflow",
    }
}

fn check_noted(file: &VectorFile<NotedTreeCase>) {
    assert_eq!(
        file.description,
        "Noted trees and leaf-to-root proofs (spec §10, §13). These cases use a test-only leaf, node, and count domain. Positive trees have 0, 1, 2, 3, 5, and 8 leaves. The empty tree root is 32 zero bytes and has no proof. Leaf i has value byte j equal to (i * 32 + j) mod 251 and size i mod 7 + 1. Each positive tree has proofs for its first, middle, and last leaves, with duplicates removed. Negative cases record the exact NotedError variant. The note-rule cases use the count root of the mutated proof. Two more cases are a non-zero root at leaf count 0, and a leaf count of 2^32."
    );
    for case in &file.cases {
        match case {
            NotedTreeCase::Positive {
                name,
                leaves,
                root,
                proofs,
            } => {
                let leaves = decode_noted_leaves(leaves);
                let tree = NotedTree::<VectorNotedDomain>::from_entries(&leaves).unwrap();
                assert_eq!(tree.leaf_count(), leaves.len(), "{name}");
                assert_eq!(hex_of(tree.root()), *root, "{name}");
                for vector in proofs {
                    assert_eq!(
                        leaves[vector.leaf_index].0,
                        decode_hash(&vector.value),
                        "{name} leaf {}",
                        vector.leaf_index
                    );
                    let proof = decode_hex(&vector.proof, name);
                    assert_eq!(
                        hex_of(tree.proof(vector.leaf_index).unwrap()),
                        vector.proof,
                        "{name} leaf {}",
                        vector.leaf_index
                    );
                    assert_eq!(
                        verify_noted_path(
                            &NotedRoot::<VectorNotedDomain>::from_untrusted_bytes(decode_hash(
                                root
                            )),
                            vector.leaf_index,
                            leaves.len(),
                            &NotedProof::from_untrusted_bytes(proof),
                            &leaves[vector.leaf_index],
                        ),
                        Ok(vector.start..vector.end),
                        "{name} leaf {}",
                        vector.leaf_index
                    );
                }
            }
            NotedTreeCase::Negative {
                name,
                leaves,
                root,
                leaf_index,
                leaf_count,
                proof,
                expected_error,
            } => {
                let tree =
                    NotedTree::<VectorNotedDomain>::from_entries(&decode_noted_leaves(leaves))
                        .unwrap();
                // Note-rule cases store the count root of the mutated proof.
                // A non-zero root at count 0 is not the empty-tree root.
                let root_is_not_the_leaf_root = matches!(
                    name.as_str(),
                    "rule_a_leaf_note"
                        | "rule_b_right_pivot"
                        | "rule_c_left_pivot"
                        | "nonzero_root_at_zero_count"
                );
                if root_is_not_the_leaf_root {
                    assert_ne!(hex_of(tree.root()), *root, "{name}");
                } else {
                    assert_eq!(hex_of(tree.root()), *root, "{name}");
                }
                let decoded = decode_noted_leaves(leaves);
                let entry = decoded
                    .get(*leaf_index)
                    .copied()
                    .unwrap_or(([0; HASH_SIZE], 1));
                let result = verify_noted_path(
                    &NotedRoot::<VectorNotedDomain>::from_untrusted_bytes(decode_hash(root)),
                    *leaf_index,
                    *leaf_count,
                    &NotedProof::from_untrusted_bytes(decode_hex(proof, name)),
                    &entry,
                );
                let NotedVerifyError::Noted(error) =
                    result.expect_err("negative noted vector must fail")
                else {
                    panic!("negative noted vector must fail before entry checks")
                };
                assert_eq!(noted_error_kind(&error), *expected_error, "{name}");
            }
        }
    }
}

fn decode_noted_leaves(leaves: &[NotedLeafVector]) -> Vec<([u8; HASH_SIZE], u64)> {
    leaves
        .iter()
        .map(|leaf| (decode_hash(&leaf.value), leaf.size))
        .collect()
}

fn noted_error_kind(error: &NotedError) -> &'static str {
    match error {
        NotedError::ZeroSizeLeaf { .. } => "ZeroSizeLeaf",
        NotedError::OffsetOverflow { .. } => "OffsetOverflow",
        NotedError::LeafCountOutOfRange { .. } => "LeafCountOutOfRange",
        NotedError::LeafIndexOutOfRange { .. } => "LeafIndexOutOfRange",
        NotedError::InvalidProofLength { .. } => "InvalidProofLength",
        NotedError::InvalidLeafNote => "InvalidLeafNote",
        NotedError::InvalidRightPivot => "InvalidRightPivot",
        NotedError::InvalidLeftPivot => "InvalidLeftPivot",
        NotedError::RootMismatch => "RootMismatch",
    }
}

/// Generator description text (`examples/gen_vectors.rs`). A wording change
/// has to update both. A description is not a hash, so this equality is the pin.
fn assert_descriptions(
    primitives: &str,
    roots_testing: &str,
    roots_mainnet: &str,
    chunk_proofs: &str,
    ingress: &str,
    segment_proofs: &str,
    segment_range_proofs: &str,
    multi_segment: &str,
    negative: &str,
) {
    assert_eq!(primitives, primitives_description());
    assert_eq!(
        segment_range_proofs,
        concat!(
            "Segment range proofs (spec §5, §10). Testing geometry, mod251, data_size 117. ",
            "A proof is the in-chunk boundary siblings of the first and the last covered chunk, then ",
            "be32(chunk_index) and the chunk root of each covered chunk, then the chunk-tree boundary ",
            "siblings. At each level, the left boundary is first. ",
            "Cases cover one segment, one chunk, multiple chunks, a chunk boundary, the first and ",
            "last segments, a partial last segment, and the whole data."
        )
    );
    assert_eq!(
        roots_testing,
        concat!(
            "Testing-geometry roots (spec §10): chunk_size 32, segments_per_chunk 4. ",
            "Bytes are mod251, the pattern of the printed root table. ",
            "The case holds the chunk roots, the chunk leaves chunk_leaf(c, R_c), data_root, ",
            "and data_commitment."
        )
    );
    assert_eq!(
        roots_mainnet,
        concat!(
            "Mainnet roots (spec §4, §10). Each data_size is stored twice: mod251 bytes, then zero bytes. ",
            "The case holds the chunk roots, the chunk leaves chunk_leaf(c, R_c), data_root, ",
            "and data_commitment. ",
            "Chunk counts 8, 9, 16, and 17 are full uploads (data_size = chunk_count * chunk_size). ",
            "1 GiB is 2^30 bytes (4096 chunks). 1 GiB + 1 is the next byte."
        )
    );
    assert_eq!(
        chunk_proofs,
        concat!(
            "Chunk proofs: be32(chunk_index), the chunk root, then the siblings leaf to root, ",
            "one lowercase hex string (spec §5, §10). ",
            "Mainnet geometry, mod251: every chunk of each full upload with chunk count 1 through 17 ",
            "(chunk count 5, chunk index 4 is the one-sibling proof, spec §4), ",
            "and chunks 0, 2047, and 4095 of 1 GiB. ",
            "Testing geometry, mod251: every chunk of the printed 112-byte upload, including chunk 2. ",
            "size_proof is true when chunk_index is rightmost_chunk(data_size) = chunk_count - 1, ",
            "computed from data_size (spec §5, §9). Every upload here has that case."
        )
    );
    assert_eq!(
        ingress,
        concat!(
            "Signer-bound ingress roots (spec §10, §12). ",
            "Testing and mainnet geometry each use mod251 bytes of length chunk_size + 1, ",
            "signer 0x31 repeated 20 times, and range [0, 2). ",
            "The second chunk is one byte and uses signer-bound empty tail subtrees. ",
            "The case holds the signer chunk roots, the range root, and the ingress root."
        )
    );
    assert_eq!(
        segment_proofs,
        concat!(
            "Segment proofs: be16(segment_index), the in-chunk siblings, then the chunk proof, one hex string (spec §5, §10). ",
            "Mainnet geometry, mod251: every segment of every chunk for chunk count 1 and 2 (full uploads); ",
            "segments (3, 5), (3, 31), (3, 32), and (3, 63) of the 917504-byte upload; ",
            "and segment (0, 1) of 4097 bytes, which is 1 byte. ",
            "Testing geometry, mod251: the printed proof at data_size 112, chunk 3, segment 1. ",
            "Testing geometry, n = 20: segments 0 and 1 verify against the commitment whose leaf 3 ",
            "is 32 bytes of 0xAB instead of empty(0) (spec §5). replaced_leaf names that leaf. ",
            "size_proof is true when (chunk_index, segment_index) is rightmost_segment(data_size), ",
            "computed from data_size (spec §5, §9). Every honest upload here has that case."
        )
    );
    assert_eq!(
        multi_segment,
        concat!(
            "Multi-segment proofs, option B (spec §5, §10, §11 Q2). ",
            "Each segment stores its h in-chunk siblings, level 0 first. ",
            "The chunk proof is one hex string, leaf to root, shared by the segments of that chunk. ",
            "The upload is mainnet geometry and mod251 bytes, data_size 917504: ",
            "the spec §4 example of 3.5 chunks, so chunk 3 is partial ",
            "(segments 0 to 31 hold bytes, segments 32 to 63 are empty). ",
            "Cases on that upload: m = 1, 2, 4, and 64, the first m segments of chunk 0; ",
            "an adjacent pair in chunk 3, segments 31 and 32 ",
            "(the last full segment and the first empty segment); ",
            "a pair in two chunks, segment 0 of chunk 2 and segment 0 of chunk 3, two chunk proofs."
        )
    );
    assert_eq!(
        negative,
        concat!(
            "Rejected inputs (spec §10). expected_error is the VerifyError or SizeError variant name. ",
            "A size failure is the SizeError name. source_data_size rebuilds the tree. ",
            "data_size, chunk_index, segment_index, commitment, and proof are the verifier inputs. ",
            "The mutation names how those differ from the honest proof. ",
            "The 64-byte segment is left concatenated with right, checked against the commitment of ",
            "node(left, right). That segment is a leaf (spec §3). ",
            "The unanchored case records the re-derived commitment, which verifies, ",
            "and the anchored commitment, which does not (spec §6). ",
            "A pinned in-chunk sibling that is not empty(ℓ) is checked against the commitment of that proof. ",
            "The stand-in hash is 32 bytes of 0xAB. One case is level 0 and one is a higher level (spec §5). ",
            "Test geometry, n = 20, leaf 3 is that hash: segments 2 and 3 fail. ",
            "Segments 0 and 1 of that upload verify; they are in the segment-proof file. ",
            "An honest chunk proof and an honest segment proof fail with another chunk index, ",
            "with the stand-in hash as the chunk root, and with no chunk index (a chunk proof is then a ",
            "multiple of 32; a segment proof is then 2 more than a multiple of 32). ",
            "chunk_proof_at_moved_index: the bytes and proof of chunk 2 of n = 96, the chunk index ",
            "rewritten to 1, shown as chunk 1 of n' = 64 against the commitment re-derived for 64. ",
            "The steps match, and the chunk leaf hashes the index, so it fails (spec §6). ",
            "size_proof_wrong_size_<check>_<n>_as_<n'>: for n in 1, 8, 9, 32, 33, 112, and 157, ",
            "the honest rightmost chunk or rightmost data segment of the n'-byte upload and its proof, ",
            "at the indexes computed from n', against the data commitment re-derived for n'. ",
            "n' is n - 1, n + 1, the nearest size with another chunk count, and the nearest segment ",
            "boundary with the same chunk count (spec §9 size proof). ",
            "chunk_root_as_leaf: honest one-chunk bytes and proof against ",
            "a commitment built from chunk_root(bytes) instead of chunk_leaf(0, R_0). ",
            "rightmost_segment_padding_slot: the honest proof of segment 3 of n = 20, ",
            "and the one byte of segment 3 of the 25-byte upload, shown as the ",
            "rightmost data segment of n' = 25 against the commitment re-derived for 25."
        )
    );
}

fn primitives_description() -> String {
    format!(
        "Domain-separated hashes (spec §3, §10). \
         Leaves hash mod251 bytes of length 0, 1, 4095, and 4096. \
         node hashes the 0-byte leaf with the 1-byte leaf. \
         data_commitment is mainnet geometry and data root 0x11 repeated 32 times, \
         at sizes 1, 4096, 262144, 917504, 2^40, and 5 TiB. \
         empty covers heights 0 through {MAX_SUBTREE_HEIGHT}. \
         chunk_key uses the testing-geometry commitment of 112 mod251 bytes. \
         Chunk indexes are 0, 1, and 2^24, plus 3 so the printed chunk_key is in this file. \
         2^24 is an input of the hash, not a chunk of that 112-byte tree. \
         chunk_leaf hashes (chunk_index, chunk_root): (0, leaf(\"\")), (1, empty(6)), (2^24, empty(6)), \
         (20971519, empty(6)), the last chunk index of a 5 TiB upload, and (3, R_3) of the \
         testing-geometry 112-byte mod251 upload, the printed chunk leaf."
    )
}

fn assert_file_set() {
    let mut names = Vec::new();
    for entry in fs::read_dir(vector_dir()).expect("vectors directory") {
        let entry = entry.expect("vector entry");
        let name = entry.file_name();
        let name = name.to_str().expect("vector file name");
        if name.ends_with(".json") {
            names.push(name.to_string());
        }
    }
    names.sort();
    assert_eq!(names, FILE_NAMES);
}

fn assert_printed_spec(
    primitives: &VectorFile<PrimitiveCase>,
    roots_testing: &VectorFile<RootCase>,
    roots_mainnet: &VectorFile<RootCase>,
    chunk_proofs: &VectorFile<ChunkProofCase>,
    segment_proofs: &VectorFile<SegmentProofCase>,
) {
    assert_leaf(
        primitives,
        0,
        "8eb04a374f552f39db73c204512fe4846907d94d0390be3cfcd68e332983adf1",
    );
    assert_empty(
        primitives,
        6,
        "a3d9024a1541bd3defe24668ed8b1501711fef24326a0e115f8bc8e07034d65a",
    );
    // SPC 128 and SPC 256: heights 7 and 8, the top of the empty table (spec §2, §10).
    assert_empty(
        primitives,
        MAX_SUBTREE_HEIGHT - 1,
        "e64e2682e889544cf327b3d8cf1861a2f7204fd2ca8829cf7a2382fe0559d048",
    );
    assert_empty(
        primitives,
        MAX_SUBTREE_HEIGHT,
        "c53e90f377a617dfc5715ba59b8bd441a876110d032b8537e4ef7de2729d12bd",
    );
    assert_data_commitment(
        primitives,
        1,
        "07b9d8448966f088dd9f7f85fc1ee17a39c846df9a8f398bd8013fa3c867f8ba",
    );
    assert_data_commitment(
        primitives,
        4_096,
        "bc4252dc1a13e952ee61c2c4ff7c76f93ccc8b37a3da3c34cae4f780eff4211f",
    );
    assert_data_commitment(
        primitives,
        262_144,
        "ec4087271edf12ff95b8c8e38d522fec1863ba9dc4a9389b3e5c2269c56f1f6e",
    );
    assert_data_commitment(
        primitives,
        917_504,
        "a78ded0248401ed06b346dec3da78a748ef422d4b9f3eef29c1db3f9f9fcefc4",
    );
    assert_spec_roots(roots_testing, TESTING_ROOT_ROWS);
    assert_spec_roots(roots_mainnet, MAINNET_ROOT_ROWS);
    assert_spec_chunk_proof(chunk_proofs);
    assert_spec_segment_proof(segment_proofs);
    assert_spec_chunk_key(primitives);
    assert_spec_chunk_leaves(primitives, roots_testing);
}

/// spec §10 printed chunk leaves. For `C = 1` the `data_root` is
/// `chunk_leaf(0, R_0)`. `n = 112` prints `R_3` and `chunk_leaf(3, R_3)`.
fn assert_spec_chunk_leaves(
    primitives: &VectorFile<PrimitiveCase>,
    roots_testing: &VectorFile<RootCase>,
) {
    for (data_size, chunk_leaf_hex) in [
        (
            1,
            "f2a0cb19ccdca6afbfac2fc7896e15749833407363fee574dbd09779fe6a1382",
        ),
        (
            32,
            "4cebbf84774b22e1852979cd98c5c905a07e6f9e99fe5d344824796c9a45bf8d",
        ),
    ] {
        let case = find_root(roots_testing, MOD251, data_size);
        assert_eq!(
            case.chunk_leaves,
            [chunk_leaf_hex],
            "spec §10 n = {data_size}"
        );
        assert_eq!(case.data_root, chunk_leaf_hex, "spec §10 n = {data_size}");
    }
    let printed_root = "0fabf06511a01ffd95a880593e0fb50e98ebd2e6983235914bb0a28aa85547c2";
    let printed_leaf = "c8c91cb1194dc6a01b5c021b06e3f376782ae1560db0d88b3080a1f35639a742";
    let case = find_root(roots_testing, MOD251, 112);
    assert_eq!(case.chunk_roots[3], printed_root, "spec §10 n = 112 R_3");
    assert_eq!(case.chunk_leaves[3], printed_leaf, "spec §10 n = 112 L_3");
    assert!(
        primitives.cases.iter().any(|primitive| matches!(
            primitive,
            PrimitiveCase::ChunkLeaf { chunk_index: 3, chunk_root, hash }
                if chunk_root == printed_root && hash == printed_leaf
        )),
        "spec §10 chunk_leaf(3, R_3) primitive"
    );
}

/// `(data_size, chunk_count, data_root, data_commitment)` from spec §10. mod251.
const TESTING_ROOT_ROWS: &[(u64, u32, &str, &str)] = &[
    (
        1,
        1,
        "f2a0cb19ccdca6afbfac2fc7896e15749833407363fee574dbd09779fe6a1382",
        "fe1e836ac9a2462f1165f1dffd55281f6b835bed57692a6ba605f1c573cfa679",
    ),
    (
        8,
        1,
        "7892def72f21fd1a39871622c80693a8182b488a2f79b419d91bc33512e26b2c",
        "d5dfed24f995792ff09f38d684c71f3a95f7d58f85552948d10db8b4a10b6fd4",
    ),
    (
        9,
        1,
        "64f7d0c3a015bad3bd0b3e04b83e4cfb80054edbeaf36bef7d791a677c346e6e",
        "06b9ce11cff4f92e38466cc26f076b2195f5c04260552d2651393e5ffd604036",
    ),
    (
        32,
        1,
        "4cebbf84774b22e1852979cd98c5c905a07e6f9e99fe5d344824796c9a45bf8d",
        "69a78b2153f6e91a3e66f8176d6334f273510355a1ee5e94933588c1505b5be2",
    ),
    (
        33,
        2,
        "92e460157dc6ff6b6932a47d88072910ebf513dc7936158f800cdc15c508be2d",
        "0e32792f72d73cfa263ab6c5dfdec20018f994c1bd439f486c4cb9c128465912",
    ),
    (
        112,
        4,
        "fbe819b8e5a6a056cfd8d4b8243d5c5c6693afea2912bab29f2f7de68729e29b",
        "2ba72399460db7c48c4e4615280d5b70cbe932640cb549ac2f10fe55aa4f1e05",
    ),
    (
        157,
        5,
        "5dde742c538c840a0ed31633c454aa9a0a007b8d58d3109eb0cf099ba583a903",
        "7e6fe027aaa70f9d22ad518fd42a8fd9d97e649f2772f6c9996392f75a91f885",
    ),
];

/// `(data_size, chunk_count, data_root, data_commitment)` from spec §10. mod251.
const MAINNET_ROOT_ROWS: &[(u64, u32, &str, &str)] = &[
    (
        1,
        1,
        "7232f1b5d5fa7d49cc2ea4ebf5399bc9f4ca5282d5127295dcc9b40d309e700b",
        "80cdbef8e8f5fd198597b71b82c620446026da22b16b31af390bfbdfc12ae1be",
    ),
    (
        4_095,
        1,
        "ed96c8f7d57d511c8e617b3de0398fc27ee58d7123cefc8029f0a1ac44127328",
        "e81c93cfc9d0f79879c83040b3a941fbb3e8aa9013694507ec20b548c7e4e6c9",
    ),
    (
        4_096,
        1,
        "348af6752f79447afc7328d6a3f7c16a5a1117bfac1a45f4eba2ccd346d4a1b8",
        "1102e429ac735a2e14862366d910b49a1a3ea0980ee9945453bfd8f190249e4d",
    ),
    (
        4_097,
        1,
        "ced9b1beb0e51841ad80ab8bc7d2e494655d4bb0f8443b0249d886c095f2caf0",
        "5d9844ccb285f0e8a4b4f2012d54f4aa32daf1a3cce1e5a3e2ede14992f6c8c4",
    ),
    (
        262_143,
        1,
        "c843ec0da8fa1c48315f51fdc55dae90e48a9663cbd879448bcc0648ba7f3d22",
        "1f5a47b9fb23910a0ce1344e9b7c643c7c605ec6a54a29004ae0bceb851f1366",
    ),
    (
        262_144,
        1,
        "d775a5ca8d6b94197bfa1217233194c3edbba1984c8571383947228a6fd0c3ef",
        "700064c0b96561131e090315d2f4bfcb2658e14935a6f179116103ce3517d054",
    ),
    (
        262_145,
        2,
        "9129ad6cb023e604714a761d3a3a768cfec298e546f2adbd104dfd4eb561da0b",
        "3a089acbceda165f29756272929c07c80cb098af61aaa895ae9b9cab4e753534",
    ),
    (
        917_504,
        4,
        "bae320586048e4ae1bae0348fd6a584e81592fbf7c511a6dead603c12ed0e5b6",
        "e24227c2d2c2e9718a3ed22b5f1eb27e8ef25865b979cca3f0ffc03804a2caa8",
    ),
    (
        1_310_720,
        5,
        "ce139d506bd3d9486a2bad5f5a3dd44465d6aa00a0ceabbef60e1deb4552b71c",
        "5563822a608ed6e6e0b0b507c19ea60a191e96f663fa4204419d605347bea06a",
    ),
];

fn assert_spec_roots(file: &VectorFile<RootCase>, rows: &[(u64, u32, &str, &str)]) {
    for &(data_size, chunk_count, root, commitment) in rows {
        let case = find_root(file, MOD251, data_size);
        assert_eq!(
            case.chunk_count, chunk_count,
            "spec §10 chunk count {data_size}"
        );
        assert_eq!(case.data_root, root, "spec §10 data_root {data_size}");
        assert_eq!(
            case.data_commitment, commitment,
            "spec §10 data_commitment {data_size}"
        );
    }
}

fn assert_spec_chunk_proof(file: &VectorFile<ChunkProofCase>) {
    let case = file
        .cases
        .iter()
        .find(|case| {
            case.data_size == 112 && case.chunk_index == 2 && case.geometry.chunk_size == 32
        })
        .expect("spec §10 chunk proof");
    let printed = concat!(
        "00000002",
        "7405ba8c3e47f4e6801ebe82f359b2ef77c686214b57faac553e185f5042edab",
        "c8c91cb1194dc6a01b5c021b06e3f376782ae1560db0d88b3080a1f35639a742",
        "8445631a02af313cade00989234d6428a931629717ccf00150dc4f1a9ee0f934",
    );
    assert_eq!(case.proof, printed, "spec §10 n=112 chunk proof");
    assert_eq!(
        case.data_commitment,
        "2ba72399460db7c48c4e4615280d5b70cbe932640cb549ac2f10fe55aa4f1e05"
    );
}

fn assert_spec_segment_proof(file: &VectorFile<SegmentProofCase>) {
    let case = file
        .cases
        .iter()
        .find(|case| {
            case.data_size == 112
                && case.chunk_index == 3
                && case.segment_index == 1
                && case.geometry.chunk_size == 32
        })
        .expect("spec §10 segment proof");
    let printed = concat!(
        "0001",
        "c1dceced98e1e13638fe98c89922d577e2f5ad926f608b2af90dbed4d6d5eb31",
        "a642b4f0d759254ca69923daf375b3b326ffed4f7290cc3fb9afa6ba4348cf10",
        "00000003",
        "0fabf06511a01ffd95a880593e0fb50e98ebd2e6983235914bb0a28aa85547c2",
        "9f8c81ac3e91b44a65b87932edbc26a21bc24deb532401f53e58e4aaa7cd3972",
        "8445631a02af313cade00989234d6428a931629717ccf00150dc4f1a9ee0f934",
    );
    assert_eq!(case.proof, printed, "spec §10 n=112 segment proof");
}

fn assert_spec_chunk_key(file: &VectorFile<PrimitiveCase>) {
    let Some(PrimitiveCase::ChunkKey {
        data_size,
        chunk_index,
        commitment,
        hash,
        ..
    }) = file
        .cases
        .iter()
        .find(|case| matches!(case, PrimitiveCase::ChunkKey { chunk_index: 3, .. }))
    else {
        panic!("spec §10 chunk_key");
    };
    assert_eq!(*data_size, 112);
    assert_eq!(*chunk_index, 3);
    assert_eq!(
        *commitment,
        "2ba72399460db7c48c4e4615280d5b70cbe932640cb549ac2f10fe55aa4f1e05"
    );
    assert_eq!(
        *hash,
        "6b0af64cce2dc3f09364703da84bb1b901e517a632b0e0759ee814bd2ee26ae1"
    );
}

fn assert_leaf(file: &VectorFile<PrimitiveCase>, data_size: u64, hash: &str) {
    let Some(PrimitiveCase::Leaf {
        pattern,
        hash: actual,
        ..
    }) = file.cases.iter().find(
        |case| matches!(case, PrimitiveCase::Leaf { data_size: size, .. } if *size == data_size),
    )
    else {
        panic!("spec §10 leaf {data_size}");
    };
    assert_eq!(pattern, MOD251);
    assert_eq!(actual, hash, "spec §10 leaf {data_size}");
}

fn assert_empty_heights(file: &VectorFile<PrimitiveCase>) {
    let heights: Vec<u32> = file
        .cases
        .iter()
        .filter_map(|case| match case {
            PrimitiveCase::Empty { empty_height, .. } => Some(*empty_height),
            _ => None,
        })
        .collect();
    let expected: Vec<u32> = (0..=MAX_SUBTREE_HEIGHT).collect();
    assert_eq!(
        heights, expected,
        "spec §10 pins empty(0) through empty(MAX_SUBTREE_HEIGHT)"
    );
}

fn assert_empty(file: &VectorFile<PrimitiveCase>, empty_height: u32, hash: &str) {
    let Some(PrimitiveCase::Empty { hash: actual, .. }) = file.cases.iter().find(
        |case| matches!(case, PrimitiveCase::Empty { empty_height: height, .. } if *height == empty_height),
    ) else {
        panic!("spec §10 empty {empty_height}");
    };
    assert_eq!(actual, hash, "spec §10 empty {empty_height}");
}

fn assert_data_commitment(file: &VectorFile<PrimitiveCase>, data_size: u64, hash: &str) {
    let Some(PrimitiveCase::DataCommitment {
        data_root,
        hash: actual,
        ..
    }) = file.cases.iter().find(
        |case| matches!(case, PrimitiveCase::DataCommitment { data_size: size, .. } if *size == data_size),
    ) else {
        panic!("spec §10 data_commitment {data_size}");
    };
    assert_eq!(*data_root, "11".repeat(HASH_SIZE), "spec §10 fixed root");
    assert_eq!(actual, hash, "spec §10 data_commitment {data_size}");
}

fn find_root<'a>(file: &'a VectorFile<RootCase>, pattern: &str, data_size: u64) -> &'a RootCase {
    file.cases
        .iter()
        .find(|case| case.pattern == pattern && case.data_size == data_size)
        .unwrap_or_else(|| panic!("missing root {pattern} {data_size}"))
}

fn check_primitives(file: &VectorFile<PrimitiveCase>) {
    assert_empty_heights(file);
    for case in &file.cases {
        match case {
            PrimitiveCase::Leaf {
                pattern,
                data_size,
                hash,
            } => {
                let bytes = data_bytes(pattern, *data_size);
                assert_eq!(hex_of(leaf(&bytes).as_bytes()), *hash, "leaf {data_size}");
            }
            PrimitiveCase::Node { left, right, hash } => {
                let left_hash = leaf(&data_bytes(&left.pattern, left.data_size));
                let right_hash = leaf(&data_bytes(&right.pattern, right.data_size));
                assert_eq!(
                    hex_of(node(&left_hash, &right_hash).as_bytes()),
                    *hash,
                    "node"
                );
            }
            PrimitiveCase::DataCommitment {
                data_root,
                data_size,
                geometry,
                hash,
            } => {
                let geometry = geometry_of(geometry);
                let data_root = DataRoot::from(decode_hash(data_root));
                assert_eq!(
                    hex_of(data_commitment(&geometry, &data_root, *data_size).as_bytes()),
                    *hash,
                    "data_commitment {data_size}"
                );
            }
            PrimitiveCase::Empty { empty_height, hash } => {
                assert_eq!(
                    hex_of(empty_at_height(*empty_height).as_bytes()),
                    *hash,
                    "empty {empty_height}"
                );
            }
            PrimitiveCase::ChunkKey {
                pattern,
                data_size,
                geometry,
                chunk_index,
                commitment,
                hash,
            } => {
                let geometry = geometry_of(geometry);
                let data = data_bytes(pattern, *data_size);
                let tree = DataTree::from_bytes(geometry, &data)
                    .unwrap_or_else(|err| panic!("chunk_key tree: {err}"));
                assert_eq!(hex_of(tree.data_commitment().as_bytes()), *commitment);
                // `2^24` is a hash input. It is not an index in the 112-byte tree (spec §3, §10).
                let key = chunk_key(&tree.data_commitment(), *chunk_index);
                assert_eq!(hex_of(key.as_bytes()), *hash, "chunk_key {chunk_index}");
            }
            PrimitiveCase::ChunkLeaf {
                chunk_index,
                chunk_root,
                hash,
            } => {
                let root = NodeHash::from(decode_hash(chunk_root));
                assert_eq!(
                    hex_of(chunk_leaf(*chunk_index, &root).as_bytes()),
                    *hash,
                    "chunk_leaf {chunk_index}"
                );
            }
        }
    }
}

fn check_roots(file: &VectorFile<RootCase>) {
    let geometry = file.geometry.as_ref().expect("root file has a geometry");
    let groups = group_uploads(&file.cases, |case| {
        UploadKey::new(geometry, &case.pattern, case.data_size)
    });
    for (key, cases) in groups {
        let (_data, tree) = build_upload_with_bytes(&key);
        for case in cases {
            let label = format!("{} {}", case.pattern, case.data_size);
            assert_eq!(tree.chunk_count(), case.chunk_count, "{label}");
            assert_eq!(
                hex_of(tree.data_root().as_bytes()),
                case.data_root,
                "{label}"
            );
            assert_eq!(
                hex_of(tree.data_commitment().as_bytes()),
                case.data_commitment,
                "{label}"
            );
            assert_eq!(
                case.chunk_roots.len(),
                usize::try_from(case.chunk_count).unwrap(),
                "{label}"
            );
            assert_eq!(case.chunk_leaves.len(), case.chunk_roots.len(), "{label}");
            for (chunk_index, (expected_root, expected_leaf)) in
                case.chunk_roots.iter().zip(&case.chunk_leaves).enumerate()
            {
                let chunk_index = u32::try_from(chunk_index).expect("chunk index fits");
                // spec §4: layer 0 holds `chunk_leaf(c, R_c)`. The stored leaf
                // binds the file's chunk root without hashing the chunk again.
                // `tests/integration/spec_reference.rs` re-derives each root from the bytes.
                let root = NodeHash::from(decode_hash(expected_root));
                let stored_leaf = tree
                    .chunk_leaf(chunk_index)
                    .unwrap_or_else(|err| panic!("{label}: {err}"));
                assert_eq!(
                    stored_leaf,
                    chunk_leaf(chunk_index, &root),
                    "{label} chunk root {chunk_index}"
                );
                assert_eq!(
                    hex_of(stored_leaf.as_bytes()),
                    *expected_leaf,
                    "{label} chunk leaf {chunk_index}"
                );
            }
        }
    }
}

fn check_ingress(file: &VectorFile<IngressCase>) {
    for case in &file.cases {
        let geometry = geometry_of(&case.geometry);
        let data = data_bytes(&case.pattern, case.data_size);
        let tree = DataTree::from_bytes(geometry, &data).expect("ingress vector data tree");
        let commitment = tree.data_commitment();
        assert_eq!(
            commitment.as_bytes(),
            &decode_hash(&case.data_commitment),
            "ingress commitment"
        );
        let signer_bytes = decode_hex(&case.signer, "ingress signer");
        let signer = <[u8; 20]>::try_from(signer_bytes.as_slice()).expect("signer is 20 bytes");
        let chunk_roots: Vec<NodeHash> = (case.chunk_start..case.chunk_end)
            .map(|chunk_index| {
                let chunk = chunk_slice(&geometry, &data, case.data_size, chunk_index);
                signer_chunk_root(&geometry, &signer, chunk).expect("vector chunk fits one chunk")
            })
            .collect();
        assert_eq!(
            chunk_roots
                .iter()
                .map(|root| hex_of(root.as_bytes()))
                .collect::<Vec<_>>(),
            case.signer_chunk_roots
        );
        // Both ranges are `[0, 2)`, so the range root is one node (spec §10).
        let [first_root, second_root] = chunk_roots[..] else {
            panic!("the ingress vectors have two chunks");
        };
        let range_root = ingress_node(
            &ingress_chunk_leaf(0, &first_root),
            &ingress_chunk_leaf(1, &second_root),
        );
        assert_eq!(hex_of(range_root.as_bytes()), case.range_root);

        let mut builder = IngressTreeBuilder::new(
            geometry,
            commitment,
            case.data_size,
            signer,
            case.chunk_start,
            case.chunk_end,
        )
        .expect("ingress vector builder");
        for chunk_index in case.chunk_start..case.chunk_end {
            builder
                .push_chunk(chunk_slice(&geometry, &data, case.data_size, chunk_index))
                .expect("ingress vector chunk");
        }
        assert_eq!(
            builder
                .finish()
                .expect("complete ingress vector")
                .as_bytes(),
            &decode_hash(&case.ingress_root)
        );
    }
}

fn check_chunk_proofs(file: &VectorFile<ChunkProofCase>) {
    let groups = group_uploads(&file.cases, |case| {
        UploadKey::new(&case.geometry, &case.pattern, case.data_size)
    });
    for (key, cases) in groups {
        let geometry = key.geometry();
        let (data, tree) = build_upload_with_bytes(&key);
        for case in cases {
            let label = format!("chunk {} {}", case.data_size, case.chunk_index);
            assert_eq!(case.pattern, MOD251, "{label}");
            assert_eq!(tree.chunk_count(), case.chunk_count, "{label}");
            assert_eq!(
                depth(case.chunk_index, case.chunk_count),
                Some(case.depth),
                "{label}"
            );
            // spec §5 `rightmost_chunk(n) = C − 1`, computed from `n`.
            assert_eq!(
                case.size_proof,
                case.chunk_index == tree.chunk_count() - 1,
                "{label} size_proof"
            );
            assert_eq!(
                hex_of(tree.data_commitment().as_bytes()),
                case.data_commitment,
                "{label}"
            );
            let proof = tree
                .chunk_proof(case.chunk_index)
                .unwrap_or_else(|err| panic!("{label}: {err}"));
            assert_eq!(hex_of(&proof), case.proof, "{label}");
            let chunk = chunk_slice(&geometry, &data, case.data_size, case.chunk_index);
            verify_chunk(
                &geometry,
                &tree.data_commitment(),
                case.data_size,
                case.chunk_index,
                chunk,
                &proof,
            )
            .unwrap_or_else(|err| panic!("{label}: {err}"));
        }
    }
}

fn check_segment_proofs(file: &VectorFile<SegmentProofCase>) {
    let (mixed, honest): (Vec<&SegmentProofCase>, Vec<&SegmentProofCase>) = file
        .cases
        .iter()
        .partition(|case| case.replaced_leaf.is_some());
    assert_eq!(honest.len() + mixed.len(), SEGMENT_PROOF_CASES);
    check_mixed_leaf_accepts(&mixed);
    let groups = group_segment_proofs(&honest);
    for (key, cases) in groups {
        let geometry = key.geometry();
        let (data, tree) = build_upload_with_bytes(&key);
        for case in cases {
            let label = format!(
                "segment {} chunk {} segment {}",
                case.data_size, case.chunk_index, case.segment_index
            );
            assert_eq!(case.pattern, MOD251, "{label}");
            assert_eq!(tree.chunk_count(), case.chunk_count, "{label}");
            assert_eq!(
                hex_of(tree.data_commitment().as_bytes()),
                case.data_commitment,
                "{label}"
            );
            let segment_length = geometry
                .segment_len(case.data_size, case.chunk_index, case.segment_index)
                .unwrap_or_else(|err| panic!("{label}: {err}"));
            assert_eq!(segment_length, case.segment_length, "{label}");
            assert_eq!(
                case.size_proof,
                (case.chunk_index, case.segment_index)
                    == rightmost_segment(&geometry, case.data_size),
                "{label} size_proof"
            );
            let chunk = chunk_slice(&geometry, &data, case.data_size, case.chunk_index);
            let proof = tree
                .segment_proof(case.chunk_index, case.segment_index, chunk)
                .unwrap_or_else(|err| panic!("{label}: {err}"));
            assert_eq!(hex_of(&proof), case.proof, "{label}");
            let segment = segment_slice(
                &geometry,
                &data,
                case.data_size,
                case.chunk_index,
                case.segment_index,
            );
            verify_segment(
                &geometry,
                &tree.data_commitment(),
                case.data_size,
                case.chunk_index,
                case.segment_index,
                segment,
                &proof,
            )
            .unwrap_or_else(|err| panic!("{label}: {err}"));
        }
    }
}

fn check_segment_range_proofs(file: &VectorFile<SegmentRangeProofCase>) {
    let geometry = geometry_of(file.geometry.as_ref().expect("range vectors have geometry"));
    for case in &file.cases {
        let label = format!(
            "segment range {} first {} count {}",
            case.data_size, case.first_segment, case.segment_count
        );
        assert_eq!(case.pattern, MOD251, "{label}");
        let data = data_bytes(&case.pattern, case.data_size);
        let tree = DataTree::from_bytes(geometry, &data).unwrap();
        assert_eq!(
            hex_of(tree.data_commitment().as_bytes()),
            case.data_commitment,
            "{label}"
        );
        let proof = tree
            .segment_range_proof(
                case.first_segment,
                case.segment_count,
                chunk_slice(
                    &geometry,
                    &data,
                    case.data_size,
                    u32::try_from(case.first_segment / u64::from(geometry.segments_per_chunk()))
                        .unwrap(),
                ),
                chunk_slice(
                    &geometry,
                    &data,
                    case.data_size,
                    u32::try_from(
                        (case.first_segment + case.segment_count - 1)
                            / u64::from(geometry.segments_per_chunk()),
                    )
                    .unwrap(),
                ),
            )
            .unwrap();
        assert_eq!(hex_of(&proof), case.proof, "{label}");
        let start = usize::try_from(case.first_segment * geometry.segment_size()).unwrap();
        let end =
            usize::try_from((case.first_segment + case.segment_count) * geometry.segment_size())
                .unwrap()
                .min(data.len());
        let bytes = &data[start..end];
        assert_eq!(u64::try_from(bytes.len()).unwrap(), case.byte_length);
        verify_segment_range(
            &geometry,
            &tree.data_commitment(),
            case.data_size,
            case.first_segment,
            bytes,
            &proof,
        )
        .unwrap_or_else(|err| panic!("{label}: {err}"));
    }
}

fn check_segment_range_negative(file: &VectorFile<SegmentRangeNegativeCase>) {
    let geometry = geometry_of(file.geometry.as_ref().expect("range vectors have geometry"));
    let expected_names: Vec<String> = (0..5)
        .map(|index| format!("range_flip_bit_0_of_boundary_sibling_{index}"))
        .chain(
            [
                "range_other_first_chunk_index",
                "range_other_first_chunk_root",
                "range_proof_one_hash_too_long",
                "range_proof_one_hash_too_short",
                "range_wrong_first_segment",
                "range_bytes_one_segment_shorter",
                "range_bytes_one_segment_longer",
            ]
            .into_iter()
            .map(ToString::to_string),
        )
        .collect();
    assert_eq!(
        file.cases
            .iter()
            .map(|case| case.name.clone())
            .collect::<Vec<_>>(),
        expected_names
    );

    for case in &file.cases {
        let data = data_bytes(&case.pattern, case.data_size);
        let tree = DataTree::from_bytes(geometry, &data).unwrap();
        assert_eq!(
            hex_of(tree.data_commitment().as_bytes()),
            case.data_commitment,
            "{}",
            case.name
        );
        let per_chunk = u64::from(geometry.segments_per_chunk());
        let first_chunk = u32::try_from(case.proof_first_segment / per_chunk).unwrap();
        let last_chunk =
            u32::try_from((case.proof_first_segment + case.proof_segment_count - 1) / per_chunk)
                .unwrap();
        let mut proof = tree
            .segment_range_proof(
                case.proof_first_segment,
                case.proof_segment_count,
                chunk_slice(&geometry, &data, case.data_size, first_chunk),
                chunk_slice(&geometry, &data, case.data_size, last_chunk),
            )
            .unwrap()
            .into_bytes();
        match case.mutation {
            SegmentRangeMutation::FlipBoundaryBit0 => {
                let sibling_index = usize::try_from(case.sibling_index.expect("sibling index"))
                    .expect("sibling index fits");
                // Three in-chunk siblings, two chunk root items, two chunk-level siblings.
                let offset = if sibling_index < 3 {
                    sibling_index * HASH_SIZE
                } else {
                    sibling_index * HASH_SIZE + 2 * CHUNK_ROOT_ITEM_SIZE
                };
                proof[offset] ^= 1;
            }
            // The first chunk root item follows three in-chunk siblings.
            SegmentRangeMutation::FlipFirstChunkIndexBit0 => {
                proof[3 * HASH_SIZE + CHUNK_INDEX_SIZE - 1] ^= 1;
            }
            SegmentRangeMutation::FlipFirstChunkRootBit0 => {
                proof[3 * HASH_SIZE + CHUNK_INDEX_SIZE] ^= 1;
            }
            SegmentRangeMutation::AppendOneZeroHash => {
                proof.extend_from_slice(&[0_u8; HASH_SIZE]);
            }
            SegmentRangeMutation::DropOneBoundaryHash => {
                assert!(proof.len() >= 2 * HASH_SIZE);
                proof.drain(..HASH_SIZE);
            }
            SegmentRangeMutation::WrongFirstSegment
            | SegmentRangeMutation::BytesOneSegmentLonger
            | SegmentRangeMutation::BytesOneSegmentShorter => {}
        }
        assert_eq!(hex_of(&proof), case.proof, "{}", case.name);

        let start = usize::try_from(case.proof_first_segment * geometry.segment_size()).unwrap();
        let end = usize::try_from(
            (case.proof_first_segment + case.byte_segment_count) * geometry.segment_size(),
        )
        .unwrap()
        .min(data.len());
        let bytes = &data[start..end];
        match verify_segment_range(
            &geometry,
            &tree.data_commitment(),
            case.data_size,
            case.first_segment,
            bytes,
            &proof,
        ) {
            Ok(()) => panic!("{} verified, expected {}", case.name, case.expected_error),
            Err(err) => assert_eq!(error_kind(&err), case.expected_error, "{}", case.name),
        }
    }
}

fn check_multi_segment(file: &VectorFile<MultiSegmentCase>) {
    let geometry_json = file
        .geometry
        .as_ref()
        .expect("multi-segment file has a geometry");
    let geometry = geometry_of(geometry_json);
    let data_size = half_past_three_chunks(&geometry);
    let shapes = multi_segment_shapes(&geometry, data_size);
    assert_eq!(file.cases.len(), shapes.len());
    assert_eq!(shapes.len(), MULTI_SEGMENT_CASES);

    let groups = group_uploads(&file.cases, |case| {
        UploadKey::new(geometry_json, &case.pattern, case.data_size)
    });
    assert_eq!(groups.len(), 1, "the multi-segment cases share one upload");
    for (key, cases) in groups {
        let (data, tree) = build_upload_with_bytes(&key);
        assert_eq!(cases.len(), shapes.len());
        for (case, shape) in cases.iter().zip(&shapes) {
            check_one_multi_segment(&geometry, data_size, &data, &tree, case, shape);
        }
    }
}

/// spec §4: 3.5 mainnet chunks. The last chunk is partial.
fn half_past_three_chunks(geometry: &Geometry) -> u64 {
    let chunk_size = geometry.chunk_size();
    let data_size = 3 * chunk_size + chunk_size / 2;
    assert_eq!(data_size, 917_504, "spec §4");
    let chunk_count = geometry.chunk_count(data_size).expect("data size in range");
    assert_eq!(chunk_count, 4, "spec §4");
    let last_chunk_index = chunk_count - 1;
    let last_chunk_length = geometry
        .chunk_len(data_size, last_chunk_index)
        .expect("last chunk in range");
    assert!(last_chunk_length < chunk_size, "the last chunk is partial");
    data_size
}

/// The six spec §10 shapes, in generator order.
fn multi_segment_shapes(geometry: &Geometry, data_size: u64) -> Vec<Vec<(u32, Vec<u32>)>> {
    assert_eq!(
        geometry.segments_per_chunk(),
        64,
        "spec §10: m = 64 is every segment of one mainnet chunk"
    );
    let chunk_count = geometry.chunk_count(data_size).expect("data size in range");
    let last_chunk_index = chunk_count - 1;
    let mut shapes = Vec::new();
    // Chunk 0 is full. m = 1, 2, 4, and 64 are its first m segments.
    for segment_count in [1_u32, 2, 4, geometry.segments_per_chunk()] {
        let segments: Vec<u32> = (0..segment_count).collect();
        shapes.push(vec![(0, segments)]);
    }
    // Half of the last chunk holds bytes (spec §4). The next segment is empty.
    let first_empty_segment = geometry.segments_per_chunk() / 2;
    let last_full_segment = first_empty_segment - 1;
    assert_eq!(
        first_empty_segment,
        last_full_segment + 1,
        "the pair is adjacent"
    );
    shapes.push(vec![(
        last_chunk_index,
        vec![last_full_segment, first_empty_segment],
    )]);
    shapes.push(vec![
        (last_chunk_index - 1, vec![0]),
        (last_chunk_index, vec![0]),
    ]);
    assert!(
        shapes.iter().any(|shape| shape
            .iter()
            .any(|(chunk_index, _)| *chunk_index == last_chunk_index)),
        "one case touches the last chunk"
    );
    shapes
}

fn check_one_multi_segment(
    geometry: &Geometry,
    data_size: u64,
    data: &[u8],
    tree: &DataTree,
    case: &MultiSegmentCase,
    shape: &[(u32, Vec<u32>)],
) {
    let label = format!("multi-segment {}", case.data_size);
    assert_eq!(case.pattern, MOD251, "{label}");
    assert_eq!(case.data_size, data_size, "{label}");
    assert_eq!(
        hex_of(tree.data_commitment().as_bytes()),
        case.data_commitment,
        "{label}"
    );
    assert_eq!(case.chunks.len(), shape.len(), "{label}");
    if case.chunks.len() == 2 {
        assert_ne!(
            case.chunks[0].chunk_proof, case.chunks[1].chunk_proof,
            "{label}: two chunks, two proofs"
        );
    }
    for (chunk, (chunk_index, segment_indexes)) in case.chunks.iter().zip(shape) {
        assert_eq!(chunk.chunk_index, *chunk_index, "{label}");
        let chunk_label = format!("{label} chunk {}", chunk.chunk_index);
        let chunk_proof = tree
            .chunk_proof(chunk.chunk_index)
            .unwrap_or_else(|err| panic!("{chunk_label}: {err}"));
        let stored_chunk_proof = decode_hex(&chunk.chunk_proof, &chunk_label);
        assert_eq!(stored_chunk_proof, chunk_proof, "{chunk_label}");
        let chunk_bytes = chunk_slice(geometry, data, case.data_size, chunk.chunk_index);
        let opened_root = verify_chunk_root(
            geometry,
            &tree.data_commitment(),
            case.data_size,
            chunk.chunk_index,
            &DataPath::from_untrusted_bytes(stored_chunk_proof.clone()),
        )
        .unwrap_or_else(|err| panic!("{chunk_label}: {err}"));
        assert_eq!(chunk.segments.len(), segment_indexes.len(), "{chunk_label}");
        for (segment, &segment_index) in chunk.segments.iter().zip(segment_indexes) {
            assert_eq!(segment.segment_index, segment_index, "{chunk_label}");
            let segment_label = format!("{chunk_label} segment {segment_index}");
            let segment_proof = tree
                .segment_proof(chunk.chunk_index, segment_index, chunk_bytes)
                .unwrap_or_else(|err| panic!("{segment_label}: {err}"));
            // spec §5: `be16(s)`, then the in-chunk siblings, then the chunk proof.
            let in_chunk_len = usize::try_from(geometry.height()).expect("height fits") * HASH_SIZE;
            let embedded = u16::try_from(segment_index)
                .expect("segment_index < segments_per_chunk <= 256, so it fits u16");
            assert_eq!(
                segment_proof.len(),
                SEGMENT_INDEX_LEN + in_chunk_len + chunk_proof.len(),
                "{segment_label}"
            );
            assert_eq!(
                &segment_proof[..SEGMENT_INDEX_LEN],
                embedded.to_be_bytes(),
                "{segment_label}"
            );
            let stored_siblings = decode_hex(&segment.in_chunk_siblings, &segment_label);
            assert_eq!(
                stored_siblings,
                segment_proof[SEGMENT_INDEX_LEN..SEGMENT_INDEX_LEN + in_chunk_len],
                "{segment_label}"
            );
            assert_eq!(
                &segment_proof[SEGMENT_INDEX_LEN + in_chunk_len..],
                chunk_proof.as_slice(),
                "{segment_label}"
            );
            let segment_bytes = segment_slice(
                geometry,
                data,
                case.data_size,
                chunk.chunk_index,
                segment_index,
            );
            verify_segment_in_chunk(
                geometry,
                &opened_root,
                case.data_size,
                chunk.chunk_index,
                segment_index,
                segment_bytes,
                &stored_siblings,
            )
            .unwrap_or_else(|err| panic!("{segment_label}: {err}"));
            let mut proof = embedded.to_be_bytes().to_vec();
            proof.extend_from_slice(&stored_siblings);
            proof.extend_from_slice(&stored_chunk_proof);
            verify_segment(
                geometry,
                &tree.data_commitment(),
                case.data_size,
                chunk.chunk_index,
                segment_index,
                segment_bytes,
                &proof,
            )
            .unwrap_or_else(|err| panic!("{segment_label}: {err}"));
        }
    }
}

fn check_negative(file: &VectorFile<NegativeCase>) {
    let names: Vec<String> = file.cases.iter().map(|case| case.name.clone()).collect();
    assert_eq!(names, negative_names());
    let file_geometry = file.geometry.as_ref().expect("negative file geometry");
    for case in &file.cases {
        let geometry = geometry_of(case.geometry.as_ref().unwrap_or(file_geometry));
        match case.mutation {
            Mutation::SegmentEqualsLeftAndRight => check_two_digest_segment(&geometry, case),
            Mutation::IndexOutOfRange | Mutation::DataSizeZero => check_range_case(&geometry, case),
            Mutation::ProofFromOtherChunk => check_other_index(&geometry, case),
            Mutation::ZeroPadSegment | Mutation::FlipSiblingBit0 => {
                check_segment_mutation(&geometry, case)
            }
            Mutation::HonestChunk
            | Mutation::AppendOneZeroHash
            | Mutation::DropLastHash
            | Mutation::EmptyProof
            | Mutation::DropLastChunkByte
            | Mutation::AppendZeroChunkByte => check_chunk_mutation(&geometry, case),
            Mutation::PinnedSiblingNotEmpty => check_pinned_sibling(&geometry, case),
            Mutation::BadEmptyLeaf => check_bad_empty_leaf(&geometry, case),
            Mutation::OtherChunkIndex | Mutation::OtherChunkRoot | Mutation::DropChunkIndex => {
                check_changed_chunk_root_item(&geometry, case)
            }
            Mutation::ChunkProofAtMovedIndex => check_chunk_proof_at_moved_index(&geometry, case),
            Mutation::RightmostProofOfClaimedSize => {
                check_rightmost_proof_of_claimed_size(&geometry, case)
            }
            Mutation::CommitmentOverChunkRoot => check_commitment_over_chunk_root(&geometry, case),
            Mutation::PaddingSlotAsRightmostSegment => check_padding_slot(&geometry, case),
        }
    }
}

fn check_range_case(geometry: &Geometry, case: &NegativeCase) {
    let tree = build_pattern(geometry, case);
    assert_eq!(
        hex_of(tree.data_commitment().as_bytes()),
        case.commitment,
        "{}",
        case.name
    );
    assert!(case.proof.is_empty(), "{}", case.name);
    expect_chunk_error(geometry, &tree.data_commitment(), case, &[], &[]);
}

fn check_chunk_mutation(geometry: &Geometry, case: &NegativeCase) {
    let (data, tree) = build_pattern_with_bytes(geometry, case);
    let chunk = chunk_slice(geometry, &data, case.source_data_size, case.chunk_index);
    let honest = tree
        .chunk_proof(case.chunk_index)
        .unwrap_or_else(|err| panic!("{}: {err}", case.name));
    let proof = mutate_chunk_proof(&honest, case.mutation);
    let bytes = mutate_chunk_bytes(chunk, case.mutation);
    assert_eq!(hex_of(&proof), case.proof, "{}", case.name);
    assert_eq!(
        hex_of(tree.data_commitment().as_bytes()),
        case.commitment,
        "{}",
        case.name
    );
    if let Some(rederived_hex) = &case.unanchored_commitment {
        // spec §6: the re-derived commitment passes. The anchored one does not.
        let rederived = data_commitment(geometry, &tree.data_root(), case.data_size);
        assert_eq!(
            hex_of(rederived.as_bytes()),
            *rederived_hex,
            "{}",
            case.name
        );
        verify_chunk(
            geometry,
            &rederived,
            case.data_size,
            case.chunk_index,
            &bytes,
            &proof,
        )
        .unwrap_or_else(|err| panic!("{} re-derived commitment: {err}", case.name));
    }
    expect_chunk_error(geometry, &tree.data_commitment(), case, &bytes, &proof);
}

fn check_other_index(geometry: &Geometry, case: &NegativeCase) {
    let (data, tree) = build_pattern_with_bytes(geometry, case);
    let proof_chunk_index = case.proof_chunk_index.expect("proof chunk index");
    let bytes = chunk_slice(geometry, &data, case.source_data_size, case.chunk_index).to_vec();
    let other = chunk_slice(geometry, &data, case.source_data_size, proof_chunk_index);
    assert_ne!(bytes.as_slice(), other, "{}", case.name);
    let proof = tree
        .chunk_proof(proof_chunk_index)
        .unwrap_or_else(|err| panic!("{}: {err}", case.name));
    assert_eq!(hex_of(&proof), case.proof, "{}", case.name);
    assert_eq!(
        hex_of(tree.data_commitment().as_bytes()),
        case.commitment,
        "{}",
        case.name
    );
    expect_chunk_error(geometry, &tree.data_commitment(), case, &bytes, &proof);
}

fn check_segment_mutation(geometry: &Geometry, case: &NegativeCase) {
    let (data, tree) = build_pattern_with_bytes(geometry, case);
    let segment_index = case.segment_index.expect("segment index");
    let chunk = chunk_slice(geometry, &data, case.source_data_size, case.chunk_index);
    let segment = segment_slice(
        geometry,
        &data,
        case.source_data_size,
        case.chunk_index,
        segment_index,
    );
    let honest = tree
        .segment_proof(case.chunk_index, segment_index, chunk)
        .unwrap_or_else(|err| panic!("{}: {err}", case.name));
    let (bytes, proof) = match case.mutation {
        Mutation::FlipSiblingBit0 => (
            segment.to_vec(),
            flip_sibling_bit_0(&honest, case.sibling_index.expect("sibling index")),
        ),
        Mutation::ZeroPadSegment => (zero_pad_segment(geometry, segment), honest.into_bytes()),
        Mutation::HonestChunk
        | Mutation::AppendOneZeroHash
        | Mutation::DropLastHash
        | Mutation::EmptyProof
        | Mutation::DropLastChunkByte
        | Mutation::AppendZeroChunkByte
        | Mutation::ProofFromOtherChunk
        | Mutation::IndexOutOfRange
        | Mutation::DataSizeZero
        | Mutation::SegmentEqualsLeftAndRight
        | Mutation::PinnedSiblingNotEmpty
        | Mutation::BadEmptyLeaf
        | Mutation::OtherChunkIndex
        | Mutation::OtherChunkRoot
        | Mutation::DropChunkIndex
        | Mutation::ChunkProofAtMovedIndex
        | Mutation::RightmostProofOfClaimedSize
        | Mutation::CommitmentOverChunkRoot
        | Mutation::PaddingSlotAsRightmostSegment => {
            panic!("{} is not a segment mutation", case.name)
        }
    };
    assert_eq!(hex_of(&proof), case.proof, "{}", case.name);
    assert_eq!(
        hex_of(tree.data_commitment().as_bytes()),
        case.commitment,
        "{}",
        case.name
    );
    expect_segment_error(geometry, &tree.data_commitment(), case, &bytes, &proof);
}

fn check_two_digest_segment(geometry: &Geometry, case: &NegativeCase) {
    let left = NodeHash::from(decode_hash(case.left.as_deref().expect("left")));
    let right = NodeHash::from(decode_hash(case.right.as_deref().expect("right")));
    let mut bytes = Vec::with_capacity(HASH_SIZE * 2);
    bytes.extend_from_slice(left.as_bytes());
    bytes.extend_from_slice(right.as_bytes());
    let leaf_hash = leaf(&bytes);
    let node_hash = node(&left, &right);
    // spec §3: the segment is a leaf. It is not the node of the two digests.
    assert_ne!(leaf_hash.as_bytes(), node_hash.as_bytes(), "{}", case.name);
    assert_eq!(
        hex_of(leaf_hash.as_bytes()),
        case.leaf_hash.as_deref().expect("leaf hash")
    );
    assert_eq!(
        hex_of(node_hash.as_bytes()),
        case.node_hash.as_deref().expect("node hash")
    );
    let data_size = u64::try_from(bytes.len()).expect("two digests fit");
    assert_eq!(data_size, TWO_DIGEST_SOURCE_DATA_SIZE, "{}", case.name);
    assert_eq!(case.source_data_size, data_size, "{}", case.name);
    assert_eq!(data_size, case.data_size, "{}", case.name);
    let mistaken = data_commitment(geometry, &DataRoot::from(*node_hash.as_bytes()), data_size);
    assert_eq!(
        hex_of(mistaken.as_bytes()),
        case.commitment,
        "{}",
        case.name
    );
    let tree = DataTree::from_bytes(*geometry, &bytes).expect("two digests are one chunk");
    // `h = 0` and `C = 1`: the segment proof is `be16(0) || be32(0) || R_0` (spec §5).
    let proof = tree
        .segment_proof(0, 0, &bytes)
        .expect("one segment of one chunk");
    let mut chunk_root_item = 0_u16.to_be_bytes().to_vec();
    chunk_root_item.extend_from_slice(&0_u32.to_be_bytes());
    chunk_root_item.extend_from_slice(leaf_hash.as_bytes());
    assert_eq!(proof.as_slice(), chunk_root_item);
    assert_eq!(hex_of(&proof), case.proof, "{}", case.name);
    verify_segment(
        geometry,
        &tree.data_commitment(),
        data_size,
        0,
        0,
        &bytes,
        &proof,
    )
    .unwrap_or_else(|err| panic!("{} honest leaf: {err}", case.name));
    expect_segment_error(geometry, &mistaken, case, &bytes, &proof);
}

fn expect_chunk_error(
    geometry: &Geometry,
    commitment: &DataCommitment,
    case: &NegativeCase,
    bytes: &[u8],
    proof: &[u8],
) {
    assert_eq!(case.check, Check::VerifyChunk, "{}", case.name);
    match verify_chunk(
        geometry,
        commitment,
        case.data_size,
        case.chunk_index,
        bytes,
        proof,
    ) {
        Ok(()) => panic!("{} verified, expected {}", case.name, case.expected_error),
        Err(err) => assert_eq!(error_kind(&err), case.expected_error, "{}", case.name),
    }
}

fn expect_segment_error(
    geometry: &Geometry,
    commitment: &DataCommitment,
    case: &NegativeCase,
    bytes: &[u8],
    proof: &[u8],
) {
    assert_eq!(case.check, Check::VerifySegment, "{}", case.name);
    let segment_index = case.segment_index.expect("segment index");
    match verify_segment(
        geometry,
        commitment,
        case.data_size,
        case.chunk_index,
        segment_index,
        bytes,
        proof,
    ) {
        Ok(()) => panic!("{} verified, expected {}", case.name, case.expected_error),
        Err(err) => assert_eq!(error_kind(&err), case.expected_error, "{}", case.name),
    }
}

fn mutate_chunk_proof(honest: &[u8], mutation: Mutation) -> Vec<u8> {
    match mutation {
        Mutation::AppendOneZeroHash => {
            // The length check rejects one extra hash (spec §5).
            let mut proof = honest.to_vec();
            proof.extend_from_slice(&[0_u8; HASH_SIZE]);
            proof
        }
        Mutation::DropLastHash => {
            assert!(
                honest.len() >= CHUNK_ROOT_ITEM_SIZE + HASH_SIZE,
                "one hash too short drops a sibling"
            );
            honest[..honest.len() - HASH_SIZE].to_vec()
        }
        Mutation::EmptyProof => {
            assert!(
                !honest.is_empty(),
                "empty proof is for a chunk count above 1"
            );
            Vec::new()
        }
        Mutation::HonestChunk | Mutation::DropLastChunkByte | Mutation::AppendZeroChunkByte => {
            honest.to_vec()
        }
        Mutation::ZeroPadSegment
        | Mutation::FlipSiblingBit0
        | Mutation::ProofFromOtherChunk
        | Mutation::IndexOutOfRange
        | Mutation::DataSizeZero
        | Mutation::SegmentEqualsLeftAndRight
        | Mutation::PinnedSiblingNotEmpty
        | Mutation::BadEmptyLeaf
        | Mutation::OtherChunkIndex
        | Mutation::OtherChunkRoot
        | Mutation::DropChunkIndex
        | Mutation::ChunkProofAtMovedIndex
        | Mutation::RightmostProofOfClaimedSize
        | Mutation::CommitmentOverChunkRoot
        | Mutation::PaddingSlotAsRightmostSegment => panic!("not a chunk-proof mutation"),
    }
}

fn mutate_chunk_bytes(chunk: &[u8], mutation: Mutation) -> Vec<u8> {
    match mutation {
        Mutation::DropLastChunkByte => {
            assert!(!chunk.is_empty(), "chunk length minus one");
            chunk[..chunk.len() - 1].to_vec()
        }
        Mutation::AppendZeroChunkByte => {
            let mut bytes = chunk.to_vec();
            bytes.push(0);
            bytes
        }
        Mutation::HonestChunk
        | Mutation::AppendOneZeroHash
        | Mutation::DropLastHash
        | Mutation::EmptyProof => chunk.to_vec(),
        Mutation::ZeroPadSegment
        | Mutation::FlipSiblingBit0
        | Mutation::ProofFromOtherChunk
        | Mutation::IndexOutOfRange
        | Mutation::DataSizeZero
        | Mutation::SegmentEqualsLeftAndRight
        | Mutation::PinnedSiblingNotEmpty
        | Mutation::BadEmptyLeaf
        | Mutation::OtherChunkIndex
        | Mutation::OtherChunkRoot
        | Mutation::DropChunkIndex
        | Mutation::ChunkProofAtMovedIndex
        | Mutation::RightmostProofOfClaimedSize
        | Mutation::CommitmentOverChunkRoot
        | Mutation::PaddingSlotAsRightmostSegment => panic!("not a chunk-byte mutation"),
    }
}

fn zero_pad_segment(geometry: &Geometry, segment: &[u8]) -> Vec<u8> {
    let segment_size = usize::try_from(geometry.segment_size()).expect("segment size fits");
    assert!(
        segment.len() < segment_size,
        "zero padding extends a short segment"
    );
    let mut bytes = segment.to_vec();
    bytes.resize(segment_size, 0);
    bytes
}

/// Bit 0 of the first byte of one sibling of a test-geometry segment proof
/// (spec §10). Siblings after the in-chunk ones follow the chunk root item.
fn flip_sibling_bit_0(honest: &[u8], sibling_index: u32) -> Vec<u8> {
    let mut proof = honest.to_vec();
    let item = chunk_root_item_offset(&Geometry::TESTING, Check::VerifySegment);
    let mut offset =
        SEGMENT_INDEX_LEN + usize::try_from(sibling_index).expect("sibling index fits") * HASH_SIZE;
    if offset >= item {
        offset += CHUNK_ROOT_ITEM_SIZE;
    }
    assert!(
        offset < proof.len(),
        "sibling {sibling_index} is in the proof"
    );
    proof[offset] ^= 1;
    proof
}

/// Byte offset of `be32(c) || R_c`. A segment proof has `be16(s)` and then the
/// in-chunk siblings before that item (spec §5).
fn chunk_root_item_offset(geometry: &Geometry, check: Check) -> usize {
    match check {
        Check::VerifyChunk => 0,
        Check::VerifySegment => {
            SEGMENT_INDEX_LEN + usize::try_from(geometry.height()).expect("height fits") * HASH_SIZE
        }
    }
}

fn build_pattern(geometry: &Geometry, case: &NegativeCase) -> DataTree {
    build_pattern_with_bytes(geometry, case).1
}

fn build_pattern_with_bytes(geometry: &Geometry, case: &NegativeCase) -> (Vec<u8>, DataTree) {
    let pattern = case
        .pattern
        .as_deref()
        .unwrap_or_else(|| panic!("{} has no pattern", case.name));
    let data = data_bytes(pattern, case.source_data_size);
    let tree =
        DataTree::from_bytes(*geometry, &data).unwrap_or_else(|err| panic!("{}: {err}", case.name));
    (data, tree)
}

fn group_uploads<'a, T>(
    cases: &'a [T],
    key_of: impl Fn(&T) -> UploadKey,
) -> BTreeMap<UploadKey, Vec<&'a T>> {
    let mut groups: BTreeMap<UploadKey, Vec<&'a T>> = BTreeMap::new();
    for case in cases {
        groups.entry(key_of(case)).or_default().push(case);
    }
    groups
}

fn build_upload_with_bytes(key: &UploadKey) -> (Vec<u8>, DataTree) {
    let data = data_bytes(&key.pattern, key.data_size);
    let tree = DataTree::from_bytes(key.geometry(), &data)
        .unwrap_or_else(|err| panic!("build {} {}: {err}", key.pattern, key.data_size));
    (data, tree)
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct UploadKey {
    chunk_size: u64,
    segments_per_chunk: u32,
    pattern: String,
    data_size: u64,
}

impl UploadKey {
    fn new(geometry: &GeometryJson, pattern: &str, data_size: u64) -> Self {
        Self {
            chunk_size: geometry.chunk_size,
            segments_per_chunk: geometry.segments_per_chunk,
            pattern: pattern.to_string(),
            data_size,
        }
    }

    fn geometry(&self) -> Geometry {
        Geometry::new(self.chunk_size, self.segments_per_chunk).expect("vector geometry is valid")
    }
}

fn data_bytes(pattern: &str, data_size: u64) -> Vec<u8> {
    let byte_length = usize::try_from(data_size).expect("data size fits usize");
    match pattern {
        MOD251 => {
            let mut data = Vec::with_capacity(byte_length);
            for byte_index in 0..byte_length {
                let reduced = byte_index % MOD251_MODULUS;
                data.push(u8::try_from(reduced).expect("mod 251 fits in a byte"));
            }
            data
        }
        ZEROS => vec![0; byte_length],
        _ => panic!("unknown data pattern {pattern}"),
    }
}

fn chunk_slice<'a>(
    geometry: &Geometry,
    data: &'a [u8],
    data_size: u64,
    chunk_index: u32,
) -> &'a [u8] {
    let chunk_size = usize::try_from(geometry.chunk_size()).expect("chunk size fits usize");
    let start = usize::try_from(chunk_index).expect("chunk index fits usize") * chunk_size;
    let chunk_length = usize::try_from(
        geometry
            .chunk_len(data_size, chunk_index)
            .unwrap_or_else(|err| panic!("chunk length: {err}")),
    )
    .expect("chunk length fits usize");
    &data[start..start + chunk_length]
}

fn segment_slice<'a>(
    geometry: &Geometry,
    data: &'a [u8],
    data_size: u64,
    chunk_index: u32,
    segment_index: u32,
) -> &'a [u8] {
    let segment_length = geometry
        .segment_len(data_size, chunk_index, segment_index)
        .unwrap_or_else(|err| panic!("segment length: {err}"));
    if segment_length == 0 {
        return &[];
    }
    let chunk_size = usize::try_from(geometry.chunk_size()).expect("chunk size fits usize");
    let segment_size = usize::try_from(geometry.segment_size()).expect("segment size fits usize");
    let start = usize::try_from(chunk_index).expect("chunk index fits") * chunk_size
        + usize::try_from(segment_index).expect("segment index fits") * segment_size;
    let segment_length = usize::try_from(segment_length).expect("segment length fits usize");
    &data[start..start + segment_length]
}

fn geometry_of(json: &GeometryJson) -> Geometry {
    Geometry::new(json.chunk_size, json.segments_per_chunk)
        .unwrap_or_else(|err| panic!("vector geometry: {err}"))
}

fn assert_same_geometry(json: &GeometryJson, geometry: Geometry) {
    assert_eq!(json.chunk_size, geometry.chunk_size());
    assert_eq!(json.segments_per_chunk, geometry.segments_per_chunk());
}

fn error_kind(err: &VerifyError) -> &'static str {
    match err {
        VerifyError::Size(SizeError::DataSizeOutOfRange { .. }) => "DataSizeOutOfRange",
        VerifyError::Size(SizeError::ChunkIndexOutOfRange { .. }) => "ChunkIndexOutOfRange",
        VerifyError::Size(SizeError::SegmentIndexOutOfRange { .. }) => "SegmentIndexOutOfRange",
        VerifyError::Size(SizeError::ChunkRangeOutOfRange { .. }) => "ChunkRangeOutOfRange",
        VerifyError::Size(SizeError::ChunkIndexOutsideRange { .. }) => "ChunkIndexOutsideRange",
        VerifyError::Size(SizeError::SegmentRangeOutOfRange { .. }) => "SegmentRangeOutOfRange",
        VerifyError::InvalidChunkLength { .. } => "InvalidChunkLength",
        VerifyError::InvalidSegmentLength { .. } => "InvalidSegmentLength",
        VerifyError::InvalidSegmentRangeLength { .. } => "InvalidSegmentRangeLength",
        VerifyError::InvalidProofLength { .. } => "InvalidProofLength",
        VerifyError::ChunkIndexMismatch { .. } => "ChunkIndexMismatch",
        VerifyError::SegmentIndexMismatch { .. } => "SegmentIndexMismatch",
        VerifyError::ChunkRootMismatch => "ChunkRootMismatch",
        VerifyError::ChunkPathCountMismatch { .. } => "ChunkPathCountMismatch",
        VerifyError::CommitmentMismatch => "CommitmentMismatch",
    }
}

fn hex_of(bytes: impl AsRef<[u8]>) -> String {
    hex::encode(bytes)
}

fn decode_hash(text: &str) -> [u8; HASH_SIZE] {
    let bytes = hex::decode(text).unwrap_or_else(|err| panic!("hex {text}: {err}"));
    <[u8; HASH_SIZE]>::try_from(bytes.as_slice()).expect("digest is 32 bytes")
}

fn decode_hex(text: &str, label: &str) -> Vec<u8> {
    hex::decode(text).unwrap_or_else(|err| panic!("{label}: hex: {err}"))
}

fn vector_dir() -> PathBuf {
    Path::new(
        &std::env::var_os("CARGO_MANIFEST_DIR")
            .expect("CARGO_MANIFEST_DIR is set by cargo test and nextest"),
    )
    .join("vectors")
}

fn read_json<T: for<'de> Deserialize<'de>>(file_name: &str) -> T {
    let path = vector_dir().join(file_name);
    let text =
        fs::read_to_string(&path).unwrap_or_else(|err| panic!("read {}: {err}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|err| panic!("parse {}: {err}", path.display()))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct VectorFile<T> {
    description: String,
    #[serde(default)]
    geometry: Option<GeometryJson>,
    cases: Vec<T>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GeometryJson {
    chunk_size: u64,
    segments_per_chunk: u32,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NotedLeafVector {
    value: String,
    size: u64,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum NotedTreeCase {
    Positive {
        name: String,
        leaves: Vec<NotedLeafVector>,
        root: String,
        proofs: Vec<NotedProofVector>,
    },
    Negative {
        name: String,
        leaves: Vec<NotedLeafVector>,
        root: String,
        leaf_index: usize,
        leaf_count: usize,
        proof: String,
        expected_error: String,
    },
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NotedProofVector {
    leaf_index: usize,
    value: String,
    start: u64,
    end: u64,
    proof: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TxRootCase {
    name: String,
    entries: Vec<TxRootEntryVector>,
    root: String,
    proofs: Vec<TxRootProofVector>,
    #[serde(default)]
    leaf_count: Option<u64>,
    #[serde(default)]
    expected_error: Option<String>,
    #[serde(default)]
    trusted_start: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TxRootEntryVector {
    ledger_id: u32,
    tx_id: String,
    data_root: String,
    data_size: u64,
    prefix_size: u64,
    metadata_format: u8,
    chunk_size: u64,
}

impl TxRootEntryVector {
    fn decode(&self) -> TxRootEntry {
        TxRootEntry {
            ledger_id: self.ledger_id,
            tx_id: decode_hash(&self.tx_id),
            data_root: decode_hash(&self.data_root),
            data_size: self.data_size,
            prefix_size: self.prefix_size,
            metadata_format: self.metadata_format,
            chunk_size: self.chunk_size,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TxRootProofVector {
    entry_index: usize,
    start: u64,
    end: u64,
    block_total_chunks: u64,
    proof: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LeafInput {
    pattern: String,
    data_size: u64,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum PrimitiveCase {
    Leaf {
        pattern: String,
        data_size: u64,
        hash: String,
    },
    Node {
        left: LeafInput,
        right: LeafInput,
        hash: String,
    },
    DataCommitment {
        data_root: String,
        data_size: u64,
        geometry: GeometryJson,
        hash: String,
    },
    Empty {
        empty_height: u32,
        hash: String,
    },
    ChunkKey {
        pattern: String,
        data_size: u64,
        geometry: GeometryJson,
        chunk_index: u32,
        commitment: String,
        hash: String,
    },
    ChunkLeaf {
        chunk_index: u32,
        chunk_root: String,
        hash: String,
    },
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RootCase {
    pattern: String,
    data_size: u64,
    chunk_count: u32,
    chunk_roots: Vec<String>,
    chunk_leaves: Vec<String>,
    data_root: String,
    data_commitment: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct IngressCase {
    geometry: GeometryJson,
    pattern: String,
    data_size: u64,
    signer: String,
    chunk_start: u32,
    chunk_end: u32,
    data_commitment: String,
    signer_chunk_roots: Vec<String>,
    range_root: String,
    ingress_root: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ChunkProofCase {
    geometry: GeometryJson,
    pattern: String,
    data_size: u64,
    chunk_index: u32,
    chunk_count: u32,
    depth: u32,
    data_commitment: String,
    proof: String,
    size_proof: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SegmentProofCase {
    geometry: GeometryJson,
    pattern: String,
    data_size: u64,
    chunk_index: u32,
    segment_index: u32,
    segment_length: u64,
    chunk_count: u32,
    data_commitment: String,
    proof: String,
    size_proof: bool,
    /// Set when leaf `leaf_index` is the stand-in hash instead of `empty(0)`.
    /// Honest segment proofs omit it (spec §5).
    #[serde(default)]
    replaced_leaf: Option<ReplacedLeaf>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SegmentRangeProofCase {
    pattern: String,
    data_size: u64,
    first_segment: u64,
    segment_count: u64,
    byte_length: u64,
    data_commitment: String,
    proof: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SegmentRangeNegativeCase {
    name: String,
    pattern: String,
    data_size: u64,
    first_segment: u64,
    proof_first_segment: u64,
    proof_segment_count: u64,
    byte_segment_count: u64,
    mutation: SegmentRangeMutation,
    #[serde(default)]
    sibling_index: Option<u32>,
    data_commitment: String,
    proof: String,
    expected_error: String,
}

#[derive(Debug, Deserialize, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum SegmentRangeMutation {
    FlipBoundaryBit0,
    FlipFirstChunkIndexBit0,
    FlipFirstChunkRootBit0,
    AppendOneZeroHash,
    DropOneBoundaryHash,
    WrongFirstSegment,
    BytesOneSegmentLonger,
    BytesOneSegmentShorter,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReplacedLeaf {
    leaf_index: u32,
    hash: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MultiSegmentCase {
    pattern: String,
    data_size: u64,
    data_commitment: String,
    chunks: Vec<MultiSegmentChunk>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MultiSegmentChunk {
    chunk_index: u32,
    chunk_proof: String,
    segments: Vec<MultiSegmentSegment>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MultiSegmentSegment {
    segment_index: u32,
    in_chunk_siblings: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NegativeCase {
    name: String,
    check: Check,
    #[serde(default)]
    geometry: Option<GeometryJson>,
    #[serde(default)]
    pattern: Option<String>,
    source_data_size: u64,
    data_size: u64,
    chunk_index: u32,
    #[serde(default)]
    segment_index: Option<u32>,
    mutation: Mutation,
    #[serde(default)]
    sibling_index: Option<u32>,
    #[serde(default)]
    proof_chunk_index: Option<u32>,
    #[serde(default)]
    left: Option<String>,
    #[serde(default)]
    right: Option<String>,
    #[serde(default)]
    leaf_hash: Option<String>,
    #[serde(default)]
    node_hash: Option<String>,
    commitment: String,
    #[serde(default)]
    unanchored_commitment: Option<String>,
    proof: String,
    expected_error: String,
}

#[derive(Debug, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Check {
    VerifyChunk,
    VerifySegment,
}

#[derive(Debug, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Mutation {
    HonestChunk,
    AppendOneZeroHash,
    DropLastHash,
    EmptyProof,
    DropLastChunkByte,
    AppendZeroChunkByte,
    ZeroPadSegment,
    FlipSiblingBit0,
    ProofFromOtherChunk,
    IndexOutOfRange,
    DataSizeZero,
    SegmentEqualsLeftAndRight,
    /// One in-chunk sibling that the pin requires to be `empty(ℓ)` is the stand-in hash.
    /// `sibling_index` is the level (spec §5).
    PinnedSiblingNotEmpty,
    /// Leaf `segments_per_chunk - 1` is the stand-in hash. Test geometry, `n = 20` (spec §5).
    BadEmptyLeaf,
    /// `be32(c)` in the proof is 1. The claim stays chunk 0 (spec §5).
    OtherChunkIndex,
    /// `R_c` in the proof is the stand-in hash (spec §5).
    OtherChunkRoot,
    /// The proof has no `be32(c)`. A chunk proof is then a multiple of 32.
    /// A segment proof is then 2 more than a multiple of 32 (spec §5).
    DropChunkIndex,
    /// Chunk `proof_chunk_index`'s bytes, root and siblings shown as chunk `chunk_index`
    /// of the claimed size, against the re-derived commitment (spec §6).
    ChunkProofAtMovedIndex,
    /// The claimed upload's honest rightmost proof against the source root (spec §9).
    RightmostProofOfClaimedSize,
    /// One-chunk proof against a commitment built from `R_0` (spec §4).
    CommitmentOverChunkRoot,
    /// The source siblings of a padding slot as the claimed rightmost data segment (spec §9).
    PaddingSlotAsRightmostSegment,
}

fn group_segment_proofs<'a>(
    cases: &[&'a SegmentProofCase],
) -> BTreeMap<UploadKey, Vec<&'a SegmentProofCase>> {
    let mut groups: BTreeMap<UploadKey, Vec<&'a SegmentProofCase>> = BTreeMap::new();
    for case in cases {
        groups
            .entry(UploadKey::new(
                &case.geometry,
                &case.pattern,
                case.data_size,
            ))
            .or_default()
            .push(*case);
    }
    groups
}

/// spec §5: segments 0 and 1 verify under the commitment whose leaf 3 is the stand-in.
fn check_mixed_leaf_accepts(cases: &[&SegmentProofCase]) {
    assert_eq!(cases.len(), 2, "segments 0 and 1 of n = 20");
    let geometry = Geometry::TESTING;
    let stand_in = stand_in_hash();
    assert_ne!(stand_in, empty_at_height(0), "the stand-in is not empty(0)");
    let mut commitments = Vec::new();
    for (expected_segment, case) in [0_u32, 1].into_iter().zip(cases) {
        let label = format!("mixed leaf segment {expected_segment}");
        assert_eq!(case.segment_index, expected_segment, "{label}");
        assert_eq!(case.data_size, MIXED_LEAF_DATA_SIZE, "{label}");
        assert_eq!(case.chunk_index, 0, "{label}");
        assert_eq!(case.chunk_count, 1, "{label}");
        assert_eq!(case.pattern, MOD251, "{label}");
        assert_same_geometry(&case.geometry, geometry);
        let replaced = case.replaced_leaf.as_ref().expect("replaced leaf");
        assert_eq!(replaced.leaf_index, 3, "spec §5: leaf 3");
        assert_eq!(replaced.leaf_index, geometry.segments_per_chunk() - 1);
        assert_eq!(replaced.hash, hex_of(stand_in.as_bytes()), "{label}");
        let (commitment, proof, segment) = mixed_leaf_inputs(&geometry, expected_segment);
        assert_eq!(
            hex_of(commitment.as_bytes()),
            case.data_commitment,
            "{label}"
        );
        assert_eq!(hex_of(&proof), case.proof, "{label}");
        assert_eq!(
            u64::try_from(segment.len()).unwrap(),
            case.segment_length,
            "{label}"
        );
        verify_segment(
            &geometry,
            &commitment,
            MIXED_LEAF_DATA_SIZE,
            0,
            expected_segment,
            &segment,
            &proof,
        )
        .unwrap_or_else(|err| panic!("{label}: {err}"));
        commitments.push(case.data_commitment.clone());
    }
    assert_eq!(commitments[0], commitments[1], "one malicious commitment");
}

fn check_pinned_sibling(geometry: &Geometry, case: &NegativeCase) {
    assert_same_geometry_value(geometry, Geometry::TESTING, &case.name);
    let level = case.sibling_index.expect("pinned level");
    let segment_index = case.segment_index.expect("segment index");
    assert_eq!(segment_index, 0, "{}", case.name);
    let (data, tree) = build_pattern_with_bytes(geometry, case);
    assert!(
        case.chunk_index >= 1 && case.chunk_index == tree.chunk_count() - 1,
        "{}: the malformed chunk is the last of more than one",
        case.name
    );
    let chunk = chunk_slice(geometry, &data, case.data_size, case.chunk_index);
    let segment = segment_slice(
        geometry,
        &data,
        case.data_size,
        case.chunk_index,
        segment_index,
    );
    let mut proof = tree
        .segment_proof(case.chunk_index, segment_index, chunk)
        .unwrap_or_else(|err| panic!("{}: {err}", case.name))
        .into_bytes();
    let data_segments = data_segment_count(geometry, case.data_size, case.chunk_index);
    assert_eq!(
        sibling_start(segment_index, level),
        data_segments,
        "{}: the pin boundary is start = s",
        case.name
    );
    assert_eq!(
        sibling_hash(&proof, level),
        empty_at_height(level),
        "{}: the honest sibling is empty({level})",
        case.name
    );
    if level == 0 {
        let higher = level + 1;
        assert!(higher < geometry.height(), "{}", case.name);
        assert_eq!(
            sibling_hash(&proof, higher),
            empty_at_height(higher),
            "{}",
            case.name
        );
    }
    let stand_in = stand_in_hash();
    assert_ne!(stand_in, empty_at_height(level), "{}", case.name);
    replace_sibling(&mut proof, level, &stand_in);
    let (commitment, proof) = open_without_empty_pin(
        geometry,
        case.data_size,
        case.chunk_index,
        segment_index,
        segment,
        &proof,
    );
    assert_ne!(
        hex_of(tree.data_commitment().as_bytes()),
        case.commitment,
        "{}: the honest commitment does not catch a missing pin",
        case.name
    );
    assert_eq!(hex_of(&proof), case.proof, "{}", case.name);
    assert_eq!(
        hex_of(commitment.as_bytes()),
        case.commitment,
        "{}",
        case.name
    );
    expect_segment_error(geometry, &commitment, case, segment, &proof);
}

fn check_bad_empty_leaf(geometry: &Geometry, case: &NegativeCase) {
    assert_same_geometry_value(geometry, Geometry::TESTING, &case.name);
    let segment_index = case.segment_index.expect("segment index");
    assert!(segment_index == 2 || segment_index == 3, "{}", case.name);
    assert_eq!(case.data_size, MIXED_LEAF_DATA_SIZE, "{}", case.name);
    assert_eq!(case.chunk_index, 0, "{}", case.name);
    let (commitment, proof, segment) = mixed_leaf_inputs(geometry, segment_index);
    assert_eq!(hex_of(&proof), case.proof, "{}", case.name);
    assert_eq!(
        hex_of(commitment.as_bytes()),
        case.commitment,
        "{}",
        case.name
    );
    let (unpinned, _) = open_without_empty_pin(
        geometry,
        MIXED_LEAF_DATA_SIZE,
        0,
        segment_index,
        &segment,
        &proof,
    );
    if segment_index == 2 {
        assert_eq!(
            unpinned, commitment,
            "{}: the pin is what rejects",
            case.name
        );
    } else {
        assert_ne!(
            unpinned, commitment,
            "{}: empty bytes are not the stand-in",
            case.name
        );
    }
    expect_segment_error(geometry, &commitment, case, &segment, &proof);
}

/// spec §5: another chunk index, another chunk root, or no chunk index in the proof.
fn check_changed_chunk_root_item(geometry: &Geometry, case: &NegativeCase) {
    assert_same_geometry_value(geometry, Geometry::TESTING, &case.name);
    assert_eq!(case.data_size, 2 * geometry.chunk_size(), "{}", case.name);
    assert_eq!(case.source_data_size, case.data_size, "{}", case.name);
    assert_eq!(case.chunk_index, 0, "{}", case.name);
    let (data, tree) = build_pattern_with_bytes(geometry, case);
    let chunk = chunk_slice(geometry, &data, case.data_size, 0);
    let (bytes, honest) = match case.check {
        Check::VerifyChunk => (chunk, tree.chunk_proof(0)),
        Check::VerifySegment => {
            assert_eq!(case.segment_index, Some(0), "{}", case.name);
            (
                segment_slice(geometry, &data, case.data_size, 0, 0),
                tree.segment_proof(0, 0, chunk),
            )
        }
    };
    let mut proof = honest
        .unwrap_or_else(|err| panic!("{}: {err}", case.name))
        .into_bytes();
    let item = chunk_root_item_offset(geometry, case.check);
    let root = item + CHUNK_INDEX_SIZE;
    match case.mutation {
        Mutation::OtherChunkIndex => proof[item..root].copy_from_slice(&1_u32.to_be_bytes()),
        Mutation::OtherChunkRoot => {
            proof[root..root + HASH_SIZE].copy_from_slice(stand_in_hash().as_bytes());
        }
        Mutation::DropChunkIndex => {
            proof.drain(item..root);
            let residue = match case.check {
                Check::VerifyChunk => 0,
                Check::VerifySegment => SEGMENT_INDEX_LEN,
            };
            assert_eq!(proof.len() % HASH_SIZE, residue, "{}", case.name);
        }
        _ => panic!("{} is not a chunk root item mutation", case.name),
    }
    expect_claim_error(geometry, case, &tree.data_commitment(), bytes, &proof);
}

/// Assert the file's commitment and proof, then the expected rejection.
fn expect_claim_error(
    geometry: &Geometry,
    case: &NegativeCase,
    commitment: &DataCommitment,
    bytes: &[u8],
    proof: &[u8],
) {
    assert_eq!(hex_of(proof), case.proof, "{}", case.name);
    assert_eq!(
        hex_of(commitment.as_bytes()),
        case.commitment,
        "{}",
        case.name
    );
    match case.check {
        Check::VerifyChunk => expect_chunk_error(geometry, commitment, case, bytes, proof),
        Check::VerifySegment => expect_segment_error(geometry, commitment, case, bytes, proof),
    }
}

/// spec §6: `n = 96` chunk 2 as chunk 1 of `n' = 64`. The steps match, so the
/// honest chunk leaf of index 2 climbs to the honest root under `(1, 2)`. The
/// verifier hashes index 1 into the leaf and fails.
fn check_chunk_proof_at_moved_index(geometry: &Geometry, case: &NegativeCase) {
    assert_eq!(
        (case.source_data_size, case.data_size, case.chunk_index),
        (96, 64, 1),
        "{}: spec §6",
        case.name
    );
    let proof_chunk_index = case.proof_chunk_index.expect("proof chunk index");
    assert_eq!(proof_chunk_index, 2, "{}: spec §6", case.name);
    let (data, tree) = build_pattern_with_bytes(geometry, case);
    let bytes = chunk_slice(geometry, &data, case.source_data_size, proof_chunk_index);
    let honest = tree
        .chunk_proof(proof_chunk_index)
        .unwrap_or_else(|err| panic!("{}: {err}", case.name));
    let mut proof = honest.into_bytes();
    proof[..CHUNK_INDEX_SIZE].copy_from_slice(&case.chunk_index.to_be_bytes());
    let siblings = &proof[CHUNK_ROOT_ITEM_SIZE..];
    let claimed_chunk_count = geometry.chunk_count(case.data_size).unwrap();
    assert_eq!(
        climb_without_empty_pin(
            tree.chunk_leaf(proof_chunk_index).unwrap(),
            case.chunk_index,
            claimed_chunk_count,
            siblings,
        ),
        NodeHash::from(*tree.data_root().as_bytes()),
        "{}: only the index in the leaf differs",
        case.name
    );
    let rederived = data_commitment(geometry, &tree.data_root(), case.data_size);
    expect_claim_error(geometry, case, &rederived, bytes, &proof);
}

/// spec §9 size proof: the `n'`-byte upload's honest rightmost proof, at the
/// indexes computed from `n'`, against
/// The data commitment re-derived from `data_root(n)` and `n'`.
fn check_rightmost_proof_of_claimed_size(geometry: &Geometry, case: &NegativeCase) {
    let claims = SIZE_PROOF_CLAIMS
        .iter()
        .find(|(data_size, _)| *data_size == case.source_data_size)
        .unwrap_or_else(|| panic!("{}: source size", case.name));
    assert!(
        claims.1.contains(&case.data_size),
        "{}: claimed size",
        case.name
    );
    let source = build_pattern(geometry, case);
    let claimed_data = data_bytes(MOD251, case.data_size);
    let claimed = DataTree::from_bytes(*geometry, &claimed_data)
        .unwrap_or_else(|err| panic!("{}: {err}", case.name));
    let (chunk_index, segment_index) = rightmost_segment(geometry, case.data_size);
    assert_eq!(case.chunk_index, chunk_index, "{}", case.name);
    let chunk = chunk_slice(geometry, &claimed_data, case.data_size, chunk_index);
    let (bytes, proof) = match case.check {
        Check::VerifyChunk => (
            chunk,
            claimed
                .chunk_proof(chunk_index)
                .unwrap_or_else(|err| panic!("{}: {err}", case.name)),
        ),
        Check::VerifySegment => {
            assert_eq!(case.segment_index, Some(segment_index), "{}", case.name);
            (
                segment_slice(
                    geometry,
                    &claimed_data,
                    case.data_size,
                    chunk_index,
                    segment_index,
                ),
                claimed
                    .segment_proof(chunk_index, segment_index, chunk)
                    .unwrap_or_else(|err| panic!("{}: {err}", case.name)),
            )
        }
    };
    let rederived = data_commitment(geometry, &source.data_root(), case.data_size);
    expect_claim_error(geometry, case, &rederived, bytes, &proof);
}

/// spec §4: for `C = 1` the root is `chunk_leaf(0, R_0)`. A commitment over
/// `R_0` itself does not open.
fn check_commitment_over_chunk_root(geometry: &Geometry, case: &NegativeCase) {
    let (data, tree) = build_pattern_with_bytes(geometry, case);
    assert_eq!(tree.chunk_count(), 1, "{}", case.name);
    let bytes = chunk_slice(geometry, &data, case.source_data_size, 0);
    let root = chunk_root(geometry, bytes).unwrap_or_else(|err| panic!("{}: {err}", case.name));
    assert_eq!(
        NodeHash::from(*tree.data_root().as_bytes()),
        chunk_leaf(0, &root),
        "{}",
        case.name
    );
    let proof = tree
        .chunk_proof(0)
        .unwrap_or_else(|err| panic!("{}: {err}", case.name));
    verify_chunk(
        geometry,
        &tree.data_commitment(),
        case.data_size,
        0,
        bytes,
        &proof,
    )
    .unwrap_or_else(|err| panic!("{} honest: {err}", case.name));
    let over_chunk_root = commitment_of_root(geometry, &root, case.data_size);
    expect_claim_error(geometry, case, &over_chunk_root, bytes, &proof);
}

/// spec §9 size proof: `n = 20` claimed as `n' = 25`. The honest siblings of
/// padding slot 3 open the re-derived commitment only from `leaf("")`. The
/// claimed rightmost data segment has one byte.
fn check_padding_slot(geometry: &Geometry, case: &NegativeCase) {
    assert_eq!(
        (case.source_data_size, case.data_size),
        (PADDING_SLOT_DATA_SIZE, PADDING_SLOT_CLAIMED_DATA_SIZE),
        "{}: spec §10",
        case.name
    );
    let segment_index = case.segment_index.expect("segment index");
    assert_eq!(
        (case.chunk_index, segment_index),
        rightmost_segment(geometry, case.data_size),
        "{}",
        case.name
    );
    let (data, tree) = build_pattern_with_bytes(geometry, case);
    let chunk = chunk_slice(geometry, &data, case.source_data_size, case.chunk_index);
    let proof = tree
        .segment_proof(case.chunk_index, segment_index, chunk)
        .unwrap_or_else(|err| panic!("{}: {err}", case.name));
    let claimed_data = data_bytes(MOD251, case.data_size);
    let bytes = segment_slice(
        geometry,
        &claimed_data,
        case.data_size,
        case.chunk_index,
        segment_index,
    );
    assert_eq!(bytes.len(), 1, "{}: one claimed byte", case.name);
    let rederived = data_commitment(geometry, &tree.data_root(), case.data_size);
    assert_eq!(
        open_without_empty_pin(
            geometry,
            case.data_size,
            case.chunk_index,
            segment_index,
            &[],
            &proof,
        )
        .0,
        rederived,
        "{}: the honest leaf is leaf(\"\")",
        case.name
    );
    expect_claim_error(geometry, case, &rederived, bytes, &proof);
}

fn assert_same_geometry_value(geometry: &Geometry, expected: Geometry, label: &str) {
    assert_eq!(geometry.chunk_size(), expected.chunk_size(), "{label}");
    assert_eq!(
        geometry.segments_per_chunk(),
        expected.segments_per_chunk(),
        "{label}"
    );
}

fn stand_in_hash() -> NodeHash {
    NodeHash::from([STAND_IN_HASH_BYTE; HASH_SIZE])
}

fn mixed_leaf_inputs(
    geometry: &Geometry,
    segment_index: u32,
) -> (DataCommitment, Vec<u8>, Vec<u8>) {
    assert_eq!(geometry.chunk_count(MIXED_LEAF_DATA_SIZE).unwrap(), 1);
    let leaf_index = geometry.segments_per_chunk() - 1;
    assert_eq!(leaf_index, 3, "spec §5: leaf 3");
    let data = data_bytes(MOD251, MIXED_LEAF_DATA_SIZE);
    let chunk_length = geometry.chunk_len(MIXED_LEAF_DATA_SIZE, 0).unwrap();
    let bad_root = subtree_with_stand_in_leaf(
        geometry,
        &data,
        chunk_length,
        0,
        geometry.height(),
        leaf_index,
    );
    // One chunk: `data_root = chunk_leaf(0, R_0)` (spec §4).
    let commitment = commitment_of_root(geometry, &chunk_leaf(0, &bad_root), MIXED_LEAF_DATA_SIZE);
    let segment = segment_slice(geometry, &data, MIXED_LEAF_DATA_SIZE, 0, segment_index).to_vec();
    let embedded = u16::try_from(segment_index)
        .expect("segment_index < segments_per_chunk <= 256, so it fits u16");
    let mut proof = embedded.to_be_bytes().to_vec();
    for level in 0..geometry.height() {
        let start = sibling_start(segment_index, level);
        let sibling =
            subtree_with_stand_in_leaf(geometry, &data, chunk_length, start, level, leaf_index);
        proof.extend_from_slice(sibling.as_bytes());
    }
    proof.extend_from_slice(&0_u32.to_be_bytes());
    proof.extend_from_slice(bad_root.as_bytes());
    (commitment, proof, segment)
}

/// `rightmost_segment(n) = (C − 1, s_last − 1)` (spec §5).
fn rightmost_segment(geometry: &Geometry, data_size: u64) -> (u32, u32) {
    let chunk_index = geometry.chunk_count(data_size).expect("data size in range") - 1;
    (
        chunk_index,
        data_segment_count(geometry, data_size, chunk_index) - 1,
    )
}

fn data_segment_count(geometry: &Geometry, data_size: u64, chunk_index: u32) -> u32 {
    let chunk_length = geometry
        .chunk_len(data_size, chunk_index)
        .expect("chunk in range");
    u32::try_from(chunk_length.div_ceil(geometry.segment_size())).expect("segment count fits")
}

/// `start = ((j >> ℓ) ^ 1) << ℓ` (spec §5).
fn sibling_start(segment_index: u32, level: u32) -> u32 {
    debug_assert!(level < u32::BITS);
    ((segment_index >> level) ^ 1) << level
}

fn sibling_hash(proof: &[u8], level: u32) -> NodeHash {
    let offset = SEGMENT_INDEX_LEN + usize::try_from(level).expect("level fits") * HASH_SIZE;
    let bytes = <[u8; HASH_SIZE]>::try_from(&proof[offset..offset + HASH_SIZE])
        .expect("the sibling is one hash");
    NodeHash::from(bytes)
}

fn replace_sibling(proof: &mut [u8], level: u32, sibling: &NodeHash) {
    let offset = SEGMENT_INDEX_LEN + usize::try_from(level).expect("level fits") * HASH_SIZE;
    proof[offset..offset + HASH_SIZE].copy_from_slice(sibling.as_bytes());
}

fn commitment_of_root(geometry: &Geometry, root: &NodeHash, data_size: u64) -> DataCommitment {
    data_commitment(geometry, &DataRoot::from(*root.as_bytes()), data_size)
}

/// A segment proof climbed with no empty-sibling pin (spec §5).
///
/// The result is the commitment that the siblings open when the pin is absent,
/// and the same proof with the chunk root of that climb. The pin is what
/// rejects a past-data sibling that is not `empty(ℓ)`.
fn open_without_empty_pin(
    geometry: &Geometry,
    data_size: u64,
    chunk_index: u32,
    segment_index: u32,
    segment: &[u8],
    proof: &[u8],
) -> (DataCommitment, Vec<u8>) {
    let chunk_count = geometry.chunk_count(data_size).expect("data size in range");
    let item = chunk_root_item_offset(geometry, Check::VerifySegment);
    let mut root = leaf(segment);
    let mut walked = segment_index;
    // `be16(s)` is not a sibling. Direction bits come from the checked index.
    for sibling in proof[SEGMENT_INDEX_LEN..item].chunks_exact(HASH_SIZE) {
        let bytes = <[u8; HASH_SIZE]>::try_from(sibling).expect("one hash");
        let sibling = NodeHash::from(bytes);
        root = if walked & 1 == 0 {
            node(&root, &sibling)
        } else {
            node(&sibling, &root)
        };
        walked >>= 1;
    }
    // The chunk root takes its index before the chunk level (spec §5).
    let climbed = climb_without_empty_pin(
        chunk_leaf(chunk_index, &root),
        chunk_index,
        chunk_count,
        &proof[item + CHUNK_ROOT_ITEM_SIZE..],
    );
    let mut opened = proof.to_vec();
    opened[item + CHUNK_INDEX_SIZE..item + CHUNK_ROOT_ITEM_SIZE].copy_from_slice(root.as_bytes());
    (commitment_of_root(geometry, &climbed, data_size), opened)
}

/// spec §5 `climb`. No empty-sibling pin.
fn climb_without_empty_pin(
    mut root: NodeHash,
    chunk_index: u32,
    chunk_count: u32,
    siblings: &[u8],
) -> NodeHash {
    let mut node_index = chunk_index;
    let mut last_index = chunk_count - 1;
    for sibling in siblings.chunks_exact(HASH_SIZE) {
        assert_ne!(last_index, 0, "the chunk-level sibling count is depth");
        let bytes = <[u8; HASH_SIZE]>::try_from(sibling).expect("one hash");
        let sibling = NodeHash::from(bytes);
        if node_index & 1 == 1 || node_index == last_index {
            root = node(&sibling, &root);
            while node_index & 1 == 0 && node_index != 0 {
                node_index >>= 1;
                last_index >>= 1;
            }
        } else {
            root = node(&root, &sibling);
        }
        node_index >>= 1;
        last_index >>= 1;
    }
    assert_eq!(last_index, 0, "the chunk-level sibling count is depth");
    root
}

/// Spec §4 subtree. Leaf `stand_in_leaf` is the stand-in hash instead of `empty(0)`.
fn subtree_with_stand_in_leaf(
    geometry: &Geometry,
    data: &[u8],
    chunk_length: u64,
    start_leaf: u32,
    subtree_height: u32,
    stand_in_leaf: u32,
) -> NodeHash {
    let width = 1_u32 << subtree_height;
    let end_leaf = start_leaf.checked_add(width).expect("subtree end fits");
    let contains = stand_in_leaf >= start_leaf && stand_in_leaf < end_leaf;
    let range_start = u64::from(start_leaf) * geometry.segment_size();
    if !contains && range_start >= chunk_length {
        return empty_at_height(subtree_height);
    }
    if subtree_height == 0 {
        if contains {
            return stand_in_hash();
        }
        let end = (range_start + geometry.segment_size()).min(chunk_length);
        let start = usize::try_from(range_start).expect("range start fits");
        let end = usize::try_from(end).expect("range end fits");
        return leaf(&data[start..end]);
    }
    let left_width = width / 2;
    let left = subtree_with_stand_in_leaf(
        geometry,
        data,
        chunk_length,
        start_leaf,
        subtree_height - 1,
        stand_in_leaf,
    );
    let right = subtree_with_stand_in_leaf(
        geometry,
        data,
        chunk_length,
        start_leaf + left_width,
        subtree_height - 1,
        stand_in_leaf,
    );
    node(&left, &right)
}

/// `empty(k)` at a height the caller knows is at most `MAX_SUBTREE_HEIGHT`.
fn empty_at_height(height: u32) -> NodeHash {
    empty(SubtreeHeight::new(height).expect("height is at most MAX_SUBTREE_HEIGHT"))
}
