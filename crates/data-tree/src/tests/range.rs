//! Consecutive segment range proofs (spec §5, §9).

use proptest::prelude::*;

use super::strategies;
use super::{verify_segment, verify_segment_range};
use crate::error::{ProofError, SizeError, VerifyError};
use crate::geometry::SubtreeHeight;
use crate::hash::{chunk_leaf, data_commitment, empty, leaf, node, size_witness};
use crate::range::{boundary_hash_count, range_proof_hash_count, validate_segment_range};
use crate::shape::climb;
use crate::types::{DataCommitment, DataRoot, NodeHash};
use crate::{
    DataPath, DataTree, Geometry, HASH_SIZE, MAX_CHUNK_COUNT, depth,
    segment_range_proof_from_chunk_proofs,
};

const RANGE_CASES: u32 = 512;

proptest! {
    #![proptest_config(strategies::case_config(RANGE_CASES))]

    #[test]
    fn every_derived_range_round_trips(upload in strategies::honest_upload()) {
        check_round_trip(&upload);
    }

    #[test]
    fn range_and_individual_proofs_agree(upload in strategies::honest_upload()) {
        check_differential(&upload);
    }

    #[test]
    fn a_range_from_zero_covers_each_prefix(upload in strategies::honest_upload()) {
        check_prefix(&upload);
    }
}

fn selected_range(upload: &strategies::HonestUpload) -> (u64, u64) {
    let segment_count = u64::try_from(upload.bytes.len())
        .expect("test upload length fits u64")
        .div_ceil(upload.geometry.segment_size());
    let first = upload.probe % segment_count;
    let remaining = segment_count - first;
    let count = upload.probe.rotate_left(23) % remaining + 1;
    (first, count)
}

fn check_round_trip(upload: &strategies::HonestUpload) {
    let tree = DataTree::from_bytes(upload.geometry, &upload.bytes).unwrap();
    let (first, count) = selected_range(upload);
    let bytes = range_bytes(&upload.geometry, &upload.bytes, first, count);
    let (first_chunk, last_chunk) =
        range_chunk_bytes(&upload.geometry, &upload.bytes, first, count);
    let proof = tree
        .segment_range_proof(first, count, first_chunk, last_chunk)
        .unwrap();
    verify_segment_range(
        &upload.geometry,
        &tree.data_commitment(),
        tree.data_size(),
        first,
        bytes,
        &proof,
    )
    .unwrap();
}

fn check_differential(upload: &strategies::HonestUpload) {
    let tree = DataTree::from_bytes(upload.geometry, &upload.bytes).unwrap();
    let (first, count) = selected_range(upload);
    let range_bytes = range_bytes(&upload.geometry, &upload.bytes, first, count);
    let (first_chunk, last_chunk) =
        range_chunk_bytes(&upload.geometry, &upload.bytes, first, count);
    let range_proof = tree
        .segment_range_proof(first, count, first_chunk, last_chunk)
        .unwrap();
    let range_result = verify_segment_range(
        &upload.geometry,
        &tree.data_commitment(),
        tree.data_size(),
        first,
        range_bytes,
        &range_proof,
    );

    let per_chunk = u64::from(upload.geometry.segments_per_chunk());
    let mut individual_result = Ok(());
    for global in first..first + count {
        let chunk_index = u32::try_from(global / per_chunk).unwrap();
        let segment_index = u32::try_from(global % per_chunk).unwrap();
        let chunk = chunk_bytes(&upload.geometry, &upload.bytes, chunk_index);
        let segment = segment_bytes(&upload.geometry, tree.data_size(), global, &upload.bytes);
        let proof = tree
            .segment_proof(chunk_index, segment_index, chunk)
            .unwrap();
        individual_result = verify_segment(
            &upload.geometry,
            &tree.data_commitment(),
            tree.data_size(),
            chunk_index,
            segment_index,
            segment,
            &proof,
        );
        if individual_result.is_err() {
            break;
        }
    }
    assert_eq!(range_result.is_ok(), individual_result.is_ok());
}

