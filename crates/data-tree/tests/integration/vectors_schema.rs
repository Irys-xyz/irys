//! Shared JSON schema for the vector files in `vectors/`.
//!
//! Both walkers deserialize these types. `deny_unknown_fields` makes a new
//! JSON field fail the oracle walker and the crate walker. The oracle does
//! not call `irys_data_tree`.

use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;

/// Every JSON file in `vectors/` (spec §10).
pub(crate) const FILE_NAMES: [&str; 13] = [
    "chunk_proofs.json",
    "ingress-independent.json",
    "ingress-proof-signature.json",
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
];

pub(crate) fn vector_dir() -> PathBuf {
    Path::new(
        &std::env::var_os("CARGO_MANIFEST_DIR")
            .expect("CARGO_MANIFEST_DIR is set by cargo test and nextest"),
    )
    .join("vectors")
}

pub(crate) fn read_json<T: for<'de> Deserialize<'de>>(file_name: &str) -> T {
    let path = vector_dir().join(file_name);
    let text =
        fs::read_to_string(&path).unwrap_or_else(|err| panic!("read {}: {err}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|err| panic!("parse {}: {err}", path.display()))
}

#[test]
fn vector_directory_holds_exactly_the_checked_files() {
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

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct VectorFile<T> {
    #[serde(rename = "description")]
    _description: String,
    #[serde(default)]
    pub geometry: Option<GeometryJson>,
    pub cases: Vec<T>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GeometryJson {
    pub chunk_size: u64,
    pub segments_per_chunk: u32,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NotedLeafVector {
    pub value: String,
    pub size: u64,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum NotedTreeCase {
    Positive {
        name: String,
        leaves: Vec<NotedLeafVector>,
        total_width: u64,
        root: String,
        proofs: Vec<NotedProofVector>,
    },
    Negative {
        name: String,
        leaves: Vec<NotedLeafVector>,
        root: String,
        leaf_index: usize,
        leaf_count: usize,
        total_width: u64,
        proof: String,
        expected_error: String,
    },
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NotedProofVector {
    pub leaf_index: usize,
    pub value: String,
    pub start: u64,
    pub end: u64,
    pub proof: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LeafInput {
    pub pattern: String,
    pub data_size: u64,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum PrimitiveCase {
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
pub(crate) struct RootCase {
    pub pattern: String,
    pub data_size: u64,
    pub chunk_count: u32,
    pub chunk_roots: Vec<String>,
    pub chunk_leaves: Vec<String>,
    pub data_root: String,
    pub data_commitment: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct IngressCase {
    pub geometry: GeometryJson,
    pub pattern: String,
    pub data_size: u64,
    pub signer: String,
    pub chunk_start: u32,
    pub chunk_end: u32,
    pub data_commitment: String,
    pub signer_chunk_roots: Vec<String>,
    pub range_root: String,
    pub ingress_root: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ChunkProofCase {
    pub geometry: GeometryJson,
    pub pattern: String,
    pub data_size: u64,
    pub chunk_index: u32,
    pub chunk_count: u32,
    pub depth: u32,
    pub data_commitment: String,
    pub proof: String,
    pub size_proof: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SegmentProofCase {
    pub geometry: GeometryJson,
    pub pattern: String,
    pub data_size: u64,
    pub chunk_index: u32,
    pub segment_index: u32,
    pub segment_length: u64,
    pub chunk_count: u32,
    pub data_commitment: String,
    pub proof: String,
    pub size_proof: bool,
    /// Set when leaf `leaf_index` is the stand-in hash instead of `empty(0)`.
    /// Honest segment proofs omit it (spec §5).
    #[serde(default)]
    pub replaced_leaf: Option<ReplacedLeaf>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SegmentRangeProofCase {
    pub pattern: String,
    pub data_size: u64,
    pub first_segment: u64,
    pub segment_count: u64,
    pub byte_length: u64,
    pub data_commitment: String,
    pub proof: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SegmentRangeNegativeCase {
    pub name: String,
    pub pattern: String,
    pub data_size: u64,
    pub first_segment: u64,
    pub proof_first_segment: u64,
    #[expect(dead_code, reason = "validated by serde(deny_unknown_fields)")]
    pub proof_segment_count: u64,
    pub byte_segment_count: u64,
    #[expect(dead_code, reason = "validated by serde(deny_unknown_fields)")]
    pub mutation: SegmentRangeMutation,
    #[serde(default)]
    #[expect(dead_code, reason = "validated by serde(deny_unknown_fields)")]
    pub sibling_index: Option<u32>,
    pub data_commitment: String,
    pub proof: String,
    pub expected_error: String,
}

#[derive(Debug, Deserialize, Clone, Copy)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SegmentRangeMutation {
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
pub(crate) struct ReplacedLeaf {
    pub leaf_index: u32,
    pub hash: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MultiSegmentCase {
    pub pattern: String,
    pub data_size: u64,
    pub data_commitment: String,
    pub chunks: Vec<MultiSegmentChunk>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MultiSegmentChunk {
    pub chunk_index: u32,
    pub chunk_proof: String,
    pub segments: Vec<MultiSegmentSegment>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MultiSegmentSegment {
    pub segment_index: u32,
    pub in_chunk_siblings: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NegativeCase {
    pub name: String,
    pub check: Check,
    #[serde(default)]
    pub geometry: Option<GeometryJson>,
    #[serde(default)]
    pub pattern: Option<String>,
    pub source_data_size: u64,
    pub data_size: u64,
    pub chunk_index: u32,
    #[serde(default)]
    pub segment_index: Option<u32>,
    pub mutation: Mutation,
    #[serde(default)]
    #[expect(dead_code, reason = "validated by serde(deny_unknown_fields)")]
    pub sibling_index: Option<u32>,
    #[serde(default)]
    pub proof_chunk_index: Option<u32>,
    #[serde(default)]
    pub left: Option<String>,
    #[serde(default)]
    pub right: Option<String>,
    #[serde(default)]
    pub leaf_hash: Option<String>,
    #[serde(default)]
    pub node_hash: Option<String>,
    pub commitment: String,
    #[serde(default)]
    #[expect(dead_code, reason = "deserialized from shared negative vector schema")]
    pub unanchored_commitment: Option<String>,
    pub proof: String,
    pub expected_error: String,
}

#[derive(Debug, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Check {
    VerifyChunk,
    VerifySegment,
}

#[derive(Debug, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Mutation {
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
