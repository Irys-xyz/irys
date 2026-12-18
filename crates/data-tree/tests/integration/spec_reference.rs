//! Checks the crate against a reference written from `docs/spec.md` only.
//!
//! `reference` imports nothing from the crate. Three groups of tests:
//!
//! - A pins the SHA-256 primitive with FIPS 180-4 known answers.
//! - B re-derives every committed vector file with the reference alone. These
//!   tests never call the crate, so a systematic hash-layer bug in the crate
//!   cannot hide behind expected values built by the crate itself.
//! - C compares the crate with the reference over many geometries, sizes,
//!   indexes and mutated inputs (module `differential`, the only user of the crate).

mod reference;

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use reference::{Geometry, Hash, Rejection};
use serde::Deserialize;

/// spec §10: `b[i] = i mod 251`.
const MOD251_MODULUS: u64 = 251;
const MOD251: &str = "mod251";
const ZEROS: &str = "zeros";

/// Vector files in `vectors/` (spec §10).
const VECTOR_FILE_NAMES: [&str; 14] = [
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
    "tx_root.json",
];

/// Bytes of `pattern` from byte offset `start`, `length` bytes (spec §10).
fn pattern_bytes(pattern: &str, start: u64, length: usize) -> Vec<u8> {
    match pattern {
        MOD251 => (0..length as u64)
            .map(|byte_index| {
                u8::try_from((start + byte_index) % MOD251_MODULUS).expect("below 251 fits u8")
            })
            .collect(),
        ZEROS => vec![0; length],
        _ => panic!("unknown data pattern {pattern}"),
    }
}

fn hex_of(hash: &[u8]) -> String {
    hex::encode(hash)
}

// ---------------------------------------------------------------------------
// A. SHA-256 known answers
// ---------------------------------------------------------------------------

/// FIPS 180-4 digest of the empty message.
const SHA256_OF_EMPTY: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
/// FIPS 180-4 digest of "abc".
const SHA256_OF_ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

#[test]
fn sha256_matches_fips_known_answers() {
    assert_eq!(hex_of(&reference::sha256(b"")), SHA256_OF_EMPTY);
    assert_eq!(hex_of(&reference::sha256(b"abc")), SHA256_OF_ABC);
}

// ---------------------------------------------------------------------------
// B. The reference against the committed vector files
// ---------------------------------------------------------------------------

fn vector_directory() -> PathBuf {
    Path::new(
        &std::env::var_os("CARGO_MANIFEST_DIR")
            .expect("CARGO_MANIFEST_DIR is set by cargo test and nextest"),
    )
    .join("vectors")
}

fn read_vector_file<T: for<'de> Deserialize<'de>>(file_name: &str) -> VectorFile<T> {
    let path = vector_directory().join(file_name);
    let text = fs::read_to_string(&path).unwrap_or_else(|err| panic!("read {file_name}: {err}"));
    serde_json::from_str(&text).unwrap_or_else(|err| panic!("parse {file_name}: {err}"))
}

#[derive(Deserialize)]
struct VectorFile<T> {
    #[serde(default)]
    geometry: Option<GeometryJson>,
    cases: Vec<T>,
}

#[derive(Deserialize, Clone, Copy)]
struct GeometryJson {
    chunk_size: u64,
    segments_per_chunk: u32,
}

#[derive(Deserialize)]
struct NotedLeafVector {
    value: String,
    size: u64,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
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

#[derive(Deserialize)]
struct NotedProofVector {
    leaf_index: usize,
    value: String,
    start: u64,
    end: u64,
    proof: String,
}

#[derive(Deserialize)]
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

#[derive(Deserialize)]
struct TxRootEntryVector {
    ledger_id: u32,
    tx_id: String,
    data_root: String,
    data_size: u64,
    prefix_size: u64,
    metadata_format: u8,
    chunk_size: u64,
}

#[derive(Deserialize)]
struct TxRootProofVector {
    entry_index: usize,
    start: u64,
    end: u64,
    block_total_chunks: u64,
    proof: String,
}

impl GeometryJson {
    fn to_reference(self) -> Geometry {
        Geometry::new(self.chunk_size, self.segments_per_chunk)
            .unwrap_or_else(|err| panic!("vector geometry: {err}"))
    }
}

#[derive(Deserialize)]
struct LeafInput {
    pattern: String,
    data_size: u64,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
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

#[derive(Deserialize)]
struct RootCase {
    pattern: String,
    data_size: u64,
    chunk_count: u32,
    chunk_roots: Vec<String>,
    chunk_leaves: Vec<String>,
    data_root: String,
    data_commitment: String,
}

#[derive(Deserialize)]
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

#[derive(Deserialize)]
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

#[derive(Deserialize)]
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
    /// Set when one empty leaf is replaced by a stand-in hash (spec §5).
    #[serde(default)]
    replaced_leaf: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct SegmentRangeProofCase {
    pattern: String,
    data_size: u64,
    first_segment: u64,
    segment_count: u64,
    byte_length: u64,
    data_commitment: String,
    proof: String,
}

#[derive(Deserialize)]
struct SegmentRangeNegativeCase {
    name: String,
    pattern: String,
    data_size: u64,
    first_segment: u64,
    proof_first_segment: u64,
    proof_segment_count: u64,
    byte_segment_count: u64,
    mutation: String,
    #[serde(default)]
    sibling_index: Option<u32>,
    data_commitment: String,
    proof: String,
    expected_error: String,
}

#[derive(Deserialize)]
struct MultiSegmentCase {
    pattern: String,
    data_size: u64,
    data_commitment: String,
    chunks: Vec<MultiSegmentChunk>,
}

#[derive(Deserialize)]
struct MultiSegmentChunk {
    chunk_index: u32,
    chunk_proof: String,
    segments: Vec<MultiSegmentSegment>,
}

#[derive(Deserialize)]
struct MultiSegmentSegment {
    segment_index: u32,
    in_chunk_siblings: String,
}

#[derive(Deserialize)]
struct NegativeCase {
    name: String,
    check: String,
    #[serde(default)]
    geometry: Option<GeometryJson>,
    #[serde(default)]
    pattern: Option<String>,
    source_data_size: u64,
    data_size: u64,
    chunk_index: u32,
    #[serde(default)]
    segment_index: Option<u32>,
    mutation: String,
    #[serde(default)]
    proof_chunk_index: Option<u32>,
    #[serde(default)]
    left: Option<String>,
    #[serde(default)]
    right: Option<String>,
    commitment: String,
    proof: String,
    expected_error: String,
}

/// Chunk root of an upload made from a pattern, with one memo per distinct chunk.
///
/// A chunk root depends only on the chunk bytes (spec §4). Chunks of one
/// pattern repeat, so a 1 GiB upload has few distinct chunks. The memo calls
/// the reference `chunk_root` once per distinct chunk.
#[derive(Default)]
struct ChunkRootMemo {
    roots: HashMap<(u64, u32, bool, u64, usize), Hash>,
}

impl ChunkRootMemo {
    fn chunk_root(
        &mut self,
        geometry: &Geometry,
        pattern: &str,
        chunk_start: u64,
        chunk_length: usize,
    ) -> Hash {
        let phase = if pattern == MOD251 {
            chunk_start % MOD251_MODULUS
        } else {
            0
        };
        let key = (
            geometry.chunk_size,
            geometry.segments_per_chunk,
            pattern == MOD251,
            phase,
            chunk_length,
        );
        *self.roots.entry(key).or_insert_with(|| {
            let bytes = pattern_bytes(pattern, chunk_start, chunk_length);
            reference::chunk_root(geometry, &bytes)
        })
    }
}

/// An upload of `data_size` pattern bytes, kept as its reference chunk roots and chunk leaves.
struct PatternUpload {
    geometry: Geometry,
    pattern: String,
    data_size: u64,
    chunk_roots: Vec<Hash>,
    chunk_leaves: Vec<Hash>,
}

impl PatternUpload {
    fn build(memo: &mut ChunkRootMemo, geometry: Geometry, pattern: &str, data_size: u64) -> Self {
        let chunk_count = geometry.chunk_count(data_size);
        let chunk_roots = (0..chunk_count)
            .map(|chunk_index| {
                let chunk_start = u64::from(chunk_index) * geometry.chunk_size;
                let chunk_length = geometry.chunk_len(data_size, chunk_index);
                memo.chunk_root(
                    &geometry,
                    pattern,
                    chunk_start,
                    usize::try_from(chunk_length).expect("chunk length fits"),
                )
            })
            .collect::<Vec<Hash>>();
        let chunk_leaves = reference::chunk_leaves(&chunk_roots);
        Self {
            geometry,
            pattern: pattern.to_string(),
            data_size,
            chunk_roots,
            chunk_leaves,
        }
    }

    fn chunk_count(&self) -> u32 {
        u32::try_from(self.chunk_roots.len()).expect("chunk count fits")
    }

    fn data_root(&self) -> Hash {
        reference::data_root(&self.chunk_leaves)
    }

    fn commitment(&self) -> Hash {
        reference::data_commitment(&self.geometry, &self.data_root(), self.data_size)
    }

    fn chunk_bytes(&self, chunk_index: u32) -> Vec<u8> {
        let chunk_start = u64::from(chunk_index) * self.geometry.chunk_size;
        let chunk_length = self.geometry.chunk_len(self.data_size, chunk_index);
        pattern_bytes(
            &self.pattern,
            chunk_start,
            usize::try_from(chunk_length).expect("chunk length fits"),
        )
    }

    fn segment_bytes(&self, chunk_index: u32, segment_index: u32) -> Vec<u8> {
        let segment_start = u64::from(chunk_index) * self.geometry.chunk_size
            + u64::from(segment_index) * self.geometry.segment_size();
        let segment_length = self
            .geometry
            .segment_len(self.data_size, chunk_index, segment_index);
        pattern_bytes(
            &self.pattern,
            segment_start,
            usize::try_from(segment_length).expect("segment length fits"),
        )
    }

    fn chunk_proof(&self, chunk_index: u32) -> Vec<u8> {
        reference::chunk_proof(&self.chunk_roots, chunk_index)
    }