fn check_prefix(upload: &strategies::HonestUpload) {
    let tree = DataTree::from_bytes(upload.geometry, &upload.bytes).unwrap();
    let prefix_size = usize::try_from(
        upload.probe % u64::try_from(upload.bytes.len()).expect("length fits u64") + 1,
    )
    .unwrap();
    let segment_count = u64::try_from(prefix_size)
        .unwrap()
        .div_ceil(upload.geometry.segment_size());
    let bytes = range_bytes(&upload.geometry, &upload.bytes, 0, segment_count);
    let (first_chunk, last_chunk) =
        range_chunk_bytes(&upload.geometry, &upload.bytes, 0, segment_count);
    let proof = tree
        .segment_range_proof(0, segment_count, first_chunk, last_chunk)
        .unwrap();
    verify_segment_range(
        &upload.geometry,
        &tree.data_commitment(),
        tree.data_size(),
        0,
        bytes,
        &proof,
    )
    .unwrap();
    assert!(bytes.starts_with(&upload.bytes[..prefix_size]));
}

#[test]
fn one_segment_is_the_existing_proof_byte_for_byte() {
    let geometry = Geometry::TESTING;
    let data: Vec<u8> = (0..117).map(|value| value as u8).collect();
    let tree = DataTree::from_bytes(geometry, &data).unwrap();
    let segment_count = u64::try_from(data.len())
        .unwrap()
        .div_ceil(geometry.segment_size());
    let per_chunk = u64::from(geometry.segments_per_chunk());
    for global in 0..segment_count {
        let chunk_index = u32::try_from(global / per_chunk).unwrap();
        let segment_index = u32::try_from(global % per_chunk).unwrap();
        let chunk = chunk_bytes(&geometry, &data, chunk_index);
        assert_eq!(
            tree.segment_range_proof(global, 1, chunk, chunk).unwrap(),
            tree.segment_proof(chunk_index, segment_index, chunk)
                .unwrap(),
            "global segment {global}"
        );
    }
}

#[test]
fn one_segment_has_the_existing_verifier_acceptance() {
    let geometry = Geometry::TESTING;
    let data: Vec<u8> = (0..117).map(|value| value as u8).collect();
    let tree = DataTree::from_bytes(geometry, &data).unwrap();
    let commitment = tree.data_commitment();
    let segment_count = u64::try_from(data.len())
        .unwrap()
        .div_ceil(geometry.segment_size());
    let per_chunk = u64::from(geometry.segments_per_chunk());
    for global in 0..segment_count {
        let chunk_index = u32::try_from(global / per_chunk).unwrap();
        let segment_index = u32::try_from(global % per_chunk).unwrap();
        let bytes = segment_bytes(&geometry, tree.data_size(), global, &data);
        let chunk = chunk_bytes(&geometry, &data, chunk_index);
        let proof = tree.segment_range_proof(global, 1, chunk, chunk).unwrap();
        assert_same_acceptance(
            &geometry,
            &commitment,
            tree.data_size(),
            global,
            chunk_index,
            segment_index,
            bytes,
            &proof,
        );

        let mut changed_bytes = bytes.to_vec();
        changed_bytes[0] ^= 1;
        assert_same_acceptance(
            &geometry,
            &commitment,
            tree.data_size(),
            global,
            chunk_index,
            segment_index,
            &changed_bytes,
            &proof,
        );
        for hash_index in 0..proof.len() / HASH_SIZE {
            let mut changed_proof = proof.clone().into_bytes();
            changed_proof[hash_index * HASH_SIZE] ^= 1;
            assert_same_acceptance(
                &geometry,
                &commitment,
                tree.data_size(),
                global,
                chunk_index,
                segment_index,
                bytes,
                &changed_proof,
            );
        }
    }
}

