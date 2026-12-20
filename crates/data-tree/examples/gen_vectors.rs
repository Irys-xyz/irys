//! Shared vectors for the data tree (spec §10).
//!
//! One JSON file per group under `<out_dir>`. Data bytes are not stored: a case
//! names `mod251` (`b[i] = i mod 251`) or `zeros`, and the byte length.
//!
//! Groups: primitives, ingress roots, mainnet roots, testing roots, chunk
//! proofs, segment proofs, segment range proofs, negative segment range proofs,
//! multi-segment proofs (option B, spec §5 and §11 Q2), and negative cases.
//!
//! Run: `cargo run -p irys-data-tree --example gen_vectors -- <out_dir>`.

use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use irys_data_tree::{
    CHUNK_ROOT_ITEM_SIZE, DataCommitment, DataPath, DataRoot, DataTree, Geometry, HASH_SIZE,
    IngressTreeBuilder, MAX_SUBTREE_HEIGHT, NodeHash, NotedError, NotedProof, NotedRoot, NotedTree,
    NotedTreeDomain, NotedVerifyError, SEGMENT_INDEX_LEN, SizeError, SubtreeHeight,
    TaggedHashDomain, TreeDomainTag, TxRootEntry, TxRootError, TxRootTree, VerifyError,
    checked_tx_chunk_count, chunk_key, chunk_leaf, chunk_root, data_commitment, depth, empty,
    ingress_chunk_leaf, ingress_node, leaf, node, signer_chunk_root, tx_entry_hash,
    verify_noted_path, verify_tx_root_path, verify_tx_root_path_at_offset,
};
use serde::Serialize;
use sha2::{Digest as _, Sha256};

/// spec §10: `b[i] = i mod 251`.
const MOD251_MODULUS: usize = 251;
const MOD251: &str = "mod251";
const ZEROS: &str = "zeros";

/// Signer used by the spec §10 ingress vectors.
const INGRESS_SIGNER: [u8; 20] = [0x31; 20];

fn verify_chunk(
    geometry: &Geometry,
    commitment: &DataCommitment,
    data_size: u64,
    chunk_index: u32,
    bytes: &[u8],
    proof: &[u8],
) -> Result<(), VerifyError> {
    irys_data_tree::verify_chunk(
        geometry,
        commitment,
        data_size,
        chunk_index,
        bytes,
        &DataPath::from_untrusted_bytes(proof.to_vec()),
    )
}

fn verify_segment(
    geometry: &Geometry,
    commitment: &DataCommitment,
    data_size: u64,
    chunk_index: u32,
    segment_index: u32,
    bytes: &[u8],
    proof: &[u8],
) -> Result<(), VerifyError> {
    irys_data_tree::verify_segment(
        geometry,
        commitment,
        data_size,
        chunk_index,
        segment_index,
        bytes,
        &DataPath::from_untrusted_bytes(proof.to_vec()),
    )
}

fn verify_segment_range(
    geometry: &Geometry,
    commitment: &DataCommitment,
    data_size: u64,
    first_segment: u64,
    bytes: &[u8],
    proof: &[u8],
) -> Result<(), VerifyError> {
    irys_data_tree::verify_segment_range(
        geometry,
        commitment,
        data_size,
        first_segment,
        bytes,
        &DataPath::from_untrusted_bytes(proof.to_vec()),
    )
}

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

/// spec §10: the fixed data root of the `data_commitment` primitives.
const PRIMITIVE_DATA_ROOT: [u8; HASH_SIZE] = [0x11; HASH_SIZE];

/// spec §10: `data_commitment` at size `2^40`.
const TWO_TO_THE_40: u64 = 1 << 40;

/// spec §10: `chunk_key` and `chunk_leaf` at chunk index `2^24`.
const TWO_TO_THE_24: u32 = 1 << 24;

/// Chunk index of the printed `chunk_key` and `chunk_leaf(3, R_3)` (spec §10).
const PRINTED_CHUNK_INDEX: u32 = 3;

/// spec §10: 1 GiB is `2^30` bytes, 4,096 mainnet chunks.
const ONE_GIBIBYTE: u64 = 1 << 30;

/// spec §10: every chunk for chunk counts through 17.
const EVERY_CHUNK_UP_TO: u32 = 17;

/// spec §10: every segment for chunk counts through 2.
const EVERY_SEGMENT_UP_TO: u32 = 2;

/// spec §10: in one chunk, `m` = 1, 2, 4, and 64.
const ONE_CHUNK_SEGMENT_COUNTS: [u32; 4] = [1, 2, 4, 64];

/// spec §10: chunk counts listed beside the mainnet root sizes.
const MAINNET_SHAPE_CHUNK_COUNTS: [u32; 4] = [8, 9, 16, 17];

/// spec §10: chunks 0, 2,047, and 4,095 of the 1 GiB upload.
const ONE_GIBIBYTE_CHUNK_INDEXES: [u32; 3] = [0, 2_047, 4_095];

/// Printed testing upload (spec §10). Chunk count 4.
const PRINTED_DATA_SIZE: u64 = 112;

/// spec §5: test geometry, `n = 20`, one hash other than `empty(0)` at leaf 3.
const MIXED_LEAF_DATA_SIZE: u64 = 20;

/// spec §10: test geometry, `n = 20`. Segment 3 is a padding slot (`s = 3`).
const PADDING_SLOT_DATA_SIZE: u64 = 20;

/// spec §10: the claimed size that makes segment 3 of `n = 20` the rightmost
/// data segment, with one byte (`s' = 4`).
const PADDING_SLOT_CLAIMED_DATA_SIZE: u64 = 25;

/// Width of `be32(c)` at the start of a chunk root item (spec §5).
const CHUNK_INDEX_SIZE: usize = CHUNK_ROOT_ITEM_SIZE - HASH_SIZE;

/// One byte of the stand-in hash. The hash is [`HASH_SIZE`] copies of this byte.
/// It stands in for a sibling that is not `empty(ℓ)` (spec §5).
const STAND_IN_HASH_BYTE: u8 = 0xAB;

const PRIMITIVES_DESCRIPTION: &str = concat!(
    "Domain-separated hashes (spec §3, §10). ",
    "Leaves hash mod251 bytes of length 0, 1, 4095, and 4096. ",
    "node hashes the 0-byte leaf with the 1-byte leaf. ",
    "data_commitment is mainnet geometry and data root 0x11 repeated 32 times, ",
    "at sizes 1, 4096, 262144, 917504, 2^40, and 5 TiB. ",
    // 8 is MAX_SUBTREE_HEIGHT (spec §2: SPC ≤ 256). The loop uses that constant.
    "empty covers heights 0 through 8. ",
    "chunk_key uses the testing-geometry commitment of 112 mod251 bytes. ",
    "Chunk indexes are 0, 1, and 2^24, plus 3 so the printed chunk_key is in this file. ",
    "2^24 is an input of the hash, not a chunk of that 112-byte tree. ",
    "chunk_leaf hashes (chunk_index, chunk_root): (0, leaf(\"\")), (1, empty(6)), (2^24, empty(6)), ",
    "(20971519, empty(6)), the last chunk index of a 5 TiB upload, and (3, R_3) of the ",
    "testing-geometry 112-byte mod251 upload, the printed chunk leaf."
);

const ROOTS_MAINNET_DESCRIPTION: &str = concat!(
    "Mainnet roots (spec §4, §10). Each data_size is stored twice: mod251 bytes, then zero bytes. ",
    "The case holds the chunk roots, the chunk leaves chunk_leaf(c, R_c), data_root, ",
    "and data_commitment. ",
    "Chunk counts 8, 9, 16, and 17 are full uploads (data_size = chunk_count * chunk_size). ",
    "1 GiB is 2^30 bytes (4096 chunks). 1 GiB + 1 is the next byte."
);

const ROOTS_TESTING_DESCRIPTION: &str = concat!(
    "Testing-geometry roots (spec §10): chunk_size 32, segments_per_chunk 4. ",
    "Bytes are mod251, the pattern of the printed root table. ",
    "The case holds the chunk roots, the chunk leaves chunk_leaf(c, R_c), data_root, ",
    "and data_commitment."
);

const INGRESS_DESCRIPTION: &str = concat!(
    "Signer-bound ingress roots (spec §10, §12). ",
    "Testing and mainnet geometry each use mod251 bytes of length chunk_size + 1, ",
    "signer 0x31 repeated 20 times, and range [0, 2). ",
    "The second chunk is one byte and uses signer-bound empty tail subtrees. ",
    "The case holds the signer chunk roots, the range root, and the ingress root."
);

const CHUNK_PROOFS_DESCRIPTION: &str = concat!(
    "Chunk proofs: be32(chunk_index), the chunk root, then the siblings leaf to root, ",
    "one lowercase hex string (spec §5, §10). ",
    "Mainnet geometry, mod251: every chunk of each full upload with chunk count 1 through 17 ",
    "(chunk count 5, chunk index 4 is the one-sibling proof, spec §4), ",
    "and chunks 0, 2047, and 4095 of 1 GiB. ",
    "Testing geometry, mod251: every chunk of the printed 112-byte upload, including chunk 2. ",
    "size_proof is true when chunk_index is rightmost_chunk(data_size) = chunk_count - 1, ",
    "computed from data_size (spec §5, §9). Every upload here has that case."
);

const SEGMENT_PROOFS_DESCRIPTION: &str = concat!(
    "Segment proofs: be16(segment_index), the in-chunk siblings, then the chunk proof, one hex string (spec §5, §10). ",
    "Mainnet geometry, mod251: every segment of every chunk for chunk count 1 and 2 (full uploads); ",
    "segments (3, 5), (3, 31), (3, 32), and (3, 63) of the 917504-byte upload; ",
    "and segment (0, 1) of 4097 bytes, which is 1 byte. ",
    "Testing geometry, mod251: the printed proof at data_size 112, chunk 3, segment 1. ",
    "Testing geometry, n = 20: segments 0 and 1 verify against the commitment whose leaf 3 ",
    "is 32 bytes of 0xAB instead of empty(0) (spec §5). replaced_leaf names that leaf. ",
    "size_proof is true when (chunk_index, segment_index) is rightmost_segment(data_size), ",
    "computed from data_size (spec §5, §9). Every honest upload here has that case."
);

const SEGMENT_RANGE_PROOFS_DESCRIPTION: &str = concat!(
    "Segment range proofs (spec §5, §10). Testing geometry, mod251, data_size 117. ",
    "A proof is the in-chunk boundary siblings of the first and the last covered chunk, then ",
    "be32(chunk_index) and the chunk root of each covered chunk, then the chunk-tree boundary ",
    "siblings. At each level, the left boundary is first. ",
    "Cases cover one segment, one chunk, multiple chunks, a chunk boundary, the first and ",
    "last segments, a partial last segment, and the whole data."
);

const SEGMENT_RANGE_NEGATIVE_DESCRIPTION: &str = concat!(
    "Rejected segment range proofs (spec §5, §10). Testing geometry and mod251 bytes. ",
    "The corpus flips one bit in each boundary sibling, in the chunk index and in the chunk root ",
    "of the first covered chunk, changes the proof by one hash, ",
    "claims another first_segment, and supplies bytes one segment shorter or longer than ",
    "the range for which the proof was generated. expected_error names the exact VerifyError."
);

const MULTI_SEGMENT_DESCRIPTION: &str = concat!(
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
);

const NEGATIVE_DESCRIPTION: &str = concat!(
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
);

const NOTED_TREE_DESCRIPTION: &str = concat!(
    "Noted trees and leaf-to-root proofs (spec §10, §13). ",
    "These cases use a test-only leaf, node, and count domain. ",
    "Positive trees have 0, 1, 2, 3, 5, and 8 leaves. ",
    "The empty tree root is 32 zero bytes and has no proof. ",
    "Leaf i has value byte j equal to (i * 32 + j) mod 251 and size i mod 7 + 1. ",
    "Each positive tree has proofs for its first, middle, and last leaves, with duplicates removed. ",
    "Negative cases record the exact NotedError variant. ",
    "The note-rule cases use the count root of the mutated proof. ",
    "Two more cases are a non-zero root at leaf count 0, and a leaf count of 2^32."
);

const TX_ROOT_DESCRIPTION: &str = concat!(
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
);

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("gen_vectors: {err}");
            ExitCode::from(1)
        }
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    let out_dir = out_dir_from_args()?;
    fs::create_dir_all(&out_dir)?;

    // Small groups first. A rejected case then fails before the 1 GiB uploads are hashed.
    let primitives = primitive_cases();
    write_group(
        &out_dir,
        "primitives.json",
        &group(PRIMITIVES_DESCRIPTION, None, primitives),
    )?;
    write_group(
        &out_dir,
        "noted_tree.json",
        &group(NOTED_TREE_DESCRIPTION, None, noted_tree_cases()),
    )?;
    write_group(
        &out_dir,
        "tx_root.json",
        &group(TX_ROOT_DESCRIPTION, None, tx_root_cases()),
    )?;
    let ingress = ingress_cases();
    write_group(
        &out_dir,
        "ingress.json",
        &group(INGRESS_DESCRIPTION, None, ingress),
    )?;
    let testing_roots = testing_root_cases();
    write_group(
        &out_dir,
        "roots_testing.json",
        &group(
            ROOTS_TESTING_DESCRIPTION,
            Some(Geometry::TESTING.into()),
            testing_roots,
        ),
    )?;
    let negative = negative_cases();
    write_group(
        &out_dir,
        "negative.json",
        &group(
            NEGATIVE_DESCRIPTION,
            Some(Geometry::TESTING.into()),
            negative,
        ),
    )?;
    let segment_proofs = segment_proof_cases();
    assert_every_upload_has_a_size_proof(
        segment_proofs
            .iter()
            .filter(|case| case.replaced_leaf.is_none())
            .map(|case| (case.geometry, case.data_size, case.size_proof)),
    );
    write_group(
        &out_dir,
        "segment_proofs.json",
        &group(SEGMENT_PROOFS_DESCRIPTION, None, segment_proofs),
    )?;
    write_group(
        &out_dir,
        "segment_range_proofs.json",
        &group(
            SEGMENT_RANGE_PROOFS_DESCRIPTION,
            Some(Geometry::TESTING.into()),
            segment_range_proof_cases(),
        ),
    )?;
    write_group(
        &out_dir,
        "segment_range_negative.json",
        &group(
            SEGMENT_RANGE_NEGATIVE_DESCRIPTION,
            Some(Geometry::TESTING.into()),
            segment_range_negative_cases(),
        ),
    )?;
    let multi_segment = multi_segment_cases();
    write_group(
        &out_dir,
        "multi_segment.json",
        &group(
            MULTI_SEGMENT_DESCRIPTION,
            Some(Geometry::MAINNET.into()),
            multi_segment,
        ),
    )?;
    let chunk_proofs = chunk_proof_cases();
    assert_every_upload_has_a_size_proof(
        chunk_proofs
            .iter()
            .map(|case| (case.geometry, case.data_size, case.size_proof)),
    );
    write_group(
        &out_dir,
        "chunk_proofs.json",
        &group(CHUNK_PROOFS_DESCRIPTION, None, chunk_proofs),
    )?;
    let mainnet_roots = mainnet_root_cases();
    write_group(
        &out_dir,
        "roots_mainnet.json",
        &group(
            ROOTS_MAINNET_DESCRIPTION,
            Some(Geometry::MAINNET.into()),
            mainnet_roots,
        ),
    )?;
    Ok(())
}

/// Every honest upload in a proof group holds its rightmost proof, flagged `size_proof` (spec §10).
fn assert_every_upload_has_a_size_proof(cases: impl Iterator<Item = (GeometryJson, u64, bool)>) {
    let mut uploads = std::collections::BTreeMap::new();
    for (geometry, data_size, size_proof) in cases {
        let upload = (geometry.chunk_size, geometry.segments_per_chunk, data_size);
        *uploads.entry(upload).or_insert(false) |= size_proof;
    }
    for (upload, has_size_proof) in uploads {
        assert!(has_size_proof, "upload {upload:?} has no size proof");
    }
}

fn out_dir_from_args() -> Result<PathBuf, Box<dyn Error>> {
    let mut args = std::env::args().skip(1);
    let Some(out_dir) = args.next() else {
        return Err("usage: gen_vectors <out_dir>".into());
    };
    if args.next().is_some() {
        return Err("usage: gen_vectors <out_dir>".into());
    }
    Ok(PathBuf::from(out_dir))
}

fn group<T: Serialize>(
    description: &'static str,
    geometry: Option<GeometryJson>,
    cases: Vec<T>,
) -> VectorFile<T> {
    VectorFile {
        description,
        geometry,
        cases,
    }
}

fn write_group<T: Serialize>(
    dir: &Path,
    file_name: &str,
    value: &VectorFile<T>,
) -> Result<(), Box<dyn Error>> {
    let path = dir.join(file_name);
    let mut text = serde_json::to_string_pretty(value)?;
    // A trailing newline keeps the file a POSIX text file. Pretty JSON has no other variance.
    text.push('\n');
    fs::write(&path, text)?;
    println!("{file_name}: {} cases", value.cases.len());
    Ok(())
}

