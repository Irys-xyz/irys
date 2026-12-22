//! The data commitment binds `data_size` and the geometry (spec §3, §9).
//!
//! A commitment and a `chunk_key` are specific to one `(data_size, chunk_size,
//! segments_per_chunk)`.

use sha2::{Digest as _, Sha256};

use crate::geometry::Geometry;
use crate::hash::TreeDomainTag;
use crate::types::{DataCommitment, DataRoot, HASH_SIZE};
use crate::{DataTree, chunk_root, data_commitment, verify_chunk, verify_segment, verify_size};

/// `be64` width (spec §3).
const BE64_LEN: usize = 8;
/// `be16` width (spec §3).
const BE16_LEN: usize = 2;
/// `T ‖ be64(data_size) ‖ be64(chunk_size) ‖ be16(segments_per_chunk)` (spec §3).
const COMMITMENT_MESSAGE_LEN: usize = HASH_SIZE + BE64_LEN + BE64_LEN + BE16_LEN;

/// Break: `data_commitment` omits `chunk_size` or `segments_per_chunk`.
///
/// Then one commitment is valid under two geometries that split the same bytes
/// differently, `chunk_key` aliases, and proofs under one geometry verify under
/// the other (spec §3, §7, §9).
///
/// The first pair splits the bytes into one chunk of two segments and into two
/// chunks of one segment. The chunk leaf hashes the index at the chunk level
/// only, so those roots differ too (spec §4). The second pair has one equal
/// root, and only the commitment separates it.
#[test]
fn commitment_and_chunk_key_bind_geometry() {
    let wide = Geometry::new(8, 2).unwrap();
    let narrow = Geometry::new(4, 1).unwrap();
    let data = b"AAAABBBB";
    let data_size = u64::try_from(data.len()).unwrap();
    let wide_tree = DataTree::from_bytes(wide, data).unwrap();
    let narrow_tree = DataTree::from_bytes(narrow, data).unwrap();

    // `chunk_leaf(0, node(leaf("AAAA"), leaf("BBBB")))` and
    // `node(chunk_leaf(0, leaf("AAAA")), chunk_leaf(1, leaf("BBBB")))` (spec §4).
    assert_ne!(wide_tree.data_root(), narrow_tree.data_root());
    assert_ne!(wide_tree.data_commitment(), narrow_tree.data_commitment());
    assert_ne!(
        wide_tree.chunk_key(0).unwrap(),
        narrow_tree.chunk_key(0).unwrap()
    );

    let segment_proof = wide_tree.segment_proof(0, 1, data).unwrap();
    let chunk_proof = narrow_tree.chunk_proof(1).unwrap();
    // The segment proof is the same sibling and chunk-path width, plus `be16(s)`.
    assert_eq!(segment_proof.len(), chunk_proof.len() + size_of::<u16>());
    assert_ne!(segment_proof, chunk_proof);

    verify_segment(
        &wide,
        &wide_tree.data_commitment(),
        data_size,
        0,
        1,
        b"BBBB",
        &segment_proof,
    )
    .unwrap();
    verify_chunk(
        &narrow,
        &narrow_tree.data_commitment(),
        data_size,
        1,
        b"BBBB",
        &chunk_proof,
    )
    .unwrap();
    assert!(
        verify_chunk(
            &narrow,
            &narrow_tree.data_commitment(),
            data_size,
            1,
            b"BBBB",
            &segment_proof,
        )
        .is_err(),
        "the wide segment proof must fail as a narrow chunk proof"
    );
    assert!(
        verify_segment(
            &wide,
            &wide_tree.data_commitment(),
            data_size,
            0,
            1,
            b"BBBB",
            &chunk_proof,
        )
        .is_err(),
        "the narrow chunk proof must fail as a wide segment proof"
    );
    assert!(
        verify_segment(
            &wide,
            &narrow_tree.data_commitment(),
            data_size,
            0,
            1,
            b"BBBB",
            &segment_proof,
        )
        .is_err(),
        "the wide proof must fail against the narrow commitment"
    );
    assert!(
        verify_chunk(
            &narrow,
            &wide_tree.data_commitment(),
            data_size,
            1,
            b"BBBB",
            &chunk_proof,
        )
        .is_err(),
        "the narrow proof must fail against the wide commitment"
    );

    // Same height, different segment size. A chunk shorter than both segment
    // sizes shares a chunk root. The commitment still differs.
    let coarse = Geometry::new(32, 4).unwrap();
    let wider_chunk = Geometry::new(64, 4).unwrap();
    let short = b"xyz";
    assert_eq!(
        chunk_root(&coarse, short).unwrap(),
        chunk_root(&wider_chunk, short).unwrap()
    );
    let coarse_tree = DataTree::from_bytes(coarse, short).unwrap();
    let wider_tree = DataTree::from_bytes(wider_chunk, short).unwrap();
    assert_eq!(coarse_tree.data_root(), wider_tree.data_root());
    assert_ne!(coarse_tree.data_commitment(), wider_tree.data_commitment());
    // The trees match, so the proofs match. Only the commitment separates them.
    assert_ne!(
        coarse_tree.chunk_key(0).unwrap(),
        wider_tree.chunk_key(0).unwrap()
    );
    assert_equal_proofs_need_their_own_geometry(
        coarse,
        &coarse_tree,
        wider_chunk,
        &wider_tree,
        short,
    );

    // Same root and size. Only the geometry differs, so verify_size rejects the other.
    verify_size(
        &wide,
        &wide_tree.data_commitment(),
        &wide_tree.data_root(),
        data_size,
    )
    .unwrap();
    assert!(
        verify_size(
            &narrow,
            &wide_tree.data_commitment(),
            &wide_tree.data_root(),
            data_size,
        )
        .is_err()
    );
}