#[test]
fn ranges_cover_boundaries_and_the_whole_data() {
    let geometry = Geometry::TESTING;
    let data: Vec<u8> = (0..117).map(|value| value as u8).collect();
    let tree = DataTree::from_bytes(geometry, &data).unwrap();
    let cases = [
        (0, 1),  // first segment
        (2, 2),  // inside one chunk
        (3, 2),  // across a chunk boundary
        (4, 4),  // one whole chunk
        (0, 8),  // whole chunks
        (14, 1), // partial last segment
        (0, 15), // whole data
    ];
    for (first, count) in cases {
        let bytes = range_bytes(&geometry, &data, first, count);
        let (first_chunk, last_chunk) = range_chunk_bytes(&geometry, &data, first, count);
        let proof = tree
            .segment_range_proof(first, count, first_chunk, last_chunk)
            .unwrap();
        verify_segment_range(
            &geometry,
            &tree.data_commitment(),
            tree.data_size(),
            first,
            bytes,
            &proof,
        )
        .unwrap();
    }
}

#[test]
fn maximum_upload_tail_ranges_verify_without_large_allocations() {
    let geometry = Geometry::MAINNET;
    let max_data_size = geometry.max_data_size();
    assert_eq!(
        max_data_size,
        u64::from(MAX_CHUNK_COUNT) * geometry.chunk_size()
    );

    for data_size in [max_data_size - 1, max_data_size] {
        for segment_count in [1_u32, 2] {
            let (first_segment, bytes, proof, commitment) =
                synthetic_tail_range(&geometry, data_size, segment_count);
            verify_segment_range(
                &geometry,
                &commitment,
                data_size,
                first_segment,
                &bytes,
                &proof,
            )
            .unwrap_or_else(|err| {
                panic!(
                    "max tail range n={data_size} first={first_segment} count={segment_count}: {err}"
                )
            });
        }
    }
}

#[test]
fn overflowing_segment_end_inputs_are_rejected_before_multiplication() {
    let geometry = Geometry::MAINNET;
    let commitment = data_commitment(
        &geometry,
        &DataRoot::from_hash(NodeHash::from([0_u8; HASH_SIZE])),
        geometry.max_data_size(),
    );
    let bytes = vec![0_u8; usize::try_from(2 * geometry.segment_size()).unwrap()];
    let first_segment = u64::MAX / geometry.segment_size();
    assert!(
        (first_segment + 2)
            .checked_mul(geometry.segment_size())
            .is_none(),
        "the unchecked end-byte calculation would overflow"
    );
    assert!(matches!(
        verify_segment_range(
            &geometry,
            &commitment,
            geometry.max_data_size(),
            first_segment,
            &bytes,
            &[],
        ),
        Err(VerifyError::Size(SizeError::SegmentRangeOutOfRange {
            first_segment: rejected_first,
            segment_count: 2,
            ..
        })) if rejected_first == first_segment
    ));

    assert!(matches!(
        verify_segment_range(
            &geometry,
            &commitment,
            geometry.max_data_size(),
            u64::MAX,
            &bytes[..usize::try_from(geometry.segment_size()).unwrap()],
            &[],
        ),
        Err(VerifyError::Size(SizeError::SegmentRangeOutOfRange {
            first_segment: u64::MAX,
            segment_count: 1,
            ..
        }))
    ));
}

#[test]
fn range_ending_in_padding_pins_a_higher_empty_subtree() {
    let geometry = Geometry::TESTING;
    let data: Vec<u8> = (0..141).map(|value| value as u8).collect();
    let tree = DataTree::from_bytes(geometry, &data).unwrap();
    // Chunk count 5. The range crosses from chunk 3 into the two data segments
    // of the short last chunk. Its last segment has five bytes, and the other
    // half of the chunk is the required empty(1) boundary subtree.
    let first_segment = 15_u64;
    let segment_count = 3_u64;
    let bytes = range_bytes(&geometry, &data, first_segment, segment_count);
    let (first_chunk, last_chunk) =
        range_chunk_bytes(&geometry, &data, first_segment, segment_count);
    let proof = tree
        .segment_range_proof(first_segment, segment_count, first_chunk, last_chunk)
        .unwrap();
    assert_eq!(
        bytes.len(),
        2 * usize::try_from(geometry.segment_size()).unwrap() + 5
    );
    assert_eq!(
        &proof[2 * HASH_SIZE..3 * HASH_SIZE],
        empty(SubtreeHeight::new(1).unwrap()).as_bytes()
    );
    verify_segment_range(
        &geometry,
        &tree.data_commitment(),
        tree.data_size(),
        first_segment,
        bytes,
        &proof,
    )
    .unwrap();
}

