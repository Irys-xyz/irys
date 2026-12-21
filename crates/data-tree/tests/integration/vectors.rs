//! Shared vectors (spec §10).
//!
//! Each JSON file is regenerated from its pattern. Positive proofs must verify.
//! Negative cases must fail with the recorded error kind. Printed spec §10 hex is
//! compared to the files and is not adjusted to match a mismatch.
//!
//! Mutations match `examples/gen_vectors.rs`.

use std::collections::BTreeMap;

use super::vectors_schema::{
    Check, ChunkProofCase, GeometryJson, IngressCase, MultiSegmentCase, Mutation, NegativeCase,
    NotedLeafVector, NotedTreeCase, PrimitiveCase, RootCase, SegmentProofCase,
    SegmentRangeMutation, SegmentRangeNegativeCase, SegmentRangeProofCase, VectorFile, read_json,
};
use super::{verify_chunk, verify_segment, verify_segment_range};
use irys_data_tree::{
    CHUNK_ROOT_ITEM_SIZE, DataCommitment, DataPath, DataRoot, DataTree, Geometry, HASH_SIZE,
    IngressTreeBuilder, MAX_SUBTREE_HEIGHT, NodeHash, NotedError, NotedProof, NotedRoot, NotedTree,
    NotedTreeDomain, NotedVerifyError, SEGMENT_INDEX_LEN, SizeError, SubtreeHeight,
    TaggedHashDomain, VerifyError, chunk_key, chunk_leaf, data_commitment, depth, empty,
    ingress_chunk_leaf, ingress_node, leaf, node, signer_chunk_root, verify_chunk_root,
    verify_noted_path, verify_segment_in_chunk,
};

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
        static DOMAIN: TaggedHashDomain = TaggedHashDomain::new("irys/l1/tx-root/v2/leaf");
        &DOMAIN
    }

    fn node_hash_domain() -> &'static TaggedHashDomain {
        static DOMAIN: TaggedHashDomain = TaggedHashDomain::new("irys/l1/tx-root/v2/node");
        &DOMAIN
    }

    fn count_hash_domain() -> &'static TaggedHashDomain {
        static DOMAIN: TaggedHashDomain = TaggedHashDomain::new("irys/l1/tx-root/v2/count");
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

/// Two digests, `l ‖ r`, each [`HASH_SIZE`] (spec §3, §10).
const TWO_DIGEST_SOURCE_DATA_SIZE: u64 = (HASH_SIZE * 2) as u64;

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

#[test]
fn shared_vectors_match_the_crate_and_spec() {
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
    assert!(primitives.geometry.is_none(), "primitives have no geometry");
    assert!(chunk_proofs.geometry.is_none());
    assert!(ingress.geometry.is_none());
    assert!(segment_proofs.geometry.is_none());
    assert!(noted.geometry.is_none());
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
}