/// Same data tree, two geometries. The proof bytes are equal, and each
/// commitment accepts them only under its own geometry.
///
/// `bytes` is shorter than both segment sizes, so every segment length matches.
fn assert_equal_proofs_need_their_own_geometry(
    coarse: Geometry,
    coarse_tree: &DataTree,
    wider: Geometry,
    wider_tree: &DataTree,
    bytes: &[u8],
) {
    let data_size = u64::try_from(bytes.len()).unwrap();
    assert_eq!(coarse.segments_per_chunk(), wider.segments_per_chunk());
    assert!(
        data_size < coarse.segment_size() && data_size < wider.segment_size(),
        "the chunk is shorter than both segment sizes"
    );
    let cases = [
        (coarse, coarse_tree.data_commitment(), true),
        (wider, wider_tree.data_commitment(), true),
        (coarse, wider_tree.data_commitment(), false),
        (wider, coarse_tree.data_commitment(), false),
    ];

    let chunk_proof = coarse_tree.chunk_proof(0).unwrap();
    assert_eq!(chunk_proof, wider_tree.chunk_proof(0).unwrap());
    for (geometry, commitment, accepted) in &cases {
        let result = verify_chunk(geometry, commitment, data_size, 0, bytes, &chunk_proof);
        assert_eq!(result.is_ok(), *accepted, "{geometry:?}: {result:?}");
    }

    for segment_index in 0..coarse.chunk_segment_count(data_size, 0).unwrap() {
        let segment_length = coarse
            .segment_len(data_size, 0, segment_index)
            .expect("segment index is inside the chunk");
        assert_eq!(
            segment_length,
            wider
                .segment_len(data_size, 0, segment_index)
                .expect("segment index is inside the chunk"),
            "segment {segment_index}"
        );
        let segment_length = usize::try_from(segment_length).expect("segment length fits");
        let segment = &bytes[..segment_length];
        let segment_proof = coarse_tree.segment_proof(0, segment_index, bytes).unwrap();
        assert_eq!(
            segment_proof,
            wider_tree.segment_proof(0, segment_index, bytes).unwrap()
        );
        for (geometry, commitment, accepted) in &cases {
            let result = verify_segment(
                geometry,
                commitment,
                data_size,
                0,
                segment_index,
                segment,
                &segment_proof,
            );
            assert_eq!(
                result.is_ok(),
                *accepted,
                "{geometry:?} segment {segment_index}: {result:?}"
            );
        }
    }
}