#[test]
fn invalid_ranges_and_lengths_fail_before_hashing() {
    let geometry = Geometry::TESTING;
    let data: Vec<u8> = (0..117).map(|value| value as u8).collect();
    let tree = DataTree::from_bytes(geometry, &data).unwrap();
    let first = 3_u64;
    let count = 7_u64;
    let bytes = range_bytes(&geometry, &data, first, count);
    let (first_chunk, last_chunk) = range_chunk_bytes(&geometry, &data, first, count);
    let proof = tree
        .segment_range_proof(first, count, first_chunk, last_chunk)
        .unwrap();
    let commitment = tree.data_commitment();

    assert!(matches!(
        tree.segment_range_proof(0, 0, first_chunk, first_chunk),
        Err(ProofError::Size(SizeError::SegmentRangeOutOfRange { .. }))
    ));
    assert!(matches!(
        tree.segment_range_proof(14, 2, last_chunk, last_chunk),
        Err(ProofError::Size(SizeError::SegmentRangeOutOfRange { .. }))
    ));
    assert!(matches!(
        verify_segment_range(&geometry, &commitment, tree.data_size(), 0, &[], &proof),
        Err(VerifyError::Size(SizeError::SegmentRangeOutOfRange { .. }))
    ));

    for shifted in [first + 1, first + u64::from(geometry.segments_per_chunk())] {
        assert!(
            verify_segment_range(
                &geometry,
                &commitment,
                tree.data_size(),
                shifted,
                bytes,
                &proof,
            )
            .is_err()
        );
    }

    let mut flipped_bytes = bytes.to_vec();
    flipped_bytes[0] ^= 1;
    assert_eq!(
        verify_segment_range(
            &geometry,
            &commitment,
            tree.data_size(),
            first,
            &flipped_bytes,
            &proof,
        ),
        Err(VerifyError::CommitmentMismatch)
    );

    for hash_index in 0..proof.len() / HASH_SIZE {
        let mut flipped = proof.clone().into_bytes();
        flipped[hash_index * HASH_SIZE] ^= 1;
        assert!(
            verify_segment_range(
                &geometry,
                &commitment,
                tree.data_size(),
                first,
                bytes,
                &flipped,
            )
            .is_err()
        );
    }
    assert!(matches!(
        verify_segment_range(
            &geometry,
            &commitment,
            tree.data_size(),
            first,
            bytes,
            &proof[..proof.len() - HASH_SIZE],
        ),
        Err(VerifyError::InvalidProofLength { .. })
    ));
    let mut long_proof = proof.clone().into_bytes();
    long_proof.extend([0; HASH_SIZE]);
    assert!(matches!(
        verify_segment_range(
            &geometry,
            &commitment,
            tree.data_size(),
            first,
            bytes,
            &long_proof,
        ),
        Err(VerifyError::InvalidProofLength { .. })
    ));

    assert!(matches!(
        verify_segment_range(
            &geometry,
            &commitment,
            tree.data_size(),
            first,
            &bytes[..bytes.len() - 1],
            &proof,
        ),
        Err(VerifyError::InvalidSegmentRangeLength { .. })
    ));
    let mut long_bytes = bytes.to_vec();
    long_bytes.push(0);
    assert!(
        verify_segment_range(
            &geometry,
            &commitment,
            tree.data_size(),
            first,
            &long_bytes,
            &proof,
        )
        .is_err()
    );
    assert!(
        verify_segment_range(
            &geometry,
            &commitment,
            tree.data_size() - 1,
            first,
            bytes,
            &proof,
        )
        .is_err()
    );
    let wrong_geometry = Geometry::new(32, 2).unwrap();
    assert!(
        verify_segment_range(
            &wrong_geometry,
            &commitment,
            tree.data_size(),
            first,
            bytes,
            &proof,
        )
        .is_err()
    );
}