fn primitive_cases() -> Vec<PrimitiveCase> {
    let mut cases = Vec::new();
    for data_size in leaf_lengths() {
        let bytes = data_bytes(MOD251, data_size);
        cases.push(PrimitiveCase::Leaf {
            pattern: MOD251,
            data_size,
            hash: hex_of(leaf(&bytes).as_bytes()),
        });
    }

    // spec §3: node is one hash of the two children. The inputs are the first two leaves.
    let left = leaf(&data_bytes(MOD251, 0));
    let right = leaf(&data_bytes(MOD251, 1));
    cases.push(PrimitiveCase::Node {
        left: LeafInput {
            pattern: MOD251,
            data_size: 0,
        },
        right: LeafInput {
            pattern: MOD251,
            data_size: 1,
        },
        hash: hex_of(node(&left, &right).as_bytes()),
    });

    let geometry = Geometry::MAINNET;
    // The shared corpus keeps its ratified 5 TiB size even though the tree
    // bound is now MAX_CHUNK_COUNT rather than a geometry field (spec §10).
    assert!(5 * TWO_TO_THE_40 <= geometry.max_data_size());
    let data_root = DataRoot::from(PRIMITIVE_DATA_ROOT);
    for data_size in primitive_commitment_data_sizes(geometry) {
        cases.push(PrimitiveCase::DataCommitment {
            data_root: hex_of(data_root.as_bytes()),
            data_size,
            geometry: geometry.into(),
            hash: hex_of(data_commitment(&geometry, &data_root, data_size).as_bytes()),
        });
    }

    // empty(0) through empty(MAX_SUBTREE_HEIGHT). SPC 128 and 256 use heights
    // 7 and 8. Mainnet SPC 64 stops at empty(6) (spec §2, §10).
    for empty_height in 0..=MAX_SUBTREE_HEIGHT {
        cases.push(PrimitiveCase::Empty {
            empty_height,
            hash: hex_of(empty_at_height(empty_height).as_bytes()),
        });
    }

    let testing = Geometry::TESTING;
    let (_data, tree) = build_upload(testing, MOD251, PRINTED_DATA_SIZE);
    let commitment = tree.data_commitment();
    // Spec §10: c = 0, 1, and 2^24, plus the printed key at c = 3.
    for chunk_index in [0_u32, 1, TWO_TO_THE_24, PRINTED_CHUNK_INDEX] {
        let key = chunk_key(&commitment, chunk_index);
        cases.push(PrimitiveCase::ChunkKey {
            pattern: MOD251,
            data_size: PRINTED_DATA_SIZE,
            geometry: testing.into(),
            chunk_index,
            commitment: hex_of(commitment.as_bytes()),
            hash: hex_of(key.as_bytes()),
        });
    }

    // spec §10: chunk_leaf(c, R). Keep the last index of the ratified 5 TiB
    // vector even though MAX_CHUNK_COUNT is now the tree bound. `empty(6)` is
    // the root of an empty mainnet chunk.
    let empty_mainnet_chunk = empty_at_height(geometry.height());
    let last_mainnet_chunk_index =
        u32::try_from(5 * TWO_TO_THE_40 / geometry.chunk_size() - 1).unwrap();
    let printed_chunk = chunk_slice_from_pattern(testing, PRINTED_DATA_SIZE, PRINTED_CHUNK_INDEX);
    let printed_chunk_root = chunk_root(&testing, &printed_chunk).expect("printed chunk is legal");
    for (chunk_index, root) in [
        (0, leaf(b"")),
        (1, empty_mainnet_chunk),
        (TWO_TO_THE_24, empty_mainnet_chunk),
        (last_mainnet_chunk_index, empty_mainnet_chunk),
        (PRINTED_CHUNK_INDEX, printed_chunk_root),
    ] {
        cases.push(PrimitiveCase::ChunkLeaf {
            chunk_index,
            chunk_root: hex_of(root.as_bytes()),
            hash: hex_of(chunk_leaf(chunk_index, &root).as_bytes()),
        });
    }
    assert_eq!(
        tree.chunk_leaf(PRINTED_CHUNK_INDEX)
            .expect("chunk 3 of 112 bytes"),
        chunk_leaf(PRINTED_CHUNK_INDEX, &printed_chunk_root),
        "spec §10: the printed chunk leaf is the stored chunk leaf"
    );
    cases
}

fn noted_tree_cases() -> Vec<NotedTreeCase> {
    let mut cases = Vec::new();
    let empty = NotedTree::<VectorNotedDomain>::from_entries(&[])
        .expect("an empty noted tree has a zero root");
    assert_eq!(empty.root().as_bytes(), &[0; HASH_SIZE]);
    cases.push(NotedTreeCase::Positive {
        name: "0_leaves".to_string(),
        leaves: Vec::new(),
        root: hex_of(empty.root()),
        proofs: Vec::new(),
    });
    for leaf_count in [1_usize, 2, 3, 5, 8] {
        let leaves = noted_leaves(leaf_count);
        let input: Vec<([u8; HASH_SIZE], u64)> =
            leaves.iter().map(|leaf| (leaf.value, leaf.size)).collect();
        let tree =
            NotedTree::<VectorNotedDomain>::from_entries(&input).expect("vector leaves are valid");
        let mut indexes = vec![0, leaf_count / 2, leaf_count - 1];
        indexes.sort_unstable();
        indexes.dedup();
        let mut start = 0_u64;
        let ranges: Vec<(u64, u64)> = leaves
            .iter()
            .map(|leaf| {
                let leaf_start = start;
                start += leaf.size;
                (leaf_start, start)
            })
            .collect();
        let proofs = indexes
            .into_iter()
            .map(|leaf_index| {
                let (start, end) = ranges[leaf_index];
                NotedProofVector {
                    leaf_index,
                    value: hex_of(leaves[leaf_index].value),
                    start,
                    end,
                    proof: hex_of(tree.proof(leaf_index).expect("index is in range")),
                }
            })
            .collect();
        cases.push(NotedTreeCase::Positive {
            name: format!("{leaf_count}_leaves"),
            leaves,
            root: hex_of(tree.root()),
            proofs,
        });
    }

    let leaves = noted_leaves(8);
    let input: Vec<([u8; HASH_SIZE], u64)> =
        leaves.iter().map(|leaf| (leaf.value, leaf.size)).collect();
    let tree =
        NotedTree::<VectorNotedDomain>::from_entries(&input).expect("vector leaves are valid");
    let root = tree.root();
    let valid = tree.proof(0).unwrap();
    push_noted_negative(
        &mut cases,
        "wrong_leaf_index",
        &leaves,
        root,
        1,
        8,
        valid.clone(),
    );
    push_noted_negative(
        &mut cases,
        "wrong_leaf_count",
        &leaves,
        root,
        0,
        16,
        valid.clone(),
    );

    let three_leaves = noted_leaves(3);
    let three_input: Vec<([u8; HASH_SIZE], u64)> = three_leaves
        .iter()
        .map(|leaf| (leaf.value, leaf.size))
        .collect();
    let three_tree = NotedTree::<VectorNotedDomain>::from_entries(&three_input).unwrap();
    push_noted_negative(
        &mut cases,
        "wrong_leaf_count_same_shape",
        &three_leaves,
        three_tree.root(),
        0,
        4,
        three_tree.proof(0).unwrap(),
    );

    let one_leaf = noted_leaves(1);
    let one_input = [(one_leaf[0].value, one_leaf[0].size)];
    let one_tree = NotedTree::<VectorNotedDomain>::from_entries(&one_input).unwrap();
    let mut bad_leaf_note = one_tree.proof(0).unwrap().into_bytes();
    set_noted_note(&mut bad_leaf_note, 0, 0);
    let forged_leaf_root = forged_noted_root(0, 1, &bad_leaf_note);
    assert_ne!(forged_leaf_root.as_bytes(), one_tree.root().as_bytes());
    push_noted_negative(
        &mut cases,
        "rule_a_leaf_note",
        &one_leaf,
        NotedRoot::from_untrusted_bytes(*forged_leaf_root.as_bytes()),
        0,
        1,
        NotedProof::from_untrusted_bytes(bad_leaf_note),
    );

    let mut bad_right_pivot = tree.proof(6).unwrap().into_bytes();
    let previous = noted_note(&bad_right_pivot, 2);
    set_noted_note(&mut bad_right_pivot, 3, previous);
    let forged_right_root = forged_noted_root(6, 8, &bad_right_pivot);
    assert_ne!(forged_right_root.as_bytes(), root.as_bytes());
    push_noted_negative(
        &mut cases,
        "rule_b_right_pivot",
        &leaves,
        NotedRoot::from_untrusted_bytes(*forged_right_root.as_bytes()),
        6,
        8,
        NotedProof::from_untrusted_bytes(bad_right_pivot),
    );

    let mut bad_left_pivot = valid.clone().into_bytes();
    let previous = noted_note(&bad_left_pivot, 1);
    set_noted_note(&mut bad_left_pivot, 2, previous);
    let forged_left_root = forged_noted_root(0, 8, &bad_left_pivot);
    assert_ne!(forged_left_root.as_bytes(), root.as_bytes());
    push_noted_negative(
        &mut cases,
        "rule_c_left_pivot",
        &leaves,
        NotedRoot::from_untrusted_bytes(*forged_left_root.as_bytes()),
        0,
        8,
        NotedProof::from_untrusted_bytes(bad_left_pivot),
    );

    let mut extra = valid.clone().into_bytes();
    extra.extend_from_slice(&[0_u8; 40]);
    push_noted_negative(
        &mut cases,
        "extra_step",
        &leaves,
        root,
        0,
        8,
        NotedProof::from_untrusted_bytes(extra),
    );
    let missing = valid.as_bytes()[..valid.as_bytes().len() - 40].to_vec();
    push_noted_negative(
        &mut cases,
        "missing_step",
        &leaves,
        root,
        0,
        8,
        NotedProof::from_untrusted_bytes(missing),
    );
    push_noted_negative(
        &mut cases,
        "leaf_index_at_leaf_count",
        &leaves,
        root,
        8,
        8,
        valid,
    );
    push_noted_negative(
        &mut cases,
        "nonzero_root_at_zero_count",
        &[],
        NotedRoot::from_untrusted_bytes([1; HASH_SIZE]),
        0,
        0,
        NotedProof::from_untrusted_bytes(Vec::new()),
    );
    let above_u32 = usize::try_from(u64::from(u32::MAX) + 1)
        .expect("the vector generator runs where usize holds 2^32");
    push_noted_negative(
        &mut cases,
        "leaf_count_above_u32",
        &[],
        NotedRoot::from_untrusted_bytes([0; HASH_SIZE]),
        0,
        above_u32,
        NotedProof::from_untrusted_bytes(Vec::new()),
    );
    cases
}

fn tx_root_cases() -> Vec<TxRootCase> {
    let mut cases: Vec<TxRootCase> = [0_usize, 1, 2, 3, 5, 8, 100]
        .into_iter()
        .map(|entry_count| {
            let entries: Vec<TxRootEntry> = (0..entry_count).map(tx_root_entry).collect();
            tx_root_tree_case(&format!("{entry_count}_entries"), entries)
        })
        .collect();
    cases.push(tx_root_tree_case(
        "publish_in_bounds",
        publish_in_bound_entries(),
    ));
    let max_path = index_zero_max_count_path();
    cases.push(max_path.honest);
    cases.push(max_path.flipped_sibling);
    cases.push(max_path.short_path);
    cases.push(tx_root_tree_case(
        "prefix_above_u32",
        vec![prefix_above_u32_entry()],
    ));
    cases.push(tx_root_tree_case(
        "second_chunk_size",
        second_chunk_size_entries(),
    ));
    cases.extend(path_mutation_cases());
    cases
}

fn tx_root_tree_case(name: &str, entries: Vec<TxRootEntry>) -> TxRootCase {
    let tree = TxRootTree::from_entries(&entries).expect("vector entries are valid");
    let mut indexes = if entries.is_empty() {
        Vec::new()
    } else {
        vec![0, entries.len() / 2, entries.len() - 1]
    };
    indexes.sort_unstable();
    indexes.dedup();
    let proofs = indexes
        .into_iter()
        .map(|entry_index| {
            let proof = tree.proof(entry_index).expect("index is in range");
            let (range, block_total_chunks) = verify_tx_root_path(
                &tree.root(),
                entry_index,
                entries.len(),
                &proof,
                &entries[entry_index],
            )
            .expect("generated path verifies");
            TxRootProofVector {
                entry_index,
                start: range.start,
                end: range.end,
                block_total_chunks,
                proof: hex_of(proof),
            }
        })
        .collect();
    TxRootCase {
        name: name.to_owned(),
        entries: entries.into_iter().map(Into::into).collect(),
        root: hex_of(tree.root()),
        proofs,
        leaf_count: None,
        expected_error: None,
        trusted_start: None,
    }
}

fn publish_in_bound_entries() -> Vec<TxRootEntry> {
    (0..3)
        .map(|index| {
            // Bit 56 keeps the top byte of the u64 set. Bits 40, 48, and 56
            // keep each size distinct and above 2^32. The +4 keeps a whole chunk.
            // Write and parse this as an integer. Binary64 drops the low bits.
            let data_size = lossless_integer((1_u64 << 56) + (1_u64 << (40 + 8 * index)) + 4);
            TxRootEntry {
                ledger_id: 0,
                tx_id: varied_hash(u8::try_from(index).expect("index fits u8")),
                data_root: varied_hash(u8::try_from(index + 9).expect("index fits u8")),
                data_size,
                prefix_size: 4,
                metadata_format: u8::try_from(index + 1).expect("index fits u8"),
                chunk_size: 4,
            }
        })
        .collect()
}

struct MaxCountPath {
    honest: TxRootCase,
    flipped_sibling: TxRootCase,
    short_path: TxRootCase,
}

fn index_zero_max_count_path() -> MaxCountPath {
    let entry = TxRootEntry {
        ledger_id: 0,
        tx_id: varied_hash(4),
        data_root: varied_hash(5),
        data_size: (1_u64 << 40) + 4,
        prefix_size: 4,
        metadata_format: 1,
        chunk_size: 4,
    };
    let width = checked_tx_chunk_count(entry.data_size, entry.chunk_size)
        .expect("the max-count entry has a chunk width");
    let start = 0_u64;
    let end = start + width;
    let block_total = end + (1_u64 << 40);
    let mut siblings = Vec::with_capacity(32 * HASH_SIZE);
    for sibling_index in 0..32 {
        let mut sibling = [0_u8; HASH_SIZE];
        for (byte_index, byte) in sibling.iter_mut().enumerate() {
            *byte = u8::try_from((sibling_index * HASH_SIZE + byte_index) % 251)
                .expect("the modulus fits u8");
        }
        siblings.extend_from_slice(&sibling);
    }
    let root = fold_index_zero_root(&entry, start, end, block_total, &siblings);
    let mut proof = Vec::with_capacity(16 + siblings.len());
    proof.extend_from_slice(&start.to_be_bytes());
    proof.extend_from_slice(&block_total.to_be_bytes());
    proof.extend_from_slice(&siblings);
    assert_eq!(proof.len(), 1040, "index 0 at u32::MAX has 32 siblings");
    let root_hash = NodeHash::from(root);
    let leaf_count = usize::try_from(u32::MAX).expect("u32::MAX fits usize");
    verify_tx_root_path(&root_hash, 0, leaf_count, &proof, &entry)
        .expect("the folded max-count path verifies");

    let mut flipped = proof.clone();
    flipped[16] ^= 0x01;
    let flipped_error = verify_tx_root_path(&root_hash, 0, leaf_count, &flipped, &entry)
        .expect_err("a flipped sibling must not open the folded root");
    assert!(
        matches!(flipped_error, TxRootError::RootMismatch),
        "{flipped_error}"
    );

    let short = proof[..proof.len() - HASH_SIZE].to_vec();
    let short_error = verify_tx_root_path(&root_hash, 0, leaf_count, &short, &entry)
        .expect_err("a short path must fail the length check");
    assert!(
        matches!(short_error, TxRootError::InvalidProofLength { .. }),
        "{short_error}"
    );

    let case = |name: &str, proof: Vec<u8>, expected_error: Option<&str>| TxRootCase {
        name: name.to_owned(),
        entries: vec![entry.into()],
        root: hex_of(root),
        proofs: vec![TxRootProofVector {
            entry_index: 0,
            start,
            end,
            block_total_chunks: block_total,
            proof: hex_of(proof),
        }],
        leaf_count: Some(u64::from(u32::MAX)),
        expected_error: expected_error.map(str::to_owned),
        trusted_start: None,
    };
    MaxCountPath {
        honest: case("index_0_of_u32_max", proof, None),
        flipped_sibling: case(
            "index_0_of_u32_max_flipped_sibling",
            flipped,
            Some("root_mismatch"),
        ),
        short_path: case(
            "index_0_of_u32_max_short_path",
            short,
            Some("invalid_proof_length"),
        ),
    }
}