fn check_noted(file: &VectorFile<NotedTreeCase>) {
    assert_eq!(
        file.description,
        "Noted trees and leaf-to-root proofs (spec §10, §13). These cases use the node tx_root leaf, node, and count domains. Positive trees have 0, 1, 2, 3, 5, and 8 leaves. The empty tree root is 32 zero bytes and has no proof. Leaf i has value byte j equal to (i * 32 + j) mod 251 and size i mod 7 + 1. Each positive tree has proofs for its first, middle, and last leaves, with duplicates removed. Negative cases record the exact NotedError variant. The note-rule cases use the count root of the mutated proof. Two more cases are a non-zero root at leaf count 0, and a leaf count of 2^32."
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
        NotedError::ChunkSizeZero => "ChunkSizeZero",
        NotedError::DataSizeZero => "DataSizeZero",
        NotedError::ChunkRangeOverflow { .. } => "ChunkRangeOverflow",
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
                    hex_of(
                        empty(SubtreeHeight::new(*empty_height).expect("empty height")).as_bytes()
                    ),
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
        if case.mutation == Mutation::SegmentEqualsLeftAndRight {
            check_two_digest_segment(&geometry, case);
            continue;
        }
        let bytes = negative_case_bytes(&geometry, case);
        let commitment = DataCommitment::from(decode_hash(&case.commitment));
        let proof = decode_hex(&case.proof, &case.name);
        match case.check {
            Check::VerifyChunk => expect_chunk_error(&geometry, &commitment, case, &bytes, &proof),
            Check::VerifySegment => {
                expect_segment_error(&geometry, &commitment, case, &bytes, &proof)
            }
        }
    }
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

fn negative_case_bytes(geometry: &Geometry, case: &NegativeCase) -> Vec<u8> {
    if matches!(
        case.mutation,
        Mutation::IndexOutOfRange | Mutation::DataSizeZero
    ) {
        return Vec::new();
    }
    let pattern = case
        .pattern
        .as_deref()
        .unwrap_or_else(|| panic!("{} has no pattern", case.name));
    let mut bytes = match case.mutation {
        Mutation::ChunkProofAtMovedIndex => {
            let proof_chunk_index = case.proof_chunk_index.expect("proof chunk index");
            let data = data_bytes(pattern, case.source_data_size);
            chunk_slice(geometry, &data, case.source_data_size, proof_chunk_index).to_vec()
        }
        Mutation::RightmostProofOfClaimedSize => {
            let (chunk_index, segment_index) = rightmost_segment(geometry, case.data_size);
            assert_eq!(case.chunk_index, chunk_index, "{}", case.name);
            let data = data_bytes(pattern, case.data_size);
            match case.check {
                Check::VerifySegment => {
                    assert_eq!(case.segment_index, Some(segment_index), "{}", case.name);
                    segment_slice(geometry, &data, case.data_size, chunk_index, segment_index)
                        .to_vec()
                }
                Check::VerifyChunk => {
                    chunk_slice(geometry, &data, case.data_size, chunk_index).to_vec()
                }
            }
        }
        Mutation::PaddingSlotAsRightmostSegment => {
            let segment_index = case.segment_index.expect("segment index");
            assert_eq!(
                (case.chunk_index, segment_index),
                rightmost_segment(geometry, case.data_size),
                "{}",
                case.name
            );
            let data = data_bytes(pattern, case.data_size);
            segment_slice(
                geometry,
                &data,
                case.data_size,
                case.chunk_index,
                segment_index,
            )
            .to_vec()
        }
        Mutation::ZeroPadSegment
        | Mutation::FlipSiblingBit0
        | Mutation::PinnedSiblingNotEmpty
        | Mutation::BadEmptyLeaf
        | Mutation::OtherChunkIndex
        | Mutation::OtherChunkRoot
        | Mutation::DropChunkIndex
            if case.check == Check::VerifySegment =>
        {
            let segment_index = case.segment_index.expect("segment index");
            let data = data_bytes(pattern, case.source_data_size);
            segment_slice(
                geometry,
                &data,
                case.source_data_size,
                case.chunk_index,
                segment_index,
            )
            .to_vec()
        }
        _ => {
            let data = data_bytes(pattern, case.source_data_size);
            chunk_slice(geometry, &data, case.source_data_size, case.chunk_index).to_vec()
        }
    };
    match case.mutation {
        Mutation::DropLastChunkByte => {
            bytes.pop();
        }
        Mutation::AppendZeroChunkByte => bytes.push(0),
        Mutation::ZeroPadSegment => {
            let segment_size = usize::try_from(geometry.segment_size()).expect("segment size fits");
            bytes.resize(segment_size, 0);
        }
        _ => {}
    }
    bytes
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
        assert_eq!(replaced.hash, "ab".repeat(HASH_SIZE), "{label}");
        let data = data_bytes(MOD251, MIXED_LEAF_DATA_SIZE);
        let segment = segment_slice(&geometry, &data, MIXED_LEAF_DATA_SIZE, 0, expected_segment);
        assert_eq!(
            u64::try_from(segment.len()).unwrap(),
            case.segment_length,
            "{label}"
        );
        let commitment = DataCommitment::from(decode_hash(&case.data_commitment));
        let proof = decode_hex(&case.proof, &label);
        verify_segment(
            &geometry,
            &commitment,
            MIXED_LEAF_DATA_SIZE,
            0,
            expected_segment,
            segment,
            &proof,
        )
        .unwrap_or_else(|err| panic!("{label}: {err}"));
        commitments.push(case.data_commitment.clone());
    }
    assert_eq!(commitments[0], commitments[1], "one malicious commitment");
}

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