#[test]
fn a_prehashed_builder_makes_the_same_range_proof() {
    let geometry = Geometry::TESTING;
    let data: Vec<u8> = (0..117).map(|value| value as u8).collect();
    let byte_tree = DataTree::from_bytes(geometry, &data).unwrap();
    let mut builder = crate::DataTreeBuilder::new(geometry);
    for chunk_index in 0..byte_tree.chunk_count() {
        let chunk = chunk_bytes(&geometry, &data, chunk_index);
        let root = crate::chunk_root(&geometry, chunk).unwrap();
        builder
            .push_chunk_root(root, u64::try_from(chunk.len()).unwrap())
            .unwrap();
    }
    let prehashed_tree = builder.finish().unwrap();
    let first = 3;
    let count = 7;
    let (first_chunk, last_chunk) = range_chunk_bytes(&geometry, &data, first, count);
    assert_eq!(
        prehashed_tree
            .segment_range_proof(first, count, first_chunk, last_chunk)
            .unwrap(),
        byte_tree
            .segment_range_proof(first, count, first_chunk, last_chunk)
            .unwrap()
    );
}

#[test]
fn endpoint_chunk_proofs_make_the_full_tree_proof_for_every_range() {
    let geometry = Geometry::TESTING;
    // These sizes cover partial and complete last chunks in trees with one to
    // five chunks. The odd widths exercise the pair-and-carry levels.
    for data_size in [1, 31, 32, 33, 63, 64, 65, 95, 96, 97, 117, 129] {
        let data: Vec<u8> = (0..data_size).map(|value| value as u8).collect();
        let tree = DataTree::from_bytes(geometry, &data).unwrap();
        let segment_count = u64::try_from(data.len())
            .unwrap()
            .div_ceil(geometry.segment_size());

        for first in 0..segment_count {
            for count in 1..=segment_count - first {
                let per_chunk = u64::from(geometry.segments_per_chunk());
                let first_index = u32::try_from(first / per_chunk).unwrap();
                let last_index = u32::try_from((first + count - 1) / per_chunk).unwrap();
                let (first_bytes, last_bytes) = range_chunk_bytes(&geometry, &data, first, count);
                let from_paths = segment_range_proof_from_chunk_proofs(
                    &geometry,
                    &tree.data_commitment(),
                    tree.data_size(),
                    first,
                    count,
                    first_bytes,
                    &tree.chunk_proof(first_index).unwrap(),
                    last_bytes,
                    &tree.chunk_proof(last_index).unwrap(),
                )
                .unwrap();
                let from_tree = tree
                    .segment_range_proof(first, count, first_bytes, last_bytes)
                    .unwrap();
                assert_eq!(
                    from_paths, from_tree,
                    "data_size={data_size} first={first} count={count}"
                );
            }
        }
    }
}

#[test]
fn a_full_interior_chunk_adds_no_boundary_sibling() {
    assert_eq!(boundary_hash_count(0, 64, 64), 0);
    assert_eq!(boundary_hash_count(0, 4, 4), 0);
}