fn fold_index_zero_root(
    entry: &TxRootEntry,
    start: u64,
    end: u64,
    block_total: u64,
    siblings: &[u8],
) -> [u8; HASH_SIZE] {
    let entry_hash = tx_entry_hash(entry);
    let mut running = tagged_parts(
        TreeDomainTag::TxRootLeaf,
        &[&entry_hash, &start.to_be_bytes(), &end.to_be_bytes()],
    );
    for sibling in siblings.chunks_exact(HASH_SIZE) {
        running = tagged_parts(TreeDomainTag::TxRootNode, &[&running, sibling]);
    }
    let count = u32::MAX.to_be_bytes();
    let total = block_total.to_be_bytes();
    tagged_parts(TreeDomainTag::TxRootCount, &[&running, &count, &total])
}

fn tagged_bytes(tag: &[u8], parts: &[&[u8]]) -> [u8; HASH_SIZE] {
    let tag_hash = Sha256::digest(tag);
    let mut hasher = Sha256::new();
    hasher.update(tag_hash);
    hasher.update(tag_hash);
    for part in parts {
        hasher.update(part);
    }
    hasher.finalize().into()
}

fn tagged_parts(tag: TreeDomainTag, parts: &[&[u8]]) -> [u8; HASH_SIZE] {
    tagged_bytes(tag.name().as_bytes(), parts)
}

fn varied_hash(seed: u8) -> [u8; HASH_SIZE] {
    let mut bytes = [0_u8; HASH_SIZE];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = seed
            .wrapping_add(u8::try_from(index).expect("hash width fits u8"))
            .wrapping_mul(17)
            .wrapping_add(3);
    }
    bytes
}

/// A value whose low bits a binary64 parse would drop.
fn lossless_integer(value: u64) -> u64 {
    assert_ne!(
        value, value as f64 as u64,
        "parse this integer from its decimal text; binary64 drops low bits"
    );
    value
}

fn second_chunk_size_entries() -> Vec<TxRootEntry> {
    vec![
        TxRootEntry {
            ledger_id: 1,
            tx_id: varied_hash(20),
            data_root: varied_hash(21),
            data_size: 4,
            prefix_size: 0,
            metadata_format: 1,
            chunk_size: 4,
        },
        TxRootEntry {
            ledger_id: 1,
            tx_id: varied_hash(22),
            data_root: varied_hash(23),
            data_size: 8,
            prefix_size: 1,
            metadata_format: 2,
            chunk_size: 8,
        },
    ]
}

/// Honest one-entry path with the header or the entry changed.
///
/// These are not new trees. Each one keeps the path shape and fails one check.
fn path_mutation_cases() -> Vec<TxRootCase> {
    let entry = TxRootEntry {
        ledger_id: 1,
        tx_id: varied_hash(30),
        data_root: varied_hash(31),
        data_size: 4,
        prefix_size: 0,
        metadata_format: 1,
        chunk_size: 4,
    };
    let tree = TxRootTree::from_entries(std::slice::from_ref(&entry)).expect("one entry fits");
    let proof = tree.proof(0).expect("the only entry has a path");
    let root = tree.root();
    let root_hex = hex_of(root);
    let mut cases = Vec::new();

    let mut zero_chunk = entry;
    zero_chunk.chunk_size = 0;
    cases.push(rejected_path_case(
        "chunk_size_zero",
        zero_chunk,
        &proof,
        &root_hex,
        0,
        0,
        1,
        None,
        TxRootError::ChunkSizeZero,
    ));

    let mut zero_data = entry;
    zero_data.data_size = 0;
    cases.push(rejected_path_case(
        "data_size_zero",
        zero_data,
        &proof,
        &root_hex,
        0,
        0,
        1,
        None,
        TxRootError::DataSizeZero,
    ));

    let mut nonzero_start = proof.clone();
    set_path_header(&mut nonzero_start, 1, 2);
    cases.push(rejected_path_case(
        "nonzero_index_0_start",
        entry,
        &nonzero_start,
        &root_hex,
        1,
        2,
        2,
        None,
        TxRootError::FirstLeafStartMismatch { actual: 1 },
    ));

    let mut last_end = proof.clone();
    set_path_header(&mut last_end, 0, 2);
    cases.push(rejected_path_case(
        "last_end_not_total",
        entry,
        &last_end,
        &root_hex,
        0,
        1,
        2,
        None,
        TxRootError::LastLeafEndMismatch {
            expected: 2,
            actual: 1,
        },
    ));

    let mut past_total = proof.clone();
    set_path_header(&mut past_total, 0, 0);
    cases.push(rejected_path_case(
        "end_past_total",
        entry,
        &past_total,
        &root_hex,
        0,
        1,
        0,
        None,
        TxRootError::EndPastBlockTotal {
            end: 1,
            block_total: 0,
        },
    ));

    cases.push(rejected_path_case(
        "trusted_offset_mismatch",
        entry,
        &proof,
        &root_hex,
        0,
        1,
        1,
        Some(1),
        TxRootError::TrustedOffsetMismatch {
            expected: 1,
            actual: 0,
        },
    ));
    cases
}

fn set_path_header(proof: &mut [u8], start: u64, block_total: u64) {
    proof[..8].copy_from_slice(&start.to_be_bytes());
    proof[8..16].copy_from_slice(&block_total.to_be_bytes());
}

fn rejected_path_case(
    name: &str,
    entry: TxRootEntry,
    proof: &[u8],
    root_hex: &str,
    start: u64,
    end: u64,
    block_total: u64,
    trusted_start: Option<u64>,
    expected: TxRootError,
) -> TxRootCase {
    let root = NodeHash::from(hash_bytes(root_hex));
    let error = match trusted_start {
        Some(trusted_start) => {
            verify_tx_root_path_at_offset(&root, 0, 1, proof, &entry, trusted_start)
                .expect_err(name)
        }
        None => verify_tx_root_path(&root, 0, 1, proof, &entry).expect_err(name),
    };
    assert_eq!(
        std::mem::discriminant(&error),
        std::mem::discriminant(&expected),
        "{name}: {error}"
    );
    TxRootCase {
        name: name.to_owned(),
        entries: vec![entry.into()],
        root: root_hex.to_owned(),
        proofs: vec![TxRootProofVector {
            entry_index: 0,
            start,
            end,
            block_total_chunks: block_total,
            proof: hex_of(proof),
        }],
        leaf_count: None,
        expected_error: Some(tx_root_error_name(&expected).to_owned()),
        trusted_start,
    }
}

fn tx_root_error_name(error: &TxRootError) -> &'static str {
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

fn hash_bytes(hex_text: &str) -> [u8; HASH_SIZE] {
    let bytes = hex::decode(hex_text).expect("root hex");
    bytes.as_slice().try_into().expect("root is 32 bytes")
}

fn prefix_above_u32_entry() -> TxRootEntry {
    let prefix_size = lossless_integer((1_u64 << 56) + 4);
    assert!(prefix_size > u64::from(u32::MAX));
    TxRootEntry {
        ledger_id: 0,
        tx_id: varied_hash(7),
        data_root: varied_hash(8),
        data_size: 4,
        prefix_size,
        metadata_format: 1,
        chunk_size: 4,
    }
}

fn tx_root_entry(entry_index: usize) -> TxRootEntry {
    let index = u64::try_from(entry_index).expect("vector index fits u64");
    let byte = u8::try_from(entry_index % 251).expect("modulo 251 fits u8");
    let root_byte = u8::try_from((entry_index + 1) % 251).expect("modulo 251 fits u8");
    TxRootEntry {
        ledger_id: 1,
        tx_id: [byte; HASH_SIZE],
        data_root: [root_byte; HASH_SIZE],
        data_size: index % 9 + 1,
        prefix_size: index,
        metadata_format: byte,
        chunk_size: 4,
    }
}

fn noted_leaves(leaf_count: usize) -> Vec<NotedLeafVector> {
    (0..leaf_count)
        .map(|leaf_index| {
            let mut value = [0_u8; HASH_SIZE];
            for (byte_index, byte) in value.iter_mut().enumerate() {
                *byte = u8::try_from((leaf_index * HASH_SIZE + byte_index) % 251)
                    .expect("the modulus fits u8");
            }
            NotedLeafVector {
                value,
                size: u64::try_from(leaf_index % 7 + 1).expect("small size fits"),
            }
        })
        .collect()
}

fn push_noted_negative(
    cases: &mut Vec<NotedTreeCase>,
    name: &'static str,
    leaves: &[NotedLeafVector],
    root: NotedRoot<VectorNotedDomain>,
    leaf_index: usize,
    leaf_count: usize,
    proof: NotedProof<VectorNotedDomain>,
) {
    let entry = leaves
        .get(leaf_index)
        .map_or(([0; HASH_SIZE], 1), |leaf| (leaf.value, leaf.size));
    let error = verify_noted_path(&root, leaf_index, leaf_count, &proof, &entry)
        .expect_err("a negative vector must fail");
    let NotedVerifyError::Noted(error) = error else {
        panic!("a structural negative vector must fail before entry checks")
    };
    cases.push(NotedTreeCase::Negative {
        name,
        leaves: leaves.to_vec(),
        root: hex_of(root),
        leaf_index,
        leaf_count,
        proof: hex_of(proof),
        expected_error: noted_error_kind(&error),
    });
}

fn noted_note(proof: &[u8], step: usize) -> u64 {
    let start = step * 40 + HASH_SIZE;
    u64::from_be_bytes(proof[start..start + 8].try_into().unwrap())
}

fn set_noted_note(proof: &mut [u8], step: usize, note: u64) {
    let start = step * 40 + HASH_SIZE;
    proof[start..start + 8].copy_from_slice(&note.to_be_bytes());
}

/// Sibling side in the RFC 9162 walk. `Left` means the sibling is on the left.
#[derive(Clone, Copy)]
enum ForgedSiblingSide {
    Left,
    Right,
}

/// The same walk `path_steps` uses. The example cannot call that function.
struct ForgedPathSteps {
    node_index: usize,
    last_index: usize,
}

impl Iterator for ForgedPathSteps {
    type Item = ForgedSiblingSide;

    fn next(&mut self) -> Option<Self::Item> {
        if self.last_index == 0 {
            return None;
        }
        let side = if self.node_index & 1 == 1 || self.node_index == self.last_index {
            while self.node_index & 1 == 0 && self.node_index != 0 {
                self.node_index >>= 1;
                self.last_index >>= 1;
            }
            ForgedSiblingSide::Left
        } else {
            ForgedSiblingSide::Right
        };
        self.node_index >>= 1;
        self.last_index >>= 1;
        Some(side)
    }
}

/// Count root of a mutated proof, with the note rules skipped.
///
/// A verifier that skips those rules accepts this root. Only the rule check
/// rejects the vector.
fn forged_noted_root(leaf_index: usize, leaf_count: usize, proof: &[u8]) -> NodeHash {
    assert!(leaf_count > 0 && leaf_index < leaf_count);
    let (value, end) = proof[..40].split_at(HASH_SIZE);
    let value: [u8; HASH_SIZE] = value.try_into().expect("the leaf value is one hash");
    let end = u64::from_be_bytes(end.try_into().expect("the leaf note is u64"));
    let mut inner = tagged_digest(
        "irys/test/noted-tree/v1/leaf",
        &[&value, &end.to_be_bytes()],
    );
    assert!(
        proof[40..].len().is_multiple_of(40),
        "a forged proof is whole steps"
    );
    let mut steps = ForgedPathSteps {
        node_index: leaf_index,
        last_index: leaf_count - 1,
    };
    for step in proof[40..].chunks_exact(40) {
        let side = steps.next().expect("the proof has one step per path side");
        let sibling = NodeHash::from(
            <[u8; HASH_SIZE]>::try_from(&step[..HASH_SIZE]).expect("a sibling is one hash"),
        );
        let pivot = u64::from_be_bytes(step[HASH_SIZE..].try_into().expect("a pivot is u64"));
        inner = match side {
            ForgedSiblingSide::Left => tagged_digest(
                "irys/test/noted-tree/v1/node",
                &[sibling.as_bytes(), inner.as_bytes(), &pivot.to_be_bytes()],
            ),
            ForgedSiblingSide::Right => tagged_digest(
                "irys/test/noted-tree/v1/node",
                &[inner.as_bytes(), sibling.as_bytes(), &pivot.to_be_bytes()],
            ),
        };
    }
    assert!(steps.next().is_none(), "the path has no step left");
    let count = u32::try_from(leaf_count).expect("a forged vector count fits u32");
    tagged_digest(
        "irys/test/noted-tree/v1/count",
        &[inner.as_bytes(), &count.to_be_bytes()],
    )
}