/// Break: two of `(data_size, chunk_size, segments_per_chunk)` share one encoding.
///
/// Each triple below is a valid geometry. Dropping a field, or writing two
/// fields without a fixed width, makes at least one pair equal.
#[test]
fn commitment_differs_for_each_size_and_geometry() {
    let triples = [
        (1_u64, 8_u64, 1_u32),
        (1, 8, 2),
        (1, 16, 1),
        (1, 16, 2),
        (8, 8, 1),
        (8, 16, 1),
        (16, 8, 1),
        (16, 16, 2),
        (16, 32, 2),
        (32, 16, 2),
        (9, 8, 2),
        (255, 256, 256),
        (256, 256, 1),
        (256, 256, 256),
    ];
    let root = DataRoot::from([0x41; HASH_SIZE]);
    let commitments: Vec<DataCommitment> = triples
        .iter()
        .map(|(data_size, chunk_size, segments_per_chunk)| {
            let geometry = Geometry::new(*chunk_size, *segments_per_chunk).unwrap();
            data_commitment(&geometry, &root, *data_size)
        })
        .collect();
    for left in 0..commitments.len() {
        for right in (left + 1)..commitments.len() {
            assert_ne!(
                commitments[left], commitments[right],
                "{:?} and {:?} share a commitment",
                triples[left], triples[right]
            );
        }
    }
}

#[test]
fn commitment_message_is_fifty_big_endian_bytes() {
    let geometry = Geometry::new(256, 256).unwrap();
    let data_size = 1_u64;
    let tree = DataTree::from_bytes(geometry, &[0x11]).unwrap();
    let message = commitment_message(&geometry, &tree.data_root(), data_size);
    assert_eq!(COMMITMENT_MESSAGE_LEN, 50);
    assert_eq!(
        message[HASH_SIZE..],
        [
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, // data_size = 1
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, // chunk_size = 256
            0x01, 0x00, // segments_per_chunk = 256
        ]
    );
    assert_eq!(
        tree.data_commitment().as_bytes(),
        tagged_hash(TreeDomainTag::DataCommitment.name(), &message).as_slice()
    );

    // Neither integer is a single-byte value, so a swapped endianness fails.
    let geometry = Geometry::new(0x0100, 1).unwrap();
    let data_size = 0x0201_u64;
    let data = vec![0_u8; usize::try_from(data_size).unwrap()];
    let tree = DataTree::from_bytes(geometry, &data).unwrap();
    let message = commitment_message(&geometry, &tree.data_root(), data_size);
    assert_eq!(
        tree.data_commitment().as_bytes(),
        tagged_hash(TreeDomainTag::DataCommitment.name(), &message).as_slice()
    );
}

/// Independent tagged-hash message: the root and three fixed-width big-endian
/// integers (spec §3).
fn commitment_message(
    geometry: &Geometry,
    root: &DataRoot,
    data_size: u64,
) -> [u8; COMMITMENT_MESSAGE_LEN] {
    let segments_per_chunk = u16::try_from(geometry.segments_per_chunk())
        .expect("segments_per_chunk fits be16: Geometry::new caps it at 256");
    let mut message = Vec::with_capacity(COMMITMENT_MESSAGE_LEN);
    message.extend_from_slice(root.as_bytes());
    message.extend_from_slice(&data_size.to_be_bytes());
    message.extend_from_slice(&geometry.chunk_size().to_be_bytes());
    message.extend_from_slice(&segments_per_chunk.to_be_bytes());
    message.try_into().expect("every field has a fixed width")
}

fn tagged_hash(name: &str, message: &[u8]) -> [u8; HASH_SIZE] {
    let tag_hash = Sha256::digest(name.as_bytes());
    let mut hasher = Sha256::new();
    hasher.update(tag_hash);
    hasher.update(tag_hash);
    hasher.update(message);
    hasher.finalize().into()
}