#[test]
fn large_range_hash_count_uses_the_endpoints_only() {
    let geometry = Geometry::MAINNET;
    // 5 TiB at the mainnet chunk size. Counting this by walking every chunk
    // would visit 20,971,520 interiors that add nothing.
    let chunk_count: u32 = 20_971_520;
    let data_size = u64::from(chunk_count) * geometry.chunk_size();
    let segment_count = data_size / geometry.segment_size();
    let first = 1_u64;
    let count = segment_count - 2;
    let range = validate_segment_range(&geometry, data_size, first, count).unwrap();
    let actual = range_proof_hash_count(&geometry, chunk_count, range).unwrap();

    let width = geometry.segments_per_chunk();
    let first_chunk = range.first_chunk(&geometry);
    let last_chunk = range.last_chunk(&geometry);
    let (first_start, first_end) = range.in_chunk(&geometry, first_chunk);
    let (last_start, last_end) = range.in_chunk(&geometry, last_chunk);
    let expected = 1
        + boundary_hash_count(first_start, first_end, width)
        + boundary_hash_count(last_start, last_end, width)
        + boundary_hash_count(first_chunk, last_chunk + 1, chunk_count);
    assert_eq!(actual, expected);
    assert!(last_chunk - first_chunk > 1_000_000);
    assert!(
        actual < 128,
        "a span of {chunk_count} chunks counted {actual} siblings"
    );
}

#[test]
fn endpoint_chunk_proof_builder_rejects_changed_bytes_and_paths() {
    let geometry = Geometry::TESTING;
    let data: Vec<u8> = (0..117).map(|value| value as u8).collect();
    let tree = DataTree::from_bytes(geometry, &data).unwrap();
    let first = 3;
    let count = 7;
    let (first_bytes, last_bytes) = range_chunk_bytes(&geometry, &data, first, count);
    let first_path = tree.chunk_proof(0).unwrap();
    let last_path = tree.chunk_proof(2).unwrap();

    let mut changed_bytes = first_bytes.to_vec();
    changed_bytes[0] ^= 1;
    assert!(
        segment_range_proof_from_chunk_proofs(
            &geometry,
            &tree.data_commitment(),
            tree.data_size(),
            first,
            count,
            &changed_bytes,
            &first_path,
            last_bytes,
            &last_path,
        )
        .is_err()
    );

    let mut changed_path = last_path.into_bytes();
    changed_path[0] ^= 1;
    let changed_path = DataPath::from_untrusted_bytes(changed_path);
    assert!(
        segment_range_proof_from_chunk_proofs(
            &geometry,
            &tree.data_commitment(),
            tree.data_size(),
            first,
            count,
            first_bytes,
            &first_path,
            last_bytes,
            &changed_path,
        )
        .is_err()
    );
}

#[test]
fn boundary_chunk_bytes_are_checked_before_proof_generation() {
    let geometry = Geometry::TESTING;
    let data: Vec<u8> = (0..117).map(|value| value as u8).collect();
    let tree = DataTree::from_bytes(geometry, &data).unwrap();
    let first = 3;
    let count = 7;
    let first_chunk = chunk_bytes(&geometry, &data, 0);
    let another_full_chunk = chunk_bytes(&geometry, &data, 1);
    let last_chunk = chunk_bytes(&geometry, &data, 2);

    for (wrong_first, wrong_last) in [
        (&first_chunk[..first_chunk.len() - 1], last_chunk),
        (first_chunk, &last_chunk[..last_chunk.len() - 1]),
    ] {
        assert!(matches!(
            tree.segment_range_proof(first, count, wrong_first, wrong_last),
            Err(ProofError::InvalidChunkLength { .. })
        ));
    }

    let mut changed_first = first_chunk.to_vec();
    changed_first[0] ^= 1;
    let mut changed_last = last_chunk.to_vec();
    changed_last[0] ^= 1;
    for (wrong_first, wrong_last) in [
        (changed_first.as_slice(), last_chunk),
        (first_chunk, changed_last.as_slice()),
        (another_full_chunk, last_chunk),
        (first_chunk, another_full_chunk),
    ] {
        assert_eq!(
            tree.segment_range_proof(first, count, wrong_first, wrong_last),
            Err(ProofError::ChunkRootMismatch)
        );
    }
}