fn tagged_digest(tag: &str, parts: &[&[u8]]) -> NodeHash {
    NodeHash::from(tagged_bytes(tag.as_bytes(), parts))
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

fn ingress_cases() -> Vec<IngressCase> {
    [Geometry::TESTING, Geometry::MAINNET]
        .into_iter()
        .map(|geometry| {
            let data_size = geometry.chunk_size() + 1;
            let bytes = data_bytes(MOD251, data_size);
            let tree = DataTree::from_bytes(geometry, &bytes).expect("ingress vector tree");
            let commitment = tree.data_commitment();
            let chunk_start = 0;
            let chunk_end = 2;
            let mut builder = IngressTreeBuilder::new(
                geometry,
                commitment,
                data_size,
                INGRESS_SIGNER,
                chunk_start,
                chunk_end,
            )
            .expect("ingress vector range");
            let mut signer_chunk_roots = Vec::new();
            for chunk_index in chunk_start..chunk_end {
                let start = usize::try_from(u64::from(chunk_index) * geometry.chunk_size())
                    .expect("chunk start fits usize");
                let length = usize::try_from(
                    geometry
                        .chunk_len(data_size, chunk_index)
                        .expect("vector chunk exists"),
                )
                .expect("chunk length fits usize");
                let chunk = &bytes[start..start + length];
                builder
                    .push_chunk(chunk)
                    .expect("vector chunk has the exact length");
                signer_chunk_roots.push(
                    signer_chunk_root(&geometry, &INGRESS_SIGNER, chunk)
                        .expect("vector chunk fits one chunk"),
                );
            }
            let range_root = ingress_node(
                &ingress_chunk_leaf(0, &signer_chunk_roots[0]),
                &ingress_chunk_leaf(1, &signer_chunk_roots[1]),
            );
            let root = builder.finish().expect("ingress vector is complete");
            IngressCase {
                geometry: geometry.into(),
                pattern: MOD251,
                data_size,
                signer: hex_of(INGRESS_SIGNER),
                chunk_start,
                chunk_end,
                data_commitment: hex_of(commitment.as_bytes()),
                signer_chunk_roots: signer_chunk_roots
                    .iter()
                    .map(|root| hex_of(root.as_bytes()))
                    .collect(),
                range_root: hex_of(range_root.as_bytes()),
                ingress_root: hex_of(root.as_bytes()),
            }
        })
        .collect()
}

fn leaf_lengths() -> [u64; 4] {
    // 4095 and 4096 are one below and equal to the mainnet segment size (spec §10).
    let segment_size = Geometry::MAINNET.segment_size();
    [0, 1, segment_size - 1, segment_size]
}

fn primitive_commitment_data_sizes(geometry: Geometry) -> [u64; 6] {
    let chunk_size = geometry.chunk_size();
    [
        1,
        geometry.segment_size(),
        chunk_size,
        3 * chunk_size + chunk_size / 2,
        TWO_TO_THE_40,
        5 * TWO_TO_THE_40,
    ]
}

fn testing_root_cases() -> Vec<RootCase> {
    let geometry = Geometry::TESTING;
    assert_eq!(geometry.chunk_size(), 32, "spec §2");
    assert_eq!(geometry.segment_size(), 8, "spec §2");
    let mut cases = Vec::new();
    for data_size in testing_root_data_sizes(geometry) {
        let (data, tree) = build_upload(geometry, MOD251, data_size);
        cases.push(root_case(geometry, MOD251, &data, &tree));
    }
    cases
}

fn testing_root_data_sizes(geometry: Geometry) -> [u64; 7] {
    let chunk_size = geometry.chunk_size();
    let segment_size = geometry.segment_size();
    // 112 and 157 are the printed rows that are not a one-byte step off a full chunk (spec §10).
    let data_sizes = [
        1,
        segment_size,
        segment_size + 1,
        chunk_size,
        chunk_size + 1,
        PRINTED_DATA_SIZE,
        157,
    ];
    assert_eq!(
        geometry.chunk_count(PRINTED_DATA_SIZE).unwrap(),
        4,
        "spec §10"
    );
    assert_eq!(geometry.chunk_count(157).unwrap(), 5, "spec §10");
    data_sizes
}

fn mainnet_root_cases() -> Vec<RootCase> {
    let geometry = Geometry::MAINNET;
    assert_mainnet_numbers(geometry);
    let mut cases = Vec::new();
    for data_size in mainnet_root_data_sizes(geometry) {
        for pattern in [MOD251, ZEROS] {
            let (data, tree) = build_upload(geometry, pattern, data_size);
            cases.push(root_case(geometry, pattern, &data, &tree));
        }
    }
    cases
}

fn assert_mainnet_numbers(geometry: Geometry) {
    let chunk_size = geometry.chunk_size();
    let segment_size = geometry.segment_size();
    assert_eq!(chunk_size, 262_144, "spec §2");
    assert_eq!(segment_size, 4_096, "spec §2");
    assert_eq!(2 * chunk_size, 524_288, "spec §10");
    assert_eq!(3 * chunk_size, 786_432, "spec §10");
    assert_eq!(3 * chunk_size + chunk_size / 2, 917_504, "spec §10");
    assert_eq!(5 * chunk_size, 1_310_720, "spec §10");
    assert_eq!(
        ONE_GIBIBYTE / chunk_size,
        4_096,
        "spec §10: 1 GiB is 4096 chunks"
    );
    assert_eq!(geometry.chunk_count(ONE_GIBIBYTE).unwrap(), 4_096);
    assert_eq!(geometry.chunk_count(ONE_GIBIBYTE + 1).unwrap(), 4_097);
}

fn mainnet_root_data_sizes(geometry: Geometry) -> Vec<u64> {
    let chunk_size = geometry.chunk_size();
    let segment_size = geometry.segment_size();
    let mut data_sizes = vec![
        1,
        segment_size - 1,
        segment_size,
        segment_size + 1,
        chunk_size - 1,
        chunk_size,
        chunk_size + 1,
        2 * chunk_size,
        3 * chunk_size,
        3 * chunk_size + chunk_size / 2,
        5 * chunk_size,
    ];
    for chunk_count in MAINNET_SHAPE_CHUNK_COUNTS {
        data_sizes.push(u64::from(chunk_count) * chunk_size);
    }
    data_sizes.push(ONE_GIBIBYTE);
    data_sizes.push(ONE_GIBIBYTE + 1);
    data_sizes
}

fn root_case(geometry: Geometry, pattern: &'static str, data: &[u8], tree: &DataTree) -> RootCase {
    let data_size = tree.data_size();
    let chunk_count = tree.chunk_count();
    let capacity = usize::try_from(chunk_count).expect("chunk count fits");
    let mut chunk_roots = Vec::with_capacity(capacity);
    let mut chunk_leaves = Vec::with_capacity(capacity);
    for chunk_index in 0..chunk_count {
        // The tree stores chunk leaves only. The chunk root comes from the bytes (spec §4).
        let chunk = chunk_slice(&geometry, data, data_size, chunk_index);
        let root = chunk_root(&geometry, chunk)
            .unwrap_or_else(|err| panic!("chunk root {chunk_index}: {err}"));
        let stored_leaf = tree
            .chunk_leaf(chunk_index)
            .unwrap_or_else(|err| panic!("chunk leaf {chunk_index}: {err}"));
        assert_eq!(
            chunk_leaf(chunk_index, &root),
            stored_leaf,
            "spec §4: layer 0 holds chunk_leaf(c, R_c)"
        );
        chunk_roots.push(hex_of(root.as_bytes()));
        chunk_leaves.push(hex_of(stored_leaf.as_bytes()));
    }
    RootCase {
        pattern,
        data_size,
        chunk_count,
        chunk_roots,
        chunk_leaves,
        data_root: hex_of(tree.data_root().as_bytes()),
        data_commitment: hex_of(tree.data_commitment().as_bytes()),
    }
}

fn chunk_proof_cases() -> Vec<ChunkProofCase> {
    let mut cases = Vec::new();
    let mainnet = Geometry::MAINNET;
    for chunk_count in 1..=EVERY_CHUNK_UP_TO {
        let data_size = u64::from(chunk_count) * mainnet.chunk_size();
        push_every_chunk(&mut cases, mainnet, data_size);
    }
    push_chunk_indexes(
        &mut cases,
        mainnet,
        ONE_GIBIBYTE,
        &ONE_GIBIBYTE_CHUNK_INDEXES,
    );
    // The printed proof is testing geometry, chunk count 4, which the mainnet sweep does not cover.
    push_every_chunk(&mut cases, Geometry::TESTING, PRINTED_DATA_SIZE);
    cases
}

fn push_every_chunk(cases: &mut Vec<ChunkProofCase>, geometry: Geometry, data_size: u64) {
    let chunk_count = geometry
        .chunk_count(data_size)
        .unwrap_or_else(|err| panic!("data_size {data_size}: {err}"));
    let mut indexes = Vec::with_capacity(usize::try_from(chunk_count).expect("chunk count fits"));
    for chunk_index in 0..chunk_count {
        indexes.push(chunk_index);
    }
    push_chunk_indexes(cases, geometry, data_size, &indexes);
}

fn push_chunk_indexes(
    cases: &mut Vec<ChunkProofCase>,
    geometry: Geometry,
    data_size: u64,
    chunk_indexes: &[u32],
) {
    let (data, tree) = build_upload(geometry, MOD251, data_size);
    let chunk_count = tree.chunk_count();
    let commitment = tree.data_commitment();
    for &chunk_index in chunk_indexes {
        let proof = chunk_proof_bytes(&tree, chunk_index);
        let sibling_count =
            depth(chunk_index, chunk_count).expect("the case index is below chunk_count");
        assert_eq!(
            proof.len(),
            CHUNK_ROOT_ITEM_SIZE + usize::try_from(sibling_count).expect("depth fits") * HASH_SIZE,
            "proof length is 36 + 32 * depth (spec §5)"
        );
        if chunk_count == 5 && chunk_index == 4 {
            assert_eq!(
                sibling_count, 1,
                "spec §4: chunk 4 of chunk count 5 has one sibling"
            );
        }
        let chunk = chunk_slice(&geometry, &data, data_size, chunk_index);
        verify_chunk(
            &geometry,
            &commitment,
            data_size,
            chunk_index,
            chunk,
            &proof,
        )
        .unwrap_or_else(|err| panic!("chunk proof {data_size} chunk {chunk_index}: {err}"));
        cases.push(ChunkProofCase {
            geometry: geometry.into(),
            pattern: MOD251,
            data_size,
            chunk_index,
            chunk_count,
            depth: sibling_count,
            data_commitment: hex_of(commitment.as_bytes()),
            proof: hex_of(&proof),
            size_proof: is_rightmost_chunk(&geometry, data_size, chunk_index),
        });
    }
}

fn segment_proof_cases() -> Vec<SegmentProofCase> {
    let mut cases = Vec::new();
    let mainnet = Geometry::MAINNET;
    for chunk_count in 1..=EVERY_SEGMENT_UP_TO {
        push_every_segment(&mut cases, mainnet, chunk_count);
    }
    push_mainnet_boundary_segments(&mut cases, mainnet);
    // Printed segment proof: testing geometry, outside the chunk-count-2 sweep (spec §10).
    push_segment_pairs(&mut cases, Geometry::TESTING, PRINTED_DATA_SIZE, &[(3, 1)]);
    // spec §5: segments 0 and 1 verify under the malicious commitment.
    cases.extend(mixed_leaf_accept_cases());
    cases
}

fn segment_range_proof_cases() -> Vec<SegmentRangeProofCase> {
    let geometry = Geometry::TESTING;
    let mut cases: Vec<_> = [(0, 1), (1, 2), (3, 2), (4, 4), (2, 10), (14, 1), (0, 15)]
        .into_iter()
        .map(|(first_segment, segment_count)| {
            segment_range_proof_case(geometry, 117, first_segment, segment_count)
        })
        .collect();
    for chunk_count in [3_u64, 5, 7, 13] {
        let data_size = (chunk_count - 1) * geometry.chunk_size() + 13;
        let first_segment = chunk_count * u64::from(geometry.segments_per_chunk()) - 5;
        cases.push(segment_range_proof_case(
            geometry,
            data_size,
            first_segment,
            3,
        ));
    }
    cases
}

fn segment_range_proof_case(
    geometry: Geometry,
    data_size: u64,
    first_segment: u64,
    segment_count: u64,
) -> SegmentRangeProofCase {
    let (data, tree) = build_upload(geometry, MOD251, data_size);
    let commitment = tree.data_commitment();
    let start = usize::try_from(first_segment * geometry.segment_size()).unwrap();
    let end = usize::try_from((first_segment + segment_count) * geometry.segment_size())
        .unwrap()
        .min(data.len());
    let bytes = &data[start..end];
    let per_chunk = u64::from(geometry.segments_per_chunk());
    let first_chunk = u32::try_from(first_segment / per_chunk).unwrap();
    let last_chunk = u32::try_from((first_segment + segment_count - 1) / per_chunk).unwrap();
    let first_chunk_bytes = chunk_slice(&geometry, &data, data_size, first_chunk);
    let last_chunk_bytes = chunk_slice(&geometry, &data, data_size, last_chunk);
    let proof = tree
        .segment_range_proof(
            first_segment,
            segment_count,
            first_chunk_bytes,
            last_chunk_bytes,
        )
        .unwrap();
    verify_segment_range(
        &geometry,
        &commitment,
        data_size,
        first_segment,
        bytes,
        &proof,
    )
    .unwrap();
    SegmentRangeProofCase {
        pattern: MOD251,
        data_size,
        first_segment,
        segment_count,
        byte_length: u64::try_from(bytes.len()).unwrap(),
        data_commitment: hex_of(commitment.as_bytes()),
        proof: hex_of(&proof),
    }
}

/// Byte offsets of the boundary siblings of segments 15 to 17 of 141 bytes in
/// test geometry: two in chunk 3, one in chunk 4, then two at the chunk level.
const BOUNDARY_SIBLING_OFFSETS: [usize; 5] = [
    0,
    HASH_SIZE,
    2 * HASH_SIZE,
    3 * HASH_SIZE + 2 * CHUNK_ROOT_ITEM_SIZE,
    4 * HASH_SIZE + 2 * CHUNK_ROOT_ITEM_SIZE,
];

/// Byte offset of the first chunk root item in the same proof.
const BOUNDARY_FIRST_ITEM_OFFSET: usize = 3 * HASH_SIZE;

fn segment_range_negative_cases() -> Vec<SegmentRangeNegativeCase> {
    let geometry = Geometry::TESTING;
    let mut cases = Vec::new();

    // Five boundary siblings: two in chunk 3, empty(1) in the short chunk 4,
    // and two at the chunk level, after the roots of chunks 3 and 4.
    let boundary_data_size = 141;
    let boundary_first = 15;
    let boundary_count = 3;
    let (_, boundary_tree) = build_upload(geometry, MOD251, boundary_data_size);
    let boundary_proof = range_proof(
        &geometry,
        &boundary_tree,
        boundary_data_size,
        boundary_first,
        boundary_count,
    );
    assert_eq!(
        boundary_proof.len(),
        2 * CHUNK_ROOT_ITEM_SIZE + BOUNDARY_SIBLING_OFFSETS.len() * HASH_SIZE
    );
    // A data sibling inside a chunk breaks the chunk root. A pinned empty
    // sibling and a chunk-level sibling break the commitment (spec §5).
    for (sibling_index, expected_error) in [
        "ChunkRootMismatch",
        "ChunkRootMismatch",
        "CommitmentMismatch",
        "CommitmentMismatch",
        "CommitmentMismatch",
    ]
    .into_iter()
    .enumerate()
    {
        cases.push(segment_range_negative_case(
            format!("range_flip_bit_0_of_boundary_sibling_{sibling_index}"),
            boundary_data_size,
            boundary_first,
            boundary_first,
            boundary_count,
            boundary_count,
            SegmentRangeMutation::FlipBoundaryBit0,
            Some(u32::try_from(sibling_index).unwrap()),
            expected_error,
        ));
    }
    for (name, mutation, expected_error) in [
        (
            "range_other_first_chunk_index",
            SegmentRangeMutation::FlipFirstChunkIndexBit0,
            "ChunkIndexMismatch",
        ),
        (
            "range_other_first_chunk_root",
            SegmentRangeMutation::FlipFirstChunkRootBit0,
            "CommitmentMismatch",
        ),
    ] {
        cases.push(segment_range_negative_case(
            name.to_string(),
            boundary_data_size,
            boundary_first,
            boundary_first,
            boundary_count,
            boundary_count,
            mutation,
            None,
            expected_error,
        ));
    }
    cases.push(segment_range_negative_case(
        "range_proof_one_hash_too_long".to_string(),
        boundary_data_size,
        boundary_first,
        boundary_first,
        boundary_count,
        boundary_count,
        SegmentRangeMutation::AppendOneZeroHash,
        None,
        "InvalidProofLength",
    ));
    cases.push(segment_range_negative_case(
        "range_proof_one_hash_too_short".to_string(),
        boundary_data_size,
        boundary_first,
        boundary_first,
        boundary_count,
        boundary_count,
        SegmentRangeMutation::DropOneBoundaryHash,
        None,
        "InvalidProofLength",
    ));
    cases.push(segment_range_negative_case(
        "range_wrong_first_segment".to_string(),
        boundary_data_size,
        boundary_first - 1,
        boundary_first,
        boundary_count,
        boundary_count,
        SegmentRangeMutation::WrongFirstSegment,
        None,
        "InvalidSegmentRangeLength",
    ));

    // The honest proof covers segments 3 and 4 across a chunk boundary. A one-
    // segment shorter or longer byte string derives another valid range shape,
    // whose canonical proof length differs from this proof.
    for (name, byte_segment_count, mutation) in [
        (
            "range_bytes_one_segment_shorter",
            1,
            SegmentRangeMutation::BytesOneSegmentShorter,
        ),
        (
            "range_bytes_one_segment_longer",
            3,
            SegmentRangeMutation::BytesOneSegmentLonger,
        ),
    ] {
        cases.push(segment_range_negative_case(
            name.to_string(),
            117,
            3,
            3,
            2,
            byte_segment_count,
            mutation,
            None,
            "InvalidProofLength",
        ));
    }
    cases
}

#[expect(
    clippy::too_many_arguments,
    reason = "the arguments are the serialized negative-vector dimensions"
)]
fn segment_range_negative_case(
    name: String,
    data_size: u64,
    first_segment: u64,
    proof_first_segment: u64,
    proof_segment_count: u64,
    byte_segment_count: u64,
    mutation: SegmentRangeMutation,
    sibling_index: Option<u32>,
    expected_error: &'static str,
) -> SegmentRangeNegativeCase {
    let geometry = Geometry::TESTING;
    let (data, tree) = build_upload(geometry, MOD251, data_size);
    let mut proof = range_proof(
        &geometry,
        &tree,
        data_size,
        proof_first_segment,
        proof_segment_count,
    );
    match mutation {
        SegmentRangeMutation::FlipBoundaryBit0 => {
            let sibling_index = usize::try_from(sibling_index.expect("sibling index")).unwrap();
            proof[BOUNDARY_SIBLING_OFFSETS[sibling_index]] ^= 1;
        }
        SegmentRangeMutation::FlipFirstChunkIndexBit0 => {
            proof[BOUNDARY_FIRST_ITEM_OFFSET + CHUNK_INDEX_SIZE - 1] ^= 1;
        }
        SegmentRangeMutation::FlipFirstChunkRootBit0 => {
            proof[BOUNDARY_FIRST_ITEM_OFFSET + CHUNK_INDEX_SIZE] ^= 1;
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
    let bytes = range_slice(&geometry, &data, proof_first_segment, byte_segment_count);
    match verify_segment_range(
        &geometry,
        &tree.data_commitment(),
        data_size,
        first_segment,
        bytes,
        &proof,
    ) {
        Ok(()) => panic!("{name} verified"),
        Err(err) => assert_eq!(error_kind(&err), expected_error, "{name}"),
    }
    SegmentRangeNegativeCase {
        name,
        pattern: MOD251,
        data_size,
        first_segment,
        proof_first_segment,
        proof_segment_count,
        byte_segment_count,
        mutation,
        sibling_index,
        data_commitment: hex_of(tree.data_commitment().as_bytes()),
        proof: hex_of(&proof),
        expected_error,
    }
}

fn range_proof(
    geometry: &Geometry,
    tree: &DataTree,
    data_size: u64,
    first_segment: u64,
    segment_count: u64,
) -> Vec<u8> {
    let data = data_bytes(MOD251, data_size);
    let per_chunk = u64::from(geometry.segments_per_chunk());
    let first_chunk = u32::try_from(first_segment / per_chunk).unwrap();
    let last_chunk = u32::try_from((first_segment + segment_count - 1) / per_chunk).unwrap();
    tree.segment_range_proof(
        first_segment,
        segment_count,
        chunk_slice(geometry, &data, data_size, first_chunk),
        chunk_slice(geometry, &data, data_size, last_chunk),
    )
    .unwrap()
    .into_bytes()
}

fn range_slice<'a>(
    geometry: &Geometry,
    data: &'a [u8],
    first_segment: u64,
    segment_count: u64,
) -> &'a [u8] {
    let start = usize::try_from(first_segment * geometry.segment_size()).unwrap();
    let end = usize::try_from((first_segment + segment_count) * geometry.segment_size())
        .unwrap()
        .min(data.len());
    &data[start..end]
}