    fn segment_proof(&self, chunk_index: u32, segment_index: u32) -> Vec<u8> {
        reference::segment_proof(
            &self.geometry,
            &self.chunk_roots,
            chunk_index,
            segment_index,
            &self.chunk_bytes(chunk_index),
        )
    }

    fn segment_range_proof(&self, first_segment: u64, segment_count: u64) -> Vec<u8> {
        let data = pattern_bytes(
            &self.pattern,
            0,
            usize::try_from(self.data_size).expect("data size fits"),
        );
        reference::segment_range_proof(
            &self.geometry,
            self.data_size,
            &self.chunk_roots,
            first_segment,
            segment_count,
            &data,
        )
    }
}

/// Memoised uploads, keyed by geometry, pattern and size.
#[derive(Default)]
struct UploadSet {
    memo: ChunkRootMemo,
    uploads: HashMap<(u64, u32, String, u64), PatternUpload>,
}

impl UploadSet {
    fn get(&mut self, geometry: GeometryJson, pattern: &str, data_size: u64) -> &PatternUpload {
        let key = (
            geometry.chunk_size,
            geometry.segments_per_chunk,
            pattern.to_string(),
            data_size,
        );
        let Self { memo, uploads } = self;
        uploads.entry(key).or_insert_with(|| {
            PatternUpload::build(memo, geometry.to_reference(), pattern, data_size)
        })
    }
}

fn hash_of(text: &str) -> Hash {
    Hash::try_from(hex::decode(text).expect("hex").as_slice()).expect("a hash is 32 bytes")
}

fn rejection_of_name(name: &str) -> Rejection {
    match name {
        "DataSizeOutOfRange"
        | "ChunkIndexOutOfRange"
        | "SegmentIndexOutOfRange"
        | "SegmentRangeOutOfRange" => Rejection::Range,
        "InvalidChunkLength" | "InvalidSegmentLength" | "InvalidSegmentRangeLength" => {
            Rejection::ByteLength
        }
        "InvalidProofLength" => Rejection::ProofLength,
        "ChunkIndexMismatch" => Rejection::ChunkIndex,
        "ChunkRootMismatch" => Rejection::ChunkRoot,
        "CommitmentMismatch" => Rejection::Commitment,
        _ => panic!("unknown expected error {name}"),
    }
}

#[test]
fn vector_directory_holds_exactly_the_checked_files() {
    let mut names: Vec<String> = fs::read_dir(vector_directory())
        .expect("vectors directory")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .into_string()
                .expect("utf-8 name")
        })
        .filter(|name| name.ends_with(".json"))
        .collect();
    names.sort();
    assert_eq!(names, VECTOR_FILE_NAMES);
}

