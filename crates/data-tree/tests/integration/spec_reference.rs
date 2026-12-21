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

use super::vectors_schema::{
    Check, ChunkProofCase, GeometryJson, IngressCase, MultiSegmentCase, Mutation, NegativeCase,
    NotedLeafVector, NotedTreeCase, PrimitiveCase, RootCase, SegmentProofCase,
    SegmentRangeMutation, SegmentRangeNegativeCase, SegmentRangeProofCase, VectorFile,
};
use reference::{Geometry, Hash, Rejection};
use serde::Deserialize;

/// spec §10: `b[i] = i mod 251`.
const MOD251_MODULUS: u64 = 251;
const MOD251: &str = "mod251";
const ZEROS: &str = "zeros";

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

fn read_vector_file<T: for<'de> Deserialize<'de>>(file_name: &str) -> VectorFile<T> {
    super::vectors_schema::read_json(file_name)
}

trait ToReferenceGeometry {
    fn to_reference(self) -> Geometry;
}

impl ToReferenceGeometry for GeometryJson {
    fn to_reference(self) -> Geometry {
        Geometry::new(self.chunk_size, self.segments_per_chunk)
            .unwrap_or_else(|err| panic!("vector geometry: {err}"))
    }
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
        "SegmentIndexMismatch" => Rejection::SegmentIndex,
        "ChunkRootMismatch" => Rejection::ChunkRoot,
        "CommitmentMismatch" => Rejection::Commitment,
        _ => panic!("unknown expected error {name}"),
    }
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
    let path = super::vectors_schema::vector_dir().join("ingress-proof-signature.json");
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
        "d4a5d9c963c1b6512666f349874648ad2ddf99021caf54c4bb904e67f59c3002"
    );
    assert_eq!(
        hex_of(&reference::ingress_empty(&signer, 0)),
        "e95d8578c805f3ff8db7bc8067286b39dc774a51f607fe71616e8b2a06f2280d"
    );

    let cases = [
        (
            Geometry::new(32, 4).unwrap(),
            "c8a4e178b94e81172bbf7ac551345f867923553d913d1117fa89b5db5c468981",
            "6f95d71fe8d656c48be58ff6a833f27b948614e5fa8cd2579db5d1b520579abc",
            "681d4eead6c4d90b6904bce6705a7606b83040e044bc0fe35a175f1e7ae6ca4c",
            "91ef60becb06eabb99d301aaad2a92a8cb8a2ac829841cd82df0c7f29ccd25a6",
        ),
        (
            Geometry::new(262_144, 64).unwrap(),
            "91c83c94b2468deab83b0787aa097721ee7213eae402d4d5f1eedc9b550dec7a",
            "c03a65ba089dd5e6f38cb32120e98cbb84cf1be04a385c538f390460fc956004",
            "62a611a8e058bbbb41b88a44dc373ee462aaafa0390c455e0758cc6b950765de",
            "c7c327380d38f0a4016786b51bb72830382ca89f1dc5561b10b7006fe953ef40",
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
        match case.mutation {
            SegmentRangeMutation::FlipBoundaryBit0 => {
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
            SegmentRangeMutation::FlipFirstChunkIndexBit0 => {
                proof[3 * reference::HASH_SIZE + 3] ^= 1
            }
            SegmentRangeMutation::FlipFirstChunkRootBit0 => {
                proof[3 * reference::HASH_SIZE + 4] ^= 1
            }
            SegmentRangeMutation::AppendOneZeroHash => {
                proof.extend_from_slice(&[0_u8; reference::HASH_SIZE]);
            }
            SegmentRangeMutation::DropOneBoundaryHash => {
                assert!(proof.len() >= 2 * reference::HASH_SIZE);
                proof.drain(..reference::HASH_SIZE);
            }
            SegmentRangeMutation::WrongFirstSegment
            | SegmentRangeMutation::BytesOneSegmentLonger
            | SegmentRangeMutation::BytesOneSegmentShorter => {}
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
                let embedded = u16::try_from(segment.segment_index)
                    .expect("segment_index < segments_per_chunk <= 256, so it fits u16");
                assert_eq!(
                    &full_proof[..reference::SEGMENT_INDEX_LEN],
                    embedded.to_be_bytes(),
                    "{label}"
                );
                let siblings_at = reference::SEGMENT_INDEX_LEN;
                assert_eq!(
                    hex_of(&full_proof[siblings_at..siblings_at + siblings_length]),
                    segment.in_chunk_siblings,
                    "{label}"
                );
                // spec §5: the full proof is `be16(s)`, the siblings, then the shared chunk proof.
                assert_eq!(
                    &full_proof[siblings_at + siblings_length..],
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
fn commitment_is_honest(mutation: Mutation) -> bool {
    !matches!(
        mutation,
        Mutation::SegmentEqualsLeftAndRight
            | Mutation::PinnedSiblingNotEmpty
            | Mutation::BadEmptyLeaf
            | Mutation::IndexOutOfRange
            | Mutation::DataSizeZero
            | Mutation::ChunkProofAtMovedIndex
            | Mutation::RightmostProofOfClaimedSize
            | Mutation::CommitmentOverChunkRoot
            | Mutation::PaddingSlotAsRightmostSegment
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
    let (bytes, proof, commitment) = match case.mutation {
        Mutation::ChunkProofAtMovedIndex => {
            // The honest bytes, root and siblings of another chunk, with the claimed index.
            let source = uploads.get(geometry, pattern, case.source_data_size);
            let proof_chunk_index = case.proof_chunk_index.expect("proof chunk index");
            let mut proof = source.chunk_proof(proof_chunk_index);
            proof[..4].copy_from_slice(&case.chunk_index.to_be_bytes());
            let commitment =
                reference::data_commitment(&source.geometry, &source.data_root(), case.data_size);
            (source.chunk_bytes(proof_chunk_index), proof, commitment)
        }
        Mutation::RightmostProofOfClaimedSize => {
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
        Mutation::CommitmentOverChunkRoot => {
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
        Mutation::PaddingSlotAsRightmostSegment => {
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
        Mutation::PinnedSiblingNotEmpty => {
            // The honest sibling is replaced by the stand-in, then the chunk root
            // is the root of the climb with no empty pin (spec §5).
            let level = case.sibling_index.expect("pinned level");
            let segment_index = case.segment_index.expect("segment index");
            let source = uploads.get(geometry, pattern, case.source_data_size);
            let segment = source.segment_bytes(case.chunk_index, segment_index);
            let mut proof = source.segment_proof(case.chunk_index, segment_index);
            let offset = reference::SEGMENT_INDEX_LEN
                + usize::try_from(level).expect("level fits") * reference::HASH_SIZE;
            proof[offset..offset + reference::HASH_SIZE]
                .copy_from_slice(&reference::stand_in_hash());
            let (commitment, proof) = reference::proof_opened_without_empty_pin(
                &source.geometry,
                case.data_size,
                case.chunk_index,
                segment_index,
                &segment,
                &proof,
            );
            (segment, proof, commitment)
        }
        Mutation::BadEmptyLeaf => {
            // Leaf `segments_per_chunk - 1` is the stand-in. The bytes stay honest.
            let segment_index = case.segment_index.expect("segment index");
            let source = uploads.get(geometry, pattern, case.data_size);
            let data = pattern_bytes(
                pattern,
                0,
                usize::try_from(case.data_size).expect("data size fits"),
            );
            let (commitment, proof) = reference::bad_empty_leaf_opening(
                &source.geometry,
                case.data_size,
                segment_index,
                &data,
            );
            (
                source.segment_bytes(case.chunk_index, segment_index),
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
        let is_segment_check = case.check == Check::VerifySegment;
        let segment_index = case.segment_index.unwrap_or(0);

        // Range cases hand the verifier bytes that cannot matter: the range
        // check runs first (spec §5). The two-digest case carries its own bytes.
        let mut bytes = Vec::new();
        if case.mutation == Mutation::SegmentEqualsLeftAndRight {
            let left = hash_of(case.left.as_deref().expect("left"));
            let right = hash_of(case.right.as_deref().expect("right"));
            bytes.extend_from_slice(&left);
            bytes.extend_from_slice(&right);
            // spec §3: the segment is a leaf. It is not the node of the two digests.
            assert_ne!(
                reference::leaf(&bytes),
                reference::node(&left, &right),
                "{name}"
            );
        } else if let Some(claimed_bytes) = claimed_inputs(&mut uploads, geometry_json, case) {
            bytes = claimed_bytes;
        } else if !matches!(
            case.mutation,
            Mutation::IndexOutOfRange | Mutation::DataSizeZero
        ) {
            let pattern = case.pattern.as_deref().expect("pattern");
            let upload = uploads.get(geometry_json, pattern, case.source_data_size);
            if commitment_is_honest(case.mutation) {
                assert_eq!(hex_of(&upload.commitment()), case.commitment, "{name}");
            }
            bytes = if is_segment_check {
                upload.segment_bytes(case.chunk_index, segment_index)
            } else {
                upload.chunk_bytes(case.chunk_index)
            };
            match case.mutation {
                Mutation::DropLastChunkByte => {
                    bytes.pop();
                }
                Mutation::AppendZeroChunkByte => bytes.push(0),
                Mutation::ZeroPadSegment => {
                    bytes.resize(usize::try_from(geometry.segment_size()).unwrap(), 0);
                }
                _ => {}
            }
            // Where the file proof is an honest proof, the reference builds the same bytes.
            let honest_proof = match case.mutation {
                Mutation::HonestChunk
                | Mutation::DropLastChunkByte
                | Mutation::AppendZeroChunkByte => Some(upload.chunk_proof(case.chunk_index)),
                Mutation::ProofFromOtherChunk => {
                    Some(upload.chunk_proof(case.proof_chunk_index.expect("proof chunk index")))
                }
                Mutation::ZeroPadSegment => {
                    Some(upload.segment_proof(case.chunk_index, segment_index))
                }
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
        DataCommitment, DataTree, Geometry as CrateGeometry, IngressTreeBuilder,
        MAX_SUBTREE_HEIGHT, NotedTree, SubtreeHeight, TxRootDomain, TxRootEntry, VerifyError,
        depth, empty,
    };
    use rstest::rstest;

    #[test]
    fn reference_matches_tx_root_domain_entries() {
        let chunk_size = 32_u64;
        let entries = [
            TxRootEntry {
                ledger_id: 0,
                tx_id: [0x11; 32],
                data_root: [0x22; 32],
                data_size: 64,
                prefix_size: 0,
                metadata_format: 1,
                chunk_size,
            },
            TxRootEntry {
                ledger_id: 0,
                tx_id: [0x33; 32],
                data_root: [0x44; 32],
                data_size: 33, // partial final chunk -> width 2
                prefix_size: 16,
                metadata_format: 2,
                chunk_size,
            },
            TxRootEntry {
                ledger_id: 0,
                tx_id: [0x55; 32],
                data_root: [0x66; 32],
                data_size: 1, // partial final chunk -> width 1
                prefix_size: 7,
                metadata_format: 1,
                chunk_size,
            },
        ];

        let ref_leaves: Vec<(Hash, u64)> = entries
            .iter()
            .map(|entry| {
                let mut msg = Vec::with_capacity(85);
                msg.extend_from_slice(&entry.ledger_id.to_be_bytes());
                msg.extend_from_slice(&entry.tx_id);
                msg.extend_from_slice(&entry.data_root);
                msg.extend_from_slice(&entry.data_size.to_be_bytes());
                msg.extend_from_slice(&entry.prefix_size.to_be_bytes());
                msg.push(entry.metadata_format);
                assert_eq!(msg.len(), 85);
                let value = reference::tagged_hash("irys/l1/tx-root/v2/tx-entry", &msg);
                let width = entry.data_size.div_ceil(entry.chunk_size);
                (value, width)
            })
            .collect();

        let tree = NotedTree::<TxRootDomain>::from_entries(&entries).expect("noted tx_root tree");
        let ref_root = reference::noted_root(&reference::TEST_NOTED_DOMAIN, &ref_leaves);
        assert_eq!(tree.root().as_bytes(), &ref_root);

        let mut expected_start = 0_u64;
        for (index, (ref_value, width)) in ref_leaves.iter().enumerate() {
            let proof = tree.proof(index).expect("proof");
            let ref_proof =
                reference::noted_proof(&reference::TEST_NOTED_DOMAIN, &ref_leaves, index);
            assert_eq!(proof.as_bytes(), ref_proof.as_slice(), "leaf {index}");
            let expected_end = expected_start + width;
            assert_eq!(
                reference::validate_noted(
                    &reference::TEST_NOTED_DOMAIN,
                    &ref_root,
                    index,
                    ref_leaves.len(),
                    proof.as_bytes(),
                ),
                Ok((*ref_value, expected_start, expected_end)),
                "leaf {index}"
            );
            expected_start = expected_end;
        }
    }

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
            VerifyError::SegmentIndexMismatch { .. } => Rejection::SegmentIndex,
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
        segment_index: usize,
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
                Err(Rejection::SegmentIndex) => self.segment_index += 1,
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
                let offset = reference::SEGMENT_INDEX_LEN
                    + pair.reference.subtree_height() as usize * reference::HASH_SIZE;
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

        // Flip one bit in `be16(s)` when the proof has it, then in each
        // in-chunk sibling, the chunk index, the chunk root, and each
        // chunk-level sibling in turn. Direction bits come from `(c, s)`.
        let (prefix, item) = match honest.segment_index {
            Some(_) => (
                reference::SEGMENT_INDEX_LEN,
                reference::SEGMENT_INDEX_LEN
                    + geometry.subtree_height() as usize * reference::HASH_SIZE,
            ),
            None => (0, 0),
        };
        let siblings = item + reference::CHUNK_ROOT_ITEM_SIZE;
        let offsets = (0..prefix)
            .chain((prefix..item).step_by(reference::HASH_SIZE))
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

    #[derive(Clone, Copy)]
    enum DifferentialGeometry {
        Testing,
        OneSegment,
        TwoSegments,
        EightSegments,
        MaxSegments,
        Mainnet,
    }

    fn differential_plan(geometry: DifferentialGeometry) -> Plan {
        match geometry {
            DifferentialGeometry::Testing => Plan {
                chunk_size: TESTING_CHUNK_SIZE,
                segments_per_chunk: TESTING_SEGMENTS_PER_CHUNK,
                sizes: all_sizes(TESTING_CHUNK_SIZE, SMALL_GEOMETRY_CHUNK_LIMIT),
                mutated_sizes: dense_then_boundary_sizes(TESTING_CHUNK_SIZE, 1),
                every_segment: true,
            },
            DifferentialGeometry::OneSegment => {
                let (chunk_size, segments_per_chunk) = (8, 1);
                Plan {
                    chunk_size,
                    segments_per_chunk,
                    sizes: all_sizes(chunk_size, SMALL_GEOMETRY_CHUNK_LIMIT),
                    mutated_sizes: dense_then_boundary_sizes(chunk_size, 1),
                    every_segment: true,
                }
            }
            DifferentialGeometry::TwoSegments => {
                let (chunk_size, segments_per_chunk) = (64, 2);
                Plan {
                    chunk_size,
                    segments_per_chunk,
                    sizes: dense_then_boundary_sizes(chunk_size, DENSE_CHUNK_LIMIT)
                        .into_iter()
                        .collect(),
                    mutated_sizes: dense_then_boundary_sizes(chunk_size, 1),
                    every_segment: true,
                }
            }
            DifferentialGeometry::EightSegments => {
                // A chunk size that is not a power of two: 8 segments of 3 bytes.
                let (chunk_size, segments_per_chunk) = (24, 8);
                Plan {
                    chunk_size,
                    segments_per_chunk,
                    sizes: dense_then_boundary_sizes(chunk_size, DENSE_CHUNK_LIMIT)
                        .into_iter()
                        .collect(),
                    mutated_sizes: dense_then_boundary_sizes(chunk_size, 1),
                    every_segment: true,
                }
            }
            DifferentialGeometry::MaxSegments => {
                // 256 segments of 1 byte. Segment edges near both ends and the middle of the
                // first two chunks, and every chunk boundary up to 12 chunks.
                let (chunk_size, segments_per_chunk) = (256, 256);
                let mut sizes = chunk_boundary_sizes(chunk_size, MAX_SEGMENT_GEOMETRY_CHUNK_LIMIT);
                sizes.extend(segment_edge_sizes(
                    chunk_size,
                    segments_per_chunk,
                    &[1, 2, 127, 128, 129, 254, 255],
                ));
                Plan {
                    chunk_size,
                    segments_per_chunk,
                    mutated_sizes: sizes.iter().copied().step_by(5).collect(),
                    sizes: sizes.into_iter().collect(),
                    every_segment: false,
                }
            }
            DifferentialGeometry::Mainnet => {
                // 1 byte; one segment; one full chunk; 3.5 chunks (spec §4); and 3 full
                // chunks plus a short last chunk that holds one segment and one byte.
                let sizes = vec![
                    1,
                    4_096,
                    MAINNET_CHUNK_SIZE,
                    917_504,
                    3 * MAINNET_CHUNK_SIZE + 4_097,
                ];
                Plan {
                    chunk_size: MAINNET_CHUNK_SIZE,
                    segments_per_chunk: MAINNET_SEGMENTS_PER_CHUNK,
                    mutated_sizes: sizes.iter().copied().collect(),
                    sizes,
                    every_segment: false,
                }
            }
        }
    }

    #[rstest]
    #[case::testing(DifferentialGeometry::Testing)]
    #[case::one_segment(DifferentialGeometry::OneSegment)]
    #[case::two_segments(DifferentialGeometry::TwoSegments)]
    #[case::eight_segments(DifferentialGeometry::EightSegments)]
    #[case::max_segments(DifferentialGeometry::MaxSegments)]
    #[case::mainnet(DifferentialGeometry::Mainnet)]
    fn reference_matches_crate(#[case] geometry: DifferentialGeometry) {
        let plan = differential_plan(geometry);
        run(&plan);
        if matches!(geometry, DifferentialGeometry::Mainnet) {
            let pair = Pair::new(plan.chunk_size, plan.segments_per_chunk);
            assert_eq!(pair.crate_geometry, CrateGeometry::MAINNET);
        }
    }

    /// Full uploads of the chunk counts the old unit fold covered, plus one
    /// partial range that includes a short last chunk.
    #[test]
    fn reference_matches_crate_on_ingress_shapes() {
        let signer = [0x31_u8; 20];
        for crate_geometry in [CrateGeometry::TESTING, CrateGeometry::MAINNET] {
            for chunk_count in [1, 2, 3, 4, 5, 8, 9, 16, 17] {
                let data_size = crate_geometry.chunk_size() * u64::from(chunk_count);
                compare_ingress(crate_geometry, data_size, 0, chunk_count, &signer);
            }
        }
        let testing = CrateGeometry::TESTING;
        compare_ingress(testing, testing.chunk_size() * 6 - 13, 1, 6, &signer);
    }

    fn compare_ingress(
        crate_geometry: CrateGeometry,
        data_size: u64,
        chunk_start: u32,
        chunk_end: u32,
        signer: &[u8; 20],
    ) {
        let data = pattern_bytes(
            MOD251,
            0,
            usize::try_from(data_size).expect("data size fits"),
        );
        let reference_geometry = Geometry::new(
            crate_geometry.chunk_size(),
            crate_geometry.segments_per_chunk(),
        )
        .expect("geometry");
        let tree = DataTree::from_bytes(crate_geometry, &data).expect("upload");
        let mut builder = IngressTreeBuilder::new(
            crate_geometry,
            tree.data_commitment(),
            data_size,
            *signer,
            chunk_start,
            chunk_end,
        )
        .expect("range");
        for chunk_index in chunk_start..chunk_end {
            let start = usize::try_from(u64::from(chunk_index) * crate_geometry.chunk_size())
                .expect("chunk start fits");
            let length = usize::try_from(
                crate_geometry
                    .chunk_len(data_size, chunk_index)
                    .expect("chunk in range"),
            )
            .expect("chunk length fits");
            builder
                .push_chunk(&data[start..start + length])
                .expect("chunk");
        }
        let crate_root = builder.finish().expect("ingress root");
        let reference_root = reference::ingress_root(
            &reference_geometry,
            tree.data_commitment().as_bytes(),
            data_size,
            signer,
            chunk_start,
            chunk_end,
            &data,
        );
        assert_eq!(crate_root.as_bytes(), &reference_root);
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
}