fn push_every_segment(cases: &mut Vec<SegmentProofCase>, geometry: Geometry, chunk_count: u32) {
    let data_size = u64::from(chunk_count) * geometry.chunk_size();
    let (data, tree) = build_upload(geometry, MOD251, data_size);
    assert_eq!(tree.chunk_count(), chunk_count);
    let mut pairs = Vec::new();
    for chunk_index in 0..chunk_count {
        for segment_index in 0..geometry.segments_per_chunk() {
            pairs.push((chunk_index, segment_index));
        }
    }
    push_segment_pairs_with_tree(cases, geometry, data_size, &tree, &data, &pairs);
}

fn push_mainnet_boundary_segments(cases: &mut Vec<SegmentProofCase>, geometry: Geometry) {
    let three_and_a_half = 3 * geometry.chunk_size() + geometry.chunk_size() / 2;
    assert_eq!(three_and_a_half, 917_504, "spec §10");
    // (3, 31) is the last full segment, (3, 32) the first empty (spec §4, §10).
    assert_eq!(
        geometry.segment_len(three_and_a_half, 3, 5).unwrap(),
        geometry.segment_size()
    );
    assert_eq!(
        geometry.segment_len(three_and_a_half, 3, 31).unwrap(),
        geometry.segment_size()
    );
    assert_eq!(geometry.segment_len(three_and_a_half, 3, 32).unwrap(), 0);
    assert_eq!(geometry.segment_len(three_and_a_half, 3, 63).unwrap(), 0);
    push_segment_pairs(
        cases,
        geometry,
        three_and_a_half,
        &[(3, 5), (3, 31), (3, 32), (3, 63)],
    );

    let one_past_segment = geometry.segment_size() + 1;
    assert_eq!(one_past_segment, 4_097, "spec §10");
    assert_eq!(geometry.segment_len(one_past_segment, 0, 1).unwrap(), 1);
    push_segment_pairs(cases, geometry, one_past_segment, &[(0, 1)]);
}

fn push_segment_pairs(
    cases: &mut Vec<SegmentProofCase>,
    geometry: Geometry,
    data_size: u64,
    pairs: &[(u32, u32)],
) {
    let (data, tree) = build_upload(geometry, MOD251, data_size);
    push_segment_pairs_with_tree(cases, geometry, data_size, &tree, &data, pairs);
}

fn push_segment_pairs_with_tree(
    cases: &mut Vec<SegmentProofCase>,
    geometry: Geometry,
    data_size: u64,
    tree: &DataTree,
    data: &[u8],
    pairs: &[(u32, u32)],
) {
    let chunk_count = tree.chunk_count();
    let commitment = tree.data_commitment();
    for &(chunk_index, segment_index) in pairs {
        let chunk = chunk_slice(&geometry, data, data_size, chunk_index);
        let proof = tree
            .segment_proof(chunk_index, segment_index, chunk)
            .unwrap_or_else(|err| {
                panic!(
                    "segment proof {data_size} chunk {chunk_index} segment {segment_index}: {err}"
                )
            });
        let hash_count = geometry.height()
            + depth(chunk_index, chunk_count).expect("the case index is below chunk_count");
        assert_eq!(
            proof.len(),
            SEGMENT_INDEX_LEN
                + CHUNK_ROOT_ITEM_SIZE
                + usize::try_from(hash_count).expect("hash count fits") * HASH_SIZE,
            "segment proof length is 2 + 36 + 32 * (h + depth) (spec §5)"
        );
        let segment_length = geometry
            .segment_len(data_size, chunk_index, segment_index)
            .unwrap_or_else(|err| panic!("segment length: {err}"));
        let segment = segment_slice(&geometry, data, data_size, chunk_index, segment_index);
        assert_eq!(u64::try_from(segment.len()).unwrap(), segment_length);
        verify_segment(
            &geometry,
            &commitment,
            data_size,
            chunk_index,
            segment_index,
            segment,
            &proof,
        )
        .unwrap_or_else(|err| {
            panic!("verify segment {data_size} chunk {chunk_index} segment {segment_index}: {err}")
        });
        cases.push(SegmentProofCase {
            geometry: geometry.into(),
            pattern: MOD251,
            data_size,
            chunk_index,
            segment_index,
            segment_length,
            chunk_count,
            data_commitment: hex_of(commitment.as_bytes()),
            proof: hex_of(&proof),
            size_proof: is_rightmost_segment(&geometry, data_size, chunk_index, segment_index),
            replaced_leaf: None,
        });
    }
}

fn multi_segment_cases() -> Vec<MultiSegmentCase> {
    let geometry = Geometry::MAINNET;
    let chunk_size = geometry.chunk_size();
    // spec §4: 3.5 chunks. The last chunk is partial, so one case can use it.
    let data_size = 3 * chunk_size + chunk_size / 2;
    assert_eq!(data_size, 917_504, "spec §4");
    let (data, tree) = build_upload(geometry, MOD251, data_size);
    let chunk_count = tree.chunk_count();
    assert_eq!(chunk_count, 4, "spec §4");
    let last_chunk_index = chunk_count - 1;
    let last_chunk_length = geometry
        .chunk_len(data_size, last_chunk_index)
        .expect("last chunk is in range");
    assert!(last_chunk_length < chunk_size, "the last chunk is partial");
    assert_eq!(
        *ONE_CHUNK_SEGMENT_COUNTS.last().expect("four counts"),
        geometry.segments_per_chunk(),
        "spec §10: m = 64 is every segment of one mainnet chunk"
    );

    let mut shapes = Vec::new();
    // Chunk 0 is full. The m cases share it: the first m segments.
    for segment_count in ONE_CHUNK_SEGMENT_COUNTS {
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
    assert_eq!(
        geometry
            .segment_len(data_size, last_chunk_index, last_full_segment)
            .expect("segment in range"),
        geometry.segment_size(),
        "spec §4: the last occupied segment is full"
    );
    assert_eq!(
        geometry
            .segment_len(data_size, last_chunk_index, first_empty_segment)
            .expect("segment in range"),
        0,
        "spec §4: the next segment is empty"
    );
    shapes.push(vec![(
        last_chunk_index,
        vec![last_full_segment, first_empty_segment],
    )]);

    let previous_chunk_index = last_chunk_index - 1;
    shapes.push(vec![
        (previous_chunk_index, vec![0]),
        (last_chunk_index, vec![0]),
    ]);

    let mut cases = Vec::with_capacity(shapes.len());
    for chunks in shapes {
        cases.push(multi_segment_case(
            geometry, data_size, &tree, &data, &chunks,
        ));
    }
    cases
}

fn multi_segment_case(
    geometry: Geometry,
    data_size: u64,
    tree: &DataTree,
    data: &[u8],
    chunks: &[(u32, Vec<u32>)],
) -> MultiSegmentCase {
    let commitment = tree.data_commitment();
    let mut chunk_cases = Vec::with_capacity(chunks.len());
    for (chunk_index, segment_indexes) in chunks {
        let chunk_proof = chunk_proof_bytes(tree, *chunk_index);
        let chunk_bytes = chunk_slice(&geometry, data, data_size, *chunk_index);
        let mut segments = Vec::with_capacity(segment_indexes.len());
        for &segment_index in segment_indexes {
            let segment_proof = tree
                .segment_proof(*chunk_index, segment_index, chunk_bytes)
                .unwrap_or_else(|err| {
                    panic!(
                        "segment proof {data_size} chunk {chunk_index} segment {segment_index}: {err}"
                    )
                });
            // spec §5: the full proof is be16(s), the in-chunk siblings, then the
            // chunk proof. The file stores the siblings without be16(s).
            let in_chunk = in_chunk_sibling_bytes(&geometry, &segment_proof, &chunk_proof);
            let segment = segment_slice(&geometry, data, data_size, *chunk_index, segment_index);
            let embedded = u16::try_from(segment_index)
                .expect("segment_index < segments_per_chunk <= 256, so it fits u16");
            let mut proof = embedded.to_be_bytes().to_vec();
            proof.extend_from_slice(in_chunk);
            proof.extend_from_slice(&chunk_proof);
            verify_segment(
                &geometry,
                &commitment,
                data_size,
                *chunk_index,
                segment_index,
                segment,
                &proof,
            )
            .unwrap_or_else(|err| {
                panic!(
                    "verify multi-segment {data_size} chunk {chunk_index} segment {segment_index}: {err}"
                )
            });
            segments.push(MultiSegmentSegment {
                segment_index,
                in_chunk_siblings: hex_of(in_chunk),
            });
        }
        chunk_cases.push(MultiSegmentChunk {
            chunk_index: *chunk_index,
            chunk_proof: hex_of(&chunk_proof),
            segments,
        });
    }
    if chunk_cases.len() == 2 {
        assert_ne!(
            chunk_cases[0].chunk_proof, chunk_cases[1].chunk_proof,
            "a pair in two chunks is two chunk proofs"
        );
    }
    MultiSegmentCase {
        pattern: MOD251,
        data_size,
        data_commitment: hex_of(commitment.as_bytes()),
        chunks: chunk_cases,
    }
}

/// The `h` in-chunk siblings after `be16(s)` and before the chunk proof (spec §5).
fn in_chunk_sibling_bytes<'a>(
    geometry: &Geometry,
    segment_proof: &'a [u8],
    chunk_proof: &[u8],
) -> &'a [u8] {
    let in_chunk_len = usize::try_from(geometry.height()).expect("height fits usize") * HASH_SIZE;
    let rest = segment_proof
        .get(SEGMENT_INDEX_LEN..)
        .expect("a segment proof starts with be16(s)");
    let (in_chunk, path) = rest
        .split_at_checked(in_chunk_len)
        .expect("segment proof holds the h in-chunk siblings");
    assert_eq!(
        path, chunk_proof,
        "a segment proof is be16(s), the in-chunk siblings, then the chunk proof (spec §5)"
    );
    in_chunk
}

fn negative_cases() -> Vec<NegativeCase> {
    let geometry = Geometry::TESTING;
    assert_negative_shape(geometry);
    let chunk_size = geometry.chunk_size();
    let three_chunks = 3 * chunk_size;
    let drafts = [
        draft(
            "wrong_data_size_same_chunk_count",
            Check::VerifyChunk,
            three_chunks,
            2 * chunk_size + chunk_size / 2,
            0,
            Mutation::HonestChunk,
            "CommitmentMismatch",
        ),
        draft(
            "wrong_data_size_other_chunk_count",
            Check::VerifyChunk,
            three_chunks,
            4 * chunk_size,
            2,
            Mutation::HonestChunk,
            "InvalidProofLength",
        ),
        draft(
            "chunk_index_out_of_range",
            Check::VerifyChunk,
            chunk_size,
            chunk_size,
            1,
            Mutation::IndexOutOfRange,
            "ChunkIndexOutOfRange",
        ),
        draft(
            "proof_one_hash_too_long",
            Check::VerifyChunk,
            2 * chunk_size,
            2 * chunk_size,
            0,
            Mutation::AppendOneZeroHash,
            "InvalidProofLength",
        ),
        draft(
            "proof_one_hash_too_short",
            Check::VerifyChunk,
            three_chunks,
            three_chunks,
            0,
            Mutation::DropLastHash,
            "InvalidProofLength",
        ),
        draft(
            "empty_proof_for_chunk_count_above_one",
            Check::VerifyChunk,
            2 * chunk_size,
            2 * chunk_size,
            0,
            Mutation::EmptyProof,
            "InvalidProofLength",
        ),
        draft(
            "chunk_length_minus_one",
            Check::VerifyChunk,
            chunk_size,
            chunk_size,
            0,
            Mutation::DropLastChunkByte,
            "InvalidChunkLength",
        ),
        draft(
            "chunk_length_plus_one",
            Check::VerifyChunk,
            chunk_size,
            chunk_size,
            0,
            Mutation::AppendZeroChunkByte,
            "InvalidChunkLength",
        ),
        draft(
            "data_size_zero",
            Check::VerifyChunk,
            chunk_size,
            0,
            0,
            Mutation::DataSizeZero,
            "DataSizeOutOfRange",
        ),
        NegativeDraft {
            proof_chunk_index: Some(0),
            ..draft(
                "proof_at_another_index",
                Check::VerifyChunk,
                three_chunks,
                three_chunks,
                1,
                Mutation::ProofFromOtherChunk,
                "ChunkIndexMismatch",
            )
        },
        // Honest chunk bytes and proof of chunk 0, which keeps its depth at the claimed size (spec §6).
        NegativeDraft {
            record_unanchored: true,
            ..draft(
                "unanchored_commitment",
                Check::VerifyChunk,
                three_chunks,
                three_chunks + 1,
                0,
                Mutation::HonestChunk,
                "CommitmentMismatch",
            )
        },
        NegativeDraft {
            segment_index: Some(0),
            ..draft(
                "zero_padded_segment",
                Check::VerifySegment,
                chunk_size + 1,
                chunk_size + 1,
                1,
                Mutation::ZeroPadSegment,
                "InvalidSegmentLength",
            )
        },
    ];
    let mut cases: Vec<NegativeCase> = drafts.iter().copied().map(realize).collect();
    cases.extend(flip_sibling_cases(geometry));
    cases.push(two_digest_case());
    cases.extend(pinned_sibling_cases());
    cases.extend(mixed_leaf_rejection_cases());
    cases.extend(changed_chunk_root_item_cases());
    cases.push(chunk_proof_at_moved_index_case());
    cases.extend(size_proof_wrong_size_cases());
    cases.push(chunk_root_as_leaf_case());
    cases.push(rightmost_segment_padding_slot_case());
    let mut names = std::collections::BTreeSet::new();
    for case in &cases {
        assert!(
            names.insert(case.name.clone()),
            "duplicate case {}",
            case.name
        );
    }
    cases
}

/// Last chunk holds one segment, so segment 0's level-0 sibling starts at `s` (spec §5).
fn level_0_pin_data_size(geometry: Geometry) -> u64 {
    geometry.chunk_size() + geometry.segment_size()
}

/// Last chunk holds two segments, so segment 0's level-1 sibling starts at `s` (spec §5).
fn level_1_pin_data_size(geometry: Geometry) -> u64 {
    geometry.chunk_size() + 2 * geometry.segment_size()
}

fn stand_in_hash() -> NodeHash {
    NodeHash::from([STAND_IN_HASH_BYTE; HASH_SIZE])
}

fn pinned_sibling_cases() -> Vec<NegativeCase> {
    let geometry = Geometry::TESTING;
    // Level 0, then a higher level. Each `start` equals `s`, so a pin that uses `>` misses it.
    vec![
        pinned_sibling_case(
            "pinned_sibling_not_empty_level_0",
            level_0_pin_data_size(geometry),
            0,
        ),
        pinned_sibling_case(
            "pinned_sibling_not_empty_level_1",
            level_1_pin_data_size(geometry),
            1,
        ),
    ]
}

fn pinned_sibling_case(name: &'static str, data_size: u64, level: u32) -> NegativeCase {
    let geometry = Geometry::TESTING;
    let (data, tree) = build_upload(geometry, MOD251, data_size);
    let chunk_index = tree.chunk_count() - 1;
    assert!(
        chunk_index >= 1,
        "{name}: the malformed chunk is the last of more than one"
    );
    let segment_index = 0;
    let chunk = chunk_slice(&geometry, &data, data_size, chunk_index);
    let segment = segment_slice(&geometry, &data, data_size, chunk_index, segment_index).to_vec();
    let proof = tree
        .segment_proof(chunk_index, segment_index, chunk)
        .unwrap_or_else(|err| panic!("{name}: {err}"));
    let data_segments = data_segment_count(&geometry, data_size, chunk_index);
    let start = sibling_start(segment_index, level);
    assert_eq!(
        start, data_segments,
        "{name}: the pin boundary is start = s"
    );
    assert_eq!(
        sibling_hash(&proof, level),
        empty_at_height(level),
        "{name}: the honest sibling is empty({level})"
    );
    // A higher level stays `empty(ℓ)` here, so the stand-in is the only bad pin.
    if level == 0 {
        let higher = level + 1;
        assert!(higher < geometry.height(), "{name}: a higher level exists");
        assert_eq!(sibling_hash(&proof, higher), empty_at_height(higher));
        assert!(sibling_start(segment_index, higher) >= data_segments);
    }
    let stand_in = stand_in_hash();
    assert_ne!(
        stand_in,
        empty_at_height(level),
        "{name}: the stand-in is not empty({level})"
    );
    let mut proof_bytes = proof.into_bytes();
    replace_sibling(&mut proof_bytes, level, &stand_in);
    let (commitment, proof) = open_without_empty_pin(
        &geometry,
        data_size,
        chunk_index,
        segment_index,
        &segment,
        &proof_bytes,
    );
    assert_eq!(
        verify_segment(
            &geometry,
            &commitment,
            data_size,
            chunk_index,
            segment_index,
            &segment,
            &proof,
        )
        .expect_err(name),
        irys_data_tree::VerifyError::CommitmentMismatch,
        "{name}"
    );
    negative_segment_case(
        name,
        Mutation::PinnedSiblingNotEmpty,
        data_size,
        chunk_index,
        segment_index,
        Some(level),
        &commitment,
        &proof,
        "CommitmentMismatch",
    )
}