#[test]
fn reference_matches_primitive_vectors() {
    let file = read_vector_file::<PrimitiveCase>("primitives.json");
    let mut uploads = UploadSet::default();
    for case in &file.cases {
        match case {
            PrimitiveCase::Leaf {
                pattern,
                data_size,
                hash,
            } => {
                let bytes = pattern_bytes(pattern, 0, usize::try_from(*data_size).unwrap());
                assert_eq!(hex_of(&reference::leaf(&bytes)), *hash, "leaf {data_size}");
            }
            PrimitiveCase::Node { left, right, hash } => {
                let left_leaf = reference::leaf(&pattern_bytes(
                    &left.pattern,
                    0,
                    usize::try_from(left.data_size).unwrap(),
                ));
                let right_leaf = reference::leaf(&pattern_bytes(
                    &right.pattern,
                    0,
                    usize::try_from(right.data_size).unwrap(),
                ));
                assert_eq!(hex_of(&reference::node(&left_leaf, &right_leaf)), *hash);
            }
            PrimitiveCase::DataCommitment {
                data_root,
                data_size,
                geometry,
                hash,
            } => {
                let commitment = reference::data_commitment(
                    &geometry.to_reference(),
                    &hash_of(data_root),
                    *data_size,
                );
                assert_eq!(hex_of(&commitment), *hash, "data_commitment {data_size}");
            }
            PrimitiveCase::Empty { empty_height, hash } => {
                assert_eq!(
                    hex_of(&reference::empty(*empty_height)),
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
                let upload = uploads.get(*geometry, pattern, *data_size);
                assert_eq!(hex_of(&upload.commitment()), *commitment);
                // The index is a hash input: it need not be a chunk of this upload.
                let key = reference::chunk_key(&upload.commitment(), *chunk_index);
                assert_eq!(hex_of(&key), *hash, "chunk_key {chunk_index}");
            }
            PrimitiveCase::ChunkLeaf {
                chunk_index,
                chunk_root,
                hash,
            } => {
                let leaf = reference::chunk_leaf(*chunk_index, &hash_of(chunk_root));
                assert_eq!(hex_of(&leaf), *hash, "chunk_leaf {chunk_index}");
            }
        }
    }
}

#[test]
fn reference_matches_noted_tree_vectors() {
    let file = read_vector_file::<NotedTreeCase>("noted_tree.json");
    for case in file.cases {
        match case {
            NotedTreeCase::Positive {
                name,
                leaves,
                root,
                proofs,
            } => {
                let leaves = reference_noted_leaves(&leaves);
                let expected_root = reference::noted_root(&reference::TEST_NOTED_DOMAIN, &leaves);
                assert_eq!(hex_of(&expected_root), root, "{name}");
                for vector in proofs {
                    let proof = reference::noted_proof(
                        &reference::TEST_NOTED_DOMAIN,
                        &leaves,
                        vector.leaf_index,
                    );
                    assert_eq!(hex_of(&proof), vector.proof, "{name}");
                    assert_eq!(
                        reference::validate_noted(
                            &reference::TEST_NOTED_DOMAIN,
                            &expected_root,
                            vector.leaf_index,
                            leaves.len(),
                            &proof,
                        ),
                        Ok((hash_of(&vector.value), vector.start, vector.end)),
                        "{name}"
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
                let leaves = reference_noted_leaves(&leaves);
                let proof = hex::decode(proof).expect("proof hex");
                let honest = reference::noted_root(&reference::TEST_NOTED_DOMAIN, &leaves);
                if matches!(
                    name.as_str(),
                    "rule_a_leaf_note" | "rule_b_right_pivot" | "rule_c_left_pivot"
                ) {
                    let forged = reference::forged_noted_root(
                        &reference::TEST_NOTED_DOMAIN,
                        leaf_index,
                        leaf_count,
                        &proof,
                    );
                    assert_eq!(hex_of(&forged), root, "{name}");
                    assert_ne!(hex_of(&honest), root, "{name}");
                } else if name == "nonzero_root_at_zero_count" {
                    assert_ne!(hex_of(&honest), root, "{name}");
                } else {
                    assert_eq!(hex_of(&honest), root, "{name}");
                }
                assert_eq!(
                    reference::validate_noted(
                        &reference::TEST_NOTED_DOMAIN,
                        &hash_of(&root),
                        leaf_index,
                        leaf_count,
                        &proof,
                    ),
                    Err(expected_error.as_str()),
                    "{name}"
                );
            }
        }
    }
}

fn reference_noted_leaves(leaves: &[NotedLeafVector]) -> Vec<(Hash, u64)> {
    leaves
        .iter()
        .map(|leaf| (hash_of(&leaf.value), leaf.size))
        .collect()
}

#[test]
fn reference_matches_tx_root_vectors() {
    let file = read_vector_file::<TxRootCase>("tx_root.json");
    for case in file.cases {
        let entries: Vec<reference::TxRootEntry> = case
            .entries
            .iter()
            .map(|entry| reference::TxRootEntry {
                ledger_id: entry.ledger_id,
                tx_id: hash_of(&entry.tx_id),
                data_root: hash_of(&entry.data_root),
                data_size: entry.data_size,
                prefix_size: entry.prefix_size,
                metadata_format: entry.metadata_format,
                chunk_size: entry.chunk_size,
            })
            .collect();
        let declared_count = case.leaf_count.is_some();
        if matches!(
            case.name.as_str(),
            "index_0_of_u32_max"
                | "index_0_of_u32_max_flipped_sibling"
                | "index_0_of_u32_max_short_path"
        ) {
            assert_eq!(case.leaf_count, Some(u64::from(u32::MAX)), "{}", case.name);
        }
        let leaf_count = case
            .leaf_count
            .map(|count| usize::try_from(count).expect("N fits usize"))
            .unwrap_or(entries.len());
        if case.expected_error.is_none() && !declared_count {
            assert_eq!(
                hex_of(&reference::tx_root(&entries)),
                case.root,
                "{}",
                case.name
            );
            for vector in &case.proofs {
                assert_eq!(
                    hex_of(&reference::tx_root_proof(&entries, vector.entry_index)),
                    vector.proof,
                    "{} entry {}",
                    case.name,
                    vector.entry_index
                );
                assert_eq!(
                    reference::tx_root_range(&entries, vector.entry_index),
                    (vector.start, vector.end, vector.block_total_chunks),
                    "{} entry {}",
                    case.name,
                    vector.entry_index
                );
            }
        }
        let root = hash_of(&case.root);
        for vector in &case.proofs {
            let proof = hex::decode(&vector.proof).expect("proof hex");
            let entry = &entries[vector.entry_index];
            let result = if let Some(trusted_start) = case.trusted_start {
                reference::verify_tx_root_path_at_offset(
                    &root,
                    vector.entry_index,
                    leaf_count,
                    &proof,
                    entry,
                    trusted_start,
                )
            } else {
                reference::verify_tx_root_path(&root, vector.entry_index, leaf_count, &proof, entry)
            };
            match case.expected_error.as_deref() {
                None => {
                    let (start, end, block_total) = result.expect(&case.name);
                    assert_eq!(
                        (start, end, block_total),
                        (vector.start, vector.end, vector.block_total_chunks),
                        "{}",
                        case.name
                    );
                    // The range comes from the path header, not from the JSON fields.
                    assert_eq!(start.to_be_bytes(), proof[..8], "{}", case.name);
                    assert_eq!(block_total.to_be_bytes(), proof[8..16], "{}", case.name);
                }
                Some(expected) => {
                    assert_eq!(result.expect_err(&case.name), expected, "{}", case.name);
                }
            }
        }
    }
}

/// A changed block total in the path header must fail even when the JSON range stays honest.
#[test]
fn reference_rejects_a_changed_max_depth_header() {
    let file = read_vector_file::<TxRootCase>("tx_root.json");
    let case = file
        .cases
        .iter()
        .find(|case| case.name == "index_0_of_u32_max")
        .expect("max-depth case");
    let entry = reference::TxRootEntry {
        ledger_id: case.entries[0].ledger_id,
        tx_id: hash_of(&case.entries[0].tx_id),
        data_root: hash_of(&case.entries[0].data_root),
        data_size: case.entries[0].data_size,
        prefix_size: case.entries[0].prefix_size,
        metadata_format: case.entries[0].metadata_format,
        chunk_size: case.entries[0].chunk_size,
    };
    let mut proof = hex::decode(&case.proofs[0].proof).expect("proof hex");
    proof[8] ^= 0x01;
    let leaf_count = usize::try_from(case.leaf_count.expect("declared count")).expect("N fits");
    let error = reference::verify_tx_root_path(
        &hash_of(&case.root),
        case.proofs[0].entry_index,
        leaf_count,
        &proof,
        &entry,
    )
    .expect_err("a changed path header must not open the root");
    assert_eq!(error, "root_mismatch");
}

fn check_root_file(file_name: &str) {
    let file = read_vector_file::<RootCase>(file_name);
    let geometry = file.geometry.expect("root file geometry");
    let mut uploads = UploadSet::default();
    for case in &file.cases {
        let label = format!("{file_name} {} {}", case.pattern, case.data_size);
        let upload = uploads.get(geometry, &case.pattern, case.data_size);
        assert_eq!(upload.chunk_count(), case.chunk_count, "{label}");
        let chunk_roots: Vec<String> = upload.chunk_roots.iter().map(|root| hex_of(root)).collect();
        assert_eq!(chunk_roots, case.chunk_roots, "{label} chunk roots");
        let chunk_leaves: Vec<String> = upload
            .chunk_leaves
            .iter()
            .map(|leaf| hex_of(leaf))
            .collect();
        assert_eq!(chunk_leaves, case.chunk_leaves, "{label} chunk leaves");
        assert_eq!(hex_of(&upload.data_root()), case.data_root, "{label}");
        assert_eq!(
            hex_of(&upload.commitment()),
            case.data_commitment,
            "{label}"
        );
    }
}

#[test]
fn reference_matches_testing_root_vectors() {
    check_root_file("roots_testing.json");
}

#[test]
fn reference_matches_mainnet_root_vectors() {
    check_root_file("roots_mainnet.json");
}

#[test]
fn reference_matches_ingress_vectors() {
    let file = read_vector_file::<IngressCase>("ingress.json");
    let mut uploads = UploadSet::default();
    for case in &file.cases {
        let upload = uploads.get(case.geometry, &case.pattern, case.data_size);
        let commitment = upload.commitment();
        assert_eq!(hex_of(&commitment), case.data_commitment);
        let signer_bytes = hex::decode(&case.signer).expect("signer hex");
        let signer = <[u8; 20]>::try_from(signer_bytes.as_slice()).expect("signer is 20 bytes");
        let data = pattern_bytes(
            &case.pattern,
            0,
            usize::try_from(case.data_size).expect("data size fits usize"),
        );
        let signer_chunk_roots = (case.chunk_start..case.chunk_end)
            .map(|chunk_index| {
                let chunk = upload.chunk_bytes(chunk_index);
                reference::ingress_chunk_root(&upload.geometry, &signer, &chunk)
            })
            .collect::<Vec<_>>();
        assert_eq!(
            signer_chunk_roots
                .iter()
                .map(|root| hex_of(root))
                .collect::<Vec<_>>(),
            case.signer_chunk_roots
        );
        assert_eq!(
            hex_of(&reference::ingress_range_root(
                case.chunk_start,
                &signer_chunk_roots
            )),
            case.range_root
        );
        let root = reference::ingress_root(
            &upload.geometry,
            &commitment,
            case.data_size,
            &signer,
            case.chunk_start,
            case.chunk_end,
            &data,
        );
        assert_eq!(hex_of(&root), case.ingress_root);
    }
}

#[derive(Deserialize)]
struct IngressProofSignatureCase {
    name: String,
    chunk_size: u64,
    segments_per_chunk: u32,
    chain_id: u64,
    tx_id_hex: String,
    data_root_hex: String,
    data_size: u64,
    chunk_start: u32,
    chunk_end: u32,
    ingress_root_hex: String,
    anchor_hex: String,
    commitment_hex: String,
    digest_hex: String,
    message_len: usize,
}

#[test]
fn reference_matches_ingress_proof_signature_vectors() {
    let path = vector_directory().join("ingress-proof-signature.json");
    let text = fs::read_to_string(&path).expect("read ingress-proof-signature.json");
    let cases: Vec<IngressProofSignatureCase> =
        serde_json::from_str(&text).expect("parse ingress-proof-signature.json");
    assert_eq!(cases.len(), 3);
    for case in &cases {
        assert_eq!(case.message_len, 144, "{}", case.name);
        let geometry = reference::Geometry::new(case.chunk_size, case.segments_per_chunk)
            .expect("vector geometry");
        let commitment =
            reference::data_commitment(&geometry, &hash_of(&case.data_root_hex), case.data_size);
        assert_eq!(hex_of(&commitment), case.commitment_hex, "{}", case.name);
        let digest = reference::ingress_proof_signing_digest(
            &geometry,
            case.chain_id,
            &hash_of(&case.tx_id_hex),
            &hash_of(&case.data_root_hex),
            case.data_size,
            case.chunk_start,
            case.chunk_end,
            &hash_of(&case.ingress_root_hex),
            &hash_of(&case.anchor_hex),
        );
        assert_eq!(hex_of(&digest), case.digest_hex, "{}", case.name);
    }
}

#[test]
fn reference_rederives_every_printed_ingress_value() {
    let signer = [0x31; 20];
    assert_eq!(
        hex_of(&reference::ingress_segment_leaf(&signer, b"segment")),
        "81cdfa25874d8a371e7feba55449384558d9183fb6fbe330ad129973b2d1c380"
    );
    assert_eq!(
        hex_of(&reference::ingress_empty(&signer, 0)),
        "d5f0b6ed01ddf2be8e2d2757d65f5db686892d26da13d3688094072da572100c"
    );

    let cases = [
        (
            Geometry::new(32, 4).unwrap(),
            "5f40360cd3431c0ba40634c47d4ec1cc47a2162d9b8e440c9ab62a966f8b38b0",
            "6e9e3f444de28fbb7be324383b9ace013d66d0764964ea7b9297b683e206becd",
            "a3c0584f494efb630fdab0303f4568153d638b9ed7bb16f5bc3a2423af19838e",
            "7bd85dd4531b2d5eb81740a5bbb64ea92312d3c4e5dd1e6e0f84a719a46cfa6d",
        ),
        (
            Geometry::new(262_144, 64).unwrap(),
            "289ea41644a5810c85a5b439163441376c68b3bf9a04135f35ae03a4518043a7",
            "b3b6e29c0bb2cbcd0d456a3d9f5af16d8932b87e8355fa6d19e44891600dd04c",
            "96f1926be4f187eaf5093107ebe573513d436e7013091e5c993a4defea968c71",
            "50353e2442d130c8c6709c0f71917d5fa3c6a5e37d97bdb7b029a3564dd79d63",
        ),
    ];
    for (geometry, expected_empty, expected_chunk, expected_range_root, expected_root) in cases {
        let data_size = geometry.chunk_size + 1;
        let data = pattern_bytes(MOD251, 0, usize::try_from(data_size).unwrap());
        let chunk_roots = data
            .chunks(usize::try_from(geometry.chunk_size).unwrap())
            .map(|chunk| reference::chunk_root(&geometry, chunk))
            .collect::<Vec<_>>();
        let chunk_leaves = reference::chunk_leaves(&chunk_roots);
        let data_root = reference::data_root(&chunk_leaves);
        let commitment = reference::data_commitment(&geometry, &data_root, data_size);
        assert_eq!(
            hex_of(&reference::ingress_empty(
                &signer,
                geometry.subtree_height()
            )),
            expected_empty
        );
        assert_eq!(
            hex_of(&reference::ingress_chunk_root(
                &geometry,
                &signer,
                &data[usize::try_from(geometry.chunk_size).unwrap()..],
            )),
            expected_chunk
        );
        assert_eq!(
            hex_of(&reference::ingress_range_root(
                0,
                &data
                    .chunks(usize::try_from(geometry.chunk_size).unwrap())
                    .map(|chunk| reference::ingress_chunk_root(&geometry, &signer, chunk))
                    .collect::<Vec<_>>(),
            )),
            expected_range_root
        );
        assert_eq!(
            hex_of(&reference::ingress_root(
                &geometry,
                &commitment,
                data_size,
                &signer,
                0,
                2,
                &data,
            )),
            expected_root
        );
    }
}

#[test]
fn reference_matches_chunk_proof_vectors() {
    let file = read_vector_file::<ChunkProofCase>("chunk_proofs.json");
    let mut uploads = UploadSet::default();
    for case in &file.cases {
        let label = format!(
            "chunk proof n={} c={} chunk_size={}",
            case.data_size, case.chunk_index, case.geometry.chunk_size
        );
        assert_eq!(case.pattern, MOD251, "{label}");
        let upload = uploads.get(case.geometry, &case.pattern, case.data_size);
        assert_eq!(upload.chunk_count(), case.chunk_count, "{label}");
        assert_eq!(
            reference::depth(case.chunk_index, case.chunk_count),
            case.depth,
            "{label}"
        );
        let commitment = upload.commitment();
        assert_eq!(hex_of(&commitment), case.data_commitment, "{label}");
        assert_eq!(
            case.size_proof,
            case.chunk_index == reference::rightmost_chunk(&upload.geometry, case.data_size),
            "{label} size_proof"
        );
        let proof = upload.chunk_proof(case.chunk_index);
        assert_eq!(hex_of(&proof), case.proof, "{label}");
        reference::verify_chunk(
            &upload.geometry,
            &commitment,
            case.data_size,
            case.chunk_index,
            &upload.chunk_bytes(case.chunk_index),
            &proof,
        )
        .unwrap_or_else(|rejection| panic!("{label}: {rejection:?}"));
    }
}

#[test]
fn reference_matches_segment_proof_vectors() {
    let file = read_vector_file::<SegmentProofCase>("segment_proofs.json");
    let mut uploads = UploadSet::default();
    for case in &file.cases {
        let label = format!(
            "segment proof n={} c={} j={} chunk_size={}",
            case.data_size, case.chunk_index, case.segment_index, case.geometry.chunk_size
        );
        assert_eq!(case.pattern, MOD251, "{label}");
        let upload = uploads.get(case.geometry, &case.pattern, case.data_size);
        assert_eq!(upload.chunk_count(), case.chunk_count, "{label}");
        let segment_length =
            upload
                .geometry
                .segment_len(case.data_size, case.chunk_index, case.segment_index);
        assert_eq!(segment_length, case.segment_length, "{label}");
        assert_eq!(
            case.size_proof,
            (case.chunk_index, case.segment_index)
                == reference::rightmost_segment(&upload.geometry, case.data_size),
            "{label} size_proof"
        );
        let segment = upload.segment_bytes(case.chunk_index, case.segment_index);
        if case.replaced_leaf.is_some() {
            // spec §5: a bad hash in an empty leaf of a mixed sibling does not
            // fail these data segments. The commitment is the malicious one.
            assert_ne!(
                hex_of(&upload.commitment()),
                case.data_commitment,
                "{label}"
            );
        } else {
            assert_eq!(
                hex_of(&upload.commitment()),
                case.data_commitment,
                "{label}"
            );
            let proof = upload.segment_proof(case.chunk_index, case.segment_index);
            assert_eq!(hex_of(&proof), case.proof, "{label}");
        }
        reference::verify_segment(
            &upload.geometry,
            &hash_of(&case.data_commitment),
            case.data_size,
            case.chunk_index,
            case.segment_index,
            &segment,
            &hex::decode(&case.proof).expect("hex"),
        )
        .unwrap_or_else(|rejection| panic!("{label}: {rejection:?}"));
    }
}

#[test]
fn reference_matches_segment_range_proof_vectors() {
    let file = read_vector_file::<SegmentRangeProofCase>("segment_range_proofs.json");
    let geometry = file.geometry.expect("range proof geometry");
    let mut uploads = UploadSet::default();
    for case in &file.cases {
        let label = format!(
            "segment range n={} first={} count={}",
            case.data_size, case.first_segment, case.segment_count
        );
        let upload = uploads.get(geometry, &case.pattern, case.data_size);
        assert_eq!(
            hex_of(&upload.commitment()),
            case.data_commitment,
            "{label}"
        );
        let proof = upload.segment_range_proof(case.first_segment, case.segment_count);
        assert_eq!(hex_of(&proof), case.proof, "{label}");
        let expected_length = (case.first_segment + case.segment_count)
            .checked_mul(upload.geometry.segment_size())
            .unwrap()
            .min(case.data_size)
            - case.first_segment * upload.geometry.segment_size();
        assert_eq!(expected_length, case.byte_length, "{label}");
        let bytes = pattern_bytes(
            &case.pattern,
            case.first_segment * upload.geometry.segment_size(),
            usize::try_from(expected_length).unwrap(),
        );
        reference::verify_segment_range(
            &upload.geometry,
            &upload.commitment(),
            case.data_size,
            case.first_segment,
            &bytes,
            &proof,
        )
        .unwrap_or_else(|rejection| panic!("{label}: {rejection:?}"));
    }
}

#[test]
fn reference_rejects_segment_range_negative_vectors() {
    let file = read_vector_file::<SegmentRangeNegativeCase>("segment_range_negative.json");
    let geometry_json = file.geometry.expect("range proof geometry");
    let mut uploads = UploadSet::default();
    for case in &file.cases {
        let upload = uploads.get(geometry_json, &case.pattern, case.data_size);
        assert_eq!(
            hex_of(&upload.commitment()),
            case.data_commitment,
            "{}",
            case.name
        );
        let mut proof =
            upload.segment_range_proof(case.proof_first_segment, case.proof_segment_count);
        match case.mutation.as_str() {
            "flip_boundary_bit0" => {
                let sibling_index = usize::try_from(case.sibling_index.expect("sibling index"))
                    .expect("sibling index fits");
                // Three in-chunk siblings, two chunk root items, two chunk-level siblings.
                let offset = if sibling_index < 3 {
                    sibling_index * reference::HASH_SIZE
                } else {
                    sibling_index * reference::HASH_SIZE + 2 * reference::CHUNK_ROOT_ITEM_SIZE
                };
                proof[offset] ^= 1;
            }
            // The first chunk root item follows three in-chunk siblings.
            "flip_first_chunk_index_bit0" => proof[3 * reference::HASH_SIZE + 3] ^= 1,
            "flip_first_chunk_root_bit0" => proof[3 * reference::HASH_SIZE + 4] ^= 1,
            "append_one_zero_hash" => {
                proof.extend_from_slice(&[0_u8; reference::HASH_SIZE]);
            }
            "drop_one_boundary_hash" => {
                assert!(proof.len() >= 2 * reference::HASH_SIZE);
                proof.drain(..reference::HASH_SIZE);
            }
            "wrong_first_segment" | "bytes_one_segment_longer" | "bytes_one_segment_shorter" => {}
            mutation => panic!("unknown range mutation {mutation}"),
        }
        assert_eq!(hex_of(&proof), case.proof, "{}", case.name);
        let byte_start = case.proof_first_segment * upload.geometry.segment_size();
        let byte_end = ((case.proof_first_segment + case.byte_segment_count)
            * upload.geometry.segment_size())
        .min(case.data_size);
        let bytes = pattern_bytes(
            &case.pattern,
            byte_start,
            usize::try_from(byte_end - byte_start).unwrap(),
        );
        assert_eq!(
            reference::verify_segment_range(
                &upload.geometry,
                &upload.commitment(),
                case.data_size,
                case.first_segment,
                &bytes,
                &proof,
            ),
            Err(rejection_of_name(&case.expected_error)),
            "{}",
            case.name
        );
    }
}

#[test]
fn reference_matches_multi_segment_vectors() {
    let file = read_vector_file::<MultiSegmentCase>("multi_segment.json");
    let geometry = file.geometry.expect("multi-segment geometry");
    let mut uploads = UploadSet::default();
    for case in &file.cases {
        let upload = uploads.get(geometry, &case.pattern, case.data_size);
        assert_eq!(hex_of(&upload.commitment()), case.data_commitment);
        for chunk in &case.chunks {
            let label = format!("multi-segment chunk {}", chunk.chunk_index);
            let chunk_proof = upload.chunk_proof(chunk.chunk_index);
            assert_eq!(hex_of(&chunk_proof), chunk.chunk_proof, "{label}");
            for segment in &chunk.segments {
                let label = format!("{label} segment {}", segment.segment_index);
                let full_proof = upload.segment_proof(chunk.chunk_index, segment.segment_index);
                let siblings_length =
                    reference::HASH_SIZE * upload.geometry.subtree_height() as usize;
                assert_eq!(
                    hex_of(&full_proof[..siblings_length]),
                    segment.in_chunk_siblings,
                    "{label}"
                );
                // spec §5: the full proof is the siblings, then the shared chunk proof.
                assert_eq!(
                    &full_proof[siblings_length..],
                    chunk_proof.as_slice(),
                    "{label}"
                );
                reference::verify_segment(
                    &upload.geometry,
                    &upload.commitment(),
                    case.data_size,
                    chunk.chunk_index,
                    segment.segment_index,
                    &upload.segment_bytes(chunk.chunk_index, segment.segment_index),
                    &full_proof,
                )
                .unwrap_or_else(|rejection| panic!("{label}: {rejection:?}"));
            }
        }
    }
}

/// Mutations whose commitment in the file is the honest commitment of the source upload.
fn commitment_is_honest(mutation: &str) -> bool {
    !matches!(
        mutation,
        "segment_equals_left_and_right"
            | "pinned_sibling_not_empty"
            | "bad_empty_leaf"
            | "index_out_of_range"
            | "data_size_zero"
            | "chunk_proof_at_moved_index"
            | "rightmost_proof_of_claimed_size"
            | "commitment_over_chunk_root"
            | "padding_slot_as_rightmost_segment"
    )
}

/// Inputs of the cases that claim another size, another index, or another
/// commitment (spec §6, §9). The reference rebuilds the file's proof and
/// commitment and returns the verifier bytes. `None` for every other mutation.
fn claimed_inputs(
    uploads: &mut UploadSet,
    geometry: GeometryJson,
    case: &NegativeCase,
) -> Option<Vec<u8>> {
    let name = case.name.as_str();
    let pattern = case.pattern.as_deref().unwrap_or(MOD251);
    let (bytes, proof, commitment) = match case.mutation.as_str() {
        "chunk_proof_at_moved_index" => {
            // The honest bytes, root and siblings of another chunk, with the claimed index.
            let source = uploads.get(geometry, pattern, case.source_data_size);
            let proof_chunk_index = case.proof_chunk_index.expect("proof chunk index");
            let mut proof = source.chunk_proof(proof_chunk_index);
            proof[..4].copy_from_slice(&case.chunk_index.to_be_bytes());
            let commitment =
                reference::data_commitment(&source.geometry, &source.data_root(), case.data_size);
            (source.chunk_bytes(proof_chunk_index), proof, commitment)
        }
        "rightmost_proof_of_claimed_size" => {
            // The claimed upload's own rightmost proof against the source root.
            let source_root = uploads
                .get(geometry, pattern, case.source_data_size)
                .data_root();
            let claimed = uploads.get(geometry, pattern, case.data_size);
            let (chunk_index, segment_index) =
                reference::rightmost_segment(&claimed.geometry, case.data_size);
            assert_eq!(case.chunk_index, chunk_index, "{name}: rightmost chunk");
            let (bytes, proof) = match case.segment_index {
                None => (
                    claimed.chunk_bytes(chunk_index),
                    claimed.chunk_proof(chunk_index),
                ),
                Some(claimed_segment_index) => {
                    assert_eq!(
                        claimed_segment_index, segment_index,
                        "{name}: rightmost segment"
                    );
                    (
                        claimed.segment_bytes(chunk_index, segment_index),
                        claimed.segment_proof(chunk_index, segment_index),
                    )
                }
            };
            let commitment =
                reference::data_commitment(&claimed.geometry, &source_root, case.data_size);
            (bytes, proof, commitment)
        }
        "commitment_over_chunk_root" => {
            // A commitment whose root is the chunk root, not the chunk leaf.
            let source = uploads.get(geometry, pattern, case.source_data_size);
            assert_eq!(source.chunk_count(), 1, "{name}: one chunk");
            let bytes = source.chunk_bytes(case.chunk_index);
            let commitment = reference::data_commitment(
                &source.geometry,
                &reference::chunk_root(&source.geometry, &bytes),
                case.data_size,
            );
            (bytes, source.chunk_proof(case.chunk_index), commitment)
        }
        "padding_slot_as_rightmost_segment" => {
            // The source siblings of a padding slot, the claimed upload's bytes there.
            let segment_index = case.segment_index.expect("segment index");
            let source = uploads.get(geometry, pattern, case.source_data_size);
            let proof = source.segment_proof(case.chunk_index, segment_index);
            let commitment =
                reference::data_commitment(&source.geometry, &source.data_root(), case.data_size);
            let claimed = uploads.get(geometry, pattern, case.data_size);
            assert_eq!(
                (case.chunk_index, segment_index),
                reference::rightmost_segment(&claimed.geometry, case.data_size),
                "{name}: rightmost segment of the claimed size"
            );
            (
                claimed.segment_bytes(case.chunk_index, segment_index),
                proof,
                commitment,
            )
        }
        _ => return None,
    };
    assert_eq!(hex_of(&proof), case.proof, "{name} proof");
    assert_eq!(hex_of(&commitment), case.commitment, "{name} commitment");
    Some(bytes)
}

#[test]
fn reference_matches_negative_vectors() {
    let file = read_vector_file::<NegativeCase>("negative.json");
    let file_geometry = file.geometry.expect("negative file geometry");
    let mut uploads = UploadSet::default();
    for case in &file.cases {
        let name = case.name.as_str();
        let geometry_json = case.geometry.unwrap_or(file_geometry);
        let geometry = geometry_json.to_reference();
        let expected = Err(rejection_of_name(&case.expected_error));
        let commitment = hash_of(&case.commitment);
        let proof = hex::decode(&case.proof).expect("hex");
        let is_segment_check = case.check == "verify_segment";
        let segment_index = case.segment_index.unwrap_or(0);

        // Range cases hand the verifier bytes that cannot matter: the range
        // check runs first (spec §5). The two-digest case carries its own bytes.
        let mut bytes = Vec::new();
        if case.mutation == "segment_equals_left_and_right" {
            bytes.extend_from_slice(&hash_of(case.left.as_deref().expect("left")));
            bytes.extend_from_slice(&hash_of(case.right.as_deref().expect("right")));
        } else if let Some(claimed_bytes) = claimed_inputs(&mut uploads, geometry_json, case) {
            bytes = claimed_bytes;
        } else if !matches!(
            case.mutation.as_str(),
            "index_out_of_range" | "data_size_zero"
        ) {
            let pattern = case.pattern.as_deref().expect("pattern");
            let upload = uploads.get(geometry_json, pattern, case.source_data_size);
            if commitment_is_honest(&case.mutation) {
                assert_eq!(hex_of(&upload.commitment()), case.commitment, "{name}");
            }
            bytes = if is_segment_check {
                upload.segment_bytes(case.chunk_index, segment_index)
            } else {
                upload.chunk_bytes(case.chunk_index)
            };
            match case.mutation.as_str() {
                "drop_last_chunk_byte" => {
                    bytes.pop();
                }
                "append_zero_chunk_byte" => bytes.push(0),
                "zero_pad_segment" => {
                    bytes.resize(usize::try_from(geometry.segment_size()).unwrap(), 0);
                }
                _ => {}
            }
            // Where the file proof is an honest proof, the reference builds the same bytes.
            let honest_proof = match case.mutation.as_str() {
                "honest_chunk" | "drop_last_chunk_byte" | "append_zero_chunk_byte" => {
                    Some(upload.chunk_proof(case.chunk_index))
                }
                "proof_from_other_chunk" => {
                    Some(upload.chunk_proof(case.proof_chunk_index.expect("proof chunk index")))
                }
                "zero_pad_segment" => Some(upload.segment_proof(case.chunk_index, segment_index)),
                _ => None,
            };
            if let Some(honest_proof) = honest_proof {
                assert_eq!(hex_of(&honest_proof), case.proof, "{name}");
            }
        }

        let outcome = if is_segment_check {
            reference::verify_segment(
                &geometry,
                &commitment,
                case.data_size,
                case.chunk_index,
                segment_index,
                &bytes,
                &proof,
            )
        } else {
            reference::verify_chunk(
                &geometry,
                &commitment,
                case.data_size,
                case.chunk_index,
                &bytes,
                &proof,
            )
        };
        assert_eq!(outcome, expected, "{name}");
    }
}

// ---------------------------------------------------------------------------
// C. The crate against the reference
// ---------------------------------------------------------------------------

mod differential {
    use super::pattern_bytes;
    use super::{BTreeSet, Geometry, Hash, MOD251, Rejection, reference};
    use irys_data_tree::{
        DataCommitment, DataTree, Geometry as CrateGeometry, MAX_SUBTREE_HEIGHT, SubtreeHeight,
        VerifyError, depth, empty,
    };

    /// spec §2 mainnet geometry.
    const MAINNET_CHUNK_SIZE: u64 = 262_144;
    const MAINNET_SEGMENTS_PER_CHUNK: u32 = 64;
    /// spec §2 testing geometry.
    const TESTING_CHUNK_SIZE: u64 = 32;
    const TESTING_SEGMENTS_PER_CHUNK: u32 = 4;

    /// Chunk counts for which `depth(c, C)` is compared.
    const DEPTH_CHUNK_COUNT_LIMIT: u32 = 130;

    /// Chunks in the largest uploads of the small geometries (at least 40, so
    /// the chunk level has 5 or 6 levels and several carried nodes).
    const SMALL_GEOMETRY_CHUNK_LIMIT: u64 = 40;

    /// Chunks whose every size is compared in the geometries that are not the
    /// testing geometry. Their larger uploads are compared at chunk boundaries.
    const DENSE_CHUNK_LIMIT: u64 = 10;

    /// Chunks of the boundary sizes in the maximum-segments geometry.
    const MAX_SEGMENT_GEOMETRY_CHUNK_LIMIT: u64 = 12;

    /// Bit flipped in a proof or byte string: bit 0 of the byte.
    const FLIPPED_BIT: u8 = 1;

    /// A geometry as the reference and as the crate build it.
    struct Pair {
        reference: Geometry,
        crate_geometry: CrateGeometry,
    }

    impl Pair {
        fn new(chunk_size: u64, segments_per_chunk: u32) -> Self {
            Self {
                reference: Geometry::new(chunk_size, segments_per_chunk)
                    .expect("reference geometry"),
                crate_geometry: CrateGeometry::new(chunk_size, segments_per_chunk)
                    .expect("crate geometry"),
            }
        }
    }

    /// Which sizes, chunks and segments one geometry covers.
    struct Plan {
        chunk_size: u64,
        segments_per_chunk: u32,
        /// Sizes whose roots, keys, proofs and honest verification are compared.
        sizes: Vec<u64>,
        /// Sizes that also run the mutated-input comparison. A subset of `sizes`.
        mutated_sizes: BTreeSet<u64>,
        /// Compare every segment index of every chunk in the honest checks.
        every_segment: bool,
    }

    /// Every size from 1 through `chunk_limit` chunks.
    fn all_sizes(chunk_size: u64, chunk_limit: u64) -> Vec<u64> {
        (1..=chunk_size * chunk_limit).collect()
    }

    /// Sizes at and around every chunk boundary, up to `chunk_limit` chunks.
    ///
    /// The chunk count, the last chunk length and the data segment count change
    /// at `k × chunk_size`, so the sizes just below, at and just above it are
    /// the cases where the shape changes.
    fn chunk_boundary_sizes(chunk_size: u64, chunk_limit: u64) -> BTreeSet<u64> {
        let mut sizes = BTreeSet::new();
        for chunk_number in 1..=chunk_limit {
            let boundary = chunk_number * chunk_size;
            sizes.extend([boundary - 1, boundary, boundary + 1]);
        }
        sizes.remove(&0);
        sizes.retain(|&size| size <= chunk_limit * chunk_size);
        sizes
    }

    /// Sizes just below, at and just above segment edges inside the first two chunks.
    ///
    /// The data segment count of the last chunk changes there, and so does the
    /// set of in-chunk siblings that spec §5 pins to `empty(level)`.
    fn segment_edge_sizes(chunk_size: u64, segments_per_chunk: u32, edges: &[u32]) -> Vec<u64> {
        let segment_size = chunk_size / u64::from(segments_per_chunk);
        let mut sizes = BTreeSet::new();
        for last_chunk_start in [0, chunk_size] {
            for &edge in edges {
                let size = last_chunk_start + u64::from(edge) * segment_size;
                sizes.extend([size - 1, size, size + 1]);
            }
        }
        sizes.remove(&0);
        sizes.into_iter().collect()
    }

    fn rejection_of(error: VerifyError) -> Rejection {
        match error {
            VerifyError::Size(_) => Rejection::Range,
            VerifyError::InvalidChunkLength { .. }
            | VerifyError::InvalidSegmentLength { .. }
            | VerifyError::InvalidSegmentRangeLength { .. } => Rejection::ByteLength,
            VerifyError::InvalidProofLength { .. } => Rejection::ProofLength,
            VerifyError::ChunkIndexMismatch { .. } => Rejection::ChunkIndex,
            VerifyError::ChunkRootMismatch => Rejection::ChunkRoot,
            VerifyError::ChunkPathCountMismatch { .. } => {
                panic!("a builder error, not a verifier error: {error}")
            }
            VerifyError::CommitmentMismatch => Rejection::Commitment,
        }
    }

    /// Which outcomes the comparisons produced, to show that none is vacuous.
    #[derive(Default)]
    struct Tally {
        accepted: usize,
        range: usize,
        byte_length: usize,
        proof_length: usize,
        chunk_index: usize,
        chunk_root: usize,
        commitment: usize,
    }

    impl Tally {
        fn record(&mut self, outcome: Result<(), Rejection>) {
            match outcome {
                Ok(()) => self.accepted += 1,
                Err(Rejection::Range) => self.range += 1,
                Err(Rejection::ByteLength) => self.byte_length += 1,
                Err(Rejection::ProofLength) => self.proof_length += 1,
                Err(Rejection::ChunkIndex) => self.chunk_index += 1,
                Err(Rejection::ChunkRoot) => self.chunk_root += 1,
                Err(Rejection::Commitment) => self.commitment += 1,
            }
        }

        fn assert_every_rejection_seen(&self) {
            assert!(self.accepted > 0, "no honest case accepted");
            assert!(self.range > 0, "no range rejection");
            assert!(self.byte_length > 0, "no byte-length rejection");
            assert!(self.proof_length > 0, "no proof-length rejection");
            assert!(self.chunk_index > 0, "no chunk-index rejection");
            assert!(self.chunk_root > 0, "no chunk-root rejection");
            assert!(self.commitment > 0, "no commitment rejection");
        }
    }

    /// One input to both verifiers. `what` names the change made to an honest input.
    struct Input {
        what: &'static str,
        /// Which hash, size or index `what` changed.
        detail: u64,
        data_size: u64,
        chunk_index: u32,
        /// `Some(j)` for a segment check, `None` for a chunk check.
        segment_index: Option<u32>,
        bytes: Vec<u8>,
        proof: Vec<u8>,
    }

    /// Run both verifiers, require the same outcome and the same rejection kind.
    fn compare_verifiers(
        pair: &Pair,
        commitment: &Hash,
        input: &Input,
        tally: &mut Tally,
    ) -> Result<(), Rejection> {
        let anchored = DataCommitment::from(*commitment);
        let (oracle, actual) = match input.segment_index {
            None => (
                reference::verify_chunk(
                    &pair.reference,
                    commitment,
                    input.data_size,
                    input.chunk_index,
                    &input.bytes,
                    &input.proof,
                ),
                crate::verify_chunk(
                    &pair.crate_geometry,
                    &anchored,
                    input.data_size,
                    input.chunk_index,
                    &input.bytes,
                    &input.proof,
                ),
            ),
            Some(segment_index) => (
                reference::verify_segment(
                    &pair.reference,
                    commitment,
                    input.data_size,
                    input.chunk_index,
                    segment_index,
                    &input.bytes,
                    &input.proof,
                ),
                crate::verify_segment(
                    &pair.crate_geometry,
                    &anchored,
                    input.data_size,
                    input.chunk_index,
                    segment_index,
                    &input.bytes,
                    &input.proof,
                ),
            ),
        };
        let actual = actual.map_err(rejection_of);
        assert_eq!(
            oracle,
            actual,
            "chunk_size {} segments_per_chunk {}: {} {}: n {} c {} j {:?}",
            pair.reference.chunk_size,
            pair.reference.segments_per_chunk,
            input.what,
            input.detail,
            input.data_size,
            input.chunk_index,
            input.segment_index
        );
        compare_chunk_root_openings(pair, commitment, input);
        tally.record(oracle);
        oracle
    }

    /// The chunk path inside this input. A segment proof stores it after the in-chunk siblings.
    fn chunk_path<'a>(pair: &Pair, input: &'a Input) -> &'a [u8] {
        match input.segment_index {
            None => input.proof.as_slice(),
            Some(_) => {
                let offset = pair.reference.subtree_height() as usize * reference::HASH_SIZE;
                input.proof.get(offset..).unwrap_or(&[])
            }
        }
    }

    fn opened_roots(
        roots: Result<Vec<irys_data_tree::NodeHash>, VerifyError>,
    ) -> Result<Vec<Hash>, Rejection> {
        roots
            .map(|roots| roots.into_iter().map(|root| *root.as_bytes()).collect())
            .map_err(rejection_of)
    }

    /// `verify_chunk_root` and the one-chunk `verify_chunk_root_range` see the same path.
    fn compare_chunk_root_openings(pair: &Pair, commitment: &Hash, input: &Input) {
        let path = chunk_path(pair, input);
        let anchored = DataCommitment::from(*commitment);
        let oracle = reference::verify_chunk_root(
            &pair.reference,
            commitment,
            input.data_size,
            input.chunk_index,
            path,
        );
        let actual = crate::verify_chunk_root(
            &pair.crate_geometry,
            &anchored,
            input.data_size,
            input.chunk_index,
            path,
        )
        .map(|root| *root.as_bytes())
        .map_err(rejection_of);
        assert_eq!(
            oracle,
            actual,
            "chunk root chunk_size {} segments_per_chunk {}: {} {}: n {} c {} j {:?}",
            pair.reference.chunk_size,
            pair.reference.segments_per_chunk,
            input.what,
            input.detail,
            input.data_size,
            input.chunk_index,
            input.segment_index
        );
        let oracle_range = reference::verify_chunk_root_range(
            &pair.reference,
            commitment,
            input.data_size,
            input.chunk_index,
            1,
            path,
        );
        let actual_range = opened_roots(crate::verify_chunk_root_range(
            &pair.crate_geometry,
            &anchored,
            input.data_size,
            input.chunk_index,
            1,
            path,
        ));
        assert_eq!(
            oracle_range,
            actual_range,
            "one-chunk range chunk_size {} segments_per_chunk {}: {} {}: n {} c {} j {:?}",
            pair.reference.chunk_size,
            pair.reference.segments_per_chunk,
            input.what,
            input.detail,
            input.data_size,
            input.chunk_index,
            input.segment_index
        );
    }

    fn compare_chunk_root_range(
        pair: &Pair,
        commitment: &Hash,
        data_size: u64,
        first_chunk: u32,
        chunk_count: u32,
        part: &[u8],
        what: &str,
    ) -> Result<Vec<Hash>, Rejection> {
        let oracle = reference::verify_chunk_root_range(
            &pair.reference,
            commitment,
            data_size,
            first_chunk,
            chunk_count,
            part,
        );
        let actual = opened_roots(crate::verify_chunk_root_range(
            &pair.crate_geometry,
            &DataCommitment::from(*commitment),
            data_size,
            first_chunk,
            chunk_count,
            part,
        ));
        assert_eq!(
            oracle, actual,
            "{what}: n {data_size} a {first_chunk} count {chunk_count}"
        );
        oracle
    }

    fn flip_bit(bytes: &mut [u8], index: usize) {
        bytes[index] ^= FLIPPED_BIT;
    }

    /// Every mutation of one honest input, one change at a time.
    fn mutated_inputs(pair: &Pair, honest: &Input) -> Vec<Input> {
        let geometry = &pair.reference;
        let chunk_count = geometry.chunk_count(honest.data_size);
        let make = |what: &'static str, detail: u64| Input {
            what,
            detail,
            data_size: honest.data_size,
            chunk_index: honest.chunk_index,
            segment_index: honest.segment_index,
            bytes: honest.bytes.clone(),
            proof: honest.proof.clone(),
        };
        let mut inputs = Vec::new();

        // Flip one bit in each in-chunk sibling, the chunk index, the chunk
        // root, and each chunk-level sibling in turn.
        let item = match honest.segment_index {
            Some(_) => geometry.subtree_height() as usize * reference::HASH_SIZE,
            None => 0,
        };
        let siblings = item + reference::CHUNK_ROOT_ITEM_SIZE;
        let offsets = (0..item)
            .step_by(reference::HASH_SIZE)
            .chain([item, item + 4])
            .chain((siblings..honest.proof.len()).step_by(reference::HASH_SIZE));
        for offset in offsets {
            let mut input = make("flip a bit at proof byte", offset as u64);
            flip_bit(&mut input.proof, offset);
            inputs.push(input);
        }

        // Wrong data size: one with the same chunk count, others with another count.
        let data_size = honest.data_size;
        let in_range = |size: &u64| (1..=geometry.max_data_size()).contains(size);
        let same_count = [data_size + 1, data_size - 1]
            .into_iter()
            .filter(in_range)
            .find(|&size| geometry.chunk_count(size) == chunk_count);
        let other_count = [
            data_size.checked_add(geometry.chunk_size),
            data_size.checked_sub(geometry.chunk_size),
        ]
        .into_iter()
        .flatten()
        .filter(in_range);
        for wrong_size in same_count.into_iter().chain(other_count) {
            let mut input = make("wrong data_size", wrong_size);
            input.data_size = wrong_size;
            inputs.push(input);
        }

        // Wrong chunk index: one past the end, and the next chunk (wrapping).
        let mut wrong_chunk_indexes = vec![chunk_count];
        if chunk_count > 1 {
            wrong_chunk_indexes.push((honest.chunk_index + 1) % chunk_count);
        }
        for wrong_chunk in wrong_chunk_indexes {
            let mut input = make("wrong chunk_index", u64::from(wrong_chunk));
            input.chunk_index = wrong_chunk;
            inputs.push(input);
        }

        // Wrong segment index: one past the end, and the next segment (wrapping).
        if let Some(segment_index) = honest.segment_index {
            let mut wrong_segment_indexes = vec![geometry.segments_per_chunk];
            if geometry.segments_per_chunk > 1 {
                wrong_segment_indexes.push((segment_index + 1) % geometry.segments_per_chunk);
            }
            for wrong_segment in wrong_segment_indexes {
                let mut input = make("wrong segment_index", u64::from(wrong_segment));
                input.segment_index = Some(wrong_segment);
                inputs.push(input);
            }
        }

        // Proof one hash short, without its chunk index, and one hash long.
        let mut short = make("proof one hash short", 0);
        short
            .proof
            .truncate(honest.proof.len() - reference::HASH_SIZE);
        inputs.push(short);
        let mut without_index = make("proof without the chunk index", 0);
        without_index.proof.drain(item..item + 4);
        inputs.push(without_index);
        let mut long_after_root = make("proof one hash long after the chunk root", 0);
        long_after_root
            .proof
            .splice(siblings..siblings, [0; reference::HASH_SIZE]);
        inputs.push(long_after_root);
        let mut long_at_end = make("proof one hash long at the end", 0);
        long_at_end
            .proof
            .extend_from_slice(&[0; reference::HASH_SIZE]);
        inputs.push(long_at_end);

        // Bytes one short, one long, and one changed byte (first and last).
        let mut short_bytes = make("bytes one short", 0);
        short_bytes.bytes.pop();
        inputs.push(short_bytes);
        let mut long_bytes = make("bytes one long", 0);
        long_bytes.bytes.push(0);
        inputs.push(long_bytes);
        if !honest.bytes.is_empty() {
            let mut changed_first = make("first byte changed", 0);
            flip_bit(&mut changed_first.bytes, 0);
            inputs.push(changed_first);
            let last_index = honest.bytes.len() - 1;
            let mut changed_last = make("last byte changed", last_index as u64);
            flip_bit(&mut changed_last.bytes, last_index);
            inputs.push(changed_last);
        }
        inputs
    }

    /// Segment indexes at the data edge (the spec §5 pin boundary), the middle and both ends.
    fn selected_segment_indexes(geometry: &Geometry, data_size: u64, chunk_index: u32) -> Vec<u32> {
        let data_segment_count = geometry
            .chunk_len(data_size, chunk_index)
            .div_ceil(geometry.segment_size());
        let data_segment_count = u32::try_from(data_segment_count).expect("segment count fits");
        let last = geometry.segments_per_chunk - 1;
        [
            0,
            data_segment_count.saturating_sub(1),
            data_segment_count,
            geometry.segments_per_chunk / 2,
            last,
        ]
        .into_iter()
        .filter(|&index| index <= last)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
    }

    /// Chunk indexes at both ends and the middle.
    fn selected_chunk_indexes(chunk_count: u32) -> Vec<u32> {
        [0, 1, chunk_count / 2, chunk_count - 1]
            .into_iter()
            .filter(|&index| index < chunk_count)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    fn compare_upload(pair: &Pair, plan: &Plan, data_size: u64, tally: &mut Tally) {
        let geometry = &pair.reference;
        let data = pattern_bytes(MOD251, 0, usize::try_from(data_size).expect("size fits"));
        let chunk_count = geometry.chunk_count(data_size);
        let chunk_slice = |chunk_index: u32| -> &[u8] {
            let start = usize::try_from(u64::from(chunk_index) * geometry.chunk_size).unwrap();
            let length = usize::try_from(geometry.chunk_len(data_size, chunk_index)).unwrap();
            &data[start..start + length]
        };

        let chunk_roots: Vec<Hash> = (0..chunk_count)
            .map(|chunk_index| reference::chunk_root(geometry, chunk_slice(chunk_index)))
            .collect();
        let chunk_leaves = reference::chunk_leaves(&chunk_roots);
        let root = reference::data_root(&chunk_leaves);
        let commitment = reference::data_commitment(geometry, &root, data_size);

        let tree = DataTree::from_bytes(pair.crate_geometry, &data).expect("crate builds");
        assert_eq!(tree.chunk_count(), chunk_count, "n {data_size}");
        assert_eq!(tree.data_root().as_bytes(), &root, "n {data_size} root");
        assert_eq!(
            tree.data_commitment().as_bytes(),
            &commitment,
            "n {data_size} commitment"
        );

        let mutate_this_size = plan.mutated_sizes.contains(&data_size);
        let mutated_chunks = selected_chunk_indexes(chunk_count);
        for chunk_index in 0..chunk_count {
            let chunk_bytes = chunk_slice(chunk_index);
            assert_eq!(
                tree.chunk_leaf(chunk_index).unwrap().as_bytes(),
                &chunk_leaves[chunk_index as usize],
                "n {data_size} c {chunk_index} chunk leaf"
            );
            assert_eq!(
                irys_data_tree::chunk_root(&pair.crate_geometry, chunk_bytes)
                    .unwrap()
                    .as_bytes(),
                &chunk_roots[chunk_index as usize],
                "n {data_size} c {chunk_index} chunk root"
            );
            assert_eq!(
                tree.chunk_key(chunk_index).unwrap().as_bytes(),
                &reference::chunk_key(&commitment, chunk_index),
                "n {data_size} c {chunk_index} chunk key"
            );
            assert_eq!(
                depth(chunk_index, chunk_count),
                Some(reference::depth(chunk_index, chunk_count)),
                "n {data_size} c {chunk_index} depth"
            );
            let chunk_proof = reference::chunk_proof(&chunk_roots, chunk_index);
            assert_eq!(
                tree.chunk_proof(chunk_index).unwrap(),
                chunk_proof,
                "n {data_size} c {chunk_index} chunk proof"
            );
            assert_eq!(
                reference::chunk_root_range_part(&chunk_roots, chunk_index, 1),
                chunk_proof,
                "n {data_size} c {chunk_index} one-chunk range part"
            );
            let honest_chunk = Input {
                what: "honest chunk",
                detail: 0,
                data_size,
                chunk_index,
                segment_index: None,
                bytes: chunk_bytes.to_vec(),
                proof: chunk_proof,
            };
            assert_eq!(
                compare_verifiers(pair, &commitment, &honest_chunk, tally),
                Ok(()),
                "honest chunk n {data_size} c {chunk_index}"
            );
            let mutate_this_chunk = mutate_this_size && mutated_chunks.contains(&chunk_index);
            if mutate_this_chunk {
                for input in mutated_inputs(pair, &honest_chunk) {
                    let _ = compare_verifiers(pair, &commitment, &input, tally);
                }
            }

            let selected_segments = selected_segment_indexes(geometry, data_size, chunk_index);
            let segment_indexes: Vec<u32> = if plan.every_segment {
                (0..geometry.segments_per_chunk).collect()
            } else {
                selected_segments.clone()
            };
            for segment_index in segment_indexes {
                let segment_proof = reference::segment_proof(
                    geometry,
                    &chunk_roots,
                    chunk_index,
                    segment_index,
                    chunk_bytes,
                );
                assert_eq!(
                    tree.segment_proof(chunk_index, segment_index, chunk_bytes)
                        .unwrap(),
                    segment_proof,
                    "n {data_size} c {chunk_index} j {segment_index} segment proof"
                );
                let segment_start =
                    usize::try_from(u64::from(segment_index) * geometry.segment_size()).unwrap();
                let segment_length =
                    usize::try_from(geometry.segment_len(data_size, chunk_index, segment_index))
                        .unwrap();
                let honest_segment = Input {
                    what: "honest segment",
                    detail: 0,
                    data_size,
                    chunk_index,
                    segment_index: Some(segment_index),
                    bytes: chunk_bytes[segment_start.min(chunk_bytes.len())..][..segment_length]
                        .to_vec(),
                    proof: segment_proof,
                };
                assert_eq!(
                    compare_verifiers(pair, &commitment, &honest_segment, tally),
                    Ok(()),
                    "honest segment n {data_size} c {chunk_index} j {segment_index}"
                );
                if mutate_this_chunk && selected_segments.contains(&segment_index) {
                    for input in mutated_inputs(pair, &honest_segment) {
                        let _ = compare_verifiers(pair, &commitment, &input, tally);
                    }
                }
            }
        }

        let full_part = reference::chunk_root_range_part(&chunk_roots, 0, chunk_count);
        assert_eq!(
            tree.chunk_root_range_proof(0, chunk_count)
                .unwrap()
                .as_bytes(),
            full_part.as_slice(),
            "n {data_size} full chunk-range part"
        );
        assert_eq!(
            compare_chunk_root_range(
                pair,
                &commitment,
                data_size,
                0,
                chunk_count,
                &full_part,
                "honest full chunk range",
            ),
            Ok(chunk_roots.clone()),
            "n {data_size} full chunk range roots"
        );
        if chunk_count >= 2 {
            let prefix_count = chunk_count - 1;
            let prefix = reference::chunk_root_range_part(&chunk_roots, 0, prefix_count);
            assert_eq!(
                tree.chunk_root_range_proof(0, prefix_count)
                    .unwrap()
                    .as_bytes(),
                prefix.as_slice(),
                "n {data_size} prefix chunk-range part"
            );
            assert_eq!(
                compare_chunk_root_range(
                    pair,
                    &commitment,
                    data_size,
                    0,
                    prefix_count,
                    &prefix,
                    "honest prefix chunk range",
                ),
                Ok(chunk_roots[..usize::try_from(prefix_count).unwrap()].to_vec())
            );
            let tail_start = chunk_count - 2;
            let tail = reference::chunk_root_range_part(&chunk_roots, tail_start, 2);
            assert_eq!(
                tree.chunk_root_range_proof(tail_start, 2)
                    .unwrap()
                    .as_bytes(),
                tail.as_slice(),
                "n {data_size} tail chunk-range part"
            );
            assert_eq!(
                compare_chunk_root_range(
                    pair,
                    &commitment,
                    data_size,
                    tail_start,
                    2,
                    &tail,
                    "honest tail chunk range",
                ),
                Ok(chunk_roots[usize::try_from(tail_start).unwrap()..].to_vec())
            );
        }
        if mutate_this_size {
            let mut flipped = full_part.clone();
            flip_bit(&mut flipped, 0);
            assert!(
                compare_chunk_root_range(
                    pair,
                    &commitment,
                    data_size,
                    0,
                    chunk_count,
                    &flipped,
                    "flipped chunk-range part",
                )
                .is_err(),
                "n {data_size} flipped chunk-range part accepted"
            );
            let short = &full_part[..full_part.len() - reference::HASH_SIZE];
            assert!(
                compare_chunk_root_range(
                    pair,
                    &commitment,
                    data_size,
                    0,
                    chunk_count,
                    short,
                    "short chunk-range part",
                )
                .is_err(),
                "n {data_size} short chunk-range part accepted"
            );
            if let Some(too_many) = chunk_count.checked_add(1) {
                assert!(
                    compare_chunk_root_range(
                        pair,
                        &commitment,
                        data_size,
                        0,
                        too_many,
                        &full_part,
                        "chunk range past the tree",
                    )
                    .is_err(),
                    "n {data_size} chunk range past the tree accepted"
                );
            }
        }
    }

    fn run(plan: &Plan) {
        let pair = Pair::new(plan.chunk_size, plan.segments_per_chunk);
        let mut tally = Tally::default();
        for &data_size in &plan.sizes {
            compare_upload(&pair, plan, data_size, &mut tally);
        }
        tally.assert_every_rejection_seen();
    }

    /// Every size up to `dense_chunk_limit` chunks, and the chunk boundaries up to the limit.
    fn dense_then_boundary_sizes(chunk_size: u64, dense_chunk_limit: u64) -> BTreeSet<u64> {
        let mut sizes: BTreeSet<u64> = (1..=dense_chunk_limit * chunk_size).collect();
        sizes.extend(chunk_boundary_sizes(chunk_size, SMALL_GEOMETRY_CHUNK_LIMIT));
        sizes
    }

    #[test]
    fn reference_matches_crate_at_testing_geometry() {
        run(&Plan {
            chunk_size: TESTING_CHUNK_SIZE,
            segments_per_chunk: TESTING_SEGMENTS_PER_CHUNK,
            sizes: all_sizes(TESTING_CHUNK_SIZE, SMALL_GEOMETRY_CHUNK_LIMIT),
            mutated_sizes: dense_then_boundary_sizes(TESTING_CHUNK_SIZE, 1),
            every_segment: true,
        });
    }

    #[test]
    fn reference_matches_crate_at_one_segment_per_chunk() {
        let (chunk_size, segments_per_chunk) = (8, 1);
        run(&Plan {
            chunk_size,
            segments_per_chunk,
            sizes: all_sizes(chunk_size, SMALL_GEOMETRY_CHUNK_LIMIT),
            mutated_sizes: dense_then_boundary_sizes(chunk_size, 1),
            every_segment: true,
        });
    }

    #[test]
    fn reference_matches_crate_at_two_segments_per_chunk() {
        let (chunk_size, segments_per_chunk) = (64, 2);
        run(&Plan {
            chunk_size,
            segments_per_chunk,
            sizes: dense_then_boundary_sizes(chunk_size, DENSE_CHUNK_LIMIT)
                .into_iter()
                .collect(),
            mutated_sizes: dense_then_boundary_sizes(chunk_size, 1),
            every_segment: true,
        });
    }

    #[test]
    fn reference_matches_crate_at_eight_segments_per_chunk() {
        // A chunk size that is not a power of two: 8 segments of 3 bytes.
        let (chunk_size, segments_per_chunk) = (24, 8);
        run(&Plan {
            chunk_size,
            segments_per_chunk,
            sizes: dense_then_boundary_sizes(chunk_size, DENSE_CHUNK_LIMIT)
                .into_iter()
                .collect(),
            mutated_sizes: dense_then_boundary_sizes(chunk_size, 1),
            every_segment: true,
        });
    }

    #[test]
    fn reference_matches_crate_at_the_maximum_segments_per_chunk() {
        // 256 segments of 1 byte. Segment edges near both ends and the middle of the
        // first two chunks, and every chunk boundary up to 40 chunks.
        let (chunk_size, segments_per_chunk) = (256, 256);
        let mut sizes = chunk_boundary_sizes(chunk_size, MAX_SEGMENT_GEOMETRY_CHUNK_LIMIT);
        sizes.extend(segment_edge_sizes(
            chunk_size,
            segments_per_chunk,
            &[1, 2, 127, 128, 129, 254, 255],
        ));
        run(&Plan {
            chunk_size,
            segments_per_chunk,
            mutated_sizes: sizes.iter().copied().step_by(5).collect(),
            sizes: sizes.into_iter().collect(),
            every_segment: false,
        });
    }

    #[test]
    fn reference_matches_crate_at_mainnet_geometry() {
        // 1 byte; one segment; one full chunk; 3.5 chunks (spec §4); and 3 full
        // chunks plus a short last chunk that holds one segment and one byte.
        let sizes = vec![
            1,
            4_096,
            MAINNET_CHUNK_SIZE,
            917_504,
            3 * MAINNET_CHUNK_SIZE + 4_097,
        ];
        run(&Plan {
            chunk_size: MAINNET_CHUNK_SIZE,
            segments_per_chunk: MAINNET_SEGMENTS_PER_CHUNK,
            mutated_sizes: sizes.iter().copied().collect(),
            sizes,
            every_segment: false,
        });
        let pair = Pair::new(MAINNET_CHUNK_SIZE, MAINNET_SEGMENTS_PER_CHUNK);
        assert_eq!(pair.crate_geometry, CrateGeometry::MAINNET);
    }

    #[test]
    fn reference_matches_crate_on_empty_subtrees_and_depth() {
        for height in 0..=MAX_SUBTREE_HEIGHT {
            let crate_empty = empty(SubtreeHeight::new(height).expect("height in bound"));
            assert_eq!(
                crate_empty.as_bytes(),
                &reference::empty(height),
                "empty({height})"
            );
        }
        assert_eq!(
            CrateGeometry::TESTING,
            CrateGeometry::new(TESTING_CHUNK_SIZE, TESTING_SEGMENTS_PER_CHUNK).unwrap()
        );
        for chunk_count in 1..=DEPTH_CHUNK_COUNT_LIMIT {
            for chunk_index in 0..chunk_count {
                assert_eq!(
                    depth(chunk_index, chunk_count),
                    Some(reference::depth(chunk_index, chunk_count)),
                    "depth({chunk_index}, {chunk_count})"
                );
            }
        }
    }

    /// Small transaction trees, plus the folded max-depth path. Neither side builds 2^32 leaves.
    #[test]
    fn reference_matches_crate_tx_root() {
        for count in [0_usize, 1, 2, 3, 5, 8] {
            let entries: Vec<irys_data_tree::TxRootEntry> = (0..count)
                .map(|index| tx_root_entry(index, 4, u64::try_from(index).expect("index fits") + 1))
                .collect();
            let reference_entries: Vec<reference::TxRootEntry> =
                entries.iter().map(reference_tx_root_entry).collect();
            let reference_root = reference::tx_root(&reference_entries);
            let tree = irys_data_tree::TxRootTree::from_entries(&entries).expect("entries fit");
            assert_eq!(tree.root().as_bytes(), &reference_root, "count {count}");
            for index in 0..count {
                let proof = tree.proof(index).expect("index is in range");
                assert_eq!(
                    reference::tx_root_proof(&reference_entries, index),
                    proof,
                    "count {count} index {index}"
                );
                let (range, block_total) = irys_data_tree::verify_tx_root_path(
                    &tree.root(),
                    index,
                    count,
                    &proof,
                    &entries[index],
                )
                .expect("crate path");
                let trusted_start = range.start;
                let (start, end, reference_total) = reference::verify_tx_root_path(
                    &reference_root,
                    index,
                    count,
                    &proof,
                    &reference_entries[index],
                )
                .expect("reference path");
                assert_eq!((start..end, reference_total), (range, block_total));
                assert_eq!(
                    reference::verify_tx_root_path_at_offset(
                        &reference_root,
                        index,
                        count,
                        &proof,
                        &reference_entries[index],
                        trusted_start.saturating_add(1),
                    ),
                    Err("trusted_offset_mismatch"),
                    "count {count} index {index}"
                );
            }
        }

        let file = super::read_vector_file::<super::TxRootCase>("tx_root.json");
        let case = file
            .cases
            .iter()
            .find(|case| case.name == "index_0_of_u32_max")
            .expect("max-depth case");
        let entry = tx_root_entry_from_vector(&case.entries[0]);
        let reference_entry = reference_tx_root_entry(&entry);
        let proof = hex::decode(&case.proofs[0].proof).expect("proof hex");
        let root = irys_data_tree::NodeHash::from(super::hash_of(&case.root));
        let leaf_count = usize::try_from(case.leaf_count.expect("declared count")).expect("N fits");
        let crate_ok = irys_data_tree::verify_tx_root_path(&root, 0, leaf_count, &proof, &entry)
            .expect("crate max-depth path");
        let reference_ok = reference::verify_tx_root_path(
            root.as_bytes(),
            0,
            leaf_count,
            &proof,
            &reference_entry,
        )
        .expect("reference max-depth path");
        assert_eq!(
            (reference_ok.0..reference_ok.1, reference_ok.2),
            (crate_ok.0, crate_ok.1)
        );
    }

    fn tx_root_entry(index: usize, chunk_size: u64, data_size: u64) -> irys_data_tree::TxRootEntry {
        let byte = u8::try_from(index % 251).expect("modulo fits");
        irys_data_tree::TxRootEntry {
            ledger_id: 1,
            tx_id: [byte; 32],
            data_root: [byte.wrapping_add(1); 32],
            data_size,
            prefix_size: u64::try_from(index).expect("index fits"),
            metadata_format: byte,
            chunk_size,
        }
    }

    fn tx_root_entry_from_vector(entry: &super::TxRootEntryVector) -> irys_data_tree::TxRootEntry {
        irys_data_tree::TxRootEntry {
            ledger_id: entry.ledger_id,
            tx_id: super::hash_of(&entry.tx_id),
            data_root: super::hash_of(&entry.data_root),
            data_size: entry.data_size,
            prefix_size: entry.prefix_size,
            metadata_format: entry.metadata_format,
            chunk_size: entry.chunk_size,
        }
    }

    fn reference_tx_root_entry(entry: &irys_data_tree::TxRootEntry) -> reference::TxRootEntry {
        reference::TxRootEntry {
            ledger_id: entry.ledger_id,
            tx_id: entry.tx_id,
            data_root: entry.data_root,
            data_size: entry.data_size,
            prefix_size: entry.prefix_size,
            metadata_format: entry.metadata_format,
            chunk_size: entry.chunk_size,
        }
    }
}
