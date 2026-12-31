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
use rstest::rstest;
use serde::Deserialize;

/// spec §10: `b[i] = i mod 251`.
const MOD251_MODULUS: u64 = 251;
const MOD251: &str = "mod251";
const ZEROS: &str = "zeros";

/// Vector files in `vectors/` (spec §10).
const VECTOR_FILE_NAMES: [&str; 13] = [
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

fn to_usize(n: u64) -> usize {
    usize::try_from(n).expect("length fits usize")
}

/// Bytes of `pattern` from byte offset `start`, `length` bytes (spec §10).
fn pattern_bytes(pattern: &str, start: u64, length: usize) -> Vec<u8> {
    match pattern {
        MOD251 => (0..length as u64)
            .map(|i| u8::try_from((start + i) % MOD251_MODULUS).expect("below 251 fits u8"))
            .collect(),
        ZEROS => vec![0; length],
        _ => panic!("unknown data pattern {pattern}"),
    }
}

fn hash_of(text: &str) -> Hash {
    Hash::try_from(hex::decode(text).expect("hex").as_slice()).expect("a hash is 32 bytes")
}

fn hex_vec(hashes: &[Hash]) -> Vec<String> {
    hashes.iter().map(hex::encode).collect()
}

fn assert_hex(bytes: &[u8], expected: &str, ctx: &str) {
    assert_eq!(hex::encode(bytes), expected, "{ctx}");
}

// ---------------------------------------------------------------------------
// A. SHA-256 known answers
// ---------------------------------------------------------------------------

/// FIPS 180-4 digest of the empty message and "abc".
const SHA256_OF_EMPTY: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
const SHA256_OF_ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

#[test]
fn sha256_matches_fips_known_answers() {
    assert_hex(&reference::sha256(b""), SHA256_OF_EMPTY, "empty");
    assert_hex(&reference::sha256(b"abc"), SHA256_OF_ABC, "abc");
}

// ---------------------------------------------------------------------------
// B. The reference against the committed vector files
// ---------------------------------------------------------------------------

fn vector_directory() -> PathBuf {
    let dir =
        std::env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR set by test runner");
    Path::new(&dir).join("vectors")
}

fn read_vector_json<T: for<'de> Deserialize<'de>>(file_name: &str) -> T {
    let text = fs::read_to_string(vector_directory().join(file_name))
        .unwrap_or_else(|err| panic!("read {file_name}: {err}"));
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

impl GeometryJson {
    fn to_ref(self) -> Geometry {
        Geometry::new(self.chunk_size, self.segments_per_chunk).expect("vector geometry")
    }
}

#[derive(Deserialize)]
struct NotedLeafVector {
    value: String,
    size: u64,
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
#[serde(tag = "kind", rename_all = "snake_case")]
enum NotedTreeCase {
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
        proof: String,
        expected_error: String,
    },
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

/// An upload of `data_size` pattern bytes, kept as its reference chunk roots and chunk leaves.
struct PatternUpload {
    g: Geometry,
    pattern: String,
    n: u64,
    chunk_roots: Vec<Hash>,
    chunk_leaves: Vec<Hash>,
}

impl PatternUpload {
    fn chunk_count(&self) -> u32 {
        u32::try_from(self.chunk_roots.len()).expect("chunk count fits")
    }

    fn data_root(&self) -> Hash {
        reference::data_root(&self.chunk_leaves)
    }

    fn commitment(&self) -> Hash {
        reference::data_commitment(&self.g, &self.data_root(), self.n)
    }

    fn chunk_bytes(&self, c: u32) -> Vec<u8> {
        pattern_bytes(
            &self.pattern,
            u64::from(c) * self.g.chunk_size,
            to_usize(self.g.chunk_len(self.n, c)),
        )
    }

    fn segment_bytes(&self, c: u32, s: u32) -> Vec<u8> {
        let start = u64::from(c) * self.g.chunk_size + u64::from(s) * self.g.segment_size();
        pattern_bytes(
            &self.pattern,
            start,
            to_usize(self.g.segment_len(self.n, c, s)),
        )
    }

    fn chunk_proof(&self, c: u32) -> Vec<u8> {
        reference::chunk_proof(&self.chunk_roots, c)
    }

    fn segment_proof(&self, c: u32, s: u32) -> Vec<u8> {
        reference::segment_proof(&self.g, &self.chunk_roots, c, s, &self.chunk_bytes(c))
    }

    fn segment_range_proof(&self, first: u64, count: u64) -> Vec<u8> {
        let data = pattern_bytes(&self.pattern, 0, to_usize(self.n));
        reference::segment_range_proof(&self.g, self.n, &self.chunk_roots, first, count, &data)
    }
}

/// Memoised uploads and chunk roots. A chunk root depends only on the chunk bytes
/// (spec §4), so repeating pattern chunks in a 1 GiB upload are hashed once per phase.
#[derive(Default)]
struct UploadSet {
    roots: HashMap<(u64, u32, bool, u64, usize), Hash>,
    uploads: HashMap<(u64, u32, String, u64), PatternUpload>,
}

impl UploadSet {
    fn get(&mut self, gj: GeometryJson, pattern: &str, n: u64) -> &PatternUpload {
        let key = (gj.chunk_size, gj.segments_per_chunk, pattern.to_string(), n);
        let Self { roots, uploads } = self;
        uploads.entry(key).or_insert_with(|| {
            let g = gj.to_ref();
            let chunk_roots: Vec<Hash> = (0..g.chunk_count(n))
                .map(|c| {
                    let start = u64::from(c) * g.chunk_size;
                    let len = to_usize(g.chunk_len(n, c));
                    let phase = if pattern == MOD251 {
                        start % MOD251_MODULUS
                    } else {
                        0
                    };
                    let rkey = (
                        g.chunk_size,
                        g.segments_per_chunk,
                        pattern == MOD251,
                        phase,
                        len,
                    );
                    *roots.entry(rkey).or_insert_with(|| {
                        reference::chunk_root(&g, &pattern_bytes(pattern, start, len))
                    })
                })
                .collect();
            let chunk_leaves = reference::chunk_leaves(&chunk_roots);
            PatternUpload {
                g,
                pattern: pattern.to_string(),
                n,
                chunk_roots,
                chunk_leaves,
            }
        })
    }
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
        "SegmentIndexMismatch" => Rejection::SegmentIndex,
        "ChunkRootMismatch" => Rejection::ChunkRoot,
        "CommitmentMismatch" => Rejection::Commitment,
        _ => panic!("unknown expected error {name}"),
    }
}

#[test]
fn vector_directory_holds_exactly_the_checked_files() {
    let mut names: Vec<String> = fs::read_dir(vector_directory())
        .expect("vectors directory")
        .map(|e| e.expect("entry").file_name().into_string().expect("utf-8"))
        .filter(|n| n.ends_with(".json"))
        .collect();
    names.sort();
    assert_eq!(names, VECTOR_FILE_NAMES);
}

#[test]
fn reference_matches_primitive_vectors() {
    let file: VectorFile<PrimitiveCase> = read_vector_json("primitives.json");
    let mut uploads = UploadSet::default();
    for case in &file.cases {
        match case {
            PrimitiveCase::Leaf {
                pattern,
                data_size,
                hash,
            } => {
                assert_hex(
                    &reference::leaf(&pattern_bytes(pattern, 0, to_usize(*data_size))),
                    hash,
                    "leaf",
                );
            }
            PrimitiveCase::Node { left, right, hash } => {
                let l = reference::leaf(&pattern_bytes(&left.pattern, 0, to_usize(left.data_size)));
                let r =
                    reference::leaf(&pattern_bytes(&right.pattern, 0, to_usize(right.data_size)));
                assert_hex(&reference::node(&l, &r), hash, "node");
            }
            PrimitiveCase::DataCommitment {
                data_root,
                data_size,
                geometry,
                hash,
            } => {
                let c =
                    reference::data_commitment(&geometry.to_ref(), &hash_of(data_root), *data_size);
                assert_hex(&c, hash, "data_commitment");
            }
            PrimitiveCase::ChunkKey {
                pattern,
                data_size,
                geometry,
                chunk_index,
                commitment,
                hash,
            } => {
                let u = uploads.get(*geometry, pattern, *data_size);
                assert_hex(&u.commitment(), commitment, "chunk_key commitment");
                // The index is a hash input: it need not be a chunk of this upload.
                assert_hex(
                    &reference::chunk_key(&u.commitment(), *chunk_index),
                    hash,
                    "chunk_key",
                );
            }
            PrimitiveCase::ChunkLeaf {
                chunk_index,
                chunk_root,
                hash,
            } => {
                assert_hex(
                    &reference::chunk_leaf(*chunk_index, &hash_of(chunk_root)),
                    hash,
                    "chunk_leaf",
                );
            }
        }
    }
}

#[test]
fn reference_matches_noted_tree_vectors() {
    let file: VectorFile<NotedTreeCase> = read_vector_json("noted_tree.json");
    let dom = &reference::TEST_NOTED_DOMAIN;
    for case in file.cases {
        match case {
            NotedTreeCase::Positive {
                name,
                leaves,
                total_width,
                root,
                proofs,
            } => {
                let ls: Vec<_> = leaves.iter().map(|l| (hash_of(&l.value), l.size)).collect();
                let exp_width: u64 = ls.iter().map(|(_, s)| *s).sum();
                assert_eq!(exp_width, total_width, "{name}");
                let exp = reference::noted_root(dom, &ls);
                assert_hex(&exp, &root, &name);
                for v in proofs {
                    let proof = reference::noted_proof(dom, &ls, v.leaf_index);
                    assert_hex(&proof, &v.proof, &name);
                    assert_eq!(
                        reference::validate_noted(
                            dom,
                            &exp,
                            v.leaf_index,
                            ls.len(),
                            &proof,
                            &hash_of(&v.value),
                            ls[v.leaf_index].1,
                        ),
                        Ok((v.start, v.end, total_width)),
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
                let ls: Vec<_> = leaves.iter().map(|l| (hash_of(&l.value), l.size)).collect();
                let proof = hex::decode(proof).expect("proof hex");
                let honest = reference::noted_root(dom, &ls);
                let (entry_value, entry_width) =
                    ls.get(leaf_index).copied().unwrap_or(([0; 32], 1));
                if matches!(name.as_str(), "zero_sibling_width" | "width_overflow") {
                    assert_hex(
                        &reference::forged_noted_root(
                            dom,
                            leaf_index,
                            leaf_count,
                            &entry_value,
                            entry_width,
                            &proof,
                        ),
                        &root,
                        &name,
                    );
                    assert_ne!(hex::encode(honest), root, "{name}");
                } else if name == "nonzero_root_at_zero_count" {
                    assert_ne!(hex::encode(honest), root, "{name}");
                } else {
                    assert_hex(&honest, &root, &name);
                }
                assert_eq!(
                    reference::validate_noted(
                        dom,
                        &hash_of(&root),
                        leaf_index,
                        leaf_count,
                        &proof,
                        &entry_value,
                        entry_width,
                    ),
                    Err(expected_error.as_str()),
                    "{name}"
                );
            }
        }
    }
}

#[rstest]
#[case("roots_testing.json")]
#[case("roots_mainnet.json")]
fn reference_matches_root_vectors(#[case] file_name: &str) {
    let file: VectorFile<RootCase> = read_vector_json(file_name);
    let g = file.geometry.expect("root file geometry");
    let mut uploads = UploadSet::default();
    for c in &file.cases {
        let lbl = format!("{file_name} {} {}", c.pattern, c.data_size);
        let u = uploads.get(g, &c.pattern, c.data_size);
        assert_eq!(u.chunk_count(), c.chunk_count, "{lbl}");
        assert_eq!(hex_vec(&u.chunk_roots), c.chunk_roots, "{lbl} chunk roots");
        assert_eq!(
            hex_vec(&u.chunk_leaves),
            c.chunk_leaves,
            "{lbl} chunk leaves"
        );
        assert_hex(&u.data_root(), &c.data_root, &lbl);
        assert_hex(&u.commitment(), &c.data_commitment, &lbl);
    }
}

#[test]
fn reference_matches_ingress_and_signature_vectors() {
    let file: VectorFile<IngressCase> = read_vector_json("ingress.json");
    let mut uploads = UploadSet::default();
    for c in &file.cases {
        let u = uploads.get(c.geometry, &c.pattern, c.data_size);
        let com = u.commitment();
        assert_hex(&com, &c.data_commitment, "ingress commitment");
        let signer: [u8; 20] = hex::decode(&c.signer)
            .expect("hex")
            .try_into()
            .expect("20 bytes");
        let data = pattern_bytes(&c.pattern, 0, to_usize(c.data_size));
        let scr: Vec<_> = (c.chunk_start..c.chunk_end)
            .map(|i| reference::ingress_chunk_root(&u.g, &signer, &u.chunk_bytes(i)))
            .collect();
        assert_eq!(hex_vec(&scr), c.signer_chunk_roots);
        assert_hex(
            &reference::ingress_range_root(c.chunk_start, &scr),
            &c.range_root,
            "range",
        );
        let root = reference::ingress_root(
            &u.g,
            &com,
            c.data_size,
            &signer,
            c.chunk_start,
            c.chunk_end,
            &data,
        );
        assert_hex(&root, &c.ingress_root, "ingress_root");
    }

    let sigs: Vec<IngressProofSignatureCase> = read_vector_json("ingress-proof-signature.json");
    assert_eq!(sigs.len(), 3);
    for c in &sigs {
        assert_eq!(c.message_len, 144, "{}", c.name);
        let g = Geometry::new(c.chunk_size, c.segments_per_chunk).expect("geometry");
        let com = reference::data_commitment(&g, &hash_of(&c.data_root_hex), c.data_size);
        assert_hex(&com, &c.commitment_hex, &c.name);
        let d = reference::ingress_proof_signing_digest(
            &g,
            c.chain_id,
            &hash_of(&c.tx_id_hex),
            &hash_of(&c.data_root_hex),
            c.data_size,
            c.chunk_start,
            c.chunk_end,
            &hash_of(&c.ingress_root_hex),
            &hash_of(&c.anchor_hex),
        );
        assert_hex(&d, &c.digest_hex, &c.name);
    }
}

#[test]
fn reference_rederives_every_printed_ingress_value() {
    let signer = [0x31; 20];
    assert_hex(
        &reference::ingress_segment_leaf(&signer, b"segment"),
        "d4a5d9c963c1b6512666f349874648ad2ddf99021caf54c4bb904e67f59c3002",
        "segment leaf",
    );
    for (g, exp_chunk, exp_range, exp_root) in [
        (
            Geometry::new(32, 4).unwrap(),
            "6d7ccf1188a43614033654c5d85dc14a3cb51e02a53f802af151e9172584d180",
            "d8af931f38902d949814b59cceb62bebfb7062e8e13ee60e851d2fd968ed468c",
            "740efa5e6cd42a88ed78922d2442cb3789e465ffc66d0304a6c9ab9f8a104455",
        ),
        (
            Geometry::new(262_144, 64).unwrap(),
            "53aaa06273b7a0539093d365fb76bf017b0544c3c215bf62d50b692385a83c89",
            "4d388d8db80ce43984dccfc6a4f91e8135cfd06ed99a0bf87ec1d9489addae8b",
            "d533674cd70f698dadf3bb541104f7e35a34d4b7091f3bf16d49a567201698b2",
        ),
    ] {
        let (n, cs) = (g.chunk_size + 1, to_usize(g.chunk_size));
        let data = pattern_bytes(MOD251, 0, to_usize(n));
        let cr: Vec<_> = data
            .chunks(cs)
            .map(|ch| reference::chunk_root(&g, ch))
            .collect();
        let com =
            reference::data_commitment(&g, &reference::data_root(&reference::chunk_leaves(&cr)), n);
        let scr: Vec<_> = data
            .chunks(cs)
            .map(|ch| reference::ingress_chunk_root(&g, &signer, ch))
            .collect();
        assert_hex(
            &reference::ingress_chunk_root(&g, &signer, &data[cs..]),
            exp_chunk,
            "chunk",
        );
        assert_hex(&reference::ingress_range_root(0, &scr), exp_range, "range");
        assert_hex(
            &reference::ingress_root(&g, &com, n, &signer, 0, 2, &data),
            exp_root,
            "root",
        );
    }
}

#[test]
fn reference_matches_chunk_segment_and_multi_segment_proof_vectors() {
    let mut uploads = UploadSet::default();

    // chunk_proofs.json
    let chunk_file: VectorFile<ChunkProofCase> = read_vector_json("chunk_proofs.json");
    for c in &chunk_file.cases {
        let lbl = format!(
            "chunk n={} c={} cs={}",
            c.data_size, c.chunk_index, c.geometry.chunk_size
        );
        assert_eq!(c.pattern, MOD251, "{lbl}");
        let u = uploads.get(c.geometry, &c.pattern, c.data_size);
        let com = u.commitment();
        assert_eq!(u.chunk_count(), c.chunk_count, "{lbl}");
        assert_eq!(
            reference::depth(c.chunk_index, c.chunk_count),
            c.depth,
            "{lbl}"
        );
        assert_hex(&com, &c.data_commitment, &lbl);
        assert_eq!(
            c.size_proof,
            c.chunk_index == reference::rightmost_chunk(&u.g, c.data_size),
            "{lbl}"
        );
        let proof = u.chunk_proof(c.chunk_index);
        assert_hex(&proof, &c.proof, &lbl);
        reference::verify_chunk(
            &u.g,
            &com,
            c.data_size,
            c.chunk_index,
            &u.chunk_bytes(c.chunk_index),
            &proof,
        )
        .unwrap_or_else(|r| panic!("{lbl}: {r:?}"));
    }

    // segment_proofs.json
    let seg_file: VectorFile<SegmentProofCase> = read_vector_json("segment_proofs.json");
    for c in &seg_file.cases {
        let lbl = format!(
            "seg n={} c={} j={}",
            c.data_size, c.chunk_index, c.segment_index
        );
        assert_eq!(c.pattern, MOD251, "{lbl}");
        let u = uploads.get(c.geometry, &c.pattern, c.data_size);
        assert_eq!(u.chunk_count(), c.chunk_count, "{lbl}");
        assert_eq!(
            u.g.segment_len(c.data_size, c.chunk_index, c.segment_index),
            c.segment_length,
            "{lbl}"
        );
        assert_eq!(
            c.size_proof,
            (c.chunk_index, c.segment_index) == reference::rightmost_segment(&u.g, c.data_size),
            "{lbl}"
        );
        assert_hex(&u.commitment(), &c.data_commitment, &lbl);
        assert_hex(
            &u.segment_proof(c.chunk_index, c.segment_index),
            &c.proof,
            &lbl,
        );
        reference::verify_segment(
            &u.g,
            &hash_of(&c.data_commitment),
            c.data_size,
            c.chunk_index,
            c.segment_index,
            &u.segment_bytes(c.chunk_index, c.segment_index),
            &hex::decode(&c.proof).expect("hex"),
        )
        .unwrap_or_else(|r| panic!("{lbl}: {r:?}"));
    }

    // multi_segment.json
    let multi_file: VectorFile<MultiSegmentCase> = read_vector_json("multi_segment.json");
    let multi_geo = multi_file.geometry.expect("multi-segment geometry");
    for c in &multi_file.cases {
        let u = uploads.get(multi_geo, &c.pattern, c.data_size);
        let com = u.commitment();
        assert_hex(&com, &c.data_commitment, "multi");
        let at = reference::SEGMENT_INDEX_LEN;
        for ch in &c.chunks {
            let cp = u.chunk_proof(ch.chunk_index);
            assert_hex(&cp, &ch.chunk_proof, "multi chunk");
            let data_segments = u.g.chunk_segment_count(c.data_size, ch.chunk_index);
            for seg in &ch.segments {
                let lbl = format!("multi c={} s={}", ch.chunk_index, seg.segment_index);
                let slen = reference::HASH_SIZE
                    * reference::depth(seg.segment_index, data_segments) as usize;
                let full = u.segment_proof(ch.chunk_index, seg.segment_index);
                assert_eq!(
                    &full[..at],
                    u16::try_from(seg.segment_index).unwrap().to_be_bytes(),
                    "{lbl}"
                );
                assert_hex(&full[at..at + slen], &seg.in_chunk_siblings, &lbl);
                // spec §5: full proof is `be16(s)`, the siblings, then the shared chunk proof.
                assert_eq!(&full[at + slen..], cp.as_slice(), "{lbl}");
                reference::verify_segment(
                    &u.g,
                    &com,
                    c.data_size,
                    ch.chunk_index,
                    seg.segment_index,
                    &u.segment_bytes(ch.chunk_index, seg.segment_index),
                    &full,
                )
                .unwrap_or_else(|r| panic!("{lbl}: {r:?}"));
            }
        }
    }
}

#[test]
fn reference_matches_segment_range_positive_and_negative_vectors() {
    let mut uploads = UploadSet::default();

    // segment_range_proofs.json
    let pos_file: VectorFile<SegmentRangeProofCase> = read_vector_json("segment_range_proofs.json");
    let pos_geo = pos_file.geometry.expect("range proof geometry");
    for c in &pos_file.cases {
        let lbl = format!(
            "range n={} {}+{}",
            c.data_size, c.first_segment, c.segment_count
        );
        let u = uploads.get(pos_geo, &c.pattern, c.data_size);
        assert_hex(&u.commitment(), &c.data_commitment, &lbl);
        let proof = u.segment_range_proof(c.first_segment, c.segment_count);
        assert_hex(&proof, &c.proof, &lbl);
        let ss = u.g.segment_size();
        let len = (c.first_segment + c.segment_count)
            .checked_mul(ss)
            .unwrap()
            .min(c.data_size)
            - c.first_segment * ss;
        assert_eq!(len, c.byte_length, "{lbl}");
        let bytes = pattern_bytes(&c.pattern, c.first_segment * ss, to_usize(len));
        reference::verify_segment_range(
            &u.g,
            &u.commitment(),
            c.data_size,
            c.first_segment,
            c.segment_count,
            &bytes,
            &proof,
        )
        .unwrap_or_else(|r| panic!("{lbl}: {r:?}"));
    }

    // segment_range_negative.json
    let neg_file: VectorFile<SegmentRangeNegativeCase> =
        read_vector_json("segment_range_negative.json");
    let neg_geo = neg_file.geometry.expect("range proof geometry");
    for c in &neg_file.cases {
        let u = uploads.get(neg_geo, &c.pattern, c.data_size);
        assert_hex(&u.commitment(), &c.data_commitment, &c.name);
        let mut proof = u.segment_range_proof(c.proof_first_segment, c.proof_segment_count);
        match c.mutation.as_str() {
            "flip_boundary_bit0" => {
                let s = usize::try_from(c.sibling_index.expect("sibling index")).unwrap();
                // Two in-chunk siblings, two chunk root items, two chunk-level siblings.
                let off = if s < 2 {
                    s * reference::HASH_SIZE
                } else {
                    s * reference::HASH_SIZE + 2 * reference::CHUNK_ROOT_ITEM_SIZE
                };
                proof[off] ^= 1;
            }
            // The first chunk root item follows two in-chunk siblings.
            "flip_first_chunk_index_bit0" => proof[2 * reference::HASH_SIZE + 3] ^= 1,
            "flip_first_chunk_root_bit0" => proof[2 * reference::HASH_SIZE + 4] ^= 1,
            "append_one_zero_hash" => proof.extend_from_slice(&[0_u8; reference::HASH_SIZE]),
            "drop_one_boundary_hash" => {
                assert!(proof.len() >= 2 * reference::HASH_SIZE);
                proof.drain(..reference::HASH_SIZE);
            }
            "wrong_first_segment" | "bytes_one_segment_longer" | "bytes_one_segment_shorter" => {}
            m => panic!("unknown range mutation {m}"),
        }
        assert_hex(&proof, &c.proof, &c.name);
        let ss = u.g.segment_size();
        let start = c.proof_first_segment * ss;
        let end = ((c.proof_first_segment + c.byte_segment_count) * ss).min(c.data_size);
        let bytes = pattern_bytes(&c.pattern, start, to_usize(end - start));
        assert_eq!(
            reference::verify_segment_range(
                &u.g,
                &u.commitment(),
                c.data_size,
                c.first_segment,
                c.byte_segment_count,
                &bytes,
                &proof
            ),
            Err(rejection_of_name(&c.expected_error)),
            "{}",
            c.name
        );
    }
}

/// Inputs for cases claiming another size, index, or commitment (spec §6, §9).
fn claimed_inputs(
    uploads: &mut UploadSet,
    gj: GeometryJson,
    case: &NegativeCase,
) -> Option<Vec<u8>> {
    let name = case.name.as_str();
    let pat = case.pattern.as_deref().unwrap_or(MOD251);
    let (bytes, proof, com) = match case.mutation.as_str() {
        "chunk_proof_at_moved_index" => {
            // Honest bytes, root and siblings of another chunk, with the claimed index.
            let src = uploads.get(gj, pat, case.source_data_size);
            let idx = case.proof_chunk_index.expect("proof chunk index");
            let mut proof = src.chunk_proof(idx);
            proof[..4].copy_from_slice(&case.chunk_index.to_be_bytes());
            let com = reference::data_commitment(&src.g, &src.data_root(), case.data_size);
            (src.chunk_bytes(idx), proof, com)
        }
        "rightmost_proof_of_claimed_size" => {
            // Claimed upload's own rightmost proof against the source root.
            let src_root = uploads.get(gj, pat, case.source_data_size).data_root();
            let cl = uploads.get(gj, pat, case.data_size);
            let (c, s) = reference::rightmost_segment(&cl.g, case.data_size);
            assert_eq!(case.chunk_index, c, "{name}: rightmost chunk");
            let (bytes, proof) = match case.segment_index {
                None => (cl.chunk_bytes(c), cl.chunk_proof(c)),
                Some(cs) => {
                    assert_eq!(cs, s, "{name}: rightmost segment");
                    (cl.segment_bytes(c, s), cl.segment_proof(c, s))
                }
            };
            (
                bytes,
                proof,
                reference::data_commitment(&cl.g, &src_root, case.data_size),
            )
        }
        "commitment_over_chunk_root" => {
            // Commitment whose root is the chunk root, not the chunk leaf.
            let src = uploads.get(gj, pat, case.source_data_size);
            assert_eq!(src.chunk_count(), 1, "{name}: one chunk");
            let bytes = src.chunk_bytes(case.chunk_index);
            let com = reference::data_commitment(
                &src.g,
                &reference::chunk_root(&src.g, &bytes),
                case.data_size,
            );
            (bytes, src.chunk_proof(case.chunk_index), com)
        }
        _ => return None,
    };
    assert_hex(&proof, &case.proof, name);
    assert_hex(&com, &case.commitment, name);
    Some(bytes)
}

#[test]
fn reference_matches_negative_vectors() {
    let file: VectorFile<NegativeCase> = read_vector_json("negative.json");
    let file_geo = file.geometry.expect("negative file geometry");
    let mut uploads = UploadSet::default();
    for c in &file.cases {
        let name = c.name.as_str();
        let gj = c.geometry.unwrap_or(file_geo);
        let g = gj.to_ref();
        let (com, proof) = (hash_of(&c.commitment), hex::decode(&c.proof).expect("hex"));
        let (is_seg, seg) = (c.check == "verify_segment", c.segment_index.unwrap_or(0));

        // Range cases pass bytes that cannot matter: range check runs first (spec §5).
        let mut bytes = Vec::new();
        if c.mutation == "segment_equals_left_and_right" {
            bytes.extend_from_slice(&hash_of(c.left.as_deref().expect("left")));
            bytes.extend_from_slice(&hash_of(c.right.as_deref().expect("right")));
        } else if let Some(claimed) = claimed_inputs(&mut uploads, gj, c) {
            bytes = claimed;
        } else if !matches!(c.mutation.as_str(), "index_out_of_range" | "data_size_zero") {
            let u = uploads.get(
                gj,
                c.pattern.as_deref().expect("pattern"),
                c.source_data_size,
            );
            if !matches!(
                c.mutation.as_str(),
                "pinned_sibling_not_empty" | "bad_empty_leaf"
            ) {
                assert_hex(&u.commitment(), &c.commitment, name);
            }
            bytes = if is_seg {
                u.segment_bytes(c.chunk_index, seg)
            } else {
                u.chunk_bytes(c.chunk_index)
            };
            match c.mutation.as_str() {
                "drop_last_chunk_byte" => {
                    bytes.pop();
                }
                "append_zero_chunk_byte" => bytes.push(0),
                "zero_pad_segment" => bytes.resize(to_usize(g.segment_size()), 0),
                _ => {}
            }
            // Where the file proof is honest, the reference builds the same bytes.
            let honest = match c.mutation.as_str() {
                "honest_chunk" | "drop_last_chunk_byte" | "append_zero_chunk_byte" => {
                    Some(u.chunk_proof(c.chunk_index))
                }
                "proof_from_other_chunk" => Some(u.chunk_proof(c.proof_chunk_index.expect("idx"))),
                "zero_pad_segment" => Some(u.segment_proof(c.chunk_index, seg)),
                _ => None,
            };
            if let Some(hp) = honest {
                assert_hex(&hp, &c.proof, name);
            }
        }

        let outcome = if is_seg {
            reference::verify_segment(&g, &com, c.data_size, c.chunk_index, seg, &bytes, &proof)
        } else {
            reference::verify_chunk(&g, &com, c.data_size, c.chunk_index, &bytes, &proof)
        };
        assert_eq!(outcome, Err(rejection_of_name(&c.expected_error)), "{name}");
    }
}

// ---------------------------------------------------------------------------
// C. The crate against the reference
// ---------------------------------------------------------------------------

mod differential {
    use super::{BTreeSet, Geometry, Hash, MOD251, Rejection, pattern_bytes, reference, to_usize};
    use irys_data_tree::{
        DataCommitment, DataTree, Geometry as CrateGeometry, TxRootDomain, TxRootEntry, TxRootTree,
        VerifyError, depth,
    };
    use rstest::rstest;

    /// spec §2 mainnet and testing geometries.
    const MAINNET_CHUNK_SIZE: u64 = 262_144;
    const MAINNET_SEGMENTS_PER_CHUNK: u32 = 64;
    const TESTING_CHUNK_SIZE: u64 = 32;
    const TESTING_SEGMENTS_PER_CHUNK: u32 = 4;

    /// Chunk counts for which `depth(c, C)` is compared.
    const DEPTH_CHUNK_COUNT_LIMIT: u32 = 130;
    /// Largest uploads of small geometries (>= 40 chunks exercises 5-6 levels + carried nodes).
    const SMALL_GEOMETRY_CHUNK_LIMIT: u64 = 40;
    const DENSE_CHUNK_LIMIT: u64 = 10;
    const MAX_SEGMENT_GEOMETRY_CHUNK_LIMIT: u64 = 12;
    const FLIPPED_BIT: u8 = 1;

    struct Pair {
        g: Geometry,
        cg: CrateGeometry,
    }

    impl Pair {
        fn new(cs: u64, spc: u32) -> Self {
            Self {
                g: Geometry::new(cs, spc).expect("ref geometry"),
                cg: CrateGeometry::new(cs, spc).expect("crate geometry"),
            }
        }

        fn compare_chunk_root_range(
            &self,
            com: &Hash,
            n: u64,
            first: u32,
            count: u32,
            part: &[u8],
            what: &str,
        ) -> Result<Vec<Hash>, Rejection> {
            let oracle = reference::verify_chunk_root_range(&self.g, com, n, first, count, part);
            let actual = crate::verify_chunk_root_range(
                &self.cg,
                &DataCommitment::from(*com),
                n,
                first,
                count,
                part,
            )
            .map(|rs| rs.into_iter().map(|r| *r.as_bytes()).collect())
            .map_err(rejection_of);
            assert_eq!(oracle, actual, "{what}: n={n} a={first} count={count}");
            oracle
        }

        /// Run both verifiers plus `verify_chunk_root` and 1-chunk `verify_chunk_root_range`.
        fn compare_verifiers(
            &self,
            com: &Hash,
            i: &Input,
            tally: &mut Tally,
        ) -> Result<(), Rejection> {
            let anchored = DataCommitment::from(*com);
            let ctx = format!(
                "cs={} spc={} {} {}: n={} c={} j={:?}",
                self.g.chunk_size, self.g.segments_per_chunk, i.what, i.detail, i.n, i.c, i.j
            );
            let (oracle, actual) = match i.j {
                None => (
                    reference::verify_chunk(&self.g, com, i.n, i.c, &i.bytes, &i.proof),
                    crate::verify_chunk(&self.cg, &anchored, i.n, i.c, &i.bytes, &i.proof),
                ),
                Some(j) => (
                    reference::verify_segment(&self.g, com, i.n, i.c, j, &i.bytes, &i.proof),
                    crate::verify_segment(&self.cg, &anchored, i.n, i.c, j, &i.bytes, &i.proof),
                ),
            };
            assert_eq!(oracle, actual.map_err(rejection_of), "{ctx}");

            let path = match i.j {
                None => i.proof.as_slice(),
                Some(j) => {
                    if i.n >= 1 && i.n <= self.g.max_data_size() && i.c < self.g.chunk_count(i.n) {
                        let data_segments = self.g.chunk_segment_count(i.n, i.c);
                        if j < data_segments {
                            let off = reference::SEGMENT_INDEX_LEN
                                + reference::depth(j, data_segments) as usize
                                    * reference::HASH_SIZE;
                            i.proof.get(off..).unwrap_or(&[])
                        } else {
                            &[]
                        }
                    } else {
                        &[]
                    }
                }
            };
            let o_root = reference::verify_chunk_root(&self.g, com, i.n, i.c, path);
            let a_root = crate::verify_chunk_root(&self.cg, &anchored, i.n, i.c, path)
                .map(|r| *r.as_bytes())
                .map_err(rejection_of);
            assert_eq!(o_root, a_root, "chunk root {ctx}");
            let _ =
                self.compare_chunk_root_range(com, i.n, i.c, 1, path, &format!("1-chunk {ctx}"));

            tally.record(oracle);
            oracle
        }
    }

    struct Plan {
        sizes: Vec<u64>,
        mutated_sizes: BTreeSet<u64>,
        every_segment: bool,
    }

    /// Sizes at and around every chunk boundary (`k * chunk_size +/- 1`), where shape changes.
    fn chunk_boundary_sizes(cs: u64, limit: u64) -> BTreeSet<u64> {
        (1..=limit)
            .flat_map(|k| [k * cs - 1, k * cs, k * cs + 1])
            .filter(|&s| s > 0 && s <= limit * cs)
            .collect()
    }

    /// Sizes around segment edges in the first two chunks (where spec §5 `empty(level)` pins change).
    fn segment_edge_sizes(cs: u64, spc: u32, edges: &[u32]) -> Vec<u64> {
        let seg = cs / u64::from(spc);
        [0, cs]
            .into_iter()
            .flat_map(|base| {
                edges.iter().flat_map(move |&e| {
                    let s = base + u64::from(e) * seg;
                    [s - 1, s, s + 1]
                })
            })
            .filter(|&s| s > 0)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    fn dense_then_boundary_sizes(cs: u64, dense_limit: u64) -> BTreeSet<u64> {
        (1..=dense_limit * cs)
            .chain(chunk_boundary_sizes(cs, SMALL_GEOMETRY_CHUNK_LIMIT))
            .collect()
    }

    fn rejection_of(error: VerifyError) -> Rejection {
        match error {
            VerifyError::Size(_) => Rejection::Range,
            VerifyError::InvalidChunkLength { .. }
            | VerifyError::InvalidSegmentLength { .. }
            | VerifyError::InvalidSegmentRangeLength { .. } => Rejection::ByteLength,
            VerifyError::InvalidProofLength { .. } => Rejection::ProofLength,
            VerifyError::ChunkIndexMismatch { .. } => Rejection::ChunkIndex,
            VerifyError::SegmentIndexMismatch { .. } => Rejection::SegmentIndex,
            VerifyError::ChunkRootMismatch => Rejection::ChunkRoot,
            VerifyError::ChunkPathCountMismatch { .. } => {
                panic!("builder error, not verifier: {error}")
            }
            VerifyError::CommitmentMismatch => Rejection::Commitment,
        }
    }

    /// Tracks which outcomes were observed so no comparison is vacuous.
    #[derive(Default)]
    struct Tally([bool; 8]);

    impl Tally {
        fn record(&mut self, outcome: Result<(), Rejection>) {
            let slot = match outcome {
                Ok(()) => 0,
                Err(Rejection::Range) => 1,
                Err(Rejection::ByteLength) => 2,
                Err(Rejection::ProofLength) => 3,
                Err(Rejection::ChunkIndex) => 4,
                Err(Rejection::SegmentIndex) => 5,
                Err(Rejection::ChunkRoot) => 6,
                Err(Rejection::Commitment) => 7,
            };
            self.0[slot] = true;
        }

        fn assert_non_vacuous(&self) {
            for (slot, name) in [
                (0, "honest"),
                (1, "range"),
                (2, "byte-length"),
                (3, "proof-length"),
                (4, "chunk-index"),
                (6, "chunk-root"),
                (7, "commitment"),
            ] {
                assert!(self.0[slot], "no {name} outcome seen");
            }
        }
    }

    struct Input {
        what: &'static str,
        detail: u64,
        n: u64,
        c: u32,
        j: Option<u32>,
        bytes: Vec<u8>,
        proof: Vec<u8>,
    }

    /// Every mutation of one honest input, one change at a time.
    fn mutated_inputs(g: &Geometry, h: &Input) -> Vec<Input> {
        let cc = g.chunk_count(h.n);
        let mut out = Vec::new();
        let mut push = |what: &'static str, detail: u64, f: &dyn Fn(&mut Input)| {
            let mut i = Input {
                what,
                detail,
                n: h.n,
                c: h.c,
                j: h.j,
                bytes: h.bytes.clone(),
                proof: h.proof.clone(),
            };
            f(&mut i);
            out.push(i);
        };

        // Flip one bit in `be16(s)` (if present), each in-chunk sibling, chunk index,
        // chunk root, and each chunk-level sibling.
        let (prefix, item) = match h.j {
            Some(j) => {
                let data_segments = g.chunk_segment_count(h.n, h.c);
                (
                    reference::SEGMENT_INDEX_LEN,
                    reference::SEGMENT_INDEX_LEN
                        + reference::depth(j, data_segments) as usize * reference::HASH_SIZE,
                )
            }
            None => (0, 0),
        };
        let sibs = item + reference::CHUNK_ROOT_ITEM_SIZE;
        for off in (0..prefix)
            .chain((prefix..item).step_by(reference::HASH_SIZE))
            .chain([item, item + 4])
            .chain((sibs..h.proof.len()).step_by(reference::HASH_SIZE))
        {
            push("flip proof byte", off as u64, &|i| {
                i.proof[off] ^= FLIPPED_BIT
            });
        }

        // Wrong data size: one with same chunk count, others with another count.
        let in_range = |s: &u64| (1..=g.max_data_size()).contains(s);
        let same_cc = [h.n + 1, h.n - 1]
            .into_iter()
            .filter(in_range)
            .find(|&s| g.chunk_count(s) == cc);
        let other_cc = [h.n.checked_add(g.chunk_size), h.n.checked_sub(g.chunk_size)]
            .into_iter()
            .flatten()
            .filter(in_range);
        for ws in same_cc.into_iter().chain(other_cc) {
            push("wrong data_size", ws, &|i| i.n = ws);
        }

        // Wrong chunk index and (if applicable) wrong segment index.
        push("wrong chunk_index", u64::from(cc), &|i| i.c = cc);
        if cc > 1 {
            let next = (h.c + 1) % cc;
            push("wrong chunk_index", u64::from(next), &|i| i.c = next);
        }
        if let Some(j) = h.j {
            let data_segments = g.chunk_segment_count(h.n, h.c);
            push("wrong segment_index", u64::from(data_segments), &|i| {
                i.j = Some(data_segments)
            });
            if data_segments > 1 {
                let next = (j + 1) % data_segments;
                push("wrong segment_index", u64::from(next), &|i| {
                    i.j = Some(next)
                });
            }
        }

        // Proof framing & byte length/content mutations.
        push("proof short", 0, &|i| {
            i.proof.truncate(h.proof.len() - reference::HASH_SIZE)
        });
        push("proof no chunk index", 0, &|i| {
            i.proof.drain(item..item + 4);
        });
        push("proof long after root", 0, &|i| {
            i.proof.splice(sibs..sibs, [0; reference::HASH_SIZE]);
        });
        push("proof long at end", 0, &|i| {
            i.proof.extend_from_slice(&[0; reference::HASH_SIZE])
        });
        push("bytes short", 0, &|i| {
            i.bytes.pop();
        });
        push("bytes long", 0, &|i| i.bytes.push(0));
        if !h.bytes.is_empty() {
            push("first byte flipped", 0, &|i| i.bytes[0] ^= FLIPPED_BIT);
            let last = h.bytes.len() - 1;
            push("last byte flipped", last as u64, &|i| {
                i.bytes[last] ^= FLIPPED_BIT
            });
        }
        out
    }

    /// Segment indexes at the data edge, middle, and both ends of the real segments.
    fn selected_segments(g: &Geometry, n: u64, c: u32) -> Vec<u32> {
        let data_segs = g.chunk_segment_count(n, c);
        let last = data_segs - 1;
        [0, data_segs / 2, last]
            .into_iter()
            .filter(|&i| i <= last)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    fn compare_upload(pair: &Pair, plan: &Plan, n: u64, tally: &mut Tally) {
        let g = &pair.g;
        let data = pattern_bytes(MOD251, 0, to_usize(n));
        let cc = g.chunk_count(n);
        let chunk_slice = |c: u32| {
            let start = to_usize(u64::from(c) * g.chunk_size);
            &data[start..start + to_usize(g.chunk_len(n, c))]
        };

        let chunk_roots: Vec<Hash> = (0..cc)
            .map(|c| reference::chunk_root(g, chunk_slice(c)))
            .collect();
        let chunk_leaves = reference::chunk_leaves(&chunk_roots);
        let root = reference::data_root(&chunk_leaves);
        let com = reference::data_commitment(g, &root, n);

        let tree = DataTree::from_bytes(pair.cg, &data).expect("crate builds");
        assert_eq!(tree.chunk_count(), cc, "n={n}");
        assert_eq!(tree.data_root().as_bytes(), &root, "n={n} root");
        assert_eq!(tree.data_commitment().as_bytes(), &com, "n={n} com");

        let mutate_size = plan.mutated_sizes.contains(&n);
        let mutated_chunks: BTreeSet<u32> = [0, 1, cc / 2, cc - 1]
            .into_iter()
            .filter(|&i| i < cc)
            .collect();

        for c in 0..cc {
            let ch = chunk_slice(c);
            assert_eq!(
                tree.chunk_leaf(c).unwrap().as_bytes(),
                &chunk_leaves[c as usize]
            );
            assert_eq!(
                irys_data_tree::chunk_root(&pair.cg, ch).unwrap().as_bytes(),
                &chunk_roots[c as usize]
            );
            assert_eq!(
                tree.chunk_key(c).unwrap().as_bytes(),
                &reference::chunk_key(&com, c)
            );
            assert_eq!(depth(c, cc), Some(reference::depth(c, cc)));
            let cp = reference::chunk_proof(&chunk_roots, c);
            assert_eq!(tree.chunk_proof(c).unwrap(), cp);
            assert_eq!(reference::chunk_root_range_part(&chunk_roots, c, 1), cp);

            let honest_c = Input {
                what: "honest chunk",
                detail: 0,
                n,
                c,
                j: None,
                bytes: ch.to_vec(),
                proof: cp,
            };
            assert_eq!(pair.compare_verifiers(&com, &honest_c, tally), Ok(()));
            let mutate_chunk = mutate_size && mutated_chunks.contains(&c);
            if mutate_chunk {
                for inp in mutated_inputs(g, &honest_c) {
                    let _ = pair.compare_verifiers(&com, &inp, tally);
                }
            }

            let data_segs = g.chunk_segment_count(n, c);
            let sel = selected_segments(g, n, c);
            let segs: Vec<u32> = if plan.every_segment {
                (0..data_segs).collect()
            } else {
                sel.clone()
            };
            for j in segs {
                let sp = reference::segment_proof(g, &chunk_roots, c, j, ch);
                assert_eq!(tree.segment_proof(c, j, ch).unwrap(), sp);
                let start = to_usize(u64::from(j) * g.segment_size()).min(ch.len());
                let len = to_usize(g.segment_len(n, c, j));
                let honest_s = Input {
                    what: "honest seg",
                    detail: 0,
                    n,
                    c,
                    j: Some(j),
                    bytes: ch[start..start + len].to_vec(),
                    proof: sp,
                };
                assert_eq!(pair.compare_verifiers(&com, &honest_s, tally), Ok(()));
                if mutate_chunk && sel.contains(&j) {
                    for inp in mutated_inputs(g, &honest_s) {
                        let _ = pair.compare_verifiers(&com, &inp, tally);
                    }
                }
            }
        }

        // Compare full, prefix, and tail chunk-root range parts.
        let mut ranges = vec![("full", 0_u32, cc)];
        if cc >= 2 {
            ranges.extend([("prefix", 0, cc - 1), ("tail", cc - 2, 2)]);
        }
        let mut full_part = Vec::new();
        for (lbl, start, count) in ranges {
            let part = reference::chunk_root_range_part(&chunk_roots, start, count);
            assert_eq!(
                tree.chunk_root_range_proof(start, count)
                    .unwrap()
                    .as_bytes(),
                part.as_slice()
            );
            let (s, e) = (
                usize::try_from(start).unwrap(),
                usize::try_from(start + count).unwrap(),
            );
            assert_eq!(
                pair.compare_chunk_root_range(&com, n, start, count, &part, lbl),
                Ok(chunk_roots[s..e].to_vec())
            );
            if lbl == "full" {
                full_part = part;
            }
        }
        if mutate_size {
            let mut flipped = full_part.clone();
            flipped[0] ^= FLIPPED_BIT;
            let short = &full_part[..full_part.len() - reference::HASH_SIZE];
            for (what, count, bytes) in [
                ("flipped part", cc, flipped.as_slice()),
                ("short part", cc, short),
            ] {
                assert!(
                    pair.compare_chunk_root_range(&com, n, 0, count, bytes, what)
                        .is_err()
                );
            }
            if let Some(too_many) = cc.checked_add(1) {
                assert!(
                    pair.compare_chunk_root_range(&com, n, 0, too_many, &full_part, "past tree")
                        .is_err()
                );
            }
        }
    }

    #[test]
    fn reference_matches_tx_root_domain_entries() {
        let entry = |tx: u8, root: u8, data_size, prefix_size, metadata_format| TxRootEntry {
            ledger_id: 0,
            tx_id: [tx; 32],
            data_commitment: irys_data_tree::DataCommitment::from([root; 32]),
            data_size,
            prefix_size,
            metadata_format,
            chunk_size: 32,
        };
        let entries = [
            entry(0x11, 0x22, 64, 0, 1),
            entry(0x33, 0x44, 33, 16, 2), // partial final chunk -> width 2
            entry(0x55, 0x66, 1, 7, 1),   // partial final chunk -> width 1
        ];
        let ref_leaves: Vec<(Hash, u64)> = entries
            .iter()
            .map(|e| {
                let mut msg = Vec::with_capacity(85);
                msg.extend_from_slice(&e.ledger_id.to_be_bytes());
                msg.extend_from_slice(&e.tx_id);
                msg.extend_from_slice(e.data_commitment.as_bytes());
                msg.extend_from_slice(&e.data_size.to_be_bytes());
                msg.extend_from_slice(&e.prefix_size.to_be_bytes());
                msg.push(e.metadata_format);
                assert_eq!(msg.len(), 85);
                (
                    reference::tagged_hash("irys/l1/tx-root/v1/tx-entry", &msg),
                    e.data_size.div_ceil(e.chunk_size),
                )
            })
            .collect();

        let dom = &reference::TEST_NOTED_DOMAIN;
        let tree = TxRootTree::<TxRootDomain>::from_entries(&entries).expect("tx_root tree");
        let ref_root = reference::noted_root(dom, &ref_leaves);
        assert_eq!(tree.root().as_bytes(), &ref_root);

        let mut start = 0_u64;
        for (i, (val, width)) in ref_leaves.iter().enumerate() {
            let proof = tree.proof(i).expect("proof");
            assert_eq!(
                proof.as_bytes(),
                reference::noted_proof(dom, &ref_leaves, i).as_slice(),
                "leaf {i}"
            );
            let end = start + width;
            assert_eq!(
                reference::validate_noted(
                    dom,
                    &ref_root,
                    i,
                    ref_leaves.len(),
                    proof.as_bytes(),
                    val,
                    *width,
                ),
                Ok((start, end, tree.total_width()))
            );
            start = end;
        }
    }

    #[test]
    fn reference_matches_tx_root_full_data_commitment_chain() {
        let dom = &reference::TEST_NOTED_DOMAIN;
        let txs = [
            (0_u32, [0x11_u8; 32], 64_u64, 0_u64, 1_u8),
            (0_u32, [0x33_u8; 32], 33_u64, 16_u64, 2_u8),
            (0_u32, [0x55_u8; 32], 1_u64, 7_u64, 1_u8),
        ];

        let mut roots_by_geometry = Vec::new();
        for (cs, spc) in [
            (TESTING_CHUNK_SIZE, TESTING_SEGMENTS_PER_CHUNK),
            (TESTING_CHUNK_SIZE, 2),
        ] {
            let pair = Pair::new(cs, spc);
            let g = &pair.g;

            let mut crate_entries = Vec::with_capacity(txs.len());
            let mut ref_leaves = Vec::with_capacity(txs.len());
            for (idx, &(ledger_id, tx_id, data_size, prefix_size, metadata_format)) in
                txs.iter().enumerate()
            {
                let start_offset = u64::try_from(idx).unwrap() * 17;
                let data = pattern_bytes(MOD251, start_offset, to_usize(data_size));

                // Reference derivation: raw bytes -> chunk_roots -> data_root -> data_commitment -> tx-entry.
                let cc = g.chunk_count(data_size);
                let chunk_roots: Vec<Hash> = (0..cc)
                    .map(|c| {
                        let start = to_usize(u64::from(c) * g.chunk_size);
                        let len = to_usize(g.chunk_len(data_size, c));
                        reference::chunk_root(g, &data[start..start + len])
                    })
                    .collect();
                let chunk_leaves = reference::chunk_leaves(&chunk_roots);
                let ref_data_root = reference::data_root(&chunk_leaves);
                let ref_commitment = reference::data_commitment(g, &ref_data_root, data_size);

                let mut msg = Vec::with_capacity(85);
                msg.extend_from_slice(&ledger_id.to_be_bytes());
                msg.extend_from_slice(&tx_id);
                msg.extend_from_slice(&ref_commitment);
                msg.extend_from_slice(&data_size.to_be_bytes());
                msg.extend_from_slice(&prefix_size.to_be_bytes());
                msg.push(metadata_format);
                assert_eq!(msg.len(), 85);
                ref_leaves.push((
                    reference::tagged_hash("irys/l1/tx-root/v1/tx-entry", &msg),
                    data_size.div_ceil(g.chunk_size),
                ));

                // Crate derivation: DataTree -> data_root -> data_commitment(geometry, data_root, data_size).
                let data_tree = DataTree::from_bytes(pair.cg, &data).expect("crate data tree");
                let derived_commitment =
                    irys_data_tree::data_commitment(&pair.cg, &data_tree.data_root(), data_size);
                assert_eq!(derived_commitment, data_tree.data_commitment());
                assert_eq!(derived_commitment.as_bytes(), &ref_commitment);

                crate_entries.push(TxRootEntry {
                    ledger_id,
                    tx_id,
                    data_commitment: derived_commitment,
                    data_size,
                    prefix_size,
                    metadata_format,
                    chunk_size: pair.cg.chunk_size(),
                });
            }

            let tree = TxRootTree::<TxRootDomain>::from_entries(&crate_entries).expect("tx_root");
            let ref_root = reference::noted_root(dom, &ref_leaves);
            assert_eq!(tree.root().as_bytes(), &ref_root, "cs={cs} spc={spc}");
            roots_by_geometry.push(ref_root);

            let mut start = 0_u64;
            for (i, (val, width)) in ref_leaves.iter().enumerate() {
                let proof = tree.proof(i).expect("proof");
                assert_eq!(
                    proof.as_bytes(),
                    reference::noted_proof(dom, &ref_leaves, i).as_slice(),
                    "cs={cs} spc={spc} leaf {i}"
                );
                let end = start + width;
                assert_eq!(
                    reference::validate_noted(
                        dom,
                        &ref_root,
                        i,
                        ref_leaves.len(),
                        proof.as_bytes(),
                        val,
                        *width,
                    ),
                    Ok((start, end, tree.total_width()))
                );
                start = end;
            }
            assert_eq!(tree.total_width(), start);
        }

        // Changing segments_per_chunk with identical raw bytes must produce a distinct tx_root.
        assert_ne!(roots_by_geometry[0], roots_by_geometry[1]);
    }

    enum GeometryPlan {
        AllSmall,
        DenseThenBoundary,
        MaxSegments,
        Mainnet,
    }

    #[rstest]
    #[case::testing(TESTING_CHUNK_SIZE, TESTING_SEGMENTS_PER_CHUNK, GeometryPlan::AllSmall)]
    #[case::one_segment(8, 1, GeometryPlan::AllSmall)]
    #[case::two_segments(64, 2, GeometryPlan::DenseThenBoundary)]
    // A chunk size that is not a power of two: 8 segments of 3 bytes.
    #[case::eight_segments(24, 8, GeometryPlan::DenseThenBoundary)]
    // 256 segments of 1 byte: segment edges near both ends and middle of first two chunks.
    #[case::max_segments(256, 256, GeometryPlan::MaxSegments)]
    #[case::mainnet(MAINNET_CHUNK_SIZE, MAINNET_SEGMENTS_PER_CHUNK, GeometryPlan::Mainnet)]
    fn reference_matches_crate_across_geometries(
        #[case] cs: u64,
        #[case] spc: u32,
        #[case] kind: GeometryPlan,
    ) {
        let plan = match kind {
            GeometryPlan::AllSmall => Plan {
                sizes: (1..=cs * SMALL_GEOMETRY_CHUNK_LIMIT).collect(),
                mutated_sizes: dense_then_boundary_sizes(cs, 1),
                every_segment: true,
            },
            GeometryPlan::DenseThenBoundary => Plan {
                sizes: dense_then_boundary_sizes(cs, DENSE_CHUNK_LIMIT)
                    .into_iter()
                    .collect(),
                mutated_sizes: dense_then_boundary_sizes(cs, 1),
                every_segment: true,
            },
            GeometryPlan::MaxSegments => {
                let mut sizes = chunk_boundary_sizes(cs, MAX_SEGMENT_GEOMETRY_CHUNK_LIMIT);
                sizes.extend(segment_edge_sizes(
                    cs,
                    spc,
                    &[1, 2, 127, 128, 129, 254, 255],
                ));
                Plan {
                    mutated_sizes: sizes.iter().copied().step_by(5).collect(),
                    sizes: sizes.into_iter().collect(),
                    every_segment: false,
                }
            }
            GeometryPlan::Mainnet => {
                // 1 byte; one segment; one full chunk; 3.5 chunks (spec §4); 3 full chunks + 4097 bytes.
                let sizes = vec![1, 4_096, cs, 917_504, 3 * cs + 4_097];
                Plan {
                    mutated_sizes: sizes.iter().copied().collect(),
                    sizes,
                    every_segment: false,
                }
            }
        };
        let pair = Pair::new(cs, spc);
        if matches!(kind, GeometryPlan::Mainnet) {
            assert_eq!(pair.cg, CrateGeometry::MAINNET);
        }
        let mut tally = Tally::default();
        for &n in &plan.sizes {
            compare_upload(&pair, &plan, n, &mut tally);
        }
        tally.assert_non_vacuous();
    }

    #[test]
    fn reference_matches_crate_on_geometry_and_depth() {
        assert_eq!(
            CrateGeometry::TESTING,
            CrateGeometry::new(TESTING_CHUNK_SIZE, TESTING_SEGMENTS_PER_CHUNK).unwrap()
        );
        for cc in 1..=DEPTH_CHUNK_COUNT_LIMIT {
            for c in 0..cc {
                assert_eq!(
                    depth(c, cc),
                    Some(reference::depth(c, cc)),
                    "depth({c}, {cc})"
                );
            }
        }
    }
}