fn mixed_leaf_accept_cases() -> Vec<SegmentProofCase> {
    let geometry = Geometry::TESTING;
    // spec §5: segments 0 and 1 verify. Segments 2 and 3 are negative cases.
    [0, 1]
        .into_iter()
        .map(|segment_index| mixed_leaf_accept_case(geometry, segment_index))
        .collect()
}

fn mixed_leaf_accept_case(geometry: Geometry, segment_index: u32) -> SegmentProofCase {
    let (commitment, proof, segment, leaf_index) = mixed_leaf_inputs(&geometry, segment_index);
    verify_segment(
        &geometry,
        &commitment,
        MIXED_LEAF_DATA_SIZE,
        0,
        segment_index,
        &segment,
        &proof,
    )
    .unwrap_or_else(|err| panic!("mixed leaf segment {segment_index} verifies: {err}"));
    let segment_length = geometry
        .segment_len(MIXED_LEAF_DATA_SIZE, 0, segment_index)
        .expect("segment 0 or 1 of n = 20");
    assert_eq!(u64::try_from(segment.len()).unwrap(), segment_length);
    SegmentProofCase {
        geometry: geometry.into(),
        pattern: MOD251,
        data_size: MIXED_LEAF_DATA_SIZE,
        chunk_index: 0,
        segment_index,
        segment_length,
        chunk_count: 1,
        data_commitment: hex_of(commitment.as_bytes()),
        proof: hex_of(&proof),
        size_proof: is_rightmost_segment(&geometry, MIXED_LEAF_DATA_SIZE, 0, segment_index),
        replaced_leaf: Some(ReplacedLeaf {
            leaf_index,
            hash: hex_of(stand_in_hash().as_bytes()),
        }),
    }
}

fn mixed_leaf_rejection_cases() -> Vec<NegativeCase> {
    // spec §5: segments 2 and 3 fail under the same commitment.
    [2, 3].into_iter().map(mixed_leaf_rejection_case).collect()
}

fn mixed_leaf_rejection_case(segment_index: u32) -> NegativeCase {
    let geometry = Geometry::TESTING;
    let (commitment, proof, segment, _leaf_index) = mixed_leaf_inputs(&geometry, segment_index);
    let name = match segment_index {
        2 => "mixed_leaf_segment_2",
        3 => "mixed_leaf_segment_3",
        _ => panic!("segments 2 and 3 fail"),
    };
    // Segment 2 meets the stand-in through a pinned sibling. Segment 3 hashes
    // empty bytes, which do not open the proven chunk root (spec §5).
    let expected_error = if segment_index == 2 {
        "CommitmentMismatch"
    } else {
        "ChunkRootMismatch"
    };
    assert_eq!(
        error_kind(
            &verify_segment(
                &geometry,
                &commitment,
                MIXED_LEAF_DATA_SIZE,
                0,
                segment_index,
                &segment,
                &proof,
            )
            .expect_err(name)
        ),
        expected_error,
        "{name}"
    );
    let (unpinned, _) = open_without_empty_pin(
        &geometry,
        MIXED_LEAF_DATA_SIZE,
        0,
        segment_index,
        &segment,
        &proof,
    );
    if segment_index == 2 {
        assert_eq!(unpinned, commitment, "{name}: the pin is what rejects");
    } else {
        assert_ne!(
            unpinned, commitment,
            "{name}: empty bytes are not the stand-in"
        );
    }
    negative_segment_case(
        name,
        Mutation::BadEmptyLeaf,
        MIXED_LEAF_DATA_SIZE,
        0,
        segment_index,
        None,
        &commitment,
        &proof,
        expected_error,
    )
}

fn mixed_leaf_inputs(
    geometry: &Geometry,
    segment_index: u32,
) -> (irys_data_tree::DataCommitment, Vec<u8>, Vec<u8>, u32) {
    assert_eq!(geometry.chunk_count(MIXED_LEAF_DATA_SIZE).unwrap(), 1);
    let leaf_index = geometry.segments_per_chunk() - 1;
    assert_eq!(leaf_index, 3, "spec §5: leaf 3");
    assert_eq!(
        geometry
            .segment_len(MIXED_LEAF_DATA_SIZE, 0, leaf_index)
            .unwrap(),
        0,
        "leaf 3 is past the data"
    );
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
        // `start` uses the original segment index (spec §5), not the shifted walk.
        let start = sibling_start(segment_index, level);
        let sibling =
            subtree_with_stand_in_leaf(geometry, &data, chunk_length, start, level, leaf_index);
        proof.extend_from_slice(sibling.as_bytes());
    }
    proof.extend_from_slice(&0_u32.to_be_bytes());
    proof.extend_from_slice(bad_root.as_bytes());
    (commitment, proof, segment, leaf_index)
}

/// spec §5: a chunk proof and a segment proof with another chunk index, another
/// chunk root, or no chunk index. A chunk proof without the index is a multiple
/// of 32. A segment proof without the index is 2 more than a multiple of 32.
fn changed_chunk_root_item_cases() -> Vec<NegativeCase> {
    [
        (
            "chunk_proof_other_chunk_index",
            Check::VerifyChunk,
            Mutation::OtherChunkIndex,
            "ChunkIndexMismatch",
        ),
        (
            "chunk_proof_other_chunk_root",
            Check::VerifyChunk,
            Mutation::OtherChunkRoot,
            "CommitmentMismatch",
        ),
        (
            "chunk_proof_without_chunk_index",
            Check::VerifyChunk,
            Mutation::DropChunkIndex,
            "InvalidProofLength",
        ),
        (
            "segment_proof_other_chunk_index",
            Check::VerifySegment,
            Mutation::OtherChunkIndex,
            "ChunkIndexMismatch",
        ),
        (
            "segment_proof_other_chunk_root",
            Check::VerifySegment,
            Mutation::OtherChunkRoot,
            "CommitmentMismatch",
        ),
        (
            "segment_proof_without_chunk_index",
            Check::VerifySegment,
            Mutation::DropChunkIndex,
            "InvalidProofLength",
        ),
    ]
    .into_iter()
    .map(|(name, check, mutation, expected_error)| {
        changed_chunk_root_item_case(name, check, mutation, expected_error)
    })
    .collect()
}

