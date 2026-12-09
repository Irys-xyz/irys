//! Consecutive segment range proofs (spec §5, §9).

use proptest::prelude::*;

use super::strategies;
use crate::error::{ProofError, SizeError, VerifyError};
use crate::hash::{chunk_leaf, data_commitment, leaf, node};
use crate::shape::climb;
use crate::types::{DataTreeRoot, NodeHash};
use crate::{DataTree, Geometry, HASH_SIZE, verify_segment, verify_segment_range};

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
            let mut changed_proof = proof.clone();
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
        let mut flipped = proof.clone();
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
    let mut long_proof = proof.clone();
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
    let wrong_geometry = Geometry::new(32, 2, geometry.max_data_tx_chunks()).unwrap();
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
    let mut proof = tree.segment_range_proof(first, 1, chunk, chunk).unwrap();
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
    let malicious_root = DataTreeRoot::from_hash(climbed);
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