#[test]
fn one_chunk_range_rejects_different_boundary_slices() {
    let geometry = Geometry::TESTING;
    let data: Vec<u8> = (0..64).map(|value| value as u8).collect();
    let tree = DataTree::from_bytes(geometry, &data).unwrap();
    let first_chunk = chunk_bytes(&geometry, &data, 0);
    let mut different = first_chunk.to_vec();
    different[0] ^= 1;
    assert_eq!(
        tree.segment_range_proof(1, 2, first_chunk, &different),
        Err(ProofError::ChunkRootMismatch)
    );
}

#[test]
fn a_non_empty_hash_cannot_replace_a_required_empty_boundary() {
    let geometry = Geometry::TESTING;
    let data: Vec<u8> = (0..117).map(|value| value as u8).collect();
    let tree = DataTree::from_bytes(geometry, &data).unwrap();
    let first = 14_u64;
    let bytes = range_bytes(&geometry, &data, first, 1);
    let chunk = chunk_bytes(&geometry, &data, 3);
    let mut proof = tree
        .segment_range_proof(first, 1, chunk, chunk)
        .unwrap()
        .into_bytes();
    let stand_in = NodeHash::from([0xAB; HASH_SIZE]);
    proof[..HASH_SIZE].copy_from_slice(stand_in.as_bytes());

    // Rebuild the commitment that the changed boundary would open if the
    // verifier did not pin the subtree to empty(0).
    let mut root = node(&leaf(bytes), &stand_in);
    let level_one =
        NodeHash::from(<[u8; HASH_SIZE]>::try_from(&proof[HASH_SIZE..2 * HASH_SIZE]).unwrap());
    root = node(&level_one, &root);
    let chunk_sibling_end = proof.len() - HASH_SIZE;
    let climbed = climb(
        chunk_leaf(3, &root),
        3,
        tree.chunk_count(),
        &proof[2 * HASH_SIZE..chunk_sibling_end],
    )
    .unwrap();
    let malicious_root = DataRoot::from_hash(climbed);
    let malicious_commitment = data_commitment(&geometry, &malicious_root, tree.data_size());
    assert_eq!(
        verify_segment_range(
            &geometry,
            &malicious_commitment,
            tree.data_size(),
            first,
            bytes,
            &proof,
        ),
        Err(VerifyError::CommitmentMismatch)
    );
}

fn synthetic_tail_range(
    geometry: &Geometry,
    data_size: u64,
    segment_count: u32,
) -> (u64, Vec<u8>, Vec<u8>, DataCommitment) {
    assert!((1..=2).contains(&segment_count));
    let chunk_count = geometry.chunk_count(data_size).unwrap();
    let chunk_index = chunk_count - 1;
    let local_start = geometry.segments_per_chunk() - segment_count;
    let first_segment =
        u64::from(chunk_index) * u64::from(geometry.segments_per_chunk()) + u64::from(local_start);

    let mut bytes = Vec::new();
    let mut nodes = Vec::new();
    for segment_index in local_start..geometry.segments_per_chunk() {
        let length = usize::try_from(
            geometry
                .segment_len(data_size, chunk_index, segment_index)
                .unwrap(),
        )
        .unwrap();
        let segment = vec![u8::try_from(segment_index).unwrap(); length];
        nodes.push(leaf(&segment));
        bytes.extend_from_slice(&segment);
    }

    let mut proof = Vec::new();
    let mut start = local_start;
    let mut end = geometry.segments_per_chunk();
    let mut width = geometry.segments_per_chunk();
    let mut level = 0_u32;
    while width > 1 {
        if start & 1 == 1 {
            let sibling = NodeHash::from([u8::try_from(level + 1).unwrap(); HASH_SIZE]);
            proof.extend_from_slice(sibling.as_bytes());
            nodes.insert(0, sibling);
            start -= 1;
        }
        if end & 1 == 1 && end < width {
            let sibling = NodeHash::from([u8::try_from(level + 65).unwrap(); HASH_SIZE]);
            proof.extend_from_slice(sibling.as_bytes());
            nodes.push(sibling);
            end += 1;
        }
        let mut parents = Vec::with_capacity(nodes.len().div_ceil(2));
        let mut pairs = nodes.chunks_exact(2);
        for pair in &mut pairs {
            parents.push(node(&pair[0], &pair[1]));
        }
        if let Some(carried) = pairs.remainder().first() {
            parents.push(*carried);
        }
        nodes = parents;
        start >>= 1;
        end = end.div_ceil(2);
        width = width.div_ceil(2);
        level += 1;
    }
    assert_eq!(nodes.len(), 1);

    let chunk_leaf = chunk_leaf(chunk_index, &nodes[0]);
    let chunk_sibling_count = depth(chunk_index, chunk_count).unwrap();
    let mut chunk_siblings = Vec::new();
    for sibling_index in 0..chunk_sibling_count {
        let sibling = NodeHash::from([u8::try_from(sibling_index + 97).unwrap(); HASH_SIZE]);
        proof.extend_from_slice(sibling.as_bytes());
        chunk_siblings.extend_from_slice(sibling.as_bytes());
    }
    let root = climb(chunk_leaf, chunk_index, chunk_count, &chunk_siblings).unwrap();
    let witness = size_witness(geometry, data_size);
    proof.extend_from_slice(witness.as_bytes());
    let root = DataRoot::from_hash(root);
    let commitment = data_commitment(geometry, &root, data_size);
    (first_segment, bytes, proof, commitment)
}