fn changed_chunk_root_item_case(
    name: &'static str,
    check: Check,
    mutation: Mutation,
    expected_error: &'static str,
) -> NegativeCase {
    let geometry = Geometry::TESTING;
    let data_size = 2 * geometry.chunk_size();
    let chunk_index = 0;
    let (data, tree) = build_upload(geometry, MOD251, data_size);
    let chunk = chunk_slice(&geometry, &data, data_size, chunk_index);
    let (segment_index, bytes, mut proof) = match check {
        Check::VerifyChunk => (None, chunk.to_vec(), chunk_proof_bytes(&tree, chunk_index)),
        Check::VerifySegment => (
            Some(0),
            segment_slice(&geometry, &data, data_size, chunk_index, 0).to_vec(),
            tree.segment_proof(chunk_index, 0, chunk)
                .unwrap_or_else(|err| panic!("{name}: {err}"))
                .into_bytes(),
        ),
    };
    let item = chunk_root_item_offset(&geometry, check);
    match mutation {
        Mutation::OtherChunkIndex => {
            proof[item..item + CHUNK_INDEX_SIZE].copy_from_slice(&1_u32.to_be_bytes());
        }
        Mutation::OtherChunkRoot => {
            proof[item + CHUNK_INDEX_SIZE..item + CHUNK_ROOT_ITEM_SIZE]
                .copy_from_slice(stand_in_hash().as_bytes());
        }
        Mutation::DropChunkIndex => {
            proof.drain(item..item + CHUNK_INDEX_SIZE);
            let residue = match check {
                Check::VerifyChunk => 0,
                Check::VerifySegment => SEGMENT_INDEX_LEN,
            };
            assert_eq!(proof.len() % HASH_SIZE, residue, "{name}");
        }
        _ => panic!("{name}: not a chunk root item mutation"),
    }
    let commitment = tree.data_commitment();
    let draft = NegativeDraft {
        segment_index,
        ..draft(
            name,
            check,
            data_size,
            data_size,
            chunk_index,
            mutation,
            expected_error,
        )
    };
    reject(&geometry, &draft, &commitment, &bytes, &proof);
    NegativeCase {
        name: name.to_string(),
        check,
        geometry: None,
        pattern: Some(MOD251),
        source_data_size: data_size,
        data_size,
        chunk_index,
        segment_index,
        mutation,
        sibling_index: None,
        proof_chunk_index: None,
        left: None,
        right: None,
        leaf_hash: None,
        node_hash: None,
        commitment: hex_of(commitment.as_bytes()),
        unanchored_commitment: None,
        proof: hex_of(&proof),
        expected_error,
    }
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

/// spec §6: `n = 96` (`C = 3`), chunk 2, as chunk 1 of `n' = 64` (`C' = 2`).
///
/// Both step sequences are one left step and `chunk_len` matches, so the
/// sibling climbs to the honest root from `chunk_leaf(2, R_2)`. The verifier
/// starts from `chunk_leaf(1, R_2)` and fails at the leaf.
fn chunk_proof_at_moved_index_case() -> NegativeCase {
    let name = "chunk_proof_at_moved_index";
    let geometry = Geometry::TESTING;
    let chunk_size = geometry.chunk_size();
    let source_data_size = 3 * chunk_size;
    let claimed_data_size = 2 * chunk_size;
    let proof_chunk_index = 2;
    let claimed_chunk_index = 1;
    assert_eq!(source_data_size, 96, "spec §6");
    assert_eq!(claimed_data_size, 64, "spec §6");
    assert_eq!(
        depth(proof_chunk_index, 3),
        depth(claimed_chunk_index, 2),
        "{name}: same step count"
    );
    assert_eq!(
        geometry.chunk_len(source_data_size, proof_chunk_index),
        geometry.chunk_len(claimed_data_size, claimed_chunk_index),
        "{name}: same chunk_len"
    );
    let (data, tree) = build_upload(geometry, MOD251, source_data_size);
    let bytes = chunk_slice(&geometry, &data, source_data_size, proof_chunk_index).to_vec();
    let mut proof = chunk_proof_bytes(&tree, proof_chunk_index);
    proof[..CHUNK_INDEX_SIZE].copy_from_slice(&claimed_chunk_index.to_be_bytes());
    // The steps of (1, 2) climb the honest chunk leaf of index 2 to the honest
    // root. Only the index in the leaf differs.
    let honest_leaf = chunk_leaf(
        proof_chunk_index,
        &chunk_root(&geometry, &bytes).expect("a full chunk"),
    );
    assert_eq!(
        climb_without_empty_pin(
            honest_leaf,
            claimed_chunk_index,
            geometry.chunk_count(claimed_data_size).unwrap(),
            &proof[CHUNK_ROOT_ITEM_SIZE..],
        ),
        NodeHash::from(*tree.data_root().as_bytes()),
        "{name}: the step sequences match"
    );
    let rederived = data_commitment(&geometry, &tree.data_root(), claimed_data_size);
    let draft = NegativeDraft {
        name,
        check: Check::VerifyChunk,
        geometry: None,
        pattern: Some(MOD251),
        source_data_size,
        data_size: claimed_data_size,
        chunk_index: claimed_chunk_index,
        segment_index: None,
        mutation: Mutation::ChunkProofAtMovedIndex,
        sibling_index: None,
        proof_chunk_index: Some(proof_chunk_index),
        expected_error: "CommitmentMismatch",
        record_unanchored: false,
    };
    reject(&geometry, &draft, &rederived, &bytes, &proof);
    NegativeCase {
        name: name.to_string(),
        check: draft.check,
        geometry: None,
        pattern: Some(MOD251),
        source_data_size,
        data_size: claimed_data_size,
        chunk_index: claimed_chunk_index,
        segment_index: None,
        mutation: draft.mutation,
        sibling_index: None,
        proof_chunk_index: Some(proof_chunk_index),
        left: None,
        right: None,
        leaf_hash: None,
        node_hash: None,
        commitment: hex_of(rederived.as_bytes()),
        unanchored_commitment: None,
        proof: hex_of(&proof),
        expected_error: draft.expected_error,
    }
}

/// spec §9 size proof: for each printed testing size `n`, a rightmost proof
/// for another size `n'` fails against
/// The data commitment re-derived from `data_root(n)` and `n'`.
///
/// The claimed sizes are `n − 1`, `n + 1`, the nearest size with another chunk
/// count, and the nearest segment boundary with the same chunk count. The
/// claimed proof is the honest rightmost proof of the `n'`-byte upload of the
/// same pattern, at the indexes computed from `n'`. Under the same chunk count
/// its chunk-level siblings are the honest siblings of `n`: they cover full
/// chunks of the same bytes.
fn size_proof_wrong_size_cases() -> Vec<NegativeCase> {
    let geometry = Geometry::TESTING;
    let mut cases = Vec::new();
    for data_size in testing_root_data_sizes(geometry) {
        let (_data, tree) = build_upload(geometry, MOD251, data_size);
        for claimed_data_size in size_proof_claimed_sizes(&geometry, data_size) {
            for check in [Check::VerifyChunk, Check::VerifySegment] {
                cases.push(size_proof_wrong_size_case(
                    &geometry,
                    &tree,
                    claimed_data_size,
                    check,
                ));
            }
        }
    }
    cases
}

/// `n − 1`, `n + 1`, the nearest size with another chunk count, and the
/// nearest segment boundary with the same chunk count. Ties go to the smaller
/// size. Every size is in range and differs from `n`.
fn size_proof_claimed_sizes(geometry: &Geometry, data_size: u64) -> Vec<u64> {
    let chunk_size = geometry.chunk_size();
    let segment_size = geometry.segment_size();
    let chunk_count = u64::from(geometry.chunk_count(data_size).expect("in range"));
    let distance = |size: &u64| size.abs_diff(data_size);
    let mut claimed = std::collections::BTreeSet::new();
    if data_size > 1 {
        claimed.insert(data_size - 1);
    }
    claimed.insert(data_size + 1);
    // The last byte of the previous chunk count, or the first byte of the next.
    let previous_count_end = (chunk_count - 1) * chunk_size;
    let next_count_start = chunk_count * chunk_size + 1;
    let other_count = [previous_count_end, next_count_start]
        .into_iter()
        .filter(|size| *size >= 1)
        .min_by_key(|size| (distance(size), *size))
        .expect("the next chunk count is always a candidate");
    claimed.insert(other_count);
    // Multiples of segment_size inside the last chunk, other than n.
    let last_chunk_start = (chunk_count - 1) * chunk_size;
    let same_count_boundary = (1..=geometry.segments_per_chunk())
        .map(|segment_count| last_chunk_start + u64::from(segment_count) * segment_size)
        .filter(|size| *size != data_size)
        .min_by_key(|size| (distance(size), *size))
        .expect("a chunk holds at least two segment boundaries or one other");
    claimed.insert(same_count_boundary);
    for size in &claimed {
        assert_ne!(*size, data_size);
        assert!(*size >= 1 && *size <= geometry.max_data_size());
    }
    assert_eq!(
        u64::from(geometry.chunk_count(same_count_boundary).unwrap()),
        chunk_count,
        "the segment boundary keeps the chunk count"
    );
    assert_ne!(
        u64::from(geometry.chunk_count(other_count).unwrap()),
        chunk_count,
        "the other size changes the chunk count"
    );
    claimed.into_iter().collect()
}

fn size_proof_wrong_size_case(
    geometry: &Geometry,
    source_tree: &DataTree,
    claimed_data_size: u64,
    check: Check,
) -> NegativeCase {
    let data_size = source_tree.data_size();
    let (claimed_data, claimed_tree) = build_upload(*geometry, MOD251, claimed_data_size);
    let (chunk_index, segment_index) = rightmost_segment(geometry, claimed_data_size);
    let claimed_chunk = chunk_slice(geometry, &claimed_data, claimed_data_size, chunk_index);
    let (check_name, segment_index, bytes, proof) = match check {
        Check::VerifyChunk => (
            "chunk",
            None,
            claimed_chunk.to_vec(),
            chunk_proof_bytes(&claimed_tree, chunk_index),
        ),
        Check::VerifySegment => (
            "segment",
            Some(segment_index),
            segment_slice(
                geometry,
                &claimed_data,
                claimed_data_size,
                chunk_index,
                segment_index,
            )
            .to_vec(),
            claimed_tree
                .segment_proof(chunk_index, segment_index, claimed_chunk)
                .expect("the claimed upload's rightmost segment")
                .into_bytes(),
        ),
    };
    let name = format!("size_proof_wrong_size_{check_name}_{data_size}_as_{claimed_data_size}");
    let rederived = data_commitment(geometry, &source_tree.data_root(), claimed_data_size);
    let draft = NegativeDraft {
        name: "size_proof_wrong_size",
        check,
        geometry: None,
        pattern: Some(MOD251),
        source_data_size: data_size,
        data_size: claimed_data_size,
        chunk_index,
        segment_index,
        mutation: Mutation::RightmostProofOfClaimedSize,
        sibling_index: None,
        proof_chunk_index: None,
        expected_error: "CommitmentMismatch",
        record_unanchored: false,
    };
    reject(geometry, &draft, &rederived, &bytes, &proof);
    NegativeCase {
        name,
        check,
        geometry: None,
        pattern: Some(MOD251),
        source_data_size: data_size,
        data_size: claimed_data_size,
        chunk_index,
        segment_index,
        mutation: draft.mutation,
        sibling_index: None,
        proof_chunk_index: None,
        left: None,
        right: None,
        leaf_hash: None,
        node_hash: None,
        commitment: hex_of(rederived.as_bytes()),
        unanchored_commitment: None,
        proof: hex_of(&proof),
        expected_error: draft.expected_error,
    }
}

/// spec §4: for `C = 1` the root is `chunk_leaf(0, R_0)`, not `R_0`.
///
/// Honest one-chunk bytes and proof against a commitment built from `R_0`.
fn chunk_root_as_leaf_case() -> NegativeCase {
    let name = "chunk_root_as_leaf";
    let geometry = Geometry::TESTING;
    let data_size = geometry.chunk_size();
    let (data, tree) = build_upload(geometry, MOD251, data_size);
    assert_eq!(tree.chunk_count(), 1, "{name}: one chunk");
    let bytes = chunk_slice(&geometry, &data, data_size, 0).to_vec();
    let proof = chunk_proof_bytes(&tree, 0);
    let root = chunk_root(&geometry, &bytes).expect("one full chunk");
    assert_eq!(
        NodeHash::from(*tree.data_root().as_bytes()),
        chunk_leaf(0, &root),
        "{name}: the one-chunk root is the chunk leaf"
    );
    let over_chunk_root = commitment_of_root(&geometry, &root, data_size);
    let draft = NegativeDraft {
        name,
        check: Check::VerifyChunk,
        geometry: None,
        pattern: Some(MOD251),
        source_data_size: data_size,
        data_size,
        chunk_index: 0,
        segment_index: None,
        mutation: Mutation::CommitmentOverChunkRoot,
        sibling_index: None,
        proof_chunk_index: None,
        expected_error: "CommitmentMismatch",
        record_unanchored: false,
    };
    reject(&geometry, &draft, &over_chunk_root, &bytes, &proof);
    NegativeCase {
        name: name.to_string(),
        check: draft.check,
        geometry: None,
        pattern: Some(MOD251),
        source_data_size: data_size,
        data_size,
        chunk_index: 0,
        segment_index: None,
        mutation: draft.mutation,
        sibling_index: None,
        proof_chunk_index: None,
        left: None,
        right: None,
        leaf_hash: None,
        node_hash: None,
        commitment: hex_of(over_chunk_root.as_bytes()),
        unanchored_commitment: None,
        proof: hex_of(&proof),
        expected_error: draft.expected_error,
    }
}

/// spec §9 size proof: `n = 20` claimed as `n' = 25` (`s' = 4`, `j = 3`, one byte).
///
/// The honest in-chunk siblings of position 3 climb to the honest root only
/// from `leaf("")`. The claimed segment has one byte, so it fails at the leaf.
fn rightmost_segment_padding_slot_case() -> NegativeCase {
    let name = "rightmost_segment_padding_slot";
    let geometry = Geometry::TESTING;
    let data_size = PADDING_SLOT_DATA_SIZE;
    let claimed_data_size = PADDING_SLOT_CLAIMED_DATA_SIZE;
    let (chunk_index, segment_index) = rightmost_segment(&geometry, claimed_data_size);
    assert_eq!((chunk_index, segment_index), (0, 3), "{name}: spec §10");
    assert_eq!(
        geometry
            .segment_len(claimed_data_size, chunk_index, segment_index)
            .unwrap(),
        1,
        "{name}: one claimed byte"
    );
    assert_eq!(
        geometry
            .segment_len(data_size, chunk_index, segment_index)
            .unwrap(),
        0,
        "{name}: a padding slot of n"
    );
    let (data, tree) = build_upload(geometry, MOD251, data_size);
    let chunk = chunk_slice(&geometry, &data, data_size, chunk_index);
    let proof = tree
        .segment_proof(chunk_index, segment_index, chunk)
        .expect("a padding slot has a proof");
    let claimed_data = data_bytes(MOD251, claimed_data_size);
    let bytes = segment_slice(
        &geometry,
        &claimed_data,
        claimed_data_size,
        chunk_index,
        segment_index,
    )
    .to_vec();
    let rederived = data_commitment(&geometry, &tree.data_root(), claimed_data_size);
    // The same siblings and empty bytes open the re-derived commitment: the
    // leaf is the only difference.
    assert_eq!(
        open_without_empty_pin(
            &geometry,
            claimed_data_size,
            chunk_index,
            segment_index,
            &[],
            &proof,
        )
        .0,
        rederived,
        "{name}: the honest leaf 3 is leaf(\"\")"
    );
    let draft = NegativeDraft {
        name,
        check: Check::VerifySegment,
        geometry: None,
        pattern: Some(MOD251),
        source_data_size: data_size,
        data_size: claimed_data_size,
        chunk_index,
        segment_index: Some(segment_index),
        mutation: Mutation::PaddingSlotAsRightmostSegment,
        sibling_index: None,
        proof_chunk_index: None,
        expected_error: "ChunkRootMismatch",
        record_unanchored: false,
    };
    reject(&geometry, &draft, &rederived, &bytes, &proof);
    NegativeCase {
        name: name.to_string(),
        check: draft.check,
        geometry: None,
        pattern: Some(MOD251),
        source_data_size: data_size,
        data_size: claimed_data_size,
        chunk_index,
        segment_index: Some(segment_index),
        mutation: draft.mutation,
        sibling_index: None,
        proof_chunk_index: None,
        left: None,
        right: None,
        leaf_hash: None,
        node_hash: None,
        commitment: hex_of(rederived.as_bytes()),
        unanchored_commitment: None,
        proof: hex_of(&proof),
        expected_error: draft.expected_error,
    }
}

fn negative_segment_case(
    name: &'static str,
    mutation: Mutation,
    data_size: u64,
    chunk_index: u32,
    segment_index: u32,
    sibling_index: Option<u32>,
    commitment: &irys_data_tree::DataCommitment,
    proof: &[u8],
    expected_error: &'static str,
) -> NegativeCase {
    NegativeCase {
        name: name.to_string(),
        check: Check::VerifySegment,
        geometry: None,
        pattern: Some(MOD251),
        source_data_size: data_size,
        data_size,
        chunk_index,
        segment_index: Some(segment_index),
        mutation,
        sibling_index,
        proof_chunk_index: None,
        left: None,
        right: None,
        leaf_hash: None,
        node_hash: None,
        commitment: hex_of(commitment.as_bytes()),
        unanchored_commitment: None,
        proof: hex_of(proof),
        expected_error,
    }
}

/// `c = C − 1`, computed from `n` (spec §5 `rightmost_chunk`).
fn is_rightmost_chunk(geometry: &Geometry, data_size: u64, chunk_index: u32) -> bool {
    rightmost_chunk(geometry, data_size) == chunk_index
}

/// `(c, j) = (C − 1, s_last − 1)`, computed from `n` (spec §5 `rightmost_segment`).
fn is_rightmost_segment(
    geometry: &Geometry,
    data_size: u64,
    chunk_index: u32,
    segment_index: u32,
) -> bool {
    rightmost_segment(geometry, data_size) == (chunk_index, segment_index)
}

/// `rightmost_chunk(n) = C − 1` (spec §5).
fn rightmost_chunk(geometry: &Geometry, data_size: u64) -> u32 {
    geometry.chunk_count(data_size).expect("data size in range") - 1
}

/// `rightmost_segment(n) = (C − 1, s_last − 1)` (spec §5).
fn rightmost_segment(geometry: &Geometry, data_size: u64) -> (u32, u32) {
    let chunk_index = rightmost_chunk(geometry, data_size);
    let last_data_segment_count = data_segment_count(geometry, data_size, chunk_index);
    (chunk_index, last_data_segment_count - 1)
}

fn data_segment_count(geometry: &Geometry, data_size: u64, chunk_index: u32) -> u32 {
    let chunk_length = geometry
        .chunk_len(data_size, chunk_index)
        .expect("chunk is in range");
    u32::try_from(chunk_length.div_ceil(geometry.segment_size()))
        .expect("ceil(chunk_len / segment_size) fits segments_per_chunk")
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

fn commitment_of_root(
    geometry: &Geometry,
    root: &NodeHash,
    data_size: u64,
) -> irys_data_tree::DataCommitment {
    let root = DataRoot::from(*root.as_bytes());
    data_commitment(geometry, &root, data_size)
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

/// spec §5 `climb`. No empty-sibling pin: the caller already passed the in-chunk loop.
fn climb_without_empty_pin(
    mut root: NodeHash,
    chunk_index: u32,
    chunk_count: u32,
    siblings: &[u8],
) -> NodeHash {
    // `node_index` is the RFC's `fn`. `last_index` is the RFC's `sn`.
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

fn assert_negative_shape(geometry: Geometry) {
    let chunk_size = geometry.chunk_size();
    let three_chunks = 3 * chunk_size;
    let same_count = 2 * chunk_size + chunk_size / 2;
    // Same chunk count, and a chunk count whose proof length differs (spec §5, §10).
    assert_eq!(geometry.chunk_count(three_chunks).unwrap(), 3);
    assert_eq!(geometry.chunk_count(same_count).unwrap(), 3);
    assert_eq!(geometry.chunk_count(4 * chunk_size).unwrap(), 4);
    assert_eq!(geometry.chunk_count(three_chunks + 1).unwrap(), 4);
    assert_eq!(
        depth(0, 3),
        depth(0, 4),
        "spec §6: the left chunk keeps its depth"
    );
    assert_eq!(depth(0, 3), Some(2), "spec §5");
    assert_eq!(depth(2, 3), Some(1), "spec §5");
    assert_eq!(depth(2, 4), Some(2), "spec §5");
    assert_eq!(depth(0, 2), Some(1), "spec §5");
}

fn draft(
    name: &'static str,
    check: Check,
    source_data_size: u64,
    data_size: u64,
    chunk_index: u32,
    mutation: Mutation,
    expected_error: &'static str,
) -> NegativeDraft {
    NegativeDraft {
        name,
        check,
        geometry: None,
        pattern: Some(MOD251),
        source_data_size,
        data_size,
        chunk_index,
        segment_index: None,
        mutation,
        sibling_index: None,
        proof_chunk_index: None,
        expected_error,
        record_unanchored: false,
    }
}

fn flip_sibling_cases(geometry: Geometry) -> Vec<NegativeCase> {
    let (_data, tree) = build_upload(geometry, MOD251, PRINTED_DATA_SIZE);
    let chunk = chunk_slice_from_pattern(geometry, PRINTED_DATA_SIZE, 3);
    let proof = tree
        .segment_proof(3, 1, &chunk)
        .expect("printed segment proof");
    // Two in-chunk siblings, the chunk root item, then two chunk-level siblings
    // (spec §10). One flipped bit per sibling.
    let sibling_count = (proof.len() - CHUNK_ROOT_ITEM_SIZE) / HASH_SIZE;
    assert_eq!(sibling_count, 4, "spec §10 printed siblings");
    (0..sibling_count)
        .map(|sibling_index| {
            let sibling_index = u32::try_from(sibling_index).expect("sibling count fits");
            let name = flip_case_name(sibling_index);
            // Sibling 0 is a data segment, so it breaks the chunk root. Sibling
            // 1 is a pinned empty subtree. The others are on the chunk level.
            let expected_error = if sibling_index == 0 {
                "ChunkRootMismatch"
            } else {
                "CommitmentMismatch"
            };
            realize(NegativeDraft {
                sibling_index: Some(sibling_index),
                segment_index: Some(1),
                name,
                ..draft(
                    name,
                    Check::VerifySegment,
                    PRINTED_DATA_SIZE,
                    PRINTED_DATA_SIZE,
                    3,
                    Mutation::FlipSiblingBit0,
                    expected_error,
                )
            })
        })
        .collect()
}

fn flip_case_name(sibling_index: u32) -> &'static str {
    match sibling_index {
        0 => "flip_bit_0_of_sibling_0",
        1 => "flip_bit_0_of_sibling_1",
        2 => "flip_bit_0_of_sibling_2",
        3 => "flip_bit_0_of_sibling_3",
        _ => panic!("printed segment proof has 4 siblings"),
    }
}

fn chunk_slice_from_pattern(geometry: Geometry, data_size: u64, chunk_index: u32) -> Vec<u8> {
    let data = data_bytes(MOD251, data_size);
    chunk_slice(&geometry, &data, data_size, chunk_index).to_vec()
}

fn realize(draft: NegativeDraft) -> NegativeCase {
    if draft.mutation == Mutation::SegmentEqualsLeftAndRight {
        return two_digest_case();
    }
    let geometry = draft.geometry.unwrap_or(Geometry::TESTING);
    let pattern = draft.pattern.expect("data pattern");
    let (data, tree) = build_upload(geometry, pattern, draft.source_data_size);
    let (bytes, proof) = mutated_input(&geometry, &data, &tree, &draft);
    let commitment = tree.data_commitment();
    let unanchored_commitment = unanchored_commitment(&geometry, &tree, &draft, &bytes, &proof);
    reject(&geometry, &draft, &commitment, &bytes, &proof);
    NegativeCase {
        name: draft.name.to_string(),
        check: draft.check,
        geometry: draft.geometry.map(GeometryJson::from),
        pattern: draft.pattern,
        source_data_size: draft.source_data_size,
        data_size: draft.data_size,
        chunk_index: draft.chunk_index,
        segment_index: draft.segment_index,
        mutation: draft.mutation,
        sibling_index: draft.sibling_index,
        proof_chunk_index: draft.proof_chunk_index,
        left: None,
        right: None,
        leaf_hash: None,
        node_hash: None,
        commitment: hex_of(commitment.as_bytes()),
        unanchored_commitment,
        proof: hex_of(&proof),
        expected_error: draft.expected_error,
    }
}

fn mutated_input(
    geometry: &Geometry,
    data: &[u8],
    tree: &DataTree,
    draft: &NegativeDraft,
) -> (Vec<u8>, Vec<u8>) {
    match draft.mutation {
        Mutation::IndexOutOfRange => {
            assert_eq!(
                draft.chunk_index,
                tree.chunk_count(),
                "{} is one past the last chunk",
                draft.name
            );
            (Vec::new(), Vec::new())
        }
        Mutation::DataSizeZero => (Vec::new(), Vec::new()),
        Mutation::ProofFromOtherChunk => other_chunk_input(geometry, data, tree, draft),
        Mutation::ZeroPadSegment | Mutation::FlipSiblingBit0 => {
            segment_input(geometry, data, tree, draft)
        }
        Mutation::HonestChunk
        | Mutation::AppendOneZeroHash
        | Mutation::DropLastHash
        | Mutation::EmptyProof
        | Mutation::DropLastChunkByte
        | Mutation::AppendZeroChunkByte => chunk_input(geometry, data, tree, draft),
        Mutation::SegmentEqualsLeftAndRight
        | Mutation::PinnedSiblingNotEmpty
        | Mutation::BadEmptyLeaf
        | Mutation::OtherChunkIndex
        | Mutation::OtherChunkRoot
        | Mutation::DropChunkIndex
        | Mutation::ChunkProofAtMovedIndex
        | Mutation::RightmostProofOfClaimedSize
        | Mutation::CommitmentOverChunkRoot
        | Mutation::PaddingSlotAsRightmostSegment => {
            unreachable!("handled before the upload is built")
        }
    }
}

fn chunk_input(
    geometry: &Geometry,
    data: &[u8],
    tree: &DataTree,
    draft: &NegativeDraft,
) -> (Vec<u8>, Vec<u8>) {
    let chunk = chunk_slice(geometry, data, draft.source_data_size, draft.chunk_index);
    let honest = chunk_proof_bytes(tree, draft.chunk_index);
    let proof = mutate_chunk_proof(&honest, draft.mutation);
    let bytes = mutate_chunk_bytes(chunk, draft.mutation);
    (bytes, proof)
}

fn segment_input(
    geometry: &Geometry,
    data: &[u8],
    tree: &DataTree,
    draft: &NegativeDraft,
) -> (Vec<u8>, Vec<u8>) {
    let segment_index = draft.segment_index.expect("segment index");
    let chunk = chunk_slice(geometry, data, draft.source_data_size, draft.chunk_index);
    let segment = segment_slice(
        geometry,
        data,
        draft.source_data_size,
        draft.chunk_index,
        segment_index,
    );
    let honest = tree
        .segment_proof(draft.chunk_index, segment_index, chunk)
        .unwrap_or_else(|err| panic!("segment proof {}: {err}", draft.name));
    let proof = mutate_segment_proof(&honest, draft);
    let bytes = mutate_segment_bytes(geometry, segment, draft.mutation);
    (bytes, proof)
}

fn other_chunk_input(
    geometry: &Geometry,
    data: &[u8],
    tree: &DataTree,
    draft: &NegativeDraft,
) -> (Vec<u8>, Vec<u8>) {
    let proof_chunk_index = draft.proof_chunk_index.expect("proof chunk index");
    let bytes = chunk_slice(geometry, data, draft.source_data_size, draft.chunk_index).to_vec();
    let other = chunk_slice(geometry, data, draft.source_data_size, proof_chunk_index);
    // spec §10: a valid proof shown at another index, with different bytes.
    assert_ne!(bytes.as_slice(), other, "{}", draft.name);
    assert_eq!(bytes.len(), other.len(), "{}", draft.name);
    let proof = chunk_proof_bytes(tree, proof_chunk_index);
    let honest = chunk_proof_bytes(tree, draft.chunk_index);
    assert_ne!(proof, honest, "{}", draft.name);
    (bytes, proof)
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
                "spec §10: the empty proof is for a chunk count above 1"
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
        | Mutation::PaddingSlotAsRightmostSegment => {
            panic!("not a chunk-proof mutation")
        }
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
        | Mutation::PaddingSlotAsRightmostSegment => {
            panic!("not a chunk-byte mutation")
        }
    }
}

fn mutate_segment_proof(honest: &[u8], draft: &NegativeDraft) -> Vec<u8> {
    match draft.mutation {
        Mutation::FlipSiblingBit0 => {
            flip_sibling_bit_0(honest, draft.sibling_index.expect("sibling"))
        }
        Mutation::ZeroPadSegment => honest.to_vec(),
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
            panic!("not a segment-proof mutation")
        }
    }
}

fn mutate_segment_bytes(geometry: &Geometry, segment: &[u8], mutation: Mutation) -> Vec<u8> {
    match mutation {
        Mutation::ZeroPadSegment => {
            let segment_size = usize::try_from(geometry.segment_size()).expect("segment size fits");
            // Padding must change the length. The verifier rejects that before hashing (spec §5).
            assert!(
                segment.len() < segment_size,
                "zero padding extends a short segment"
            );
            let mut bytes = segment.to_vec();
            bytes.resize(segment_size, 0);
            bytes
        }
        Mutation::FlipSiblingBit0 => segment.to_vec(),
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
            panic!("not a segment-byte mutation")
        }
    }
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

fn unanchored_commitment(
    geometry: &Geometry,
    tree: &DataTree,
    draft: &NegativeDraft,
    bytes: &[u8],
    proof: &[u8],
) -> Option<String> {
    if !draft.record_unanchored {
        return None;
    }
    // spec §6: a commitment derived from the real root and the wrong size passes
    // when the path shape matches. The anchored commitment does not.
    let rederived = data_commitment(geometry, &tree.data_root(), draft.data_size);
    verify_chunk(
        geometry,
        &rederived,
        draft.data_size,
        draft.chunk_index,
        bytes,
        proof,
    )
    .expect("spec §6: re-derived commitment verifies");
    Some(hex_of(rederived.as_bytes()))
}

fn reject(
    geometry: &Geometry,
    draft: &NegativeDraft,
    commitment: &irys_data_tree::DataCommitment,
    bytes: &[u8],
    proof: &[u8],
) {
    let result = match draft.check {
        Check::VerifyChunk => verify_chunk(
            geometry,
            commitment,
            draft.data_size,
            draft.chunk_index,
            bytes,
            proof,
        ),
        Check::VerifySegment => verify_segment(
            geometry,
            commitment,
            draft.data_size,
            draft.chunk_index,
            draft.segment_index.expect("segment index"),
            bytes,
            proof,
        ),
    };
    match result {
        Ok(()) => panic!("{} verified", draft.name),
        Err(err) => assert_eq!(error_kind(&err), draft.expected_error, "{}", draft.name),
    }
}

fn two_digest_case() -> NegativeCase {
    // spec §3, §10: a 64-byte segment equal to `l ‖ r` is a leaf, never `node(l, r)`.
    let geometry = two_digest_geometry();
    let left = NodeHash::from([1_u8; HASH_SIZE]);
    let right = NodeHash::from([2_u8; HASH_SIZE]);
    let mut bytes = Vec::with_capacity(HASH_SIZE * 2);
    bytes.extend_from_slice(left.as_bytes());
    bytes.extend_from_slice(right.as_bytes());
    let leaf_hash = leaf(&bytes);
    let node_hash = node(&left, &right);
    assert_ne!(
        leaf_hash.as_bytes(),
        node_hash.as_bytes(),
        "a segment of two digests is not an internal node"
    );
    let data_size = u64::try_from(bytes.len()).expect("two digests fit");
    let tree = DataTree::from_bytes(geometry, &bytes).expect("two digests are one chunk");
    // `h = 0` and `C = 1`: the segment proof is `be16(0) || be32(0) || R_0` (spec §5).
    let proof = tree
        .segment_proof(0, 0, &bytes)
        .expect("one segment of one chunk");
    let mut chunk_root_item = 0_u16.to_be_bytes().to_vec();
    chunk_root_item.extend_from_slice(&0_u32.to_be_bytes());
    chunk_root_item.extend_from_slice(leaf_hash.as_bytes());
    assert_eq!(proof.as_slice(), chunk_root_item);
    verify_segment(
        &geometry,
        &tree.data_commitment(),
        data_size,
        0,
        0,
        &bytes,
        &proof,
    )
    .expect("the segment verifies as a leaf");
    let mistaken = data_commitment(&geometry, &DataRoot::from(*node_hash.as_bytes()), data_size);
    let draft = NegativeDraft {
        name: "segment_equal_to_two_hashes_is_a_leaf",
        check: Check::VerifySegment,
        geometry: Some(geometry),
        pattern: None,
        source_data_size: data_size,
        data_size,
        chunk_index: 0,
        segment_index: Some(0),
        mutation: Mutation::SegmentEqualsLeftAndRight,
        sibling_index: None,
        proof_chunk_index: None,
        expected_error: "CommitmentMismatch",
        record_unanchored: false,
    };
    reject(&geometry, &draft, &mistaken, &bytes, &proof);
    NegativeCase {
        name: draft.name.to_string(),
        check: draft.check,
        geometry: Some(geometry.into()),
        pattern: None,
        source_data_size: data_size,
        data_size,
        chunk_index: 0,
        segment_index: Some(0),
        mutation: draft.mutation,
        sibling_index: None,
        proof_chunk_index: None,
        left: Some(hex_of(left.as_bytes())),
        right: Some(hex_of(right.as_bytes())),
        leaf_hash: Some(hex_of(leaf_hash.as_bytes())),
        node_hash: Some(hex_of(node_hash.as_bytes())),
        commitment: hex_of(mistaken.as_bytes()),
        unanchored_commitment: None,
        proof: hex_of(&proof),
        expected_error: draft.expected_error,
    }
}

fn two_digest_geometry() -> Geometry {
    let chunk_size = u64::try_from(HASH_SIZE).expect("hash width fits") * 2;
    Geometry::new(chunk_size, 1).expect("two digests are one segment")
}

fn build_upload(geometry: Geometry, pattern: &str, data_size: u64) -> (Vec<u8>, DataTree) {
    let data = data_bytes(pattern, data_size);
    let tree = DataTree::from_bytes(geometry, &data)
        .unwrap_or_else(|err| panic!("build {pattern} data_size {data_size}: {err}"));
    (data, tree)
}

fn data_bytes(pattern: &str, data_size: u64) -> Vec<u8> {
    let byte_length = usize::try_from(data_size).expect("data size fits usize");
    match pattern {
        MOD251 => mod251_bytes(byte_length),
        ZEROS => vec![0; byte_length],
        _ => panic!("unknown data pattern {pattern}"),
    }
}

fn mod251_bytes(byte_length: usize) -> Vec<u8> {
    let mut data = Vec::with_capacity(byte_length);
    for byte_index in 0..byte_length {
        let reduced = byte_index % MOD251_MODULUS;
        data.push(u8::try_from(reduced).expect("mod 251 fits in a byte"));
    }
    data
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

fn chunk_proof_bytes(tree: &DataTree, chunk_index: u32) -> Vec<u8> {
    tree.chunk_proof(chunk_index)
        .unwrap_or_else(|err| panic!("chunk proof {chunk_index}: {err}"))
        .into_bytes()
}

fn hex_of(bytes: impl AsRef<[u8]>) -> String {
    hex::encode(bytes)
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

#[derive(Serialize)]
struct VectorFile<T> {
    description: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    geometry: Option<GeometryJson>,
    cases: Vec<T>,
}

#[derive(Serialize, Clone)]
struct NotedLeafVector {
    #[serde(serialize_with = "serialize_hash")]
    value: [u8; HASH_SIZE],
    size: u64,
}

fn serialize_hash<S>(hash: &[u8; HASH_SIZE], serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    serializer.serialize_str(&hex_of(hash))
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum NotedTreeCase {
    Positive {
        name: String,
        leaves: Vec<NotedLeafVector>,
        root: String,
        proofs: Vec<NotedProofVector>,
    },
    Negative {
        name: &'static str,
        leaves: Vec<NotedLeafVector>,
        root: String,
        leaf_index: usize,
        leaf_count: usize,
        proof: String,
        expected_error: &'static str,
    },
}

#[derive(Serialize)]
struct NotedProofVector {
    leaf_index: usize,
    value: String,
    start: u64,
    end: u64,
    proof: String,
}

#[derive(Serialize)]
struct TxRootCase {
    name: String,
    entries: Vec<TxRootEntryVector>,
    root: String,
    proofs: Vec<TxRootProofVector>,
    #[serde(skip_serializing_if = "Option::is_none")]
    leaf_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expected_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    trusted_start: Option<u64>,
}

#[derive(Serialize)]
struct TxRootEntryVector {
    ledger_id: u32,
    tx_id: String,
    data_root: String,
    data_size: u64,
    prefix_size: u64,
    metadata_format: u8,
    chunk_size: u64,
}

impl From<TxRootEntry> for TxRootEntryVector {
    fn from(entry: TxRootEntry) -> Self {
        Self {
            ledger_id: entry.ledger_id,
            tx_id: hex_of(entry.tx_id),
            data_root: hex_of(entry.data_root),
            data_size: entry.data_size,
            prefix_size: entry.prefix_size,
            metadata_format: entry.metadata_format,
            chunk_size: entry.chunk_size,
        }
    }
}

#[derive(Serialize)]
struct TxRootProofVector {
    entry_index: usize,
    start: u64,
    end: u64,
    block_total_chunks: u64,
    proof: String,
}

#[derive(Serialize, Clone, Copy)]
struct GeometryJson {
    chunk_size: u64,
    segments_per_chunk: u32,
}

impl From<Geometry> for GeometryJson {
    fn from(geometry: Geometry) -> Self {
        Self {
            chunk_size: geometry.chunk_size(),
            segments_per_chunk: geometry.segments_per_chunk(),
        }
    }
}

#[derive(Serialize)]
struct LeafInput {
    pattern: &'static str,
    data_size: u64,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum PrimitiveCase {
    Leaf {
        pattern: &'static str,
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
        pattern: &'static str,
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

#[derive(Serialize)]
struct RootCase {
    pattern: &'static str,
    data_size: u64,
    chunk_count: u32,
    chunk_roots: Vec<String>,
    chunk_leaves: Vec<String>,
    data_root: String,
    data_commitment: String,
}

#[derive(Serialize)]
struct IngressCase {
    geometry: GeometryJson,
    pattern: &'static str,
    data_size: u64,
    signer: String,
    chunk_start: u32,
    chunk_end: u32,
    data_commitment: String,
    signer_chunk_roots: Vec<String>,
    range_root: String,
    ingress_root: String,
}

#[derive(Serialize)]
struct ChunkProofCase {
    geometry: GeometryJson,
    pattern: &'static str,
    data_size: u64,
    chunk_index: u32,
    chunk_count: u32,
    depth: u32,
    data_commitment: String,
    proof: String,
    /// `chunk_index` is `rightmost_chunk(data_size)`: a verified proof is a size proof (spec §5, §9).
    size_proof: bool,
}

#[derive(Serialize)]
struct SegmentProofCase {
    geometry: GeometryJson,
    pattern: &'static str,
    data_size: u64,
    chunk_index: u32,
    segment_index: u32,
    segment_length: u64,
    chunk_count: u32,
    data_commitment: String,
    proof: String,
    /// `(chunk_index, segment_index)` is `rightmost_segment(data_size)`: a proof
    /// verified against an honest commitment is a size proof (spec §5, §9).
    size_proof: bool,
    /// Set when leaf `leaf_index` is the stand-in hash instead of `empty(0)`.
    /// Honest segment proofs omit it (spec §5).
    #[serde(skip_serializing_if = "Option::is_none")]
    replaced_leaf: Option<ReplacedLeaf>,
}

#[derive(Serialize)]
struct SegmentRangeProofCase {
    pattern: &'static str,
    data_size: u64,
    first_segment: u64,
    segment_count: u64,
    byte_length: u64,
    data_commitment: String,
    proof: String,
}

#[derive(Serialize)]
struct SegmentRangeNegativeCase {
    name: String,
    pattern: &'static str,
    data_size: u64,
    first_segment: u64,
    proof_first_segment: u64,
    proof_segment_count: u64,
    byte_segment_count: u64,
    mutation: SegmentRangeMutation,
    #[serde(skip_serializing_if = "Option::is_none")]
    sibling_index: Option<u32>,
    data_commitment: String,
    proof: String,
    expected_error: &'static str,
}

#[derive(Serialize, Clone, Copy)]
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

#[derive(Serialize)]
struct ReplacedLeaf {
    leaf_index: u32,
    hash: String,
}

#[derive(Serialize)]
struct MultiSegmentCase {
    pattern: &'static str,
    data_size: u64,
    data_commitment: String,
    chunks: Vec<MultiSegmentChunk>,
}

#[derive(Serialize)]
struct MultiSegmentChunk {
    chunk_index: u32,
    chunk_proof: String,
    segments: Vec<MultiSegmentSegment>,
}

#[derive(Serialize)]
struct MultiSegmentSegment {
    segment_index: u32,
    in_chunk_siblings: String,
}

#[derive(Serialize)]
struct NegativeCase {
    name: String,
    check: Check,
    #[serde(skip_serializing_if = "Option::is_none")]
    geometry: Option<GeometryJson>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pattern: Option<&'static str>,
    source_data_size: u64,
    data_size: u64,
    chunk_index: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    segment_index: Option<u32>,
    mutation: Mutation,
    #[serde(skip_serializing_if = "Option::is_none")]
    sibling_index: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    proof_chunk_index: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    left: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    right: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    leaf_hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    node_hash: Option<String>,
    commitment: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    unanchored_commitment: Option<String>,
    proof: String,
    expected_error: &'static str,
}

#[derive(Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Check {
    VerifyChunk,
    VerifySegment,
}

#[derive(Serialize, Clone, Copy, PartialEq, Eq)]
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
    /// `sibling_index` is `ℓ`. The commitment is the commitment of that proof (spec §5).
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
    /// The honest chunk and proof of chunk `proof_chunk_index`, shown as chunk
    /// `chunk_index` of the claimed `data_size`. The chunk index in the proof is
    /// `chunk_index`. The commitment is re-derived from the honest `data_root`
    /// and the claimed size (spec §6).
    ChunkProofAtMovedIndex,
    /// The claimed `data_size` upload's honest rightmost chunk or rightmost data
    /// segment, and its proof, at the index computed from that size. The
    /// commitment is re-derived from the source `data_root` and the claimed
    /// size (spec §5, §9 size proof).
    RightmostProofOfClaimedSize,
    /// Honest one-chunk bytes and proof. The commitment is
    /// A commitment built from `chunk_root(bytes)`: a climb that starts
    /// at the chunk root, not at `chunk_leaf(0, R_0)` (spec §4).
    CommitmentOverChunkRoot,
    /// The source upload's honest in-chunk siblings of a padding slot, shown as
    /// the rightmost data segment of a larger claimed size. The bytes are the
    /// claimed upload's bytes at that segment. The commitment is re-derived from
    /// the source `data_root` and the claimed size (spec §9 size proof).
    PaddingSlotAsRightmostSegment,
}

#[derive(Clone, Copy)]
struct NegativeDraft {
    name: &'static str,
    check: Check,
    geometry: Option<Geometry>,
    pattern: Option<&'static str>,
    source_data_size: u64,
    data_size: u64,
    chunk_index: u32,
    segment_index: Option<u32>,
    mutation: Mutation,
    sibling_index: Option<u32>,
    proof_chunk_index: Option<u32>,
    expected_error: &'static str,
    record_unanchored: bool,
}

/// `empty(k)` at a height the caller knows is at most `MAX_SUBTREE_HEIGHT`.
fn empty_at_height(height: u32) -> NodeHash {
    empty(SubtreeHeight::new(height).expect("height is at most MAX_SUBTREE_HEIGHT"))
}