fn range_bytes<'a>(geometry: &Geometry, data: &'a [u8], first: u64, count: u64) -> &'a [u8] {
    let start = usize::try_from(first * geometry.segment_size()).unwrap();
    let end = usize::try_from((first + count) * geometry.segment_size())
        .unwrap_or(usize::MAX)
        .min(data.len());
    &data[start..end]
}

fn segment_bytes<'a>(geometry: &Geometry, data_size: u64, global: u64, data: &'a [u8]) -> &'a [u8] {
    let per_chunk = u64::from(geometry.segments_per_chunk());
    let chunk_index = u32::try_from(global / per_chunk).unwrap();
    let segment_index = u32::try_from(global % per_chunk).unwrap();
    let start = usize::try_from(global * geometry.segment_size()).unwrap();
    let length = usize::try_from(
        geometry
            .segment_len(data_size, chunk_index, segment_index)
            .unwrap(),
    )
    .unwrap();
    &data[start..start + length]
}

fn chunk_bytes<'a>(geometry: &Geometry, data: &'a [u8], chunk_index: u32) -> &'a [u8] {
    let chunk_size = usize::try_from(geometry.chunk_size()).unwrap();
    let start = usize::try_from(chunk_index).unwrap() * chunk_size;
    let end = start.saturating_add(chunk_size).min(data.len());
    &data[start..end]
}

fn range_chunk_bytes<'a>(
    geometry: &Geometry,
    data: &'a [u8],
    first: u64,
    count: u64,
) -> (&'a [u8], &'a [u8]) {
    let per_chunk = u64::from(geometry.segments_per_chunk());
    let first_chunk = u32::try_from(first / per_chunk).unwrap();
    let last_chunk = u32::try_from((first + count - 1) / per_chunk).unwrap();
    (
        chunk_bytes(geometry, data, first_chunk),
        chunk_bytes(geometry, data, last_chunk),
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "the helper mirrors both verifier signatures"
)]
fn assert_same_acceptance(
    geometry: &Geometry,
    commitment: &crate::DataCommitment,
    data_size: u64,
    global: u64,
    chunk_index: u32,
    segment_index: u32,
    bytes: &[u8],
    proof: &[u8],
) {
    let range = verify_segment_range(geometry, commitment, data_size, global, bytes, proof);
    let segment = verify_segment(
        geometry,
        commitment,
        data_size,
        chunk_index,
        segment_index,
        bytes,
        proof,
    );
    assert_eq!(
        range.is_ok(),
        segment.is_ok(),
        "global segment {global}: range={range:?}, segment={segment:?}"
    );
}
